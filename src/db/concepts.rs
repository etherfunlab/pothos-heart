//! The shared concept vocabulary and the concept decision of each view. A
//! decision with no concepts marks a view that takes no part in matching.

use sqlx::PgPool;
use uuid::Uuid;

use super::views::CONFIDENT;

/// A usable view of a pool member that has no decision yet.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Pending {
    pub view_id: Uuid,
    pub category: String,
    pub statement: String,
}

/// What the model decided for one view; `concepts` are canonical labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub view_id: Uuid,
    pub concepts: Vec<String>,
}

/// What `record` stored.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    /// Decisions written; the others had one already or lost their owner.
    pub written: usize,
    pub new_concepts: u64,
}

/// The views `v` waiting to be filed; `$1` is the open categories and `$2` the
/// confident levels. The one definition behind `undecided` and `still_pending`.
const PENDING: &str = "FROM pothos.view_mirror v \
     JOIN pothos.match_profiles p ON p.user_id = v.user_id AND p.active \
     WHERE v.level = ANY($2) AND v.category = ANY($1) \
       AND NOT EXISTS (SELECT 1 FROM pothos.view_decisions d WHERE d.view_id = v.id)";

/// Usable views of pool members with no decision, oldest `recorded_at` first
/// (then id). `open` holds the categories that are switched on.
pub async fn undecided(pool: &PgPool, open: &[String], limit: i64) -> sqlx::Result<Vec<Pending>> {
    sqlx::query_as(&format!(
        "SELECT v.id AS view_id, v.category, v.statement {PENDING} \
         ORDER BY v.recorded_at, v.id LIMIT $3"
    ))
    .bind(open)
    .bind(&CONFIDENT[..])
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// The ids among `ids` that `undecided` would still return.
pub async fn still_pending(
    pool: &PgPool,
    ids: &[Uuid],
    open: &[String],
) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(&format!("SELECT v.id {PENDING} AND v.id = ANY($3)"))
        .bind(open)
        .bind(&CONFIDENT[..])
        .bind(ids)
        .fetch_all(pool)
        .await
}

/// Every concept label, sorted.
pub async fn vocabulary(pool: &PgPool) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar("SELECT label FROM pothos.concepts ORDER BY label")
        .fetch_all(pool)
        .await
}

/// Record decisions in one transaction. A decision whose view's owner is not
/// in the pool is dropped, and a view that already has one keeps it untouched.
pub async fn record(pool: &PgPool, model: &str, decisions: &[Decision]) -> sqlx::Result<Recorded> {
    let mut tx = pool.begin().await?;
    let mut recorded = Recorded::default();
    for d in decisions {
        // The lock holds the owner in the pool until the decision commits:
        // a user leaving waits, then deletes it with the rest.
        let in_pool: Option<Uuid> = sqlx::query_scalar(
            "SELECT p.user_id FROM pothos.view_mirror v \
             JOIN pothos.match_profiles p ON p.user_id = v.user_id \
             WHERE v.id = $1 AND p.active FOR SHARE OF p",
        )
        .bind(d.view_id)
        .fetch_optional(&mut *tx)
        .await?;
        if in_pool.is_none() {
            continue;
        }
        let landed = sqlx::query(
            "INSERT INTO pothos.view_decisions (view_id, model) VALUES ($1, $2) \
             ON CONFLICT DO NOTHING",
        )
        .bind(d.view_id)
        .bind(model)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if landed == 0 {
            continue;
        }
        recorded.written += 1;
        for c in &d.concepts {
            recorded.new_concepts += sqlx::query(
                "INSERT INTO pothos.concepts (label) VALUES ($1) ON CONFLICT DO NOTHING",
            )
            .bind(c)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            sqlx::query("INSERT INTO pothos.view_concepts (view_id, concept) VALUES ($1, $2)")
                .bind(d.view_id)
                .bind(c)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(recorded)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::*;
    use crate::config::Weights;
    use crate::db::{profiles, testkit, views};
    use crate::engine_client::ViewRow;

    fn open() -> Vec<String> {
        Weights::default().open_categories()
    }

    fn decision(view_id: Uuid, concepts: &[&str]) -> Decision {
        Decision {
            view_id,
            concepts: concepts.iter().map(|s| s.to_string()).collect(),
        }
    }

    async fn member(pool: &PgPool) -> Uuid {
        let user = Uuid::new_v4();
        testkit::join_pool(pool, user, true).await;
        user
    }

    async fn love(pool: &PgPool, user: Uuid, statement: &str) -> Uuid {
        testkit::view(pool, user, "love", statement, Some("mid")).await
    }

    async fn pending_ids(pool: &PgPool) -> Vec<Uuid> {
        undecided(pool, &open(), 100)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.view_id)
            .collect()
    }

    /// The model that decided a view and its topics, sorted; `None` undecided.
    async fn filed(pool: &PgPool, view_id: Uuid) -> Option<(String, Vec<String>)> {
        sqlx::query_as(
            "SELECT d.model, ARRAY(SELECT c.concept FROM pothos.view_concepts c \
                                   WHERE c.view_id = d.view_id ORDER BY c.concept) \
             FROM pothos.view_decisions d WHERE d.view_id = $1",
        )
        .bind(view_id)
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn undecided_takes_only_usable_views_of_pool_members(pool: PgPool) {
        let user = member(&pool).await;
        let mid = testkit::view(&pool, user, "love", "Believes in marriage.", Some("mid")).await;
        let high = testkit::view(&pool, user, "taste", "Loves old jazz.", Some("high")).await;

        for level in [Some("low"), Some("past"), None, Some("certain")] {
            testkit::view(&pool, user, "love", "s", level).await;
        }
        for category in ["kink", "dreams"] {
            testkit::view(&pool, user, category, "s", Some("high")).await;
        }
        let paused = Uuid::new_v4();
        testkit::join_pool(&pool, paused, false).await;
        love(&pool, paused, "s").await;
        love(&pool, Uuid::new_v4(), "s").await;
        let decided = love(&pool, user, "s").await;
        testkit::decide(&pool, decided, &["marriage"]).await;

        let open: Vec<String> = open().into_iter().filter(|c| c != "kink").collect();
        assert_eq!(
            undecided(&pool, &open, 100).await.unwrap(),
            vec![
                Pending {
                    view_id: mid,
                    category: "love".into(),
                    statement: "Believes in marriage.".into(),
                },
                Pending {
                    view_id: high,
                    category: "taste".into(),
                    statement: "Loves old jazz.".into(),
                },
            ]
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_view_raised_to_mid_becomes_pending(pool: PgPool) {
        let user = member(&pool).await;
        let id = Uuid::new_v4();
        let row = |level: &str| ViewRow {
            id,
            user_id: user,
            category: "love".into(),
            statement: "Believes in marriage.".into(),
            level: Some(level.into()),
            updated_at: Utc::now(),
        };
        views::apply_page(&pool, &[row("low")]).await.unwrap();
        assert!(pending_ids(&pool).await.is_empty());
        views::apply_page(&pool, &[row("mid")]).await.unwrap();
        assert_eq!(pending_ids(&pool).await, vec![id]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn undecided_is_oldest_first_and_capped(pool: PgPool) {
        let user = member(&pool).await;
        let mut same_age = Vec::new();
        for (statement, minutes) in [("new", 1), ("old", 9), ("middle", 5), ("middle", 5)] {
            let id = love(&pool, user, statement).await;
            sqlx::query(
                "UPDATE pothos.view_mirror \
                 SET recorded_at = TIMESTAMPTZ '2026-12-20 12:00Z' - make_interval(mins => $2) \
                 WHERE id = $1",
            )
            .bind(id)
            .bind(minutes)
            .execute(&pool)
            .await
            .unwrap();
            if minutes == 5 {
                same_age.push(id);
            }
        }
        same_age.sort();

        let all = undecided(&pool, &open(), 100).await.unwrap();
        let statements: Vec<&str> = all.iter().map(|p| p.statement.as_str()).collect();
        assert_eq!(statements, vec!["old", "middle", "middle", "new"]);
        assert_eq!(vec![all[1].view_id, all[2].view_id], same_age);
        assert_eq!(undecided(&pool, &open(), 2).await.unwrap(), all[..2]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_user_who_comes_back_has_their_views_pending_again(pool: PgPool) {
        let user = member(&pool).await;
        let id = love(&pool, user, "s").await;
        testkit::decide(&pool, id, &["marriage"]).await;

        // A pause keeps the decision.
        testkit::join_pool(&pool, user, false).await;
        assert!(pending_ids(&pool).await.is_empty());
        testkit::join_pool(&pool, user, true).await;
        assert!(pending_ids(&pool).await.is_empty());
        assert!(filed(&pool, id).await.is_some());

        // Leaving drops it.
        profiles::delete(&pool, user).await.unwrap();
        assert!(pending_ids(&pool).await.is_empty());
        testkit::join_pool(&pool, user, true).await;
        assert_eq!(pending_ids(&pool).await, vec![id]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn record_writes_the_decision_its_concepts_and_counts_new_labels(pool: PgPool) {
        let user = member(&pool).await;
        let a = love(&pool, user, "a").await;
        let b = love(&pool, user, "b").await;
        let c = love(&pool, user, "c").await;

        let first = [
            decision(a, &["marriage"]),
            decision(b, &["marriage", "children"]),
        ];
        assert_eq!(
            record(&pool, "m", &first).await.unwrap(),
            Recorded {
                written: 2,
                new_concepts: 2
            }
        );
        assert_eq!(
            record(&pool, "m2", &[decision(c, &["children"])])
                .await
                .unwrap(),
            Recorded {
                written: 1,
                new_concepts: 0
            }
        );

        assert_eq!(
            filed(&pool, a).await,
            Some(("m".into(), vec!["marriage".into()]))
        );
        assert_eq!(
            filed(&pool, b).await,
            Some(("m".into(), vec!["children".into(), "marriage".into()]))
        );
        assert_eq!(
            filed(&pool, c).await,
            Some(("m2".into(), vec!["children".into()]))
        );
        assert_eq!(
            vocabulary(&pool).await.unwrap(),
            vec!["children", "marriage"]
        );
        assert!(pending_ids(&pool).await.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_empty_decision_is_recorded(pool: PgPool) {
        let user = member(&pool).await;
        let id = love(&pool, user, "s").await;
        assert_eq!(
            record(&pool, "m", &[decision(id, &[])]).await.unwrap(),
            Recorded {
                written: 1,
                new_concepts: 0
            }
        );
        assert_eq!(filed(&pool, id).await, Some(("m".into(), vec![])));
        assert!(pending_ids(&pool).await.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn record_drops_a_decision_whose_owner_left_or_paused(pool: PgPool) {
        let (left, paused) = (member(&pool).await, member(&pool).await);
        let a = love(&pool, left, "a").await;
        let b = love(&pool, paused, "b").await;
        profiles::delete(&pool, left).await.unwrap();
        testkit::join_pool(&pool, paused, false).await;

        let decisions = [decision(a, &["marriage"]), decision(b, &["children"])];
        assert_eq!(
            record(&pool, "m", &decisions).await.unwrap(),
            Recorded::default()
        );
        assert_eq!(filed(&pool, a).await, None);
        assert_eq!(filed(&pool, b).await, None);
        assert!(vocabulary(&pool).await.unwrap().is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn record_keeps_an_existing_decision(pool: PgPool) {
        let user = member(&pool).await;
        let id = love(&pool, user, "s").await;
        record(&pool, "first", &[decision(id, &["marriage"])])
            .await
            .unwrap();
        assert_eq!(
            record(&pool, "second", &[decision(id, &["children"])])
                .await
                .unwrap(),
            Recorded::default()
        );
        assert_eq!(
            filed(&pool, id).await,
            Some(("first".into(), vec!["marriage".into()]))
        );
        assert_eq!(vocabulary(&pool).await.unwrap(), vec!["marriage"]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn still_pending_drops_views_decided_or_orphaned_meanwhile(pool: PgPool) {
        let (stays, leaves, pauses) = (
            member(&pool).await,
            member(&pool).await,
            member(&pool).await,
        );
        let kept = love(&pool, stays, "kept").await;
        let decided = love(&pool, stays, "decided").await;
        let deleted = love(&pool, stays, "deleted").await;
        let orphaned = love(&pool, leaves, "orphaned").await;
        let paused = love(&pool, pauses, "paused").await;
        let not_asked = love(&pool, stays, "not asked").await;
        let ids = [kept, decided, deleted, orphaned, paused];
        assert_eq!(
            still_pending(&pool, &ids, &open()).await.unwrap().len(),
            ids.len()
        );

        testkit::decide(&pool, decided, &[]).await;
        sqlx::query("DELETE FROM pothos.view_mirror WHERE id = $1")
            .bind(deleted)
            .execute(&pool)
            .await
            .unwrap();
        profiles::delete(&pool, leaves).await.unwrap();
        testkit::join_pool(&pool, pauses, false).await;

        assert_eq!(
            still_pending(&pool, &ids, &open()).await.unwrap(),
            vec![kept]
        );
        assert!(still_pending(&pool, &[kept], &[]).await.unwrap().is_empty());
        assert_eq!(pending_ids(&pool).await, vec![kept, not_asked]);
    }
}
