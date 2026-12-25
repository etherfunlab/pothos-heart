//! The match: hard filter in SQL, soft score in Rust, then the judge's cached
//! grades rerank the list. Match state is the product layer's; only the
//! judge's verdicts are stored here.

use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

use crate::db::verdicts::{self, Grade};
use crate::db::{candidates, profiles};
use crate::error::{AppError, ErrorBody};
use crate::scoring::{self, Geo, Scored, Side, Topics};
use crate::state::AppState;

const DEFAULT_LIMIT: i64 = 20;
const MAX_LIMIT: i64 = 100;

fn effective_limit(requested: Option<i64>) -> usize {
    requested.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize
}

#[derive(Deserialize, IntoParams)]
pub struct CandidatesQuery {
    /// Default 20, clamped to 1..=100.
    pub limit: Option<i64>,
}

/// One ranked candidate: the user and why they scored as they did.
#[derive(Serialize, ToSchema)]
pub struct Candidate {
    pub user_id: Uuid,
    #[serde(flatten)]
    pub scored: Scored,
    /// The judge's grade for this pair, read from each user's views and
    /// memories: `strong`, `promising`, `unclear` or `poor`; `null` until
    /// judged. A grade is shown while a newer one is pending.
    pub chemistry: Option<Grade>,
}

#[derive(Serialize, ToSchema)]
pub struct CandidatesResponse {
    pub user_id: Uuid,
    /// `no_views_yet` when the user is in the pool but has no usable view yet;
    /// candidates are then ranked by geography alone.
    pub reason: Option<&'static str>,
    pub candidates: Vec<Candidate>,
}

/// Ranked candidates for one user. The score is the weighted overlap of the
/// topics both users' views fall under, per category, plus geography;
/// `shared_concepts` lists those topics. A shared topic means both have a view
/// on it, not that they hold the same view.
///
/// With a model configured, each candidate also carries the judge's grade when
/// there is one, the list is reordered by it, and the pairs among the top
/// `JUDGE_TOP_K` scores without a grade up to date are queued for the judge,
/// provided both users have a usable view. A user with no profile row, or an
/// inactive one, is not in the pool (404).
#[utoipa::path(
    get,
    path = "/v1/match/candidates/{user_id}",
    tag = "match",
    params(("user_id" = Uuid, Path), CandidatesQuery),
    responses(
        (status = 200, body = CandidatesResponse),
        (status = 400, description = "bad_request", body = ErrorBody),
        (status = 403, description = "forbidden", body = ErrorBody),
        (status = 404, description = "not_in_pool", body = ErrorBody)
    ),
    security(("caller_secret" = []))
)]
async fn get_candidates(
    State(state): State<AppState>,
    user_id: Result<Path<Uuid>, PathRejection>,
    q: Result<Query<CandidatesQuery>, QueryRejection>,
) -> Result<Json<CandidatesResponse>, AppError> {
    let Path(user_id) = user_id?;
    let Query(q) = q?;
    let limit = effective_limit(q.limit);

    let me_profile = profiles::load(&state.pool, user_id)
        .await?
        .filter(|p| p.active)
        .ok_or(AppError::NotInPool)?;
    let open = state.weights.open_categories();
    let rows = candidates::hard_filtered(&state.pool, user_id).await?;
    let mut users: Vec<Uuid> = rows.iter().map(|c| c.user_id).collect();
    users.push(user_id);
    let topics = candidates::topics(&state.pool, &users, &open).await?;
    let no_topics = Topics::new();
    let topics_of = |user: Uuid| topics.get(&user).unwrap_or(&no_topics);

    let me = Side {
        topics: topics_of(user_id),
        geo: Geo {
            country: me_profile.country.as_deref(),
            region: me_profile.region.as_deref(),
            city: me_profile.city.as_deref(),
        },
    };

    let mut ranked: Vec<Candidate> = rows
        .iter()
        .map(|c| {
            let other = Side {
                topics: topics_of(c.user_id),
                geo: Geo {
                    country: c.country.as_deref(),
                    region: c.region.as_deref(),
                    city: c.city.as_deref(),
                },
            };
            Candidate {
                user_id: c.user_id,
                scored: scoring::score(&state.weights, &me, &other),
                chemistry: None,
            }
        })
        .collect();
    // Highest score first; ties broken by user_id so the order is stable.
    ranked.sort_by(|a, b| {
        b.scored
            .score
            .total_cmp(&a.scored.score)
            .then_with(|| a.user_id.cmp(&b.user_id))
    });
    ranked.truncate(limit);

    let ids: Vec<Uuid> = ranked.iter().map(|c| c.user_id).collect();
    let mut users = ids.clone();
    users.push(user_id);
    let versions = verdicts::versions(&state.pool, &users, &open).await?;

    // The judge is part of the model steps: with no model configured the score
    // order stands and every `chemistry` stays null.
    if state.config.llm.is_some() {
        let graded = verdicts::for_candidates(&state.pool, user_id, &ids, &versions).await?;
        if versions.contains_key(&user_id) {
            let due: Vec<Uuid> = ids
                .iter()
                .take(state.config.judge_top_k)
                .filter(|id| {
                    versions.contains_key(*id) && !graded.get(*id).is_some_and(|v| v.fresh)
                })
                .copied()
                .collect();
            verdicts::enqueue(&state.pool, user_id, &due).await?;
        }
        for c in &mut ranked {
            c.chemistry = graded.get(&c.user_id).map(|v| v.grade);
        }
        // Grade first (unjudged ranks with unclear, poor last), then score, then id.
        ranked.sort_by(|a, b| {
            Grade::rank(a.chemistry)
                .cmp(&Grade::rank(b.chemistry))
                .then_with(|| b.scored.score.total_cmp(&a.scored.score))
                .then_with(|| a.user_id.cmp(&b.user_id))
        });
    }

    Ok(Json(CandidatesResponse {
        user_id,
        reason: (!versions.contains_key(&user_id)).then_some("no_views_yet"),
        candidates: ranked,
    }))
}

pub fn router() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(get_candidates))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use sqlx::PgPool;
    use tower::ServiceExt;
    use uuid::Uuid;

    use crate::auth::CALLER_SECRET_HEADER;
    use crate::config::{Config, Weights};
    use crate::db::profiles::{self, ProfileWrite};
    use crate::db::settings;
    use crate::db::testkit;
    use crate::db::verdicts::{self, pair, Grade};
    use crate::routes::build_app;
    use crate::state::{test_state, test_state_with_llm, AppState, TEST_SECRET};

    async fn get(pool: PgPool, uri: &str) -> (StatusCode, serde_json::Value) {
        get_from(test_state(pool), uri).await
    }

    async fn get_from(state: AppState, uri: &str) -> (StatusCode, serde_json::Value) {
        let res = build_app(state)
            .oneshot(
                Request::get(uri)
                    .header(CALLER_SECRET_HEADER, TEST_SECRET)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    async fn profile_as(
        pool: &PgPool,
        id: Uuid,
        gender: &str,
        seeking: &[&str],
        city: Option<&str>,
        active: bool,
    ) {
        profiles::upsert(
            pool,
            id,
            &ProfileWrite {
                gender: gender.into(),
                seeking_genders: seeking.iter().map(|s| s.to_string()).collect(),
                birth_date: None,
                country: Some("SG".into()),
                region: None,
                city: city.map(String::from),
                age_min: None,
                age_max: None,
                active,
            },
        )
        .await
        .unwrap();
    }

    async fn profile_with(
        pool: &PgPool,
        gender: &str,
        seeking: &[&str],
        city: Option<&str>,
        active: bool,
    ) -> Uuid {
        let id = Uuid::new_v4();
        profile_as(pool, id, gender, seeking, city, active).await;
        id
    }

    async fn profile(pool: &PgPool, gender: &str, seeking: &[&str], city: Option<&str>) -> Uuid {
        profile_with(pool, gender, seeking, city, true).await
    }

    /// A usable view of `user`, filed under `concepts`.
    async fn filed_view(pool: &PgPool, user: Uuid, category: &str, concepts: &[&str]) {
        let id = testkit::view(pool, user, category, "s", Some("mid")).await;
        testkit::decide(pool, id, concepts).await;
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn unknown_user_is_404_not_in_pool(pool: PgPool) {
        let (status, body) = get(pool, &format!("/v1/match/candidates/{}", Uuid::new_v4())).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not_in_pool");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn bad_path_or_query_is_400_bad_request_json(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None).await;
        for uri in [
            "/v1/match/candidates/not-a-uuid".to_string(),
            format!("/v1/match/candidates/{me}?limit=abc"),
        ] {
            let (status, body) = get(pool.clone(), &uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(body["error"], "bad_request", "{uri}");
            assert!(!body["message"].as_str().unwrap().is_empty(), "{uri}");
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn inactive_profile_is_404_not_in_pool(pool: PgPool) {
        // The row exists and a compatible candidate is waiting, so only the
        // `active = false` check can produce the 404.
        let me = profile_with(&pool, "f", &["m"], None, false).await;
        let _him = profile(&pool, "m", &["f"], None).await;

        let (status, body) = get(pool, &format!("/v1/match/candidates/{me}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "not_in_pool");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_requester_without_usable_views_gets_no_views_yet_and_still_gets_candidates(
        pool: PgPool,
    ) {
        let me = profile(&pool, "f", &["m"], Some("Singapore")).await;
        let best = profile(&pool, "m", &["f"], Some("Singapore")).await;
        // Two candidates with identical inputs, hence identical scores, below
        // `best`; only the id tie-break orders them.
        let mut tied = [
            profile(&pool, "m", &["f"], None).await,
            profile(&pool, "m", &["f"], None).await,
        ];
        tied.sort();
        let _wrong_gender = profile(&pool, "f", &["m"], Some("Singapore")).await;
        testkit::view(&pool, me, "love", "s", Some("low")).await;
        filed_view(&pool, tied[0], "love", &["marriage"]).await;

        let (status, body) = get(pool, &format!("/v1/match/candidates/{me}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["user_id"], me.to_string());
        assert_eq!(body["reason"], "no_views_yet");
        let c = body["candidates"].as_array().unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(c[0]["user_id"], best.to_string());
        assert_eq!(c[1]["user_id"], tied[0].to_string(), "tie: lower id first");
        assert_eq!(c[2]["user_id"], tied[1].to_string(), "tie: lower id first");
        assert_eq!(c[1]["score"], c[2]["score"]);
        assert!(c[0]["score"].as_f64().unwrap() > c[1]["score"].as_f64().unwrap());

        // City match on geo alone: 0.2 * 1.0 / 1.25.
        assert!((c[0]["score"].as_f64().unwrap() - 0.16).abs() < 1e-9);
        assert_eq!(c[0]["geo_match"], "city");
        assert_eq!(c[1]["geo_match"], "country");
        assert_eq!(
            c[0]["scores"],
            serde_json::json!({
                "values": 0.0, "love": 0.0, "life": 0.0, "friendship": 0.0,
                "world": 0.0, "kink": 0.0, "taste": 0.0, "geo": 1.0
            })
        );
        assert_eq!(c[0]["shared_concepts"], serde_json::json!({}));
        assert!(c[0]["chemistry"].is_null());
        let mut keys: Vec<&str> = c[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "chemistry",
                "geo_match",
                "score",
                "scores",
                "shared_concepts",
                "user_id"
            ]
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_candidate_carries_scores_for_all_eight_and_the_shared_concepts_by_category(
        pool: PgPool,
    ) {
        let me = profile(&pool, "f", &["m"], Some("Singapore")).await;
        let him = profile(&pool, "m", &["f"], Some("Singapore")).await;
        // The same city and no topics.
        let plain = profile(&pool, "m", &["f"], Some("Singapore")).await;
        filed_view(&pool, me, "love", &["marriage", "trust"]).await;
        filed_view(&pool, me, "kink", &["power exchange", "bondage"]).await;
        filed_view(&pool, him, "love", &["marriage", "children"]).await;
        filed_view(&pool, him, "kink", &["bondage"]).await;
        filed_view(&pool, him, "kink", &["power exchange"]).await;

        let (status, body) = get(pool, &format!("/v1/match/candidates/{me}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["reason"].is_null());
        let mut first = body["candidates"][0].clone();
        assert_eq!(body["candidates"][1]["user_id"], plain.to_string());
        // (0.3 * 0.5 + 0.3 * 1.0 + 0.2 * 1.0) / 1.25
        let score = first.as_object_mut().unwrap().remove("score").unwrap();
        assert!((score.as_f64().unwrap() - 0.52).abs() < 1e-9, "{score}");
        assert_eq!(
            first,
            serde_json::json!({
                "user_id": him,
                "scores": {
                    "values": 0.0, "love": 0.5, "life": 0.0, "friendship": 0.0,
                    "world": 0.0, "kink": 1.0, "taste": 0.0, "geo": 1.0
                },
                "shared_concepts": {
                    "love": ["marriage"], "kink": ["bondage", "power exchange"]
                },
                "geo_match": "city",
                "chemistry": null
            })
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn shared_concepts_lists_only_categories_with_overlap(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None).await;
        let him = profile(&pool, "m", &["f"], None).await;
        filed_view(&pool, me, "love", &["marriage"]).await;
        filed_view(&pool, him, "love", &["marriage"]).await;
        // Both have a taste, not the same one; "trust" is in two categories.
        filed_view(&pool, me, "taste", &["jazz"]).await;
        filed_view(&pool, him, "taste", &["opera"]).await;
        filed_view(&pool, me, "values", &["trust"]).await;
        filed_view(&pool, him, "friendship", &["trust"]).await;

        let (_, body) = get(pool, &format!("/v1/match/candidates/{me}")).await;
        assert_eq!(
            body["candidates"][0]["shared_concepts"],
            serde_json::json!({ "love": ["marriage"] })
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_requester_with_a_usable_view_has_no_reason(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None).await;
        let _him = profile(&pool, "m", &["f"], None).await;
        testkit::view(&pool, me, "love", "undecided", Some("mid")).await;

        let (status, body) = get(pool, &format!("/v1/match/candidates/{me}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["reason"].is_null());
        assert_eq!(body["candidates"].as_array().unwrap().len(), 1);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn with_every_category_closed_everyone_gets_no_views_yet(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], Some("Singapore")).await;
        let him = profile(&pool, "m", &["f"], Some("Singapore")).await;
        for user in [me, him] {
            filed_view(&pool, user, "love", &["marriage"]).await;
        }
        let mut state = test_state(pool);
        state.weights = Arc::new(Weights {
            categories: [0.0; 7],
            ..Weights::default()
        });

        for user in [me, him] {
            let (status, body) =
                get_from(state.clone(), &format!("/v1/match/candidates/{user}")).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(body["reason"], "no_views_yet");
            let c = &body["candidates"][0];
            assert_eq!(c["score"], 1.0, "geo alone");
            assert_eq!(c["shared_concepts"], serde_json::json!({}));
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn limit_is_clamped_to_1_100(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None).await;
        for _ in 0..3 {
            profile(&pool, "m", &["f"], None).await;
        }
        for bad in ["0", "-1"] {
            let (status, body) = get(
                pool.clone(),
                &format!("/v1/match/candidates/{me}?limit={bad}"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "limit={bad}");
            assert_eq!(
                body["candidates"].as_array().unwrap().len(),
                1,
                "limit={bad}"
            );
        }
        let (status, body) = get(
            pool.clone(),
            &format!("/v1/match/candidates/{me}?limit=500"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["candidates"].as_array().unwrap().len(), 3);
        let (_, body) = get(pool, &format!("/v1/match/candidates/{me}?limit=2")).await;
        assert_eq!(body["candidates"].as_array().unwrap().len(), 2);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn limit_one_returns_the_best_candidate_not_the_lowest_id(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], Some("Singapore")).await;
        // SQL returns candidates by id ascending, so the best one must sit
        // on the higher id for the test to see ranking rather than SQL order.
        let mut ids = [Uuid::new_v4(), Uuid::new_v4()];
        ids.sort();
        let [low, high] = ids;
        profile_as(&pool, high, "m", &["f"], Some("Singapore"), true).await;
        profile_as(&pool, low, "m", &["f"], None, true).await;

        let (status, body) = get(pool, &format!("/v1/match/candidates/{me}?limit=1")).await;
        assert_eq!(status, StatusCode::OK);
        let c = body["candidates"].as_array().unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0]["user_id"], high.to_string());
    }

    #[test]
    fn effective_limit_defaults_to_20_and_clamps_to_1_100() {
        use super::effective_limit;
        assert_eq!(effective_limit(None), 20);
        assert_eq!(effective_limit(Some(0)), 1);
        assert_eq!(effective_limit(Some(-1)), 1);
        assert_eq!(effective_limit(Some(100)), 100);
        assert_eq!(effective_limit(Some(101)), 100);
        assert_eq!(effective_limit(Some(7)), 7);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn missing_caller_secret_is_403_forbidden(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None).await;
        let res = build_app(test_state(pool))
            .oneshot(
                Request::get(format!("/v1/match/candidates/{me}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "forbidden");
    }

    /// The candidates of `me` from an instance with a model configured.
    async fn candidates_with_model(pool: &PgPool, me: Uuid) -> Vec<serde_json::Value> {
        let uri = format!("/v1/match/candidates/{me}");
        let (status, body) = get_from(test_state_with_llm(pool.clone()), &uri).await;
        assert_eq!(status, StatusCode::OK);
        body["candidates"].as_array().unwrap().clone()
    }

    fn ids(candidates: &[serde_json::Value]) -> Vec<Uuid> {
        candidates
            .iter()
            .map(|c| c["user_id"].as_str().unwrap().parse().unwrap())
            .collect()
    }

    /// A verdict for the pair, at both users' current versions.
    async fn judged(pool: &PgPool, me: Uuid, other: Uuid, grade: Grade) {
        let open = Weights::default().open_categories();
        settings::apply_open_categories(pool, &open).await.unwrap();
        let v = verdicts::versions(pool, &[me, other], &open).await.unwrap();
        let (lo, hi) = pair(me, other);
        let stored = verdicts::store(
            pool,
            lo,
            hi,
            v[&lo],
            v[&hi],
            grade,
            "the rationale",
            "m",
            &open,
        )
        .await
        .unwrap();
        assert_eq!(stored, verdicts::StoreOutcome::Stored);
    }

    async fn queued(pool: &PgPool) -> Vec<(Uuid, Uuid)> {
        let mut pairs = verdicts::take(pool, 100).await.unwrap();
        pairs.sort();
        pairs
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn the_top_k_pairs_with_usable_views_on_both_sides_are_queued(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None).await;
        filed_view(&pool, me, "love", &["marriage", "trust"]).await;
        let first = profile(&pool, "m", &["f"], None).await;
        filed_view(&pool, first, "love", &["marriage", "trust"]).await;
        let second = profile(&pool, "m", &["f"], None).await;
        filed_view(&pool, second, "love", &["marriage", "children"]).await;
        let third = profile(&pool, "m", &["f"], None).await;
        filed_view(&pool, third, "love", &["children", "distance"]).await;
        let mut state = test_state_with_llm(pool.clone());
        state.config = Arc::new(Config {
            judge_top_k: 2,
            ..(*state.config).clone()
        });

        let (_, body) = get_from(state, &format!("/v1/match/candidates/{me}")).await;

        assert_eq!(
            ids(body["candidates"].as_array().unwrap()),
            [first, second, third]
        );
        let mut expected = [pair(me, first), pair(me, second)];
        expected.sort();
        assert_eq!(queued(&pool).await, expected);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_candidate_without_usable_views_is_not_queued(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None).await;
        testkit::view(&pool, me, "love", "s", Some("mid")).await;
        let him = profile(&pool, "m", &["f"], None).await;
        testkit::view(&pool, him, "love", "s", Some("mid")).await;
        let low = profile(&pool, "m", &["f"], None).await;
        testkit::view(&pool, low, "love", "s", Some("low")).await;
        testkit::memory(&pool, low, Some("romance"), "c").await;

        assert_eq!(candidates_with_model(&pool, me).await.len(), 2);
        assert_eq!(queued(&pool).await, [pair(me, him)]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_requester_without_usable_views_queues_nothing(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None).await;
        testkit::view(&pool, me, "love", "s", Some("low")).await;
        let him = profile(&pool, "m", &["f"], None).await;
        testkit::view(&pool, him, "love", "s", Some("mid")).await;

        assert_eq!(candidates_with_model(&pool, me).await.len(), 1);
        assert!(queued(&pool).await.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_fresh_verdict_is_not_queued_again_and_a_stale_one_is(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None).await;
        let him = profile(&pool, "m", &["f"], None).await;
        for user in [me, him] {
            testkit::view(&pool, user, "love", "s", Some("mid")).await;
        }
        judged(&pool, me, him, Grade::Promising).await;

        let c = candidates_with_model(&pool, me).await;
        assert_eq!(c[0]["chemistry"], "promising");
        assert!(queued(&pool).await.is_empty());

        testkit::memory(&pool, him, Some("romance"), "c").await;
        let c = candidates_with_model(&pool, me).await;
        assert_eq!(c[0]["chemistry"], "promising", "the old grade still shows");
        assert_eq!(queued(&pool).await, [pair(me, him)]);
    }

    /// `me` and four candidates whose scores fall in the order returned.
    async fn four_by_score(pool: &PgPool) -> (Uuid, [Uuid; 4]) {
        let me = profile(pool, "f", &["m"], None).await;
        filed_view(pool, me, "love", &["a", "b", "c"]).await;
        let mut them = [Uuid::nil(); 4];
        for (him, concepts) in them.iter_mut().zip([
            ["a", "b", "c"],
            ["a", "b", "x"],
            ["a", "x", "y"],
            ["x", "y", "z"],
        ]) {
            *him = profile(pool, "m", &["f"], None).await;
            filed_view(pool, *him, "love", &concepts).await;
        }
        (me, them)
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn chemistry_reorders_the_list(pool: PgPool) {
        let (me, [best, second, third, last]) = four_by_score(&pool).await;
        judged(&pool, me, best, Grade::Poor).await;
        judged(&pool, me, third, Grade::Strong).await;
        judged(&pool, me, last, Grade::Unclear).await;

        let c = candidates_with_model(&pool, me).await;

        // Strong, then unjudged and unclear by score, poor last.
        assert_eq!(ids(&c), [third, second, last, best]);
        let grades: Vec<_> = c.iter().map(|c| c["chemistry"].clone()).collect();
        assert_eq!(
            serde_json::json!(grades),
            serde_json::json!(["strong", null, "unclear", "poor"])
        );
        assert!(!serde_json::json!(c).to_string().contains("rationale"));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn without_a_model_nothing_is_queued_and_chemistry_is_null(pool: PgPool) {
        let (me, them) = four_by_score(&pool).await;
        // A stored grade does not show either, nor move anyone.
        judged(&pool, me, them[2], Grade::Strong).await;

        let (_, body) = get(pool.clone(), &format!("/v1/match/candidates/{me}")).await;

        let c = body["candidates"].as_array().unwrap();
        assert_eq!(ids(c), them, "plain score order");
        assert!(c.iter().all(|c| c["chemistry"].is_null()));
        assert!(queued(&pool).await.is_empty());
    }
}
