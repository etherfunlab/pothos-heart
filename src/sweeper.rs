//! Pulls the engine's exports into the mirrors. Each page is committed with
//! its cursor in one transaction, so a failure mid-walk leaves the cursor at
//! the last page that landed — never ahead of the data.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use crate::concepts::ConceptTask;
use crate::db::{erasures, memories, row_deletions, views};
use crate::engine_client::{EngineClient, EngineError};
use crate::judge::JudgeTask;

#[derive(Debug, thiserror::Error)]
pub enum SweepError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// How far behind the stored cursor each sweep starts. The engine stamps a
/// row when its write starts but the row is visible only at commit, so a
/// late-committing row can carry a timestamp the cursor already passed.
/// Re-returned rows are applied again to no effect.
const OVERLAP: chrono::Duration = chrono::Duration::seconds(5);

/// Walk the memories export from just behind its cursor to the end. Within
/// the walk `next` is passed back verbatim. Returns rows received (re-fetched
/// ones included).
pub async fn run_memories_once(pool: &PgPool, client: &EngineClient) -> Result<usize, SweepError> {
    let (mut since, mut after_id) = match memories::load_cursor(pool).await? {
        Some(c) => (c.created_at - OVERLAP, Uuid::nil()),
        None => (DateTime::<Utc>::UNIX_EPOCH, Uuid::nil()),
    };
    let mut total = 0;
    loop {
        let page = client.memory_changes(since, after_id).await?;
        if page.memories.is_empty() {
            break;
        }
        memories::apply_page(pool, &page.memories).await?;
        total += page.memories.len();
        let Some(next) = page.next else { break };
        // A conforming engine's `next` is always strictly past the request
        // position; anything else would re-fetch the same page forever.
        if (next.created_at, next.id) <= (since, after_id) {
            tracing::warn!(
                ?next,
                "engine memories cursor did not advance; ending sweep"
            );
            break;
        }
        (since, after_id) = (next.created_at, next.id);
    }
    Ok(total)
}

/// Walk the views export from just behind its cursor to the end, or from the
/// start when a full walk is due: `rewalk` is above zero and that long has
/// passed since the last one reached the end. The engine can move a view's
/// level without touching the row's `updated_at`, and only a full walk sees
/// that. Without a views secret nothing is requested. Returns rows received
/// (re-fetched ones included).
pub async fn run_views_once(
    pool: &PgPool,
    client: &EngineClient,
    rewalk: Duration,
) -> Result<usize, SweepError> {
    if !client.has_views() {
        return Ok(0);
    }
    let state = views::load_cursor(pool).await?;
    let full = rewalk > Duration::ZERO
        && state.full_walk_at.is_none_or(|at| {
            // A stamp ahead of this clock counts as just made.
            (Utc::now() - at).to_std().unwrap_or_default() >= rewalk
        });
    let (mut since, mut after_id) = match state.cursor {
        Some(c) if !full => (c.updated_at - OVERLAP, Uuid::nil()),
        _ => (DateTime::<Utc>::UNIX_EPOCH, Uuid::nil()),
    };
    let mut total = 0;
    let reached_end = loop {
        let page = client.view_changes(since, after_id).await?;
        if page.views.is_empty() {
            break true;
        }
        views::apply_page(pool, &page.views).await?;
        total += page.views.len();
        let Some(next) = page.next else { break true };
        if (next.updated_at, next.id) <= (since, after_id) {
            tracing::warn!(?next, "engine views cursor did not advance; ending sweep");
            break false;
        }
        (since, after_id) = (next.updated_at, next.id);
    };
    if full && reached_end {
        views::mark_full_walk(pool).await?;
    }
    Ok(total)
}

/// Walk the erasure (tombstone) stream from just behind its cursor to the
/// end, dropping every erased user's mirrored and derived rows. Returns
/// tombstones applied (re-fetched ones included).
pub async fn run_erasures_once(pool: &PgPool, client: &EngineClient) -> Result<usize, SweepError> {
    let (mut since, mut after_user) = match erasures::load_cursor(pool).await? {
        Some(c) => (c.erased_at - OVERLAP, Uuid::nil()),
        None => (DateTime::<Utc>::UNIX_EPOCH, Uuid::nil()),
    };
    let mut total = 0;
    loop {
        let page = client.deletions(since, after_user).await?;
        if page.erasures.is_empty() {
            break;
        }
        erasures::apply_page(pool, &page.erasures).await?;
        total += page.erasures.len();
        let Some(next) = page.next else { break };
        if (next.erased_at, next.user_id) <= (since, after_user) {
            tracing::warn!(?next, "engine erasure cursor did not advance; ending sweep");
            break;
        }
        (since, after_user) = (next.erased_at, next.user_id);
    }
    Ok(total)
}

/// Walk the row-deletion stream from just behind its cursor to the end,
/// dropping each deleted row from its mirror. Returns tombstones applied
/// (re-fetched ones included).
pub async fn run_row_deletions_once(
    pool: &PgPool,
    client: &EngineClient,
) -> Result<usize, SweepError> {
    let (mut since, mut after_id) = match row_deletions::load_cursor(pool).await? {
        Some(c) => (c.deleted_at - OVERLAP, Uuid::nil()),
        None => (DateTime::<Utc>::UNIX_EPOCH, Uuid::nil()),
    };
    let mut total = 0;
    loop {
        let page = client.row_deletions(since, after_id).await?;
        if page.deletions.is_empty() {
            break;
        }
        row_deletions::apply_page(pool, &page.deletions).await?;
        total += page.deletions.len();
        let Some(next) = page.next else { break };
        if (next.deleted_at, next.id) <= (since, after_id) {
            tracing::warn!(
                ?next,
                "engine row-deletion cursor did not advance; ending sweep"
            );
            break;
        }
        (since, after_id) = (next.deleted_at, next.id);
    }
    Ok(total)
}

/// Log a step that ended with an error. A 403 or a 404 from one of the three
/// streams behind the export secret is a setting to correct on either side.
fn warn_failed(stream: &str, e: &SweepError) {
    match e {
        SweepError::Engine(EngineError::Status(status @ (403 | 404))) => tracing::warn!(
            status,
            "the engine turned the {stream} stream away; check that ENGINE_BASE_URL is the engine, \
             that the engine is v3.3 or later, and that INSIGHTS_EXPORT_SECRET is set there and \
             equals ENGINE_EXPORT_SECRET here"
        ),
        // Debug, not Display: it carries the cause chain, so the operator can
        // tell a refused connection from DNS or TLS.
        e => {
            tracing::warn!(error = ?e, "{stream} sweep failed; cursor kept at last landed page")
        }
    }
}

/// One sweep: the two tombstone streams, the memories and the views export,
/// then the concept step and the judge when they are configured. A failed step
/// is logged and the next sweep retries it from wherever it stopped. It does
/// not stop the later ones, with one exception: when a tombstone stream failed,
/// the mirrors may still hold what an owner deleted, so nothing goes to a model.
pub async fn tick(
    pool: &PgPool,
    client: &EngineClient,
    concepts: Option<&ConceptTask>,
    judge: Option<&JudgeTask>,
    views_rewalk: Duration,
) {
    // Tombstones first, so the rest of the tick never works on data the
    // engine has already erased.
    let erasures = run_erasures_once(pool, client).await;
    match &erasures {
        Ok(n) if *n > 0 => tracing::info!(users = n, "erasure sweep"),
        Ok(_) => tracing::debug!("erasure sweep: nothing new"),
        Err(e) => warn_failed("erasure", e),
    }
    // Single rows their owner deleted, before the changes steps for the
    // same reason.
    let row_deletions = run_row_deletions_once(pool, client).await;
    match &row_deletions {
        Ok(n) if *n > 0 => tracing::info!(rows = n, "row-deletion sweep"),
        Ok(_) => tracing::debug!("row-deletion sweep: nothing new"),
        Err(e) => warn_failed("row-deletion", e),
    }
    match run_memories_once(pool, client).await {
        Ok(n) if n > 0 => tracing::info!(rows = n, "memories sweep"),
        Ok(_) => tracing::debug!("memories sweep: nothing new"),
        Err(e) => warn_failed("memories", &e),
    }
    match run_views_once(pool, client, views_rewalk).await {
        Ok(n) if n > 0 => {
            tracing::info!(rows = n, "views sweep");
            match views::none_has_a_level(pool).await {
                Ok(true) => tracing::warn!(
                    "no mirrored view has a level, so none is usable; the engine computes levels \
                     only with a [tasks.view_extraction] section in its model config"
                ),
                Ok(false) => {}
                Err(e) => tracing::warn!(error = ?e, "could not check the levels of the views"),
            }
        }
        Ok(_) => tracing::debug!("views sweep: nothing new"),
        Err(SweepError::Engine(EngineError::Status(404))) => tracing::warn!(
            "the engine has no views export: is it v3.3 or later, with VIEWS_EXPORT_SECRET set?"
        ),
        Err(SweepError::Engine(EngineError::Status(403))) => {
            tracing::warn!("the views export refused the secret; skipped")
        }
        Err(e) => {
            tracing::warn!(error = ?e, "views sweep failed; cursor kept at last landed page")
        }
    }
    if erasures.is_err() || row_deletions.is_err() {
        if concepts.is_some() || judge.is_some() {
            tracing::warn!("a deletion stream failed; the model steps are skipped this sweep");
        }
        return;
    }
    if let Some(task) = concepts {
        match crate::concepts::run_once(pool, task).await {
            Ok(r) if r.decided + r.skipped + r.refused > 0 => tracing::info!(
                decided = r.decided,
                skipped = r.skipped,
                refused = r.refused,
                new_concepts = r.new_concepts,
                vocabulary = r.vocabulary,
                tokens = r.tokens,
                "concept step"
            ),
            Ok(_) => tracing::debug!("concept step: nothing undecided"),
            Err(e) => {
                tracing::warn!(error = %e, cause = ?e, "concept step failed; views stay undecided")
            }
        }
    }
    if let Some(task) = judge {
        match crate::judge::run_once(pool, task).await {
            Ok(r) if r.judged + r.dropped > 0 => tracing::info!(
                judged = r.judged,
                dropped = r.dropped,
                tokens = r.tokens,
                "judge step"
            ),
            Ok(_) => tracing::debug!("judge step: nothing judged"),
            Err(e) => tracing::warn!(error = ?e, "judge step failed; pairs stay queued"),
        }
    }
}

/// Sweep forever, sleeping `interval` between sweeps.
pub async fn run_loop(
    pool: PgPool,
    client: EngineClient,
    concepts: Option<ConceptTask>,
    judge: Option<JudgeTask>,
    interval: Duration,
    views_rewalk: Duration,
) {
    loop {
        tick(
            &pool,
            &client,
            concepts.as_ref(),
            judge.as_ref(),
            views_rewalk,
        )
        .await;
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use sqlx::PgPool;
    use uuid::Uuid;
    use wiremock::matchers::{body_string_contains, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::config::{EngineConfig, LlmConfig, Weights};
    use crate::db::{settings, testkit, verdicts};
    use crate::llm::LlmClient;

    fn client(server: &MockServer) -> EngineClient {
        EngineClient::new(&EngineConfig {
            base_url: server.uri(),
            export_secret: "s".repeat(32),
            views_secret: Some("v".repeat(32)),
        })
    }

    fn memory(id: Uuid, user: Uuid, ts: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "user_id": user, "content": "c", "category": "fact",
            "metadata": null, "created_at": ts
        })
    }

    async fn mirrored_memories(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM pothos.memory_mirror")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn memories_walk_two_pages_and_resume_overlap_behind(pool: PgPool) {
        let server = MockServer::start().await;
        let u = Uuid::new_v4();
        let (m1, m2) = (Uuid::new_v4(), Uuid::new_v4());
        let t1 = "2026-10-13T12:00:00Z";
        let t2 = "2026-10-13T12:05:00Z";
        Mock::given(method("GET"))
            .and(path("/svc/v1/memories/changes"))
            .and(query_param("since", "1970-01-01T00:00:00Z"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "memories": [memory(m1, u, t1)],
                "next": { "created_at": t1, "id": m1 }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/svc/v1/memories/changes"))
            .and(query_param("since", t1))
            .and(query_param("after_id", m1.to_string().as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "memories": [memory(m2, u, t2)], "next": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(run_memories_once(&pool, &client(&server)).await.unwrap(), 2);
        assert_eq!(mirrored_memories(&pool).await, 2);

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/svc/v1/memories/changes"))
            .and(query_param("since", "2026-10-13T12:04:55Z"))
            .and(query_param(
                "after_id",
                "00000000-0000-0000-0000-000000000000",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                // The overlap re-returns a row already stored: a no-op.
                "memories": [memory(m2, u, t2)], "next": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(run_memories_once(&pool, &client(&server)).await.unwrap(), 1);
        assert_eq!(mirrored_memories(&pool).await, 2);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_memories_failure_on_page_two_keeps_page_one(pool: PgPool) {
        let server = MockServer::start().await;
        let u = Uuid::new_v4();
        let m1 = Uuid::new_v4();
        let t1 = "2026-10-13T12:00:00Z";
        Mock::given(method("GET"))
            .and(query_param("since", "1970-01-01T00:00:00Z"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "memories": [memory(m1, u, t1)],
                "next": { "created_at": t1, "id": m1 }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param("since", t1))
            .and(query_param("after_id", m1.to_string().as_str()))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        assert!(run_memories_once(&pool, &client(&server)).await.is_err());
        assert_eq!(mirrored_memories(&pool).await, 1, "page one landed");
        assert_eq!(
            memories::load_cursor(&pool).await.unwrap().unwrap().id,
            m1,
            "cursor at page one"
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_next_that_does_not_advance_ends_the_walk(pool: PgPool) {
        let server = MockServer::start().await;
        let (u, m) = (Uuid::new_v4(), Uuid::new_v4());
        // `next` equals the position this request was made from: a conforming
        // engine never does this, and following it would loop forever.
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "memories": [memory(m, u, "2026-10-13T12:00:00Z")],
                "next": { "created_at": "1970-01-01T00:00:00Z", "id": Uuid::nil() }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let n = tokio::time::timeout(
            Duration::from_secs(10),
            run_memories_once(&pool, &client(&server)),
        )
        .await
        .expect("walk must terminate")
        .unwrap();
        assert_eq!(n, 1);
        assert_eq!(mirrored_memories(&pool).await, 1);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn erasures_walk_two_pages_and_resume_overlap_behind(pool: PgPool) {
        let server = MockServer::start().await;
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let t1 = "2026-10-13T12:00:00Z";
        let t2 = "2026-10-13T12:05:00Z";
        Mock::given(method("GET"))
            .and(path("/svc/v1/insights/deletions"))
            .and(query_param("since", "1970-01-01T00:00:00Z"))
            .and(query_param(
                "after_user",
                "00000000-0000-0000-0000-000000000000",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "erasures": [{ "user_id": a, "erased_at": t1 }],
                "next": { "erased_at": t1, "user_id": a }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/svc/v1/insights/deletions"))
            .and(query_param("since", t1))
            .and(query_param("after_user", a.to_string().as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "erasures": [{ "user_id": b, "erased_at": t2 }], "next": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(run_erasures_once(&pool, &client(&server)).await.unwrap(), 2);
        let cur = crate::db::erasures::load_cursor(&pool)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cur.user_id, b);

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/svc/v1/insights/deletions"))
            .and(query_param("since", "2026-10-13T12:04:55Z"))
            .and(query_param(
                "after_user",
                "00000000-0000-0000-0000-000000000000",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "erasures": [{ "user_id": b, "erased_at": t2 }], "next": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(run_erasures_once(&pool, &client(&server)).await.unwrap(), 1);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn erasures_404_leaves_cursor_untouched(pool: PgPool) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = run_erasures_once(&pool, &client(&server))
            .await
            .unwrap_err();
        assert!(matches!(err, SweepError::Engine(EngineError::Status(404))));
        assert!(crate::db::erasures::load_cursor(&pool)
            .await
            .unwrap()
            .is_none());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn row_deletions_walk_two_pages_and_resume_overlap_behind(pool: PgPool) {
        let server = MockServer::start().await;
        let u = Uuid::new_v4();
        let m1 = testkit::memory(&pool, u, Some("everyday"), "likes jazz").await;
        let m2 = testkit::memory(&pool, u, Some("everyday"), "hikes").await;
        let t1 = "2026-11-10T12:00:00Z";
        let t2 = "2026-11-10T12:05:00Z";
        Mock::given(method("GET"))
            .and(path("/svc/v1/rows/deletions"))
            .and(query_param("since", "1970-01-01T00:00:00Z"))
            .and(query_param(
                "after_id",
                "00000000-0000-0000-0000-000000000000",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "deletions": [{ "kind": "memory", "id": m1, "deleted_at": t1 }],
                "next": { "deleted_at": t1, "id": m1 }
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/svc/v1/rows/deletions"))
            .and(query_param("since", t1))
            .and(query_param("after_id", m1.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "deletions": [
                    { "kind": "memory", "id": m2, "deleted_at": t2 },
                    { "kind": "journal", "id": Uuid::new_v4(), "deleted_at": t2 }
                ],
                "next": null
            })))
            .expect(1)
            .mount(&server)
            .await;

        assert_eq!(
            run_row_deletions_once(&pool, &client(&server))
                .await
                .unwrap(),
            3
        );
        assert_eq!(mirrored_memories(&pool).await, 0);
        let cur = crate::db::row_deletions::load_cursor(&pool)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cur.deleted_at.to_rfc3339(), "2026-11-10T12:05:00+00:00");

        // The next sweep resumes five seconds behind the cursor.
        Mock::given(method("GET"))
            .and(path("/svc/v1/rows/deletions"))
            .and(query_param("since", "2026-11-10T12:04:55Z"))
            .and(query_param(
                "after_id",
                "00000000-0000-0000-0000-000000000000",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "deletions": [{ "kind": "memory", "id": m2, "deleted_at": t2 }], "next": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            run_row_deletions_once(&pool, &client(&server))
                .await
                .unwrap(),
            1
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn row_deletions_404_leaves_cursor_untouched(pool: PgPool) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = run_row_deletions_once(&pool, &client(&server))
            .await
            .unwrap_err();
        assert!(matches!(err, SweepError::Engine(EngineError::Status(404))));
        assert!(crate::db::row_deletions::load_cursor(&pool)
            .await
            .unwrap()
            .is_none());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn memories_404_leaves_cursor_and_mirror_untouched(pool: PgPool) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = run_memories_once(&pool, &client(&server))
            .await
            .unwrap_err();
        assert!(matches!(err, SweepError::Engine(EngineError::Status(404))));
        assert!(crate::db::memories::load_cursor(&pool)
            .await
            .unwrap()
            .is_none());
        assert_eq!(mirrored_memories(&pool).await, 0);
    }

    const DAY: Duration = Duration::from_secs(86_400);
    const EPOCH: &str = "1970-01-01T00:00:00Z";
    const T1: &str = "2026-12-20T12:00:00Z";
    const T2: &str = "2026-12-20T12:05:00Z";

    fn view(id: Uuid, user: Uuid, ts: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id, "user_id": user, "category": "love",
            "statement": "Believes in marriage.", "level": "mid", "updated_at": ts
        })
    }

    /// Answer the views request made from `(since, after_id)` once with `response`.
    async fn on_views(
        server: &MockServer,
        since: &str,
        after_id: Uuid,
        response: ResponseTemplate,
    ) {
        Mock::given(method("GET"))
            .and(path("/svc/v1/views/changes"))
            .and(query_param("since", since))
            .and(query_param("after_id", after_id.to_string()))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }

    /// A views page whose `next` is the position of its last row, or null.
    fn views_page(views: &[serde_json::Value], more: bool) -> ResponseTemplate {
        let next = match views.last() {
            Some(v) if more => serde_json::json!({ "updated_at": v["updated_at"], "id": v["id"] }),
            _ => serde_json::Value::Null,
        };
        ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({ "views": views, "next": next }))
    }

    /// Put the views cursor at `(ts, id)`, last walked in full `full_walk_age`
    /// ago, or never.
    async fn set_views_cursor(pool: &PgPool, ts: &str, id: Uuid, full_walk_age: Option<Duration>) {
        sqlx::query(
            "UPDATE pothos.view_cursor SET last_updated_at = $1, last_id = $2, full_walk_at = $3",
        )
        .bind(ts.parse::<DateTime<Utc>>().unwrap())
        .bind(id)
        .bind(full_walk_age.map(|age| Utc::now() - age))
        .execute(pool)
        .await
        .unwrap();
    }

    async fn mirrored_views(pool: &PgPool) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM pothos.view_mirror")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn views_walk_two_pages_and_leave_the_cursor_on_the_last_row(pool: PgPool) {
        let server = MockServer::start().await;
        let (u, v1, v2) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        on_views(
            &server,
            EPOCH,
            Uuid::nil(),
            views_page(&[view(v1, u, T1)], true),
        )
        .await;
        on_views(&server, T1, v1, views_page(&[view(v2, u, T2)], false)).await;

        let n = run_views_once(&pool, &client(&server), DAY).await.unwrap();
        assert_eq!(n, 2);
        assert_eq!(mirrored_views(&pool).await, 2);
        let cursor = views::load_cursor(&pool).await.unwrap().cursor.unwrap();
        assert_eq!(cursor.id, v2);
        assert_eq!(cursor.updated_at, T2.parse::<DateTime<Utc>>().unwrap());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_views_resume_starts_overlap_behind_the_cursor(pool: PgPool) {
        let server = MockServer::start().await;
        let (u, v) = (Uuid::new_v4(), Uuid::new_v4());
        set_views_cursor(&pool, T2, v, Some(DAY / 2)).await;
        let stamped = views::load_cursor(&pool).await.unwrap().full_walk_at;
        on_views(
            &server,
            "2026-12-20T12:04:55Z",
            Uuid::nil(),
            views_page(&[view(v, u, T2)], false),
        )
        .await;

        let n = run_views_once(&pool, &client(&server), DAY).await.unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            views::load_cursor(&pool).await.unwrap().full_walk_at,
            stamped,
            "a resumed walk is not a full one"
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn without_a_views_secret_no_request_is_sent(pool: PgPool) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let client = EngineClient::new(&EngineConfig {
            base_url: server.uri(),
            export_secret: "s".repeat(32),
            views_secret: None,
        });
        assert_eq!(run_views_once(&pool, &client, DAY).await.unwrap(), 0);
        let state = views::load_cursor(&pool).await.unwrap();
        assert!(state.full_walk_at.is_none(), "nothing was walked");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_404_or_403_on_views_leaves_the_cursor_untouched(pool: PgPool) {
        let id = Uuid::new_v4();
        set_views_cursor(&pool, T1, id, None).await;
        for status in [404, 403] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let err = run_views_once(&pool, &client(&server), DAY)
                .await
                .unwrap_err();
            assert!(matches!(err, SweepError::Engine(EngineError::Status(s)) if s == status));
            let state = views::load_cursor(&pool).await.unwrap();
            assert_eq!(state.cursor.unwrap().id, id);
            assert!(state.full_walk_at.is_none());
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_due_rewalk_starts_from_the_epoch_and_stamps_only_when_it_reaches_the_end(
        pool: PgPool,
    ) {
        let (u, v) = (Uuid::new_v4(), Uuid::new_v4());
        // Never walked in full, then walked in full longer ago than the interval.
        for age in [None, Some(DAY + Duration::from_secs(60))] {
            let server = MockServer::start().await;
            set_views_cursor(&pool, T2, v, age).await;
            on_views(
                &server,
                EPOCH,
                Uuid::nil(),
                views_page(&[view(v, u, T2)], false),
            )
            .await;
            run_views_once(&pool, &client(&server), DAY).await.unwrap();
            let stamped = views::load_cursor(&pool)
                .await
                .unwrap()
                .full_walk_at
                .expect("stamped at the end of the stream");
            assert!(Utc::now() - stamped < chrono::Duration::minutes(1));
        }

        // A walk cut short by a cursor that does not advance is not stamped.
        set_views_cursor(&pool, T2, v, None).await;
        let server = MockServer::start().await;
        let stuck = ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "views": [view(v, u, T2)], "next": { "updated_at": EPOCH, "id": Uuid::nil() }
        }));
        on_views(&server, EPOCH, Uuid::nil(), stuck).await;
        run_views_once(&pool, &client(&server), DAY).await.unwrap();
        let state = views::load_cursor(&pool).await.unwrap();
        assert!(state.full_walk_at.is_none());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_rewalk_that_fails_midway_is_not_stamped_and_starts_over(pool: PgPool) {
        let (u, v1, v2) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let server = MockServer::start().await;
        on_views(
            &server,
            EPOCH,
            Uuid::nil(),
            views_page(&[view(v1, u, T1)], true),
        )
        .await;
        on_views(&server, T1, v1, ResponseTemplate::new(500)).await;
        assert!(run_views_once(&pool, &client(&server), DAY).await.is_err());
        let state = views::load_cursor(&pool).await.unwrap();
        assert_eq!(state.cursor.unwrap().id, v1, "page one landed");
        assert!(state.full_walk_at.is_none());

        let server = MockServer::start().await;
        on_views(
            &server,
            EPOCH,
            Uuid::nil(),
            views_page(&[view(v1, u, T1), view(v2, u, T2)], false),
        )
        .await;
        let n = run_views_once(&pool, &client(&server), DAY).await.unwrap();
        assert_eq!(n, 2);
        let state = views::load_cursor(&pool).await.unwrap();
        assert!(state.full_walk_at.is_some());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_rewalk_leaves_unchanged_rows_alone(pool: PgPool) {
        let (u, same, lowered) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let recorded = |pool: PgPool, id: Uuid| async move {
            sqlx::query_as::<_, (Option<String>, DateTime<Utc>)>(
                "SELECT level, recorded_at FROM pothos.view_mirror WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        let first = [view(same, u, T1), view(lowered, u, T2)];
        // The second row's level moved while its updated_at did not.
        let mut second = first.clone();
        second[1]["level"] = "low".into();

        let server = MockServer::start().await;
        on_views(&server, EPOCH, Uuid::nil(), views_page(&first, false)).await;
        run_views_once(&pool, &client(&server), DAY).await.unwrap();
        let before = (
            recorded(pool.clone(), same).await,
            recorded(pool.clone(), lowered).await,
        );

        set_views_cursor(&pool, T2, lowered, None).await;
        let server = MockServer::start().await;
        on_views(&server, EPOCH, Uuid::nil(), views_page(&second, false)).await;
        run_views_once(&pool, &client(&server), DAY).await.unwrap();
        assert_eq!(recorded(pool.clone(), same).await, before.0);
        let after = recorded(pool.clone(), lowered).await;
        assert_eq!(after.0.as_deref(), Some("low"));
        assert!(after.1 > before.1 .1);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn rewalk_zero_never_goes_back_to_the_epoch(pool: PgPool) {
        let server = MockServer::start().await;
        let (u, v) = (Uuid::new_v4(), Uuid::new_v4());
        set_views_cursor(&pool, T2, v, None).await;
        on_views(
            &server,
            "2026-12-20T12:04:55Z",
            Uuid::nil(),
            views_page(&[view(v, u, T2)], false),
        )
        .await;
        run_views_once(&pool, &client(&server), Duration::ZERO)
            .await
            .unwrap();
        let state = views::load_cursor(&pool).await.unwrap();
        assert!(state.full_walk_at.is_none());
    }

    const ERASURES: &str = "/svc/v1/insights/deletions";
    const ROW_DELETIONS: &str = "/svc/v1/rows/deletions";
    const MEMORIES: &str = "/svc/v1/memories/changes";
    const VIEWS: &str = "/svc/v1/views/changes";
    const MODEL: &str = "/chat/completions";

    /// Answer all four streams once each: `stream` with `response`, the others
    /// with an empty page.
    async fn engine_with(server: &MockServer, stream: &str, response: ResponseTemplate) {
        for (path_, rows) in [
            (ERASURES, "erasures"),
            (ROW_DELETIONS, "deletions"),
            (MEMORIES, "memories"),
            (VIEWS, "views"),
        ] {
            let empty = serde_json::json!({ rows: [], "next": null });
            let answer = if path_ == stream {
                response.clone()
            } else {
                ResponseTemplate::new(200).set_body_json(empty)
            };
            Mock::given(method("GET"))
                .and(path(path_))
                .respond_with(answer)
                .expect(1)
                .mount(server)
                .await;
        }
    }

    /// Both model steps, on a model served by `server`.
    fn model_steps(server: &MockServer) -> (ConceptTask, JudgeTask) {
        let client = || {
            LlmClient::for_test(&LlmConfig {
                base_url: server.uri(),
                api_key: "k".into(),
                model: "m".into(),
                extra_body: Default::default(),
            })
        };
        let open = Weights::default().open_categories();
        let concepts = ConceptTask {
            client: client(),
            label_language: "en".into(),
            max_per_tick: 200,
            open: open.clone(),
        };
        let judge = JudgeTask {
            client: client(),
            language: "en".into(),
            max_per_tick: 100,
            open,
            max_memories_per_domain: 40,
        };
        (concepts, judge)
    }

    /// Answer the model calls whose body contains `part` once, with `content`.
    async fn on_model(server: &MockServer, part: &str, content: &str) {
        Mock::given(method("POST"))
            .and(path(MODEL))
            .and(body_string_contains(part))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "choices": [{ "message": { "content": content } }] }),
            ))
            .expect(1)
            .mount(server)
            .await;
    }

    /// The path of every request `server` received, in order.
    async fn requested(server: &MockServer) -> Vec<String> {
        let requests = server.received_requests().await.unwrap();
        requests.iter().map(|r| r.url.path().to_string()).collect()
    }

    /// Two pool members queued as a pair, each with a usable view not filed yet.
    async fn queued_pair(pool: &PgPool) {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        for user in [a, b] {
            testkit::join_pool(pool, user, true).await;
            testkit::view(pool, user, "love", "Believes in marriage.", Some("mid")).await;
        }
        verdicts::enqueue(pool, a, &[b]).await.unwrap();
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_failed_mirror_step_does_not_stop_the_later_ones(pool: PgPool) {
        let server = MockServer::start().await;
        engine_with(&server, MEMORIES, ResponseTemplate::new(500)).await;

        tick(&pool, &client(&server), None, None, DAY).await;
        assert_eq!(
            requested(&server).await,
            [ERASURES, ROW_DELETIONS, MEMORIES, VIEWS]
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_failed_deletion_stream_skips_the_model_steps(pool: PgPool) {
        queued_pair(&pool).await;
        for (stream, status) in [
            (ERASURES, 404),
            (ERASURES, 500),
            (ROW_DELETIONS, 403),
            (ROW_DELETIONS, 404),
        ] {
            let server = MockServer::start().await;
            engine_with(&server, stream, ResponseTemplate::new(status)).await;
            let (concepts, judge) = model_steps(&server);
            // Without the skip the judge would make its call.
            settings::apply_open_categories(&pool, &judge.open)
                .await
                .unwrap();

            tick(&pool, &client(&server), Some(&concepts), Some(&judge), DAY).await;
            assert_eq!(
                requested(&server).await,
                [ERASURES, ROW_DELETIONS, MEMORIES, VIEWS],
                "{stream} {status}"
            );
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_clean_tick_runs_the_steps_in_order(pool: PgPool) {
        queued_pair(&pool).await;
        let user = Uuid::new_v4();
        testkit::join_pool(&pool, user, true).await;
        let server = MockServer::start().await;
        // A view that arrives in this very tick is filed in it.
        let mut arrived = view(Uuid::new_v4(), user, T1);
        arrived["statement"] = "Hates marriage.".into();
        engine_with(&server, VIEWS, views_page(&[arrived], false)).await;
        let filed = r#"{"results":[{"i":0,"concepts":["marriage"]},{"i":1,"concepts":["marriage"]},
                                   {"i":2,"concepts":["marriage"]}]}"#;
        on_model(&server, "Hates marriage.", filed).await;
        let graded = r#"{"rationale": "both believe", "grade": "strong"}"#;
        on_model(&server, "person_a", graded).await;
        let (concepts, judge) = model_steps(&server);
        settings::apply_open_categories(&pool, &judge.open)
            .await
            .unwrap();

        tick(&pool, &client(&server), Some(&concepts), Some(&judge), DAY).await;
        assert_eq!(
            requested(&server).await,
            [ERASURES, ROW_DELETIONS, MEMORIES, VIEWS, MODEL, MODEL]
        );
        let written: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM pothos.view_decisions), \
                    (SELECT count(*) FROM pothos.pair_verdicts)",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(written, (3, 1));
    }
}
