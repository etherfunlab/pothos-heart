//! The engine's erasure stream, honored locally. A tombstone removes
//! everything mirrored from the engine about that user and everything derived
//! from it here (concept decisions, verdicts, queued pairs). `match_profiles`
//! is the product layer's row and stays; the product layer deletes it through
//! `DELETE /v1/profiles` when the account goes.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use crate::engine_client::{ErasureCursor, ErasureRow};

pub async fn load_cursor(pool: &PgPool) -> sqlx::Result<Option<ErasureCursor>> {
    let row: (Option<DateTime<Utc>>, Option<Uuid>) = sqlx::query_as(
        "SELECT last_erased_at, last_user_id FROM pothos.erasure_cursor WHERE id = 1",
    )
    .fetch_one(pool)
    .await?;
    Ok(match row {
        (Some(erased_at), Some(user_id)) => Some(ErasureCursor { erased_at, user_id }),
        _ => None,
    })
}

/// Apply every tombstone and move the cursor to the last one, in one
/// transaction. Rows must arrive in the engine's `(erased_at, user_id)`
/// order. Idempotent: a repeated or unknown tombstone deletes nothing and
/// still advances the cursor. An empty slice is a no-op.
pub async fn apply_page(pool: &PgPool, rows: &[ErasureRow]) -> sqlx::Result<()> {
    let Some(last) = rows.last() else {
        return Ok(());
    };
    let users: Vec<Uuid> = rows.iter().map(|r| r.user_id).collect();
    let mut tx = pool.begin().await?;
    // The whole page's decisions before any verdict: `profiles::delete` takes
    // them in that order too, so the two do not deadlock.
    for sql in [
        // The concept decisions go with their views (ON DELETE CASCADE).
        "DELETE FROM pothos.view_mirror WHERE user_id = ANY($1)",
        "DELETE FROM pothos.memory_mirror WHERE user_id = ANY($1)",
        "DELETE FROM pothos.pair_verdicts WHERE user_lo = ANY($1) OR user_hi = ANY($1)",
        "DELETE FROM pothos.judge_queue WHERE user_lo = ANY($1) OR user_hi = ANY($1)",
    ] {
        sqlx::query(sql).bind(&users).execute(&mut *tx).await?;
    }
    sqlx::query(
        "UPDATE pothos.erasure_cursor SET last_erased_at = $1, last_user_id = $2, synced_at = now() WHERE id = 1",
    )
    .bind(last.erased_at)
    .bind(last.user_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::*;
    use crate::db::testkit;

    /// A user in the pool with a filed view and a memory.
    async fn mirrored_user(pool: &PgPool) -> Uuid {
        let u = Uuid::new_v4();
        testkit::join_pool(pool, u, true).await;
        let view = testkit::view(pool, u, "taste", "likes old jazz", Some("high")).await;
        testkit::decide(pool, view, &["jazz"]).await;
        testkit::memory(pool, u, Some("everyday"), "c").await;
        u
    }

    async fn queue_pair(pool: &PgPool, a: Uuid, b: Uuid) {
        sqlx::query(
            "INSERT INTO pothos.judge_queue (user_lo, user_hi) VALUES (LEAST($1, $2), GREATEST($1, $2))",
        )
        .bind(a)
        .bind(b)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A `mirrored_user` with a verdict and a queued pair.
    async fn seed_user(pool: &PgPool) -> Uuid {
        let u = mirrored_user(pool).await;
        let other = Uuid::new_v4();
        testkit::verdict(pool, u, other).await;
        queue_pair(pool, u, other).await;
        u
    }

    async fn rows(pool: &PgPool, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT count(*) FROM pothos.{table}"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn count(pool: &PgPool, table: &str, type_: &str, user: Uuid) -> i64 {
        let sql = match type_ {
            "user" => format!("SELECT count(*) FROM pothos.{table} WHERE user_id = $1"),
            _ => format!("SELECT count(*) FROM pothos.{table} WHERE user_lo = $1 OR user_hi = $1"),
        };
        sqlx::query_scalar(&sql)
            .bind(user)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn tombstone(user_id: Uuid) -> ErasureRow {
        ErasureRow {
            user_id,
            erased_at: Utc.with_ymd_and_hms(2026, 10, 16, 9, 0, 0).unwrap(),
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_tombstone_erases_mirrors_and_derived_data_but_keeps_the_profile(pool: PgPool) {
        let u = seed_user(&pool).await;

        apply_page(&pool, &[tombstone(u)]).await.unwrap();

        for table in ["view_mirror", "memory_mirror"] {
            assert_eq!(count(&pool, table, "user", u).await, 0, "{table}");
        }
        for table in ["view_decisions", "view_concepts"] {
            assert_eq!(rows(&pool, table).await, 0, "{table}");
        }
        assert_eq!(testkit::verdicts_naming(&pool, u).await, 0);
        assert_eq!(count(&pool, "judge_queue", "pair", u).await, 0);
        assert_eq!(rows(&pool, "concepts").await, 1, "the vocabulary stays");
        assert_eq!(
            count(&pool, "match_profiles", "user", u).await,
            1,
            "the product layer's row stays"
        );
        let cur = load_cursor(&pool).await.unwrap().unwrap();
        assert_eq!((cur.erased_at, cur.user_id), (tombstone(u).erased_at, u));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_page_naming_two_users_clears_both(pool: PgPool) {
        let (a, b, third) = (
            mirrored_user(&pool).await,
            mirrored_user(&pool).await,
            mirrored_user(&pool).await,
        );
        testkit::verdict(&pool, a, b).await;
        testkit::verdict(&pool, b, third).await;
        queue_pair(&pool, a, third).await;

        apply_page(&pool, &[tombstone(a), tombstone(b)])
            .await
            .unwrap();

        for table in ["view_mirror", "memory_mirror"] {
            for (user, left) in [(a, 0), (b, 0), (third, 1)] {
                assert_eq!(count(&pool, table, "user", user).await, left, "{table}");
            }
        }
        assert_eq!(rows(&pool, "view_decisions").await, 1, "the third user's");
        assert_eq!(rows(&pool, "pair_verdicts").await, 0);
        assert_eq!(rows(&pool, "judge_queue").await, 0);
        let cur = load_cursor(&pool).await.unwrap().unwrap();
        assert_eq!(cur.user_id, b);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_repeated_or_unknown_tombstone_is_a_noop_that_advances_the_cursor(pool: PgPool) {
        let u = seed_user(&pool).await;
        apply_page(&pool, &[tombstone(u)]).await.unwrap();

        // The same user again, re-stamped later, plus a user never seen here.
        let later = ErasureRow {
            user_id: u,
            erased_at: Utc.with_ymd_and_hms(2026, 10, 17, 9, 0, 0).unwrap(),
        };
        let unknown = ErasureRow {
            user_id: Uuid::new_v4(),
            erased_at: Utc.with_ymd_and_hms(2026, 10, 17, 9, 5, 0).unwrap(),
        };
        apply_page(&pool, &[later, unknown]).await.unwrap();

        let cur = load_cursor(&pool).await.unwrap().unwrap();
        assert_eq!(
            (cur.erased_at, cur.user_id),
            (unknown.erased_at, unknown.user_id)
        );
        assert_eq!(count(&pool, "match_profiles", "user", u).await, 1);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn erasures_page_and_cursor_are_one_transaction(pool: PgPool) {
        let u = seed_user(&pool).await;
        sqlx::query(
            "ALTER TABLE pothos.erasure_cursor ADD CONSTRAINT no_cursor CHECK (last_user_id IS NULL)",
        )
        .execute(&pool)
        .await
        .unwrap();

        assert!(apply_page(&pool, &[tombstone(u)]).await.is_err());
        assert_eq!(
            count(&pool, "view_mirror", "user", u).await,
            1,
            "deletes rolled back with the failed cursor update"
        );
        assert_eq!(testkit::verdicts_naming(&pool, u).await, 1);
        assert!(load_cursor(&pool).await.unwrap().is_none());
    }
}
