//! The settings the stored verdicts were made under: the categories that were
//! switched on at the last `serve` start.

use sqlx::PgPool;

/// What a start found when its open categories differed from the stored ones.
#[derive(Debug, PartialEq, Eq)]
pub struct Reapplied {
    /// The stored set; `None` when no start had stored one.
    pub previous: Option<Vec<String>>,
    /// How many verdicts were deleted.
    pub deleted: u64,
}

/// The stored set, read without a lock; `None` when no start has stored one.
pub async fn stored_open_categories(pool: &PgPool) -> sqlx::Result<Option<Vec<String>>> {
    sqlx::query_scalar("SELECT open_categories FROM pothos.applied_settings WHERE id = 1")
        .fetch_one(pool)
        .await
}

/// Compare `open` with the stored set under a row lock. Equal: `None`, nothing
/// touched. Different, or never stored: every verdict is deleted, `open` is
/// stored with the time, and the old set and the count come back.
pub async fn apply_open_categories(
    pool: &PgPool,
    open: &[String],
) -> sqlx::Result<Option<Reapplied>> {
    let mut tx = pool.begin().await?;
    let previous: Option<Vec<String>> = sqlx::query_scalar(
        "SELECT open_categories FROM pothos.applied_settings WHERE id = 1 FOR UPDATE",
    )
    .fetch_one(&mut *tx)
    .await?;
    if previous.as_deref() == Some(open) {
        tx.commit().await?;
        return Ok(None);
    }
    let deleted = sqlx::query("DELETE FROM pothos.pair_verdicts")
        .execute(&mut *tx)
        .await?
        .rows_affected();
    sqlx::query(
        "UPDATE pothos.applied_settings SET open_categories = $1, applied_at = now() WHERE id = 1",
    )
    .bind(open)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(Reapplied { previous, deleted }))
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};
    use uuid::Uuid;

    use super::*;
    use crate::db::testkit::{join_pool, verdict, verdicts_naming};
    use crate::db::verdicts;

    fn set(categories: &[&str]) -> Vec<String> {
        categories.iter().map(|c| c.to_string()).collect()
    }

    async fn apply(pool: &PgPool, open: &[&str]) -> Option<Reapplied> {
        apply_open_categories(pool, &set(open)).await.unwrap()
    }

    async fn stored(pool: &PgPool) -> (Option<Vec<String>>, Option<DateTime<Utc>>) {
        sqlx::query_as("SELECT open_categories, applied_at FROM pothos.applied_settings")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_first_start_clears_the_verdicts_and_stores_the_set(pool: PgPool) {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        verdict(&pool, a, b).await;
        assert_eq!(
            apply(&pool, &["love", "kink"]).await,
            Some(Reapplied {
                previous: None,
                deleted: 1
            })
        );
        assert_eq!(verdicts_naming(&pool, a).await, 0);
        let (open, applied_at) = stored(&pool).await;
        assert_eq!(open, Some(set(&["love", "kink"])));
        assert!(applied_at.is_some());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn the_same_set_again_deletes_nothing(pool: PgPool) {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(apply(&pool, &["love", "kink"]).await.is_some());
        let before = stored(&pool).await;
        verdict(&pool, a, b).await;
        assert_eq!(apply(&pool, &["love", "kink"]).await, None);
        assert_eq!(verdicts_naming(&pool, a).await, 1);
        assert_eq!(stored(&pool).await, before);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn switching_a_category_off_or_back_on_clears_the_verdicts(pool: PgPool) {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        apply(&pool, &["love", "kink"]).await;
        verdict(&pool, a, b).await;
        assert_eq!(
            apply(&pool, &["love"]).await,
            Some(Reapplied {
                previous: Some(set(&["love", "kink"])),
                deleted: 1
            })
        );
        assert_eq!(verdicts_naming(&pool, a).await, 0);

        verdict(&pool, a, b).await;
        assert_eq!(
            apply(&pool, &["love", "kink"]).await,
            Some(Reapplied {
                previous: Some(set(&["love"])),
                deleted: 1
            })
        );
        assert_eq!(verdicts_naming(&pool, a).await, 0);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_empty_set_is_a_stored_set(pool: PgPool) {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert!(apply(&pool, &[]).await.is_some());
        assert_eq!(stored(&pool).await.0, Some(vec![]));
        verdict(&pool, a, b).await;
        assert_eq!(apply(&pool, &[]).await, None);
        assert_eq!(verdicts_naming(&pool, a).await, 1);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn queued_pairs_are_left_alone(pool: PgPool) {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        join_pool(&pool, a, true).await;
        join_pool(&pool, b, true).await;
        verdicts::enqueue(&pool, a, &[b]).await.unwrap();
        assert!(apply(&pool, &["love"]).await.is_some());
        assert_eq!(
            verdicts::take(&pool, 10).await.unwrap(),
            vec![verdicts::pair(a, b)]
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn two_starts_at_once_clear_once(pool: PgPool) {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        verdict(&pool, a, b).await;
        let (one, two) = tokio::join!(apply(&pool, &["love"]), apply(&pool, &["love"]));
        let cleared: Vec<Reapplied> = [one, two].into_iter().flatten().collect();
        assert_eq!(
            cleared,
            vec![Reapplied {
                previous: None,
                deleted: 1
            }]
        );
        assert_eq!(verdicts_naming(&pool, a).await, 0);
        assert_eq!(stored(&pool).await.0, Some(set(&["love"])));
    }
}
