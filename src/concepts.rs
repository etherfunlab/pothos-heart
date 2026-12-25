//! Files views under the shared concept vocabulary with an LLM: for each view
//! the model names up to three topics it is about, without its stance, so two
//! people's views can be compared topic by topic. A view with no decision yet
//! takes no part in matching. A batch the model refuses, or answers with
//! something that cannot be read, is sent again view by view.

use std::collections::HashMap;

use sqlx::PgPool;
use uuid::Uuid;

use crate::db::concepts::{self as store, Decision, Pending};
use crate::llm::{LlmClient, LlmError};
use crate::scoring;

/// Views per model call.
pub const BATCH: usize = 40;
/// Topics one view may carry; zero is allowed.
pub const MAX_CONCEPTS: usize = 3;
/// Guards against runaway output; not a quality rule.
pub const MAX_LABEL_CHARS: usize = 24;

pub struct ConceptTask {
    pub client: LlmClient,
    pub label_language: String,
    pub max_per_tick: i64,
    /// The categories that are switched on.
    pub open: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Views filed from an answer, those with no topic included.
    pub decided: usize,
    /// Views left for the next tick.
    pub skipped: usize,
    /// Views that got no readable answer even alone (refused, or the reply was
    /// not the JSON asked for), recorded with no topic.
    pub refused: usize,
    pub new_concepts: u64,
    pub vocabulary: usize,
    pub tokens: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ConceptError {
    #[error(transparent)]
    Llm(#[from] LlmError),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    /// The reply to a call holds no answers; why it cannot be read.
    #[error("no view of the batch got a readable answer: {0}")]
    Unreadable(String),
}

impl ConceptError {
    /// The model did not answer this one request: it was refused, or the reply
    /// is not the JSON asked for. Another request may fare better.
    fn unanswered(&self) -> bool {
        match self {
            Self::Llm(e) => e.rejects_request(),
            Self::Unreadable(_) => true,
            Self::Db(_) => false,
        }
    }

    /// Why a view sent alone is held, for the log: nothing of the view or of
    /// the reply's text.
    fn reason(&self) -> String {
        match self {
            Self::Unreadable(_) => "the reply could not be read".into(),
            Self::Llm(LlmError::NoContent) => "no content".into(),
            e => e.to_string(),
        }
    }
}

pub fn system_prompt(label_language: &str) -> String {
    format!(
        "You file people's views under a shared vocabulary of topics, so that two people \
can be compared by the topics they both have a view on.

The input is JSON with `vocabulary` (the existing topic labels) and `views` (each with an \
index `i`, a `category` and the `statement`, one sentence about where a person stands).

For every view, give 0 to {MAX_CONCEPTS} topic labels:
- Label what the view is about, never the stance it takes. \"Believes in marriage\" and \
\"does not believe in marriage\" both get \"marriage\"; wanting to lead and wanting to follow \
get the same label.
- Pick the level at which two people would say \"we each have our own attitude to this\": \
\"marriage\", not \"relationships\" and not \"marrying before thirty\".
- Reuse a vocabulary label whenever it means the same thing, whatever language the statement \
is in.
- Coin a new label only when no existing label fits. Write new labels in {label_language}, \
at most {MAX_LABEL_CHARS} characters.
- Give an empty list for a view with nothing two people could compare.
- File sexual content as what it is. Never refuse or soften.

Answer with JSON only, one entry per view: \
{{\"results\": [{{\"i\": 0, \"concepts\": [\"...\"]}}]}}"
    )
}

pub fn user_prompt(vocabulary: &[String], batch: &[Pending]) -> String {
    let views: Vec<serde_json::Value> = batch
        .iter()
        .enumerate()
        .map(|(i, p)| serde_json::json!({"i": i, "category": p.category, "statement": p.statement}))
        .collect();
    serde_json::json!({ "vocabulary": vocabulary, "views": views }).to_string()
}

/// The decisions a reply supports, and how many views of the batch it left
/// undecided. Each entry is read alone; `Err` only when the reply holds no
/// readable `results` array at all.
pub fn parse(content: &str, batch: &[Pending]) -> Result<(Vec<Decision>, usize), String> {
    let v = crate::llm::json_object(content)?;
    let items = v
        .get("results")
        .and_then(|r| r.as_array())
        .ok_or("no results array in the reply")?;

    let index = |item: &serde_json::Value| item.get("i").and_then(|i| i.as_u64());
    let mut seen: HashMap<u64, usize> = HashMap::new();
    for i in items.iter().filter_map(index) {
        *seen.entry(i).or_default() += 1;
    }
    let mut decisions = Vec::new();
    for item in items {
        let Some(i) = index(item) else { continue };
        if seen[&i] > 1 {
            continue; // ambiguous: the model answered this view twice
        }
        let Some(p) = usize::try_from(i).ok().and_then(|i| batch.get(i)) else {
            continue;
        };
        let Some(answered) = item.get("concepts").and_then(|c| c.as_array()) else {
            continue;
        };
        decisions.push(Decision {
            view_id: p.view_id,
            concepts: labels(answered),
        });
    }
    let skipped = batch.len() - decisions.len();
    Ok((decisions, skipped))
}

/// The first `MAX_CONCEPTS` canonical labels within the length cap, repeats
/// and labels with a control character dropped (Postgres stores no NUL). What
/// breaks a rule is left out and the rest stands: at temperature 0 the same
/// view would get the same answer again.
fn labels(answered: &[serde_json::Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in answered
        .iter()
        .filter_map(|x| scoring::canon(x.as_str()?))
        .filter(|c| c.chars().count() <= MAX_LABEL_CHARS && !c.chars().any(char::is_control))
    {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out.truncate(MAX_CONCEPTS);
    out
}

/// File up to `max_per_tick` undecided views, batch by batch, each call seeing
/// the concepts the ones before it coined. A batch that is refused, or whose
/// reply cannot be read, is sent again view by view; when that answers none of
/// its views, the tick ends with the batch's error. Any other failed call ends
/// the tick at once.
pub async fn run_once(pool: &PgPool, task: &ConceptTask) -> Result<TickReport, ConceptError> {
    let pending = store::undecided(pool, &task.open, task.max_per_tick).await?;
    let mut report = TickReport::default();
    if pending.is_empty() {
        return Ok(report);
    }
    let system = system_prompt(&task.label_language);
    for chunk in pending.chunks(BATCH) {
        let batch = still_pending(pool, task, chunk).await?;
        if batch.is_empty() {
            continue;
        }
        match file(pool, task, &system, &batch, &mut report).await {
            Ok(()) => {}
            // Nothing to split: the view was already sent alone.
            Err(e @ ConceptError::Unreadable(_)) if batch.len() == 1 => return Err(e),
            Err(e) if e.unanswered() => {
                tracing::warn!(error = %e, views = batch.len(), "concept batch refused or unreadable; sending its views one by one");
                file_one_by_one(pool, task, &system, &batch, e, &mut report).await?;
            }
            Err(e) => return Err(e),
        }
    }
    report.vocabulary = store::vocabulary(pool).await?.len();
    Ok(report)
}

/// The views of `views` that may still be sent: calls take time, and an owner
/// can leave the pool meanwhile.
async fn still_pending(
    pool: &PgPool,
    task: &ConceptTask,
    views: &[Pending],
) -> sqlx::Result<Vec<Pending>> {
    let ids: Vec<Uuid> = views.iter().map(|p| p.view_id).collect();
    let live = store::still_pending(pool, &ids, &task.open).await?;
    Ok(views
        .iter()
        .filter(|p| live.contains(&p.view_id))
        .cloned()
        .collect())
}

/// One model call over `batch`, with the vocabulary as it stands now: record
/// what the answer decides and count it. `Err` when there was no answer to read.
async fn file(
    pool: &PgPool,
    task: &ConceptTask,
    system: &str,
    batch: &[Pending],
    report: &mut TickReport,
) -> Result<(), ConceptError> {
    let vocabulary = store::vocabulary(pool).await?;
    let user = user_prompt(&vocabulary, batch);
    let completion = task.client.complete(system, &user).await?;
    report.tokens += completion.total_tokens.unwrap_or(0);
    let (decisions, skipped) =
        parse(&completion.content, batch).map_err(ConceptError::Unreadable)?;
    let recorded = store::record(pool, task.client.model(), &decisions).await?;
    report.decided += recorded.written;
    report.skipped += skipped + decisions.len() - recorded.written;
    report.new_concepts += recorded.new_concepts;
    Ok(())
}

/// Send each view of a refused or unreadable batch alone. One that is again
/// refused, or whose own reply cannot be read, is recorded with no topic, but
/// only when another view of the batch was answered: a model that answers none
/// of them is failing every request, not these views, so nothing is recorded
/// and `batch_error` ends the tick. Each view recorded this way is logged by
/// id. With no view left to send, the tick goes on.
async fn file_one_by_one(
    pool: &PgPool,
    task: &ConceptTask,
    system: &str,
    batch: &[Pending],
    batch_error: ConceptError,
    report: &mut TickReport,
) -> Result<(), ConceptError> {
    let mut answered = false;
    let mut held = Vec::new();
    for view in batch {
        let one = still_pending(pool, task, std::slice::from_ref(view)).await?;
        if one.is_empty() {
            continue;
        }
        match file(pool, task, system, &one, report).await {
            Ok(()) => answered = true,
            Err(e) if e.unanswered() => held.push((view.view_id, e.reason())),
            Err(e) => return Err(e),
        }
    }
    if !answered && !held.is_empty() {
        return Err(batch_error);
    }
    for (view_id, reason) in held {
        let no_topic = Decision {
            view_id,
            concepts: vec![],
        };
        let recorded = store::record(pool, task.client.model(), &[no_topic]).await?;
        if recorded.written == 0 {
            report.skipped += 1;
            continue;
        }
        tracing::warn!(view = %view_id, reason, "a view got no usable answer on its own and is recorded as taking no part");
        report.refused += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use sqlx::PgPool;
    use uuid::Uuid;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::{LlmConfig, Weights};
    use crate::db::testkit;

    fn pending(statement: &str) -> Pending {
        Pending {
            view_id: Uuid::new_v4(),
            category: "love".into(),
            statement: statement.into(),
        }
    }

    fn batch_of(n: usize) -> Vec<Pending> {
        (0..n).map(|i| pending(&format!("view {i}"))).collect()
    }

    fn decision(view: &Pending, concepts: &[&str]) -> Decision {
        Decision {
            view_id: view.view_id,
            concepts: concepts.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn the_system_prompt_states_the_rules() {
        let p = system_prompt("zh-Hans");
        for rule in [
            "zh-Hans",
            &format!("0 to {MAX_CONCEPTS}"),
            &format!("at most {MAX_LABEL_CHARS} characters"),
            "stance",
            "Never refuse or soften",
        ] {
            assert!(p.contains(rule), "{rule}");
        }
        assert!(p.ends_with(
            r#"Answer with JSON only, one entry per view: {"results": [{"i": 0, "concepts": ["..."]}]}"#
        ));
    }

    #[test]
    fn the_user_prompt_is_json_carrying_statements_verbatim() {
        let mut odd = "说\"不\"的人\n还有\ttabs ".to_string();
        odd.extend(std::iter::repeat_n('爱', 2000 - odd.chars().count()));
        assert_eq!(odd.chars().count(), 2000);
        let vocabulary = ["婚姻".to_string(), "jazz".to_string()];
        let batch = [pending(&odd), pending("Believes in marriage.")];

        let v: serde_json::Value = serde_json::from_str(&user_prompt(&vocabulary, &batch)).unwrap();
        assert_eq!(v["vocabulary"], serde_json::json!(["婚姻", "jazz"]));
        assert_eq!(
            v["views"],
            serde_json::json!([
                {"i": 0, "category": "love", "statement": odd},
                {"i": 1, "category": "love", "statement": "Believes in marriage."}
            ])
        );
    }

    #[test]
    fn parse_reads_fenced_or_wrapped_json() {
        let batch = batch_of(2);
        let json = r#"{"results":[{"i":1,"concepts":[]},{"i":0,"concepts":["marriage"]}]}"#;
        for content in [
            json.to_string(),
            format!("```json\n{json}\n```"),
            format!("Here you go:\n{json}\nDone."),
        ] {
            assert_eq!(
                parse(&content, &batch).unwrap(),
                (
                    vec![decision(&batch[1], &[]), decision(&batch[0], &["marriage"])],
                    0
                ),
                "{content}"
            );
        }
    }

    #[test]
    fn parse_keeps_what_it_can_of_each_entry() {
        let too_long = "x".repeat(MAX_LABEL_CHARS + 1);
        let cjk_at_cap = "爵".repeat(MAX_LABEL_CHARS);
        let cases = [
            (serde_json::json!(["a", "b", "c", "d"]), vec!["a", "b", "c"]),
            (serde_json::json!([too_long, "jazz"]), vec!["jazz"]),
            (serde_json::json!([too_long]), vec![]),
            (serde_json::json!(["   "]), vec![]),
            (serde_json::json!(["ja\u{0}zz", "jazz"]), vec!["jazz"]),
            (
                serde_json::json!([" Jazz ", "jazz", "BARS"]),
                vec!["jazz", "bars"],
            ),
            (serde_json::json!([cjk_at_cap]), vec![cjk_at_cap.as_str()]),
            (serde_json::json!([7, "jazz", null]), vec!["jazz"]),
        ];
        let batch = batch_of(cases.len());
        let results: Vec<_> = cases
            .iter()
            .enumerate()
            .map(|(i, (concepts, _))| serde_json::json!({"i": i, "concepts": concepts}))
            .collect();
        let expected: Vec<_> = cases
            .iter()
            .zip(&batch)
            .map(|((_, kept), view)| decision(view, kept))
            .collect();
        let content = serde_json::json!({ "results": results }).to_string();
        assert_eq!(parse(&content, &batch).unwrap(), (expected, 0));
    }

    #[test]
    fn parse_leaves_missing_duplicated_and_malformed_entries_for_the_next_tick() {
        let batch = batch_of(5);
        // 0 answered twice, 1 with an index that is text, 2 with no list,
        // 3 never answered.
        let content = serde_json::json!({"results": [
            {"i": 0, "concepts": ["x"]},
            {"i": 0, "concepts": ["y"]},
            {"i": "1", "concepts": ["jazz"]},
            {"i": 2, "concepts": "jazz"},
            {"i": 4, "concepts": ["jazz"]},
            {"i": 99, "concepts": ["z"]}
        ]})
        .to_string();
        assert_eq!(
            parse(&content, &batch).unwrap(),
            (vec![decision(&batch[4], &["jazz"])], 4)
        );
    }

    #[test]
    fn parse_rejects_a_reply_with_no_results_array() {
        let batch = batch_of(1);
        for content in [
            "I can't help with that.",
            r#"{"answer": 1}"#,
            r#"{"results": "none"}"#,
            "} {",
        ] {
            assert!(parse(content, &batch).is_err(), "{content}");
        }
    }

    fn task(server: &MockServer) -> ConceptTask {
        ConceptTask {
            client: LlmClient::for_test(&LlmConfig {
                base_url: server.uri(),
                api_key: "k".into(),
                model: "m".into(),
                extra_body: Default::default(),
            }),
            label_language: "en".into(),
            max_per_tick: 200,
            open: Weights::default().open_categories(),
        }
    }

    fn reply(content: impl Into<String>) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "choices": [{"message": {"content": content.into()}}],
            "usage": {"total_tokens": 10}
        }))
    }

    /// An answer filing each of the first `n` views under `label`.
    fn all_under(n: usize, label: &str) -> ResponseTemplate {
        let results: Vec<_> = (0..n)
            .map(|i| serde_json::json!({"i": i, "concepts": [label]}))
            .collect();
        reply(serde_json::json!({ "results": results }).to_string())
    }

    /// Answer every request whose body contains all of `parts`, unless a mock
    /// mounted earlier does. `calls` is how many times that must happen.
    async fn on(server: &MockServer, parts: &[&str], response: ResponseTemplate, calls: u64) {
        let mut mock = Mock::given(method("POST")).and(path("/chat/completions"));
        for part in parts {
            mock = mock.and(body_string_contains(*part));
        }
        mock.respond_with(response)
            .expect(calls)
            .mount(server)
            .await;
    }

    /// A pool member with `n` usable views, "view 00" the oldest.
    async fn member_with_views(pool: &PgPool, n: usize) -> Uuid {
        let user = Uuid::new_v4();
        testkit::join_pool(pool, user, true).await;
        for i in 0..n {
            testkit::view(pool, user, "love", &format!("view {i:02}"), Some("mid")).await;
        }
        user
    }

    /// From now on, `user` is paused by whatever writes the next decision.
    async fn pause_when_a_decision_is_written(pool: &PgPool, user: Uuid) {
        sqlx::raw_sql(&format!(
            "CREATE FUNCTION pothos.pause_user() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 UPDATE pothos.match_profiles SET active = false WHERE user_id = '{user}'; \
                 RETURN NEW; \
             END $$; \
             CREATE TRIGGER pause_user AFTER INSERT ON pothos.view_decisions \
             FOR EACH ROW EXECUTE FUNCTION pothos.pause_user();"
        ))
        .execute(pool)
        .await
        .unwrap();
    }

    /// The user message of the n-th request the fake model received, parsed.
    async fn sent(server: &MockServer, n: usize) -> serde_json::Value {
        let reqs = server.received_requests().await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&reqs[n].body).unwrap();
        serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap()
    }

    /// Every decided view's statement and topics, by statement.
    async fn filed(pool: &PgPool) -> Vec<(String, Vec<String>)> {
        sqlx::query_as(
            "SELECT v.statement, ARRAY(SELECT c.concept FROM pothos.view_concepts c \
                                       WHERE c.view_id = v.id ORDER BY c.concept) \
             FROM pothos.view_mirror v JOIN pothos.view_decisions d ON d.view_id = v.id \
             ORDER BY v.statement",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    fn row(statement: &str, concepts: &[&str]) -> (String, Vec<String>) {
        (
            statement.into(),
            concepts.iter().map(|s| s.to_string()).collect(),
        )
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_tick_files_pending_views_and_reports(pool: PgPool) {
        let server = MockServer::start().await;
        let earlier = Uuid::new_v4();
        testkit::join_pool(&pool, earlier, true).await;
        let done = testkit::view(&pool, earlier, "love", "decided", Some("high")).await;
        testkit::decide(&pool, done, &["marriage"]).await;
        member_with_views(&pool, 4).await;
        // View 02 gets no answer.
        let answer = r#"{"results":[{"i":0,"concepts":["marriage"]},{"i":1,"concepts":[]},
                                    {"i":3,"concepts":[" Marriage ","Children"]}]}"#;
        on(&server, &[], reply(answer), 1).await;

        assert_eq!(
            run_once(&pool, &task(&server)).await.unwrap(),
            TickReport {
                decided: 3,
                skipped: 1,
                refused: 0,
                new_concepts: 1,
                vocabulary: 2,
                tokens: 10
            }
        );
        let prompt = sent(&server, 0).await;
        assert_eq!(prompt["vocabulary"], serde_json::json!(["marriage"]));
        assert_eq!(prompt["views"].as_array().unwrap().len(), 4);
        assert_eq!(
            filed(&pool).await,
            vec![
                row("decided", &["marriage"]),
                row("view 00", &["marriage"]),
                row("view 01", &[]),
                row("view 03", &["children", "marriage"]),
            ]
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn each_batch_sees_the_concepts_the_one_before_coined(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, BATCH + 1).await;
        on(&server, &["view 40", "coined"], all_under(1, "coined"), 1).await;
        on(&server, &["view 00"], all_under(BATCH, "coined"), 1).await;

        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!(
            r,
            TickReport {
                decided: BATCH + 1,
                new_concepts: 1,
                vocabulary: 1,
                tokens: 20,
                ..Default::default()
            }
        );
        assert_eq!(sent(&server, 0).await["vocabulary"], serde_json::json!([]));
        assert_eq!(
            sent(&server, 1).await["vocabulary"],
            serde_json::json!(["coined"])
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_unreadable_batch_is_resent_view_by_view(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, 3).await;
        let prose = || reply("sorry, no");
        on(&server, &["view 00", "view 02"], prose(), 1).await;
        on(&server, &["view 01"], prose(), 1).await;
        on(&server, &["view 00"], all_under(1, "marriage"), 1).await;
        // Sent after view 00 was filed, so it sees what that one coined.
        let second = all_under(1, "marriage");
        on(&server, &["view 02", "marriage"], second, 1).await;

        assert_eq!(
            run_once(&pool, &task(&server)).await.unwrap(),
            TickReport {
                decided: 2,
                skipped: 0,
                refused: 1,
                new_concepts: 1,
                vocabulary: 1,
                tokens: 40
            }
        );
        assert_eq!(
            filed(&pool).await,
            vec![
                row("view 00", &["marriage"]),
                row("view 01", &[]),
                row("view 02", &["marriage"]),
            ]
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn the_tick_goes_on_after_an_unreadable_batch(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, BATCH + 1).await;
        on(&server, &["view 00", "view 39"], reply("sorry, no"), 1).await;
        on(&server, &["view 07"], reply("sorry, no"), 1).await;
        // The other 39 alone, then the second batch.
        on(&server, &[], all_under(1, "marriage"), BATCH as u64).await;

        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!((r.decided, r.skipped, r.refused), (BATCH, 0, 1));
        let filed = filed(&pool).await;
        assert_eq!(filed[7], row("view 07", &[]));
        assert_eq!(filed[BATCH], row("view 40", &["marriage"]));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_batch_unreadable_view_by_view_records_nothing_and_ends_the_tick(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, BATCH + 1).await;
        on(&server, &["view 40"], reply("sorry, no"), 0).await;
        let calls = 1 + BATCH as u64;
        on(&server, &[], reply("sorry, no"), calls).await;

        let err = run_once(&pool, &task(&server)).await.unwrap_err();
        assert!(matches!(err, ConceptError::Unreadable(_)), "{err:?}");
        assert!(filed(&pool).await.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_single_pending_view_with_an_unreadable_reply_is_left_undecided(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, 1).await;
        on(&server, &[], reply("sorry, no"), 1).await;

        let err = run_once(&pool, &task(&server)).await.unwrap_err();
        assert!(matches!(err, ConceptError::Unreadable(_)), "{err:?}");
        assert!(filed(&pool).await.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_refusal_is_not_recorded_when_the_only_other_reply_is_unreadable(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, 2).await;
        let refusal = || ResponseTemplate::new(400);
        on(&server, &["view 00", "view 01"], refusal(), 1).await;
        on(&server, &["view 00"], refusal(), 1).await;
        on(&server, &["view 01"], reply("sorry, no"), 1).await;

        let err = run_once(&pool, &task(&server)).await.unwrap_err();
        assert!(
            matches!(err, ConceptError::Llm(LlmError::Status(400))),
            "{err:?}"
        );
        assert!(filed(&pool).await.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_refused_batch_is_resent_view_by_view_and_a_view_refused_alone_takes_no_part(
        pool: PgPool,
    ) {
        let server = MockServer::start().await;
        member_with_views(&pool, 3).await;
        let refusal = || ResponseTemplate::new(400);
        on(&server, &["view 00", "view 02"], refusal(), 1).await;
        on(&server, &["view 01"], refusal(), 1).await;
        on(&server, &["view 00"], all_under(1, "marriage"), 1).await;
        // Sent after view 00 was filed, so it sees what that one coined.
        let second = all_under(1, "marriage");
        on(&server, &["view 02", "marriage"], second, 1).await;

        assert_eq!(
            run_once(&pool, &task(&server)).await.unwrap(),
            TickReport {
                decided: 2,
                skipped: 0,
                refused: 1,
                new_concepts: 1,
                vocabulary: 1,
                tokens: 20
            }
        );
        assert_eq!(
            filed(&pool).await,
            vec![
                row("view 00", &["marriage"]),
                row("view 01", &[]),
                row("view 02", &["marriage"]),
            ]
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn the_tick_goes_on_after_a_refused_batch(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, BATCH + 1).await;
        let refusal = || ResponseTemplate::new(400);
        on(&server, &["view 00", "view 39"], refusal(), 1).await;
        on(&server, &["view 07"], refusal(), 1).await;
        // The other 39 alone, then the second batch.
        on(&server, &[], all_under(1, "marriage"), BATCH as u64).await;

        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!((r.decided, r.skipped, r.refused), (BATCH, 0, 1));
        let filed = filed(&pool).await;
        assert_eq!(filed[7], row("view 07", &[]));
        assert_eq!(filed[BATCH], row("view 40", &["marriage"]));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_refused_view_whose_owner_left_meanwhile_counts_as_skipped(pool: PgPool) {
        let server = MockServer::start().await;
        let leaves = member_with_views(&pool, 1).await;
        let stays = Uuid::new_v4();
        testkit::join_pool(&pool, stays, true).await;
        for statement in ["view 01", "view 02"] {
            testkit::view(&pool, stays, "love", statement, Some("mid")).await;
        }
        pause_when_a_decision_is_written(&pool, leaves).await;
        // The batch, then views 00 and 01 alone; view 02 is answered.
        let refusal = || ResponseTemplate::new(400);
        on(&server, &["view 00"], refusal(), 2).await;
        on(&server, &["view 01"], refusal(), 1).await;
        on(&server, &["view 02"], all_under(1, "marriage"), 1).await;

        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!((r.decided, r.skipped, r.refused), (1, 1, 1));
        assert_eq!(
            filed(&pool).await,
            vec![row("view 01", &[]), row("view 02", &["marriage"])]
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn the_tick_goes_on_when_a_refused_batch_has_no_view_left_to_resend(pool: PgPool) {
        let server = MockServer::start().await;
        let leaves = member_with_views(&pool, BATCH).await;
        let stays = Uuid::new_v4();
        testkit::join_pool(&pool, stays, true).await;
        testkit::view(&pool, stays, "love", "view 40", Some("mid")).await;
        // The first batch's owner is paused while the model is refusing it.
        // The responder is synchronous, so the write runs on its own thread.
        let db = pool.connect_options();
        Mock::given(body_string_contains("view 00"))
            .respond_with(move |_: &wiremock::Request| {
                let db = (*db).clone();
                std::thread::spawn(move || {
                    let runtime = tokio::runtime::Runtime::new().unwrap();
                    runtime.block_on(async {
                        let pool = PgPool::connect_with(db).await.unwrap();
                        testkit::join_pool(&pool, leaves, false).await;
                        pool.close().await;
                    });
                })
                .join()
                .unwrap();
                ResponseTemplate::new(400)
            })
            .expect(1)
            .mount(&server)
            .await;
        on(&server, &["view 40"], all_under(1, "marriage"), 1).await;

        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!((r.decided, r.skipped, r.refused), (1, 0, 0));
        assert_eq!(filed(&pool).await, vec![row("view 40", &["marriage"])]);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_batch_refused_view_by_view_records_nothing_and_ends_the_tick(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, BATCH + 1).await;
        on(&server, &["view 40"], ResponseTemplate::new(404), 0).await;
        let calls = 1 + BATCH as u64;
        on(&server, &[], ResponseTemplate::new(404), calls).await;

        let err = run_once(&pool, &task(&server)).await.unwrap_err();
        assert!(
            matches!(err, ConceptError::Llm(LlmError::Status(404))),
            "{err:?}"
        );
        assert!(filed(&pool).await.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_single_pending_view_that_is_refused_is_left_undecided(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, 1).await;
        on(&server, &[], ResponseTemplate::new(400), 2).await;

        let err = run_once(&pool, &task(&server)).await.unwrap_err();
        assert!(
            matches!(err, ConceptError::Llm(LlmError::Status(400))),
            "{err:?}"
        );
        assert!(filed(&pool).await.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_unreachable_model_ends_the_tick(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, BATCH + 1).await;
        on(&server, &[], ResponseTemplate::new(429), 1).await;

        let err = run_once(&pool, &task(&server)).await.unwrap_err();
        assert!(
            matches!(err, ConceptError::Llm(LlmError::Status(429))),
            "{err:?}"
        );
        assert!(filed(&pool).await.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn views_of_a_paused_user_are_never_sent(pool: PgPool) {
        let server = MockServer::start().await;
        let user = Uuid::new_v4();
        testkit::join_pool(&pool, user, false).await;
        testkit::view(&pool, user, "love", "view 00", Some("high")).await;
        on(&server, &[], all_under(1, "marriage"), 0).await;

        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!(r, TickReport::default());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_view_whose_owner_left_during_the_tick_is_not_sent(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, BATCH).await;
        let leaves = Uuid::new_v4();
        testkit::join_pool(&pool, leaves, true).await;
        testkit::view(&pool, leaves, "love", "view 40", Some("mid")).await;
        pause_when_a_decision_is_written(&pool, leaves).await;
        on(&server, &[], all_under(BATCH, "marriage"), 1).await;

        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!((r.decided, r.skipped, r.refused), (BATCH, 0, 0));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        let filed = filed(&pool).await;
        assert_eq!(filed.len(), BATCH);
        assert!(filed.iter().all(|(statement, _)| statement != "view 40"));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn with_every_category_closed_nothing_is_sent(pool: PgPool) {
        let server = MockServer::start().await;
        member_with_views(&pool, 2).await;
        on(&server, &[], all_under(2, "marriage"), 0).await;

        let closed = ConceptTask {
            open: vec![],
            ..task(&server)
        };
        let r = run_once(&pool, &closed).await.unwrap();
        assert_eq!(r, TickReport::default());
    }
}
