//! Route composition. Two sub-trees: public `/healthz`, and `/v1/*` behind the
//! caller-secret layer. Merged, not nested — handler paths carry their prefix.
//! Any other path is a JSON 404, with or without the secret.

use axum::middleware::from_fn_with_state;
use axum::Router;
use utoipa_axum::router::OpenApiRouter;

use crate::auth::require_caller_secret;
use crate::error::AppError;
use crate::state::AppState;

pub mod candidates;
pub mod health;
pub mod profiles;

/// Every `/v1` route is merged here, before the caller-secret layer is applied
/// in `router()` — a route added after `.layer` would bypass auth.
fn v1_routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .merge(profiles::router())
        .merge(candidates::router())
}

pub fn router(state: AppState) -> OpenApiRouter<AppState> {
    let v1 = v1_routes().layer(from_fn_with_state(state, require_caller_secret));
    OpenApiRouter::new().merge(health::router()).merge(v1)
}

/// Same shape without the auth layer or a live state — for `print-openapi`.
pub fn router_for_openapi() -> OpenApiRouter<AppState> {
    OpenApiRouter::new()
        .merge(health::router())
        .merge(v1_routes())
}

pub fn build_app(state: AppState) -> Router {
    let (router, _api) = router(state.clone()).split_for_parts();
    router
        .fallback(|| async { AppError::NotFound })
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use sqlx::PgPool;
    use tower::ServiceExt;

    use super::build_app;
    use crate::auth::CALLER_SECRET_HEADER;
    use crate::state::{test_state, TEST_SECRET};

    const NIL: &str = "00000000-0000-0000-0000-000000000000";

    async fn send(
        pool: &PgPool,
        method: &str,
        uri: &str,
        secret: Option<&str>,
        body: &str,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(secret) = secret {
            req = req.header(CALLER_SECRET_HEADER, secret);
        }
        let res = build_app(test_state(pool.clone()))
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1 << 16).await.unwrap();
        // Null when the body is not JSON.
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_unknown_path_is_a_json_404(pool: PgPool) {
        let autobio = format!("/v1/autobio/{NIL}");
        for (method, uri, body) in [
            ("GET", autobio.as_str(), ""),
            ("GET", "/nope", ""),
            ("POST", "/v1/whatever", r#"{"a":1}"#),
        ] {
            for secret in [None, Some(TEST_SECRET)] {
                assert_eq!(
                    send(&pool, method, uri, secret, body).await,
                    (
                        StatusCode::NOT_FOUND,
                        serde_json::json!({"error": "not_found", "message": "no such route"})
                    ),
                    "{method} {uri} {secret:?}"
                );
            }
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn known_routes_are_unchanged(pool: PgPool) {
        let (status, _) = send(&pool, "GET", "/healthz", None, "").await;
        assert_eq!(status, StatusCode::OK);
        let uri = format!("/v1/match/candidates/{NIL}");
        let (status, body) = send(&pool, "GET", &uri, None, "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "forbidden");
    }

    #[test]
    fn openapi_lists_the_v1_routes_and_healthz() {
        use utoipa::OpenApi;
        let (_r, api) = super::router_for_openapi().split_for_parts();
        let mut doc = crate::openapi::ApiDoc::openapi();
        doc.merge(api);
        let v = serde_json::to_value(doc).unwrap();
        for p in [
            "/healthz",
            "/v1/profiles/{user_id}",
            "/v1/match/candidates/{user_id}",
        ] {
            assert!(v["paths"][p].is_object(), "{p}");
        }
        let paths = v["paths"].as_object().unwrap();
        assert!(
            !paths.keys().any(|p| p.starts_with("/v1/autobio")),
            "{:?}",
            paths.keys()
        );
        let scheme = &v["components"]["securitySchemes"]["caller_secret"];
        assert!(scheme.is_object());
        assert_eq!(scheme["name"], "x-pothos-caller-secret");
        assert_eq!(scheme["in"], "header");
    }
}
