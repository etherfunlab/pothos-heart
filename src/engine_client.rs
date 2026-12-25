//! The engine's `/svc/v1/*` export streams, as this service consumes them:
//! the extracted memories, the views, the user-level erasure tombstones and
//! the row-level deletion tombstones, each with its keyset cursor.

use chrono::{DateTime, Utc};
use serde::Deserialize;
use uuid::Uuid;

use crate::config::EngineConfig;

pub const EXPORT_SECRET_HEADER: &str = "x-insights-export-secret";
pub const VIEWS_SECRET_HEADER: &str = "x-views-export-secret";
pub const PAGE_LIMIT: i64 = 1000;

/// One extracted memory from `GET /svc/v1/memories/changes`.
#[derive(Debug, Clone, Deserialize)]
pub struct MemoryRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub content: String,
    pub category: String,
    /// The extractor's hints (`domain`, `evidence_type`, …), kept verbatim.
    pub metadata: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct MemoryCursor {
    pub created_at: DateTime<Utc>,
    pub id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct MemoryPage {
    pub memories: Vec<MemoryRow>,
    pub next: Option<MemoryCursor>,
}

/// One view from `GET /svc/v1/views/changes`: a statement the engine infers
/// about a user.
#[derive(Debug, Clone, Deserialize)]
pub struct ViewRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub category: String,
    pub statement: String,
    /// The engine's confidence: `past`, `low`, `mid` or `high`; `None` when it
    /// computed none.
    pub level: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct ViewCursor {
    pub updated_at: DateTime<Utc>,
    pub id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct ViewsPage {
    pub views: Vec<ViewRow>,
    pub next: Option<ViewCursor>,
}

/// One user-level tombstone from the erasure stream.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct ErasureRow {
    pub user_id: Uuid,
    pub erased_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct ErasureCursor {
    pub erased_at: DateTime<Utc>,
    pub user_id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct ErasuresPage {
    pub erasures: Vec<ErasureRow>,
    pub next: Option<ErasureCursor>,
}

/// One row-level tombstone: a single memory or view its owner deleted.
#[derive(Debug, Clone, Deserialize)]
pub struct RowDeletion {
    /// `memory` or `view`; anything else is a kind this service does not mirror.
    pub kind: String,
    /// The id the row had in its changes stream.
    pub id: Uuid,
    pub deleted_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub struct RowDeletionCursor {
    pub deleted_at: DateTime<Utc>,
    pub id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct RowDeletionsPage {
    pub deletions: Vec<RowDeletion>,
    pub next: Option<RowDeletionCursor>,
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("engine request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("engine answered HTTP {0}")]
    Status(u16),
    #[error("ENGINE_VIEWS_SECRET is not configured")]
    MissingViewsSecret,
}

pub struct EngineClient {
    http: reqwest::Client,
    base_url: String,
    secret: reqwest::header::HeaderValue,
    views_secret: Option<reqwest::header::HeaderValue>,
}

impl EngineClient {
    pub fn new(cfg: &EngineConfig) -> Self {
        let sensitive = |name: &str, s: &str| {
            let mut v = reqwest::header::HeaderValue::from_str(s)
                .unwrap_or_else(|_| panic!("{name} is not valid header text"));
            // Keeps the secret out of reqwest/hyper debug output.
            v.set_sensitive(true);
            v
        };
        Self {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                // reqwest forwards custom headers on cross-host redirects; a
                // misconfigured `http://` base must not leak the secret.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("reqwest client"),
            base_url: cfg.base_url.clone(),
            secret: sensitive("ENGINE_EXPORT_SECRET", &cfg.export_secret),
            views_secret: cfg
                .views_secret
                .as_deref()
                .map(|s| sensitive("ENGINE_VIEWS_SECRET", s)),
        }
    }

    /// Whether the views export is configured; the sweeper skips the views
    /// step when it is not.
    pub fn has_views(&self) -> bool {
        self.views_secret.is_some()
    }

    /// One page of extracted memories strictly after `(since, after_id)`. The
    /// sweeper decides the position: epoch + nil on first run, a few seconds
    /// behind the stored cursor on later runs, `next` verbatim within a walk.
    /// An engine without this export answers 404.
    pub async fn memory_changes(
        &self,
        since: DateTime<Utc>,
        after_id: Uuid,
    ) -> Result<MemoryPage, EngineError> {
        self.page("/svc/v1/memories/changes", since, ("after_id", after_id))
            .await
    }

    /// One page of views strictly after `(since, after_id)`. Needs the views
    /// secret. An engine without the export answers 404; one that does not
    /// accept the secret answers 403.
    pub async fn view_changes(
        &self,
        since: DateTime<Utc>,
        after_id: Uuid,
    ) -> Result<ViewsPage, EngineError> {
        let secret = self
            .views_secret
            .clone()
            .ok_or(EngineError::MissingViewsSecret)?;
        self.page_with(
            "/svc/v1/views/changes",
            VIEWS_SECRET_HEADER,
            secret,
            since,
            ("after_id", after_id),
        )
        .await
    }

    /// One page of user-level tombstones strictly after `(since, after_user)`.
    /// Uses the export secret, like the memories stream.
    pub async fn deletions(
        &self,
        since: DateTime<Utc>,
        after_user: Uuid,
    ) -> Result<ErasuresPage, EngineError> {
        self.page(
            "/svc/v1/insights/deletions",
            since,
            ("after_user", after_user),
        )
        .await
    }

    /// One page of row-level tombstones strictly after `(since, after_id)`.
    /// Uses the export secret, like the memories stream.
    pub async fn row_deletions(
        &self,
        since: DateTime<Utc>,
        after_id: Uuid,
    ) -> Result<RowDeletionsPage, EngineError> {
        self.page("/svc/v1/rows/deletions", since, ("after_id", after_id))
            .await
    }

    /// A page of a stream that the insights secret opens.
    async fn page<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        since: DateTime<Utc>,
        after: (&str, Uuid),
    ) -> Result<T, EngineError> {
        self.page_with(
            path,
            EXPORT_SECRET_HEADER,
            self.secret.clone(),
            since,
            after,
        )
        .await
    }

    async fn page_with<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        header: &str,
        secret: reqwest::header::HeaderValue,
        since: DateTime<Utc>,
        (after_key, after): (&str, Uuid),
    ) -> Result<T, EngineError> {
        let res = self
            .http
            .get(format!("{}{path}", self.base_url))
            .header(header, secret)
            .query(&[
                // AutoSi keeps the engine's microsecond precision; a truncated
                // `since` would re-return same-second rows (harmless upserts,
                // but wasted pages). Whole-second values print without a
                // fraction, which is what the test matchers expect.
                (
                    "since",
                    since.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                ),
                (after_key, after.to_string()),
                ("limit", PAGE_LIMIT.to_string()),
            ])
            .send()
            .await?;
        if !res.status().is_success() {
            return Err(EngineError::Status(res.status().as_u16()));
        }
        Ok(res.json::<T>().await?)
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use uuid::Uuid;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn cfg(server: &MockServer) -> EngineConfig {
        EngineConfig {
            base_url: server.uri(),
            export_secret: "s".repeat(32),
            views_secret: None,
        }
    }

    #[tokio::test]
    async fn memory_changes_sends_cursor_and_secret_and_parses_rows() {
        let server = MockServer::start().await;
        let (m, u) = (Uuid::new_v4(), Uuid::new_v4());
        Mock::given(method("GET"))
            .and(path("/svc/v1/memories/changes"))
            .and(header(EXPORT_SECRET_HEADER, "s".repeat(32).as_str()))
            .and(query_param("since", "1970-01-01T00:00:00Z"))
            .and(query_param(
                "after_id",
                "00000000-0000-0000-0000-000000000000",
            ))
            .and(query_param("limit", "1000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "memories": [{
                    "id": m, "user_id": u, "content": "用户周末常去爬山",
                    "category": "preference",
                    "metadata": {"domain": "hobby", "evidence_type": "explicit_statement"},
                    "created_at": "2026-10-13T12:00:00Z"
                }],
                "next": { "created_at": "2026-10-13T12:00:00Z", "id": m }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let page = EngineClient::new(&cfg(&server))
            .memory_changes(DateTime::<Utc>::UNIX_EPOCH, Uuid::nil())
            .await
            .unwrap();
        assert_eq!(page.memories.len(), 1);
        assert_eq!(page.memories[0].id, m);
        assert_eq!(
            page.memories[0].metadata.as_ref().unwrap()["domain"],
            "hobby"
        );
        assert_eq!(page.next.unwrap().id, m);
    }

    #[tokio::test]
    async fn row_deletions_use_the_insights_secret() {
        let server = MockServer::start().await;
        let id = Uuid::new_v4();
        Mock::given(method("GET"))
            .and(path("/svc/v1/rows/deletions"))
            .and(header(EXPORT_SECRET_HEADER, "s".repeat(32).as_str()))
            .and(query_param("since", "1970-01-01T00:00:00Z"))
            .and(query_param(
                "after_id",
                "00000000-0000-0000-0000-000000000000",
            ))
            .and(query_param("limit", "1000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "deletions": [{ "kind": "view", "id": id, "deleted_at": "2026-11-10T12:00:00Z" }],
                "next": { "deleted_at": "2026-11-10T12:00:00Z", "id": id }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let page = EngineClient::new(&cfg(&server))
            .row_deletions(DateTime::<Utc>::UNIX_EPOCH, Uuid::nil())
            .await
            .unwrap();
        assert_eq!(page.deletions.len(), 1);
        assert_eq!(
            (page.deletions[0].kind.as_str(), page.deletions[0].id),
            ("view", id)
        );
        assert_eq!(page.next.unwrap().id, id);
    }

    #[tokio::test]
    async fn deletions_use_the_insights_secret() {
        let server = MockServer::start().await;
        let u = Uuid::new_v4();
        Mock::given(method("GET"))
            .and(path("/svc/v1/insights/deletions"))
            .and(header(EXPORT_SECRET_HEADER, "s".repeat(32).as_str()))
            .and(query_param("since", "1970-01-01T00:00:00Z"))
            .and(query_param(
                "after_user",
                "00000000-0000-0000-0000-000000000000",
            ))
            .and(query_param("limit", "1000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "erasures": [{ "user_id": u, "erased_at": "2026-10-13T12:00:00Z" }],
                "next": { "erased_at": "2026-10-13T12:00:00Z", "user_id": u }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let page = EngineClient::new(&cfg(&server))
            .deletions(DateTime::<Utc>::UNIX_EPOCH, Uuid::nil())
            .await
            .unwrap();
        assert_eq!(page.erasures.len(), 1);
        assert_eq!(page.erasures[0].user_id, u);
        let t = Utc.with_ymd_and_hms(2026, 10, 13, 12, 0, 0).unwrap();
        assert_eq!(page.erasures[0].erased_at, t);
        let next = page.next.unwrap();
        assert_eq!((next.erased_at, next.user_id), (t, u));
    }

    fn cfg_with_views(server: &MockServer) -> EngineConfig {
        EngineConfig {
            views_secret: Some("v".repeat(32)),
            ..cfg(server)
        }
    }

    #[tokio::test]
    async fn view_changes_sends_cursor_and_the_views_secret_and_parses_rows() {
        let server = MockServer::start().await;
        let (v1, v2, u) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        Mock::given(method("GET"))
            .and(path("/svc/v1/views/changes"))
            .and(header(VIEWS_SECRET_HEADER, "v".repeat(32).as_str()))
            .and(query_param("since", "1970-01-01T00:00:00Z"))
            .and(query_param(
                "after_id",
                "00000000-0000-0000-0000-000000000000",
            ))
            .and(query_param("limit", "1000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "views": [
                    { "id": v1, "user_id": u, "category": "love",
                      "statement": "Believes in marriage.", "level": "high",
                      "updated_at": "2026-12-20T12:00:00Z" },
                    { "id": v2, "user_id": u, "category": "taste",
                      "statement": "喜欢老爵士", "level": null,
                      "updated_at": "2026-12-20T12:05:00Z" }
                ],
                "next": { "updated_at": "2026-12-20T12:05:00Z", "id": v2 }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = EngineClient::new(&cfg_with_views(&server));
        assert!(client.has_views());
        let page = client
            .view_changes(DateTime::<Utc>::UNIX_EPOCH, Uuid::nil())
            .await
            .unwrap();
        assert_eq!(page.views.len(), 2);
        let first = &page.views[0];
        assert_eq!((first.id, first.user_id), (v1, u));
        assert_eq!(first.category, "love");
        assert_eq!(first.statement, "Believes in marriage.");
        assert_eq!(first.level.as_deref(), Some("high"));
        assert_eq!(page.views[1].level, None);
        let t = Utc.with_ymd_and_hms(2026, 12, 20, 12, 5, 0).unwrap();
        assert_eq!(page.views[1].updated_at, t);
        assert_eq!(
            page.next,
            Some(ViewCursor {
                updated_at: t,
                id: v2
            })
        );
        // Each secret goes to its own stream only.
        let requests = server.received_requests().await.unwrap();
        assert!(!requests[0].headers.contains_key(EXPORT_SECRET_HEADER));
    }

    #[tokio::test]
    async fn view_changes_without_the_secret_is_an_error_and_sends_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let client = EngineClient::new(&cfg(&server));
        assert!(!client.has_views());
        let err = client
            .view_changes(DateTime::<Utc>::UNIX_EPOCH, Uuid::nil())
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::MissingViewsSecret));
    }

    #[tokio::test]
    async fn a_404_and_a_403_are_statuses() {
        for status in [404, 403] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/svc/v1/views/changes"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let err = EngineClient::new(&cfg_with_views(&server))
                .view_changes(DateTime::<Utc>::UNIX_EPOCH, Uuid::nil())
                .await
                .unwrap_err();
            assert!(matches!(err, EngineError::Status(s) if s == status));
        }
    }

    #[tokio::test]
    async fn an_engine_without_the_memories_export_is_a_404_status() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = EngineClient::new(&cfg(&server))
            .memory_changes(DateTime::<Utc>::UNIX_EPOCH, Uuid::nil())
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::Status(404)));
    }

    #[tokio::test]
    async fn subsequent_call_passes_both_cursor_fields() {
        let server = MockServer::start().await;
        let id = Uuid::new_v4();
        let cur = MemoryCursor {
            created_at: Utc.with_ymd_and_hms(2026, 10, 13, 12, 0, 0).unwrap(),
            id,
        };
        Mock::given(method("GET"))
            .and(query_param("since", "2026-10-13T12:00:00Z"))
            .and(query_param("after_id", id.to_string().as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "memories": [], "next": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        let page = EngineClient::new(&cfg(&server))
            .memory_changes(cur.created_at, cur.id)
            .await
            .unwrap();
        assert!(page.memories.is_empty());
        assert!(page.next.is_none());
    }

    #[tokio::test]
    async fn non_2xx_is_a_status_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let err = EngineClient::new(&cfg(&server))
            .deletions(DateTime::<Utc>::UNIX_EPOCH, Uuid::nil())
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::Status(403)));
    }

    #[tokio::test]
    async fn since_keeps_microsecond_precision() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("since", "1970-01-01T00:00:00.123456Z"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "memories": [], "next": null
            })))
            .expect(1)
            .mount(&server)
            .await;
        let since = DateTime::<Utc>::UNIX_EPOCH + chrono::Duration::microseconds(123_456);
        EngineClient::new(&cfg(&server))
            .memory_changes(since, Uuid::nil())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn redirects_are_never_followed() {
        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&target)
            .await;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/svc/v1/memories/changes"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/elsewhere", target.uri()).as_str()),
            )
            .expect(1)
            .mount(&server)
            .await;

        let err = EngineClient::new(&cfg(&server))
            .memory_changes(DateTime::<Utc>::UNIX_EPOCH, Uuid::nil())
            .await
            .unwrap_err();
        assert!(matches!(err, EngineError::Status(302)));
    }

    #[test]
    fn the_secret_headers_are_marked_sensitive() {
        let client = EngineClient::new(&EngineConfig {
            base_url: "http://engine.invalid".into(),
            export_secret: "s".repeat(32),
            views_secret: Some("v".repeat(32)),
        });
        assert!(client.secret.is_sensitive());
        assert!(client.views_secret.unwrap().is_sensitive());
    }
}
