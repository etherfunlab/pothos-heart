//! The engine's row-deletion stream, honored locally. A tombstone names one
//! row its owner deleted. For a view or a memory, the mirrored row goes and
//! the id is kept so a late changes page cannot bring it back. Whatever the
//! judge may have read shrinks → every verdict naming that user goes: the
//! deleted row was a confident view or a usable memory.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use super::verdicts;
use super::views::CONFIDENT;
use crate::engine_client::{RowDeletion, RowDeletionCursor};

pub async fn load_cursor(pool: &PgPool) -> sqlx::Result<Option<RowDeletionCursor>> {
    let row: (Option<DateTime<Utc>>, Option<Uuid>) = sqlx::query_as(
        "SELECT last_deleted_at, last_id FROM pothos.row_deletion_cursor WHERE id = 1",
    )
    .fetch_one(pool)
    .await?;
    Ok(match row {
        (Some(deleted_at), Some(id)) => Some(RowDeletionCursor { deleted_at, id }),
        _ => None,
    })
}

/// Apply every tombstone and move the cursor to the last one, in one
/// transaction. Rows must arrive in the engine's `(deleted_at, id)` order.
/// Idempotent: a repeated tombstone, or one for a row never mirrored, deletes
/// nothing and still advances the cursor. A kind other than `view` or `memory`
/// is skipped. An empty slice is a no-op.
pub async fn apply_page(pool: &PgPool, rows: &[RowDeletion]) -> sqlx::Result<()> {
    let Some(last) = rows.last() else {
        return Ok(());
    };
    let mut tx = pool.begin().await?;
    // Owners who lose something the judge may have read.
    let mut shrunk: Vec<Uuid> = Vec::new();
    for r in rows {
        match r.kind.as_str() {
            "view" => {
                // Its decision and topics go with it (ON DELETE CASCADE).
                let gone: Option<(Uuid, bool)> = sqlx::query_as(
                    "DELETE FROM pothos.view_mirror WHERE id = $1 \
                     RETURNING user_id, COALESCE(level = ANY($2), false)",
                )
                .bind(r.id)
                .bind(&CONFIDENT[..])
                .fetch_optional(&mut *tx)
                .await?;
                shrunk.extend(gone.and_then(|(owner, confident)| confident.then_some(owner)));
            }
            "memory" => {
                let owner: Option<Uuid> =
                    sqlx::query_scalar("SELECT user_id FROM pothos.usable_memories WHERE id = $1")
                        .bind(r.id)
                        .fetch_optional(&mut *tx)
                        .await?;
                shrunk.extend(owner);
                sqlx::query("DELETE FROM pothos.memory_mirror WHERE id = $1")
                    .bind(r.id)
                    .execute(&mut *tx)
                    .await?;
            }
            _ => continue,
        }
        sqlx::query(
            "INSERT INTO pothos.row_tombstones (kind, id, deleted_at) VALUES ($1, $2, $3) \
             ON CONFLICT (kind, id) DO NOTHING",
        )
        .bind(&r.kind)
        .bind(r.id)
        .bind(r.deleted_at)
        .execute(&mut *tx)
        .await?;
    }
    if !shrunk.is_empty() {
        verdicts::delete_for_users(&mut tx, &shrunk).await?;
    }
    sqlx::query(
        "UPDATE pothos.row_deletion_cursor SET last_deleted_at = $1, last_id = $2, synced_at = now() WHERE id = 1",
    )
    .bind(last.deleted_at)
    .bind(last.id)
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
    use crate::db::{testkit, views};
    use crate::engine_client::ViewRow;

    fn at(min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 10, 12, min, 0).unwrap()
    }

    fn tomb(kind: &str, id: Uuid, min: u32) -> RowDeletion {
        RowDeletion {
            kind: kind.into(),
            id,
            deleted_at: at(min),
        }
    }

    async fn mirrored(pool: &PgPool, id: Uuid) -> bool {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pothos.memory_mirror WHERE id = $1)")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn tombstones(pool: &PgPool) -> Vec<(String, Uuid)> {
        sqlx::query_as("SELECT kind, id FROM pothos.row_tombstones ORDER BY kind, id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_memory_tombstone_drops_the_mirror_row_and_keeps_its_id(pool: PgPool) {
        let u = Uuid::new_v4();
        let m = testkit::memory(&pool, u, Some("everyday"), "likes jazz").await;
        let kept = testkit::memory(&pool, u, Some("everyday"), "hikes").await;

        apply_page(&pool, &[tomb("memory", m, 1)]).await.unwrap();

        assert!(!mirrored(&pool, m).await);
        assert!(mirrored(&pool, kept).await);
        assert_eq!(tombstones(&pool).await, vec![("memory".to_string(), m)]);
        let cur = load_cursor(&pool).await.unwrap().unwrap();
        assert_eq!((cur.deleted_at, cur.id), (at(1), m));

        // The page again: nothing left to delete, nothing changes.
        apply_page(&pool, &[tomb("memory", m, 1)]).await.unwrap();
        assert!(mirrored(&pool, kept).await);
        assert_eq!(tombstones(&pool).await.len(), 1);
    }

    async fn count(pool: &PgPool, table: &str, column: &str, id: Uuid) -> i64 {
        sqlx::query_scalar(&format!(
            "SELECT count(*) FROM pothos.{table} WHERE {column} = $1"
        ))
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// A verdict for `owner` on either side of a pair, and one for a pair
    /// without them. Returns a user of the latter.
    async fn verdicts_around(pool: &PgPool, owner: Uuid) -> Uuid {
        let (other, third) = (Uuid::new_v4(), Uuid::new_v4());
        testkit::verdict(pool, owner, Uuid::nil()).await;
        testkit::verdict(pool, owner, Uuid::max()).await;
        testkit::verdict(pool, other, third).await;
        third
    }

    fn view_row(id: Uuid, user_id: Uuid, level: &str) -> ViewRow {
        ViewRow {
            id,
            user_id,
            category: "love".into(),
            statement: "Believes in marriage.".into(),
            level: Some(level.into()),
            updated_at: at(0),
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_view_tombstone_drops_the_row_its_decision_and_keeps_the_id(pool: PgPool) {
        let u = Uuid::new_v4();
        let v = testkit::view(&pool, u, "love", "Believes in marriage.", Some("mid")).await;
        let kept = testkit::view(&pool, u, "life", "Gets up early.", Some("mid")).await;
        testkit::decide(&pool, v, &["marriage"]).await;
        testkit::decide(&pool, kept, &["mornings"]).await;

        apply_page(&pool, &[tomb("view", v, 1)]).await.unwrap();

        for (table, column) in [
            ("view_mirror", "id"),
            ("view_decisions", "view_id"),
            ("view_concepts", "view_id"),
        ] {
            assert_eq!(count(&pool, table, column, v).await, 0, "{table}");
            assert_eq!(count(&pool, table, column, kept).await, 1, "{table}");
        }
        assert_eq!(tombstones(&pool).await, vec![("view".to_string(), v)]);
        assert_eq!(load_cursor(&pool).await.unwrap().unwrap().id, v);

        // A late changes page cannot bring it back.
        views::apply_page(&pool, &[view_row(v, u, "mid")])
            .await
            .unwrap();
        assert_eq!(count(&pool, "view_mirror", "id", v).await, 0);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn deleting_a_confident_view_clears_its_owners_verdicts(pool: PgPool) {
        for level in ["mid", "high"] {
            let owner = Uuid::new_v4();
            let v = testkit::view(&pool, owner, "love", "s", Some(level)).await;
            let third = verdicts_around(&pool, owner).await;

            apply_page(&pool, &[tomb("view", v, 1)]).await.unwrap();

            assert_eq!(testkit::verdicts_naming(&pool, owner).await, 0, "{level}");
            assert_eq!(testkit::verdicts_naming(&pool, third).await, 1, "{level}");
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn deleting_a_view_that_was_not_confident_keeps_the_verdicts(pool: PgPool) {
        for level in [Some("low"), Some("past"), None] {
            let owner = Uuid::new_v4();
            let v = testkit::view(&pool, owner, "love", "s", level).await;
            verdicts_around(&pool, owner).await;

            apply_page(&pool, &[tomb("view", v, 1)]).await.unwrap();

            assert_eq!(count(&pool, "view_mirror", "id", v).await, 0, "{level:?}");
            assert_eq!(testkit::verdicts_naming(&pool, owner).await, 2, "{level:?}");
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_view_demoted_then_deleted_clears_once(pool: PgPool) {
        let (owner, v, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        views::apply_page(&pool, &[view_row(v, owner, "mid")])
            .await
            .unwrap();
        testkit::verdict(&pool, owner, other).await;

        views::apply_page(&pool, &[view_row(v, owner, "low")])
            .await
            .unwrap();
        assert_eq!(testkit::verdicts_naming(&pool, owner).await, 0);

        testkit::verdict(&pool, owner, other).await;
        apply_page(&pool, &[tomb("view", v, 1)]).await.unwrap();
        assert_eq!(testkit::verdicts_naming(&pool, owner).await, 1);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn deleting_a_usable_memory_clears_its_owners_verdicts(pool: PgPool) {
        for domain in ["romance", "hobby"] {
            let owner = Uuid::new_v4();
            let m = testkit::memory(&pool, owner, Some(domain), "c").await;
            let third = verdicts_around(&pool, owner).await;

            apply_page(&pool, &[tomb("memory", m, 1)]).await.unwrap();

            assert!(!mirrored(&pool, m).await);
            assert_eq!(testkit::verdicts_naming(&pool, owner).await, 0, "{domain}");
            assert_eq!(testkit::verdicts_naming(&pool, third).await, 1, "{domain}");
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn deleting_an_unused_memory_keeps_the_verdicts(pool: PgPool) {
        for domain in [Some("career"), None] {
            let owner = Uuid::new_v4();
            let m = testkit::memory(&pool, owner, domain, "c").await;
            verdicts_around(&pool, owner).await;

            apply_page(&pool, &[tomb("memory", m, 1)]).await.unwrap();

            assert!(!mirrored(&pool, m).await);
            assert_eq!(
                testkit::verdicts_naming(&pool, owner).await,
                2,
                "{domain:?}"
            );
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_memory_tombstone_for_an_id_never_mirrored_is_only_recorded(pool: PgPool) {
        let (u, id) = (Uuid::new_v4(), Uuid::new_v4());
        let kept = testkit::memory(&pool, u, Some("everyday"), "hikes").await;
        testkit::verdict(&pool, u, Uuid::new_v4()).await;

        apply_page(&pool, &[tomb("memory", id, 1)]).await.unwrap();

        assert!(mirrored(&pool, kept).await);
        assert_eq!(testkit::verdicts_naming(&pool, u).await, 1);
        assert_eq!(tombstones(&pool).await, vec![("memory".to_string(), id)]);
        assert_eq!(load_cursor(&pool).await.unwrap().unwrap().id, id);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn another_kind_is_skipped_and_the_cursor_still_moves(pool: PgPool) {
        let u = Uuid::new_v4();
        // The same ids as mirrored rows: a foreign kind must not touch them.
        let m = testkit::memory(&pool, u, Some("everyday"), "hikes").await;
        let v = testkit::view(&pool, u, "love", "s", Some("mid")).await;
        testkit::verdict(&pool, u, Uuid::new_v4()).await;

        apply_page(&pool, &[tomb("fact", m, 1), tomb("whatever", v, 2)])
            .await
            .unwrap();

        assert!(mirrored(&pool, m).await);
        assert_eq!(count(&pool, "view_mirror", "id", v).await, 1);
        assert_eq!(testkit::verdicts_naming(&pool, u).await, 1);
        assert!(tombstones(&pool).await.is_empty());
        assert_eq!(load_cursor(&pool).await.unwrap().unwrap().id, v);
    }
}
