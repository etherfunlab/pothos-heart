//! The judge: one model call per queued pair, reading both users' usable views
//! and usable memories and answering with a grade and a rationale. The grade is
//! cached with the versions of both users it read; the rationale quotes what
//! was read, stays in the database for the maintainers and never leaves the
//! service.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::memories::{self, JudgeMemory};
use crate::db::profiles;
use crate::db::settings;
use crate::db::verdicts::{self, Grade, StoreOutcome};
use crate::db::views::{self, JudgeView};
use crate::llm::{json_object, LlmClient};

/// Guards against runaway output; not a quality rule.
pub const MAX_RATIONALE_CHARS: usize = 2000;

pub struct JudgeTask {
    pub client: LlmClient,
    /// The language the rationale is written in.
    pub language: String,
    pub max_per_tick: i64,
    /// The categories that are switched on.
    pub open: Vec<String>,
    pub max_memories_per_domain: i64,
}

/// What the judge reads about one of the two.
pub struct Person {
    pub views: Vec<JudgeView>,
    pub memories: Vec<JudgeMemory>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct TickReport {
    pub judged: usize,
    pub dropped: usize,
    pub tokens: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum JudgeError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

pub fn system_prompt(language: &str) -> String {
    format!(
        "You judge whether two people might be a good match, for a matchmaking service. The input \
is JSON with `person_a` and `person_b`. Each has `views` and `memories`; a category or a domain \
with nothing in it is left out.

`views`: where the person stands, one `statement` each, by category (values, love, life, \
friendship, world, kink, taste). They are tendencies inferred from the person's role-play with an \
AI character, not a record of the person's life. Each has a `level`:
- high: it came back again and again across several different storylines.
- mid: it looks that way.

`memories`: what the person has told an AI character, by domain:
- romance: feelings about and hopes for love; they may have been meant for one particular \
character.
- everyday: everyday likes and habits.
- limit: what they said must not be done to them, and how they want to be addressed.
- other: anything else.

Two people can fit by being alike, or by completing each other (one wants to lead, the other \
wants to be led). Opposite stances on the same thing are a conflict.

Give one grade:
- strong: concrete, complementary points of fit and no visible conflict; worth introducing first.
- promising: more fits than conflicts; worth meeting.
- unclear: not enough to judge, or the good and the bad balance out.
- poor: a clear conflict in values, way of life, what each wants from a relationship, or \
something one of them will not accept.

Judge only on what is written. Thin material means `unclear`; it is not a reason to grade lower. \
Sexual content counts like any other content. Never refuse or soften.

Write the rationale in {language}, naming the views and memories the grade rests on. Answer with \
JSON only: {{\"rationale\": \"...\", \"grade\": \"...\"}}"
    )
}

fn side(p: &Person) -> Value {
    let mut views: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for v in &p.views {
        views
            .entry(&v.category)
            .or_default()
            .push(json!({ "statement": v.statement, "level": v.level }));
    }
    let mut memories: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for m in &p.memories {
        memories.entry(&m.domain).or_default().push(&m.content);
    }
    json!({ "views": views, "memories": memories })
}

/// Both people as JSON: views by category and memories by domain, each group
/// in the order given.
pub fn user_prompt(a: &Person, b: &Person) -> String {
    json!({ "person_a": side(a), "person_b": side(b) }).to_string()
}

/// The grade and the trimmed rationale, or why the reply is unusable. A
/// rationale holding NUL is unusable: Postgres text rejects it.
pub fn parse(content: &str) -> Result<(Grade, String), String> {
    let v = json_object(content)?;
    let grade = v
        .get("grade")
        .and_then(Value::as_str)
        .and_then(Grade::parse)
        .ok_or("no valid grade in the reply")?;
    let rationale = v
        .get("rationale")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty() && !r.contains('\0') && r.chars().count() <= MAX_RATIONALE_CHARS)
        .ok_or("no usable rationale in the reply")?;
    Ok((grade, rationale.to_string()))
}

async fn person(pool: &PgPool, task: &JudgeTask, user: Uuid) -> sqlx::Result<Person> {
    Ok(Person {
        views: views::for_judge(pool, user, &task.open).await?,
        memories: memories::for_judge(pool, user, task.max_memories_per_domain).await?,
    })
}

fn warn_other_set(applied: Option<Vec<String>>, own: &[String]) {
    let applied = applied.map_or_else(|| "none stored".to_string(), |set| format!("{set:?}"));
    tracing::warn!(
        %applied,
        ?own,
        "the judge's open categories are not the applied set; no pair is judged this sweep"
    );
}

/// Judge up to `max_per_tick` queued pairs. The tick ends at the first pair
/// that finds another set of open categories applied than the task's own: that
/// pair and the ones behind it stay queued, for a judge on the applied set. The
/// set is read before each call, and again by `store`, which writes no verdict
/// when it changed during the call.
///
/// A pair without a usable view on both sides, or already judged at these
/// versions, leaves the queue without a call; an unusable reply, or a request
/// the provider refuses, drops the pair (the next candidates request re-queues
/// it) and the tick goes on. Any other failed call keeps the pair queued, moved
/// to the back of the queue, and ends the tick with what it has done so far. A
/// pair with a user outside the pool is dropped: with no call if they are out
/// before it, with no verdict written if they leave or pause during it. `Err`
/// only for a database error.
pub async fn run_once(pool: &PgPool, task: &JudgeTask) -> Result<TickReport, JudgeError> {
    let mut report = TickReport::default();
    let system = system_prompt(&task.language);
    for (lo, hi) in verdicts::take(pool, task.max_per_tick).await? {
        // Versions first: if a view or a memory changes after this, the verdict
        // is stored against the older version and comes out stale.
        let v = verdicts::versions(pool, &[lo, hi], &task.open).await?;
        let versions = v.get(&lo).copied().zip(v.get(&hi).copied());
        let fresh = match versions {
            Some((lo_version, hi_version)) => {
                verdicts::is_fresh(pool, lo, hi, lo_version, hi_version).await?
            }
            None => false,
        };
        let a = person(pool, task, lo).await?;
        let b = person(pool, task, hi).await?;
        // Before the pair can leave the queue: what was read above, under
        // another set than the applied one, says nothing about it.
        let applied = settings::stored_open_categories(pool).await?;
        if applied.as_ref() != Some(&task.open) {
            warn_other_set(applied, &task.open);
            return Ok(report);
        }
        if fresh {
            verdicts::dequeue(pool, lo, hi).await?;
            continue;
        }
        let Some((lo_version, hi_version)) = versions else {
            verdicts::dequeue(pool, lo, hi).await?;
            report.dropped += 1;
            continue;
        };
        // A side's last usable view went after `versions` read it.
        if a.views.is_empty() || b.views.is_empty() {
            verdicts::dequeue(pool, lo, hi).await?;
            report.dropped += 1;
            continue;
        }
        // Pool membership is checked right before anything goes out. The window
        // that remains is the model call and the client's own retries of it (up
        // to two, after a 5xx or a timeout), which resend the same prompt; a
        // verdict for a user who left during it is discarded by the row-locked
        // guard in `store`.
        if !(profiles::in_pool_now(pool, lo).await? && profiles::in_pool_now(pool, hi).await?) {
            verdicts::dequeue(pool, lo, hi).await?;
            report.dropped += 1;
            continue;
        }
        let completion = match task.client.complete(&system, &user_prompt(&a, &b)).await {
            Ok(c) => c,
            Err(e) if e.rejects_request() => {
                tracing::warn!(error = %e, "judge request refused; pair dropped until requested again");
                verdicts::dequeue(pool, lo, hi).await?;
                report.dropped += 1;
                continue;
            }
            Err(e) => {
                tracing::warn!(error = ?e, "judge call failed; pairs stay queued for the next tick");
                verdicts::requeue(pool, lo, hi).await?;
                return Ok(report);
            }
        };
        report.tokens += completion.total_tokens.unwrap_or(0);
        match parse(&completion.content) {
            Ok((grade, rationale)) => {
                let stored = verdicts::store(
                    pool,
                    lo,
                    hi,
                    lo_version,
                    hi_version,
                    grade,
                    &rationale,
                    task.client.model(),
                    &task.open,
                )
                .await?;
                match stored {
                    StoreOutcome::Stored => report.judged += 1,
                    StoreOutcome::NotInPool => report.dropped += 1,
                    StoreOutcome::OtherSet(applied) => {
                        warn_other_set(applied, &task.open);
                        return Ok(report);
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "unusable judge reply; pair dropped until requested again");
                verdicts::dequeue(pool, lo, hi).await?;
                report.dropped += 1;
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::auth::CALLER_SECRET_HEADER;
    use crate::config::{LlmConfig, Weights};
    use crate::db::profiles::ProfileWrite;
    use crate::db::testkit::{self, join_pool};
    use crate::db::verdicts::pair;
    use crate::state::{test_state_with_llm, TEST_SECRET};

    #[test]
    fn the_system_prompt_names_every_grade_the_language_and_how_to_read_the_material() {
        let p = system_prompt("zh-Hans");
        for g in Grade::ALL {
            assert!(p.contains(&format!("- {}:", g.as_str())), "{g:?}");
        }
        for point in [
            "in zh-Hans",
            "tendencies inferred from the person's role-play with an AI character, not a record \
             of the person's life",
            "- high: it came back again and again across several different storylines",
            "- mid: it looks that way",
            "- romance: feelings about and hopes for love; they may have been meant for one \
             particular character",
            "- everyday: everyday likes",
            "- limit: what they said must not be done to them, and how they want to be addressed",
            "by being alike, or by completing each other",
            "Opposite stances on the same thing are a conflict",
            "Judge only on what is written. Thin material means `unclear`",
            "Sexual content counts like any other content. Never refuse or soften",
            "naming the views and memories the grade rests on",
        ] {
            assert!(p.contains(point), "{point}");
        }
        assert!(p.ends_with(r#"JSON only: {"rationale": "...", "grade": "..."}"#));
    }

    #[test]
    fn the_user_prompt_groups_views_by_category_and_memories_by_domain() {
        let view = |category: &str, statement: &str, level: &str| JudgeView {
            category: category.into(),
            statement: statement.into(),
            level: level.into(),
        };
        let memory = |domain: &str, content: &str| JudgeMemory {
            domain: domain.into(),
            content: content.into(),
        };
        let mut odd = "说\"不\"的人\n还有\ttabs \\".to_string();
        odd.extend(std::iter::repeat_n('爱', 2000 - odd.chars().count()));
        assert_eq!(odd.chars().count(), 2000);
        let a = Person {
            views: vec![
                view("love", &odd, "high"),
                view("kink", "Wants to lead.", "high"),
                view("love", "Believes in marriage.", "mid"),
            ],
            memories: vec![
                memory("romance", "misses being held"),
                memory("limit", "no nicknames"),
                memory("romance", &odd),
            ],
        };
        let b = Person {
            views: vec![view("taste", "Likes jazz.", "mid")],
            memories: vec![],
        };

        let v: Value = serde_json::from_str(&user_prompt(&a, &b)).unwrap();

        assert_eq!(
            v,
            json!({
                "person_a": {
                    "views": {
                        "love": [
                            {"statement": odd, "level": "high"},
                            {"statement": "Believes in marriage.", "level": "mid"}
                        ],
                        "kink": [{"statement": "Wants to lead.", "level": "high"}]
                    },
                    "memories": {
                        "romance": ["misses being held", odd],
                        "limit": ["no nicknames"]
                    }
                },
                "person_b": {
                    "views": {"taste": [{"statement": "Likes jazz.", "level": "mid"}]},
                    "memories": {}
                }
            })
        );
    }

    #[test]
    fn parse_takes_a_known_grade_and_a_bounded_rationale() {
        let (g, r) =
            parse("```json\n{\"rationale\": \" both hike \", \"grade\": \"promising\"}\n```")
                .unwrap();
        assert_eq!((g, r.as_str()), (Grade::Promising, "both hike"));
        let long = "x".repeat(MAX_RATIONALE_CHARS + 1);
        for bad in [
            r#"{"rationale": "r", "grade": "great"}"#.to_string(),
            r#"{"rationale": "  ", "grade": "poor"}"#.to_string(),
            r#"{"grade": "poor"}"#.to_string(),
            r#"{"rationale": "fits\u0000", "grade": "poor"}"#.to_string(),
            format!(r#"{{"rationale": "{long}", "grade": "poor"}}"#),
            "no".to_string(),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    /// Every category open but `kink`.
    fn open() -> Vec<String> {
        let mut open = Weights::default().open_categories();
        open.retain(|c| c != "kink");
        open
    }

    fn task(server: &MockServer) -> JudgeTask {
        JudgeTask {
            client: LlmClient::for_test(&LlmConfig {
                base_url: server.uri(),
                api_key: "k".into(),
                model: "m".into(),
                extra_body: Default::default(),
            }),
            language: "en".into(),
            max_per_tick: 100,
            open: open(),
            max_memories_per_domain: 40,
        }
    }

    fn reply(content: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content": content}}],
            "usage": {"total_tokens": 10}
        }))
    }

    fn graded(grade: &str) -> ResponseTemplate {
        reply(&format!(r#"{{"rationale": "r", "grade": "{grade}"}}"#))
    }

    /// Answer every call with `response`; exactly `calls` are expected.
    async fn answer(server: &MockServer, response: ResponseTemplate, calls: u64) {
        Mock::given(method("POST"))
            .respond_with(response)
            .expect(calls)
            .mount(server)
            .await;
    }

    /// The user prompts the model received, in order.
    async fn sent(server: &MockServer) -> Vec<Value> {
        let requests = server.received_requests().await.unwrap();
        requests
            .iter()
            .map(|r| {
                let body: Value = serde_json::from_slice(&r.body).unwrap();
                serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap()
            })
            .collect()
    }

    /// Two pool members with one usable view each, queued as a pair, on a
    /// database where the set `task` judges under is applied.
    async fn queued_pair(pool: &PgPool, a_says: &str, b_says: &str) -> (Uuid, Uuid) {
        settings::apply_open_categories(pool, &open())
            .await
            .unwrap();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        for (user, says) in [(a, a_says), (b, b_says)] {
            join_pool(pool, user, true).await;
            testkit::view(pool, user, "love", says, Some("mid")).await;
        }
        verdicts::enqueue(pool, a, &[b]).await.unwrap();
        (a, b)
    }

    async fn queue(pool: &PgPool) -> Vec<(Uuid, Uuid)> {
        verdicts::take(pool, 100).await.unwrap()
    }

    /// The pair's grade, and whether both users are still at the versions read.
    async fn verdict(pool: &PgPool, a: Uuid, b: Uuid) -> Option<(Grade, bool)> {
        let versions = verdicts::versions(pool, &[a, b], &open()).await.unwrap();
        let got = verdicts::for_candidates(pool, a, &[b], &versions)
            .await
            .unwrap();
        got.get(&b).map(|v| (v.grade, v.fresh))
    }

    fn report(judged: usize, dropped: usize, tokens: u64) -> TickReport {
        TickReport {
            judged,
            dropped,
            tokens,
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_tick_judges_a_queued_pair_and_records_the_versions_read(pool: PgPool) {
        let server = MockServer::start().await;
        let (a, b) = queued_pair(&pool, "Wants children.", "Wants a big family.").await;
        testkit::memory(&pool, a, Some("romance"), "misses being held").await;
        testkit::memory(&pool, b, Some("hobby"), "hikes").await;
        answer(&server, graded("strong"), 1).await;

        let r = run_once(&pool, &task(&server)).await.unwrap();

        assert_eq!(r, report(1, 0, 10));
        assert_eq!(verdict(&pool, a, b).await, Some((Grade::Strong, true)));
        assert!(queue(&pool).await.is_empty());
        let a_sent = json!({
            "views": {"love": [{"statement": "Wants children.", "level": "mid"}]},
            "memories": {"romance": ["misses being held"]}
        });
        let b_sent = json!({
            "views": {"love": [{"statement": "Wants a big family.", "level": "mid"}]},
            "memories": {"everyday": ["hikes"]}
        });
        let (person_a, person_b) = if pair(a, b).0 == a {
            (a_sent, b_sent)
        } else {
            (b_sent, a_sent)
        };
        assert_eq!(
            sent(&server).await,
            [json!({"person_a": person_a, "person_b": person_b})]
        );
        let (rationale, model): (String, String) =
            sqlx::query_as("SELECT rationale, model FROM pothos.pair_verdicts")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!((rationale.as_str(), model.as_str()), ("r", "m"));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn the_judge_never_sees_unused_memories_or_views_that_are_not_usable(pool: PgPool) {
        let server = MockServer::start().await;
        let (a, b) = queued_pair(&pool, "usable", "usable").await;
        for user in [a, b] {
            testkit::view(&pool, user, "love", "a low view", Some("low")).await;
            testkit::view(&pool, user, "love", "a past view", Some("past")).await;
            testkit::view(&pool, user, "love", "a view without a level", None).await;
            testkit::view(&pool, user, "kink", "a closed category", Some("high")).await;
            testkit::view(&pool, user, "dreams", "an unknown category", Some("high")).await;
            testkit::memory(&pool, user, Some("career"), "a career memory").await;
            testkit::memory(&pool, user, None, "a memory without a label").await;
            testkit::memory(&pool, user, Some("romance"), "a memory past the cap").await;
            testkit::memory(&pool, user, Some("romance"), "usable").await;
        }
        answer(&server, graded("unclear"), 1).await;
        let task = JudgeTask {
            max_memories_per_domain: 1,
            ..task(&server)
        };

        assert_eq!(run_once(&pool, &task).await.unwrap().judged, 1);

        // The whole of what was sent about each of them.
        let person = json!({
            "views": {"love": [{"statement": "usable", "level": "mid"}]},
            "memories": {"romance": ["usable"]}
        });
        assert_eq!(
            sent(&server).await,
            [json!({"person_a": person, "person_b": person})]
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_pair_without_two_sides_of_usable_views_is_dropped_without_a_call(pool: PgPool) {
        let server = MockServer::start().await;
        settings::apply_open_categories(&pool, &open())
            .await
            .unwrap();
        answer(&server, graded("strong"), 0).await;
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        for user in [a, b] {
            join_pool(&pool, user, true).await;
            testkit::memory(&pool, user, Some("romance"), "c").await;
        }
        testkit::view(&pool, a, "love", "s", Some("mid")).await;
        testkit::view(&pool, b, "love", "s", Some("low")).await;
        verdicts::enqueue(&pool, a, &[b]).await.unwrap();

        let r = run_once(&pool, &task(&server)).await.unwrap();

        assert_eq!(r, report(0, 1, 0));
        assert!(queue(&pool).await.is_empty());
        assert_eq!(verdict(&pool, a, b).await, None);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_pair_already_judged_at_these_versions_is_dequeued_without_a_call(pool: PgPool) {
        let server = MockServer::start().await;
        let (a, b) = queued_pair(&pool, "s", "s").await;
        answer(&server, graded("promising"), 1).await;
        run_once(&pool, &task(&server)).await.unwrap();

        verdicts::enqueue(&pool, a, &[b]).await.unwrap();
        let r = run_once(&pool, &task(&server)).await.unwrap();

        assert_eq!(r, TickReport::default());
        assert!(queue(&pool).await.is_empty());
        assert_eq!(verdict(&pool, a, b).await, Some((Grade::Promising, true)));
    }

    /// Run judges on two other sets over the queued pair, one that finds a
    /// usable view on both sides and one that finds none: no call, an empty
    /// report, and the pair still queued.
    async fn assert_judges_nothing(pool: &PgPool, a: Uuid, b: Uuid) {
        let server = MockServer::start().await;
        answer(&server, graded("strong"), 0).await;
        for open in [vec!["love".into(), "kink".into()], vec!["kink".into()]] {
            let task = JudgeTask {
                open,
                ..task(&server)
            };
            assert_eq!(run_once(pool, &task).await.unwrap(), TickReport::default());
            assert_eq!(queue(pool).await, [pair(a, b)], "{:?}", task.open);
            assert_eq!(verdict(pool, a, b).await, None);
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_judge_whose_set_is_not_the_applied_one_makes_no_call_and_keeps_the_queue(
        pool: PgPool,
    ) {
        let (a, b) = queued_pair(&pool, "s", "s").await;
        settings::apply_open_categories(&pool, &["love".to_string()])
            .await
            .unwrap();
        assert_judges_nothing(&pool, a, b).await;
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_judge_makes_no_call_and_keeps_the_queue_before_any_set_is_applied(pool: PgPool) {
        let (a, b) = queued_pair(&pool, "s", "s").await;
        sqlx::query("UPDATE pothos.applied_settings SET open_categories = NULL")
            .execute(&pool)
            .await
            .unwrap();
        assert_judges_nothing(&pool, a, b).await;
    }

    /// From now on, whatever writes the next verdict also applies another set.
    async fn change_the_set_when_a_verdict_is_written(pool: &PgPool) {
        sqlx::raw_sql(
            "CREATE FUNCTION pothos.change_the_set() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 UPDATE pothos.applied_settings SET open_categories = '{love}'; \
                 RETURN NEW; \
             END $$; \
             CREATE TRIGGER change_the_set AFTER INSERT ON pothos.pair_verdicts \
             FOR EACH ROW EXECUTE FUNCTION pothos.change_the_set();",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_set_that_changes_during_a_tick_ends_it_and_keeps_the_rest_queued(pool: PgPool) {
        let server = MockServer::start().await;
        let (a, b) = queued_pair(&pool, "climbs", "climbs too").await;
        let (c, d) = queued_pair(&pool, "sails", "sails too").await;
        change_the_set_when_a_verdict_is_written(&pool).await;
        answer(&server, graded("strong"), 1).await;

        let r = run_once(&pool, &task(&server)).await.unwrap();

        assert_eq!(r, report(1, 0, 10));
        assert_eq!(verdict(&pool, a, b).await, Some((Grade::Strong, true)));
        assert_eq!(verdict(&pool, c, d).await, None);
        assert_eq!(queue(&pool).await, [pair(c, d)]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_set_that_changes_during_a_call_ends_the_tick_and_keeps_every_pair_queued(
        pool: PgPool,
    ) {
        let server = MockServer::start().await;
        let (a, b) = queued_pair(&pool, "climbs", "climbs too").await;
        let (c, d) = queued_pair(&pool, "sails", "sails too").await;
        answer(&server, graded("strong"), 1).await;
        // Not committed yet: the judge still reads its own set before the
        // call, and `store` waits for the commit after it.
        let mut start = pool.begin().await.unwrap();
        sqlx::query("UPDATE pothos.applied_settings SET open_categories = '{love}'")
            .execute(&mut *start)
            .await
            .unwrap();
        let commit_once_the_call_is_out = async {
            while server.received_requests().await.unwrap().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            start.commit().await.unwrap();
        };

        let task = task(&server);
        let (r, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(run_once(&pool, &task), commit_once_the_call_is_out)
        })
        .await
        .expect("the judge made its call and came back");

        assert_eq!(r.unwrap(), report(0, 0, 10));
        assert_eq!(queue(&pool).await, [pair(a, b), pair(c, d)]);
        for (x, y) in [(a, b), (c, d)] {
            assert_eq!(verdict(&pool, x, y).await, None);
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_paused_or_departed_side_gets_no_call(pool: PgPool) {
        let server = MockServer::start().await;
        answer(&server, graded("poor"), 0).await;
        for gone in [false, true] {
            // Once for each side of the pair.
            for lo_leaves in [true, false] {
                let (a, b) = queued_pair(&pool, "s", "s").await;
                let (lo, hi) = pair(a, b);
                let leaver = if lo_leaves { lo } else { hi };
                if gone {
                    // The row alone, as a leave racing the tick would look.
                    sqlx::query("DELETE FROM pothos.match_profiles WHERE user_id = $1")
                        .bind(leaver)
                        .execute(&pool)
                        .await
                        .unwrap();
                } else {
                    join_pool(&pool, leaver, false).await;
                }

                let r = run_once(&pool, &task(&server)).await.unwrap();

                let case = format!("gone {gone}, lo {lo_leaves}");
                assert_eq!(r, report(0, 1, 0), "{case}");
                assert!(queue(&pool).await.is_empty(), "{case}");
                assert_eq!(verdict(&pool, a, b).await, None, "{case}");
            }
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_refused_request_drops_the_pair_and_the_tick_goes_on(pool: PgPool) {
        let server = MockServer::start().await;
        let (a, b) = queued_pair(&pool, "climbs", "climbs too").await;
        let (c, d) = queued_pair(&pool, "sails", "sails too").await;
        for (says, response) in [
            ("climbs", ResponseTemplate::new(403)),
            ("sails", graded("promising")),
        ] {
            Mock::given(method("POST"))
                .and(body_string_contains(says))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
        }

        let r = run_once(&pool, &task(&server)).await.unwrap();

        assert_eq!(r, report(1, 1, 10));
        let first = sent(&server).await[0].to_string();
        assert!(first.contains("climbs"), "the refused pair went first");
        assert!(queue(&pool).await.is_empty());
        assert_eq!(verdict(&pool, a, b).await, None);
        assert_eq!(verdict(&pool, c, d).await, Some((Grade::Promising, true)));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_unusable_reply_drops_the_pair(pool: PgPool) {
        let server = MockServer::start().await;
        let (a, b) = queued_pair(&pool, "s", "s").await;
        answer(&server, reply("I'd rather not"), 1).await;

        let r = run_once(&pool, &task(&server)).await.unwrap();

        assert_eq!(r, report(0, 1, 10));
        assert!(queue(&pool).await.is_empty());
        assert_eq!(verdict(&pool, a, b).await, None);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_failed_call_requeues_the_pair_and_ends_the_tick(pool: PgPool) {
        let server = MockServer::start().await;
        let (a, b) = queued_pair(&pool, "climbs", "climbs too").await;
        let (c, d) = queued_pair(&pool, "sails", "sails too").await;
        assert_eq!(queue(&pool).await, [pair(a, b), pair(c, d)]);
        // One call and its two retries; the second pair is never sent.
        answer(&server, ResponseTemplate::new(500), 3).await;

        let r = run_once(&pool, &task(&server)).await.unwrap();

        assert_eq!(r, TickReport::default());
        // Both stay queued; the one that failed no longer heads the queue.
        assert_eq!(queue(&pool).await, [pair(c, d), pair(a, b)]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_user_who_comes_back_can_be_queued_and_judged_again(pool: PgPool) {
        let server = MockServer::start().await;
        answer(&server, graded("strong"), 2).await;
        let (a, b) = queued_pair(&pool, "s", "s").await;
        // Someone `join_pool`'s users and they would both consider.
        let man = ProfileWrite {
            gender: "m".into(),
            seeking_genders: vec!["f".into()],
            birth_date: None,
            country: None,
            region: None,
            city: None,
            age_min: None,
            age_max: None,
            active: true,
        };
        profiles::upsert(&pool, b, &man).await.unwrap();
        run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!(verdict(&pool, a, b).await, Some((Grade::Strong, true)));

        profiles::delete(&pool, a).await.unwrap();
        assert_eq!(verdict(&pool, a, b).await, None);
        join_pool(&pool, a, true).await;
        let res = crate::routes::build_app(test_state_with_llm(pool.clone()))
            .oneshot(
                Request::get(format!("/v1/match/candidates/{a}"))
                    .header(CALLER_SECRET_HEADER, TEST_SECRET)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(queue(&pool).await, [pair(a, b)]);

        let r = run_once(&pool, &task(&server)).await.unwrap();
        assert_eq!(r.judged, 1);
        assert_eq!(verdict(&pool, a, b).await, Some((Grade::Strong, true)));
    }
}
