//! `pothos.view_mirror` — the engine's views, as exported. A view changes in
//! place there. `recorded_at` moves only when category, statement or level
//! does, so reading the same row again changes nothing a verdict depends on.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use super::verdicts;
use crate::engine_client::{ViewCursor, ViewRow};

/// Where the views walk stands.
pub struct CursorState {
    pub cursor: Option<ViewCursor>,
    /// When a walk from the start last reached the end of the stream.
    pub full_walk_at: Option<DateTime<Utc>>,
}

pub async fn load_cursor(pool: &PgPool) -> sqlx::Result<CursorState> {
    let (updated_at, id, full_walk_at): (
        Option<DateTime<Utc>>,
        Option<Uuid>,
        Option<DateTime<Utc>>,
    ) = sqlx::query_as(
        "SELECT last_updated_at, last_id, full_walk_at FROM pothos.view_cursor WHERE id = 1",
    )
    .fetch_one(pool)
    .await?;
    Ok(CursorState {
        cursor: updated_at
            .zip(id)
            .map(|(updated_at, id)| ViewCursor { updated_at, id }),
        full_walk_at,
    })
}

/// The confident levels, lowest first: the ones that count for matching. Every
/// other level, known or not, is not confident. Queries bind this as a `text[]`.
pub const CONFIDENT: [&str; 2] = ["mid", "high"];

fn is_confident(level: Option<&str>) -> bool {
    level.is_some_and(|l| CONFIDENT.contains(&l))
}

/// Store every row and move the cursor to the last one, in one transaction.
/// Rows must arrive in the engine's `(updated_at, id)` order. An empty slice
/// is a no-op.
///
/// A changed category or statement drops the view's concept decision, so it is
/// filed again. A confident view that stops being confident, or moves to
/// another category (which may be switched off), takes its owner's verdicts
/// with it: the judge may have read it.
pub async fn apply_page(pool: &PgPool, rows: &[ViewRow]) -> sqlx::Result<()> {
    let Some(last) = rows.last() else {
        return Ok(());
    };
    let mut tx = pool.begin().await?;
    // Owners who lose something the judge may have read.
    let mut shrunk: Vec<Uuid> = Vec::new();
    for r in rows {
        let old: Option<(Uuid, String, String, Option<String>)> = sqlx::query_as(
            "SELECT user_id, category, statement, level FROM pothos.view_mirror \
             WHERE id = $1 FOR UPDATE",
        )
        .bind(r.id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((owner, category, statement, level)) = old else {
            sqlx::query(
                "INSERT INTO pothos.view_mirror (id, user_id, category, statement, level, engine_updated_at) \
                 SELECT $1, $2, $3, $4, $5, $6 \
                 WHERE NOT EXISTS (SELECT 1 FROM pothos.row_tombstones WHERE kind = 'view' AND id = $1)",
            )
            .bind(r.id)
            .bind(r.user_id)
            .bind(&r.category)
            .bind(&r.statement)
            .bind(&r.level)
            .bind(r.updated_at)
            .execute(&mut *tx)
            .await?;
            continue;
        };

        let refile = category != r.category || statement != r.statement;
        if !refile && level == r.level {
            sqlx::query(
                "UPDATE pothos.view_mirror SET engine_updated_at = $2 \
                 WHERE id = $1 AND engine_updated_at IS DISTINCT FROM $2",
            )
            .bind(r.id)
            .bind(r.updated_at)
            .execute(&mut *tx)
            .await?;
            continue;
        }
        sqlx::query(
            "UPDATE pothos.view_mirror \
             SET category = $2, statement = $3, level = $4, engine_updated_at = $5, \
                 recorded_at = now() \
             WHERE id = $1",
        )
        .bind(r.id)
        .bind(&r.category)
        .bind(&r.statement)
        .bind(&r.level)
        .bind(r.updated_at)
        .execute(&mut *tx)
        .await?;
        if refile {
            // Its topics go with it (ON DELETE CASCADE).
            sqlx::query("DELETE FROM pothos.view_decisions WHERE view_id = $1")
                .bind(r.id)
                .execute(&mut *tx)
                .await?;
        }
        if is_confident(level.as_deref())
            && (!is_confident(r.level.as_deref()) || category != r.category)
        {
            shrunk.push(owner);
        }
    }
    // After every decision of the page: `profiles::delete` takes decisions
    // before verdicts too, so the two do not deadlock.
    if !shrunk.is_empty() {
        verdicts::delete_for_users(&mut tx, &shrunk).await?;
    }
    sqlx::query(
        "UPDATE pothos.view_cursor SET last_updated_at = $1, last_id = $2, synced_at = now() WHERE id = 1",
    )
    .bind(last.updated_at)
    .bind(last.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// One view as the judge reads it.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct JudgeView {
    pub category: String,
    pub statement: String,
    pub level: String,
}

/// The user's usable views: `high` before `mid`, then the newest
/// `engine_updated_at` first, then id. `open` holds the categories that are
/// switched on.
pub async fn for_judge(pool: &PgPool, user: Uuid, open: &[String]) -> sqlx::Result<Vec<JudgeView>> {
    sqlx::query_as(
        "SELECT category, statement, level FROM pothos.view_mirror \
         WHERE user_id = $1 AND level = ANY($3) AND category = ANY($2) \
         ORDER BY array_position($3, level) DESC, engine_updated_at DESC, id",
    )
    .bind(user)
    .bind(open)
    .bind(&CONFIDENT[..])
    .fetch_all(pool)
    .await
}

/// Whether the mirror holds views and none of them has a level.
pub async fn none_has_a_level(pool: &PgPool) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pothos.view_mirror) \
            AND NOT EXISTS (SELECT 1 FROM pothos.view_mirror WHERE level IS NOT NULL)",
    )
    .fetch_one(pool)
    .await
}

/// Record that a walk from the start has reached the end of the stream.
pub async fn mark_full_walk(pool: &PgPool) -> sqlx::Result<()> {
    sqlx::query("UPDATE pothos.view_cursor SET full_walk_at = now() WHERE id = 1")
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::*;
    use crate::config::Weights;
    use crate::db::testkit;

    fn at(min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 20, 12, min, 0).unwrap()
    }

    fn row(id: Uuid, user_id: Uuid, level: Option<&str>, min: u32) -> ViewRow {
        ViewRow {
            id,
            user_id,
            category: "love".into(),
            statement: "Believes in marriage.".into(),
            level: level.map(Into::into),
            updated_at: at(min),
        }
    }

    #[derive(sqlx::FromRow, Debug, PartialEq)]
    struct Mirrored {
        user_id: Uuid,
        category: String,
        statement: String,
        level: Option<String>,
        engine_updated_at: DateTime<Utc>,
        recorded_at: DateTime<Utc>,
    }

    async fn mirrored(pool: &PgPool, id: Uuid) -> Option<Mirrored> {
        sqlx::query_as(
            "SELECT user_id, category, statement, level, engine_updated_at, recorded_at \
             FROM pothos.view_mirror WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    /// (decisions, topics) of a view.
    async fn filed(pool: &PgPool, id: Uuid) -> (i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM pothos.view_decisions WHERE view_id = $1), \
                    (SELECT count(*) FROM pothos.view_concepts WHERE view_id = $1)",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_new_view_is_stored_and_the_cursor_moves_to_the_last_row(pool: PgPool) {
        let before = load_cursor(&pool).await.unwrap();
        assert!(before.cursor.is_none() && before.full_walk_at.is_none());

        let (a, b, u) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        apply_page(&pool, &[row(a, u, Some("high"), 0), row(b, u, None, 1)])
            .await
            .unwrap();

        let stored = mirrored(&pool, a).await.unwrap();
        assert_eq!(stored.user_id, u);
        assert_eq!(stored.category, "love");
        assert_eq!(stored.statement, "Believes in marriage.");
        assert_eq!(stored.level.as_deref(), Some("high"));
        assert_eq!(stored.engine_updated_at, at(0));
        assert_eq!(mirrored(&pool, b).await.unwrap().level, None);

        let state = load_cursor(&pool).await.unwrap();
        assert_eq!(
            state.cursor,
            Some(ViewCursor {
                updated_at: at(1),
                id: b
            })
        );
        assert!(state.full_walk_at.is_none(), "a page is not a full walk");
        mark_full_walk(&pool).await.unwrap();
        let state = load_cursor(&pool).await.unwrap();
        assert!(state.full_walk_at.is_some());
        assert_eq!(state.cursor.unwrap().id, b, "the stamp keeps the cursor");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_unchanged_row_keeps_recorded_at(pool: PgPool) {
        let u = Uuid::new_v4();
        for level in [Some("mid"), None] {
            let id = Uuid::new_v4();
            apply_page(&pool, &[row(id, u, level, 0)]).await.unwrap();
            let first = mirrored(&pool, id).await.unwrap();
            apply_page(&pool, &[row(id, u, level, 5)]).await.unwrap();
            let second = mirrored(&pool, id).await.unwrap();
            assert_eq!(second.recorded_at, first.recorded_at, "{level:?}");
            assert_eq!(second.engine_updated_at, at(5), "{level:?}");
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_level_change_moves_recorded_at_and_keeps_the_decision(pool: PgPool) {
        let (id, u) = (Uuid::new_v4(), Uuid::new_v4());
        apply_page(&pool, &[row(id, u, Some("mid"), 0)])
            .await
            .unwrap();
        testkit::decide(&pool, id, &["marriage"]).await;
        let first = mirrored(&pool, id).await.unwrap();

        apply_page(&pool, &[row(id, u, Some("high"), 1)])
            .await
            .unwrap();

        let second = mirrored(&pool, id).await.unwrap();
        assert_eq!(second.level.as_deref(), Some("high"));
        assert_eq!(second.engine_updated_at, at(1));
        assert!(second.recorded_at > first.recorded_at);
        assert_eq!(filed(&pool, id).await, (1, 1));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_changed_statement_or_category_drops_the_decision(pool: PgPool) {
        let u = Uuid::new_v4();
        let restated = |r: ViewRow| ViewRow {
            statement: "Wants to marry young.".into(),
            ..r
        };
        let moved = |r: ViewRow| ViewRow {
            category: "life".into(),
            ..r
        };
        let changes: [&dyn Fn(ViewRow) -> ViewRow; 2] = [&restated, &moved];
        for change in changes {
            let id = Uuid::new_v4();
            apply_page(&pool, &[row(id, u, Some("mid"), 0)])
                .await
                .unwrap();
            testkit::decide(&pool, id, &["marriage"]).await;
            let first = mirrored(&pool, id).await.unwrap();

            let changed = change(row(id, u, Some("mid"), 1));
            apply_page(&pool, std::slice::from_ref(&changed))
                .await
                .unwrap();

            let second = mirrored(&pool, id).await.unwrap();
            assert_eq!(second.category, changed.category);
            assert_eq!(second.statement, changed.statement);
            assert!(second.recorded_at > first.recorded_at);
            assert_eq!(filed(&pool, id).await, (0, 0));
        }
        let labels: Vec<String> = sqlx::query_scalar("SELECT label FROM pothos.concepts")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(labels, vec!["marriage"], "the vocabulary keeps the label");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_tombstoned_id_is_not_stored(pool: PgPool) {
        let (gone, live, u) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        // A memory tombstone with the live view's id is another stream's row.
        for (kind, id) in [("view", gone), ("memory", live)] {
            sqlx::query(
                "INSERT INTO pothos.row_tombstones (kind, id, deleted_at) VALUES ($1, $2, now())",
            )
            .bind(kind)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        }

        apply_page(
            &pool,
            &[row(live, u, Some("mid"), 0), row(gone, u, Some("mid"), 1)],
        )
        .await
        .unwrap();

        assert!(mirrored(&pool, gone).await.is_none());
        assert!(mirrored(&pool, live).await.is_some());
        let cursor = load_cursor(&pool).await.unwrap().cursor.unwrap();
        assert_eq!(cursor.id, gone, "the cursor passes the skipped row");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_view_that_stops_being_confident_clears_its_owners_verdicts(pool: PgPool) {
        for (old, new, cleared) in [
            (Some("high"), Some("low"), true),
            (Some("mid"), Some("past"), true),
            (Some("mid"), None, true),
            (Some("low"), Some("mid"), false),
            (Some("high"), Some("mid"), false),
            (Some("mid"), Some("high"), false),
        ] {
            let (owner, other, third) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let id = Uuid::new_v4();
            apply_page(&pool, &[row(id, owner, old, 0)]).await.unwrap();
            // The owner on either side of the pair, and a pair without them.
            testkit::verdict(&pool, owner, Uuid::nil()).await;
            testkit::verdict(&pool, owner, Uuid::max()).await;
            testkit::verdict(&pool, other, third).await;

            apply_page(&pool, &[row(id, owner, new, 1)]).await.unwrap();

            assert_eq!(
                testkit::verdicts_naming(&pool, owner).await,
                if cleared { 0 } else { 2 },
                "{old:?} -> {new:?}"
            );
            assert_eq!(testkit::verdicts_naming(&pool, third).await, 1);
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_confident_view_that_changes_category_clears_its_owners_verdicts(pool: PgPool) {
        for (level, cleared) in [(Some("mid"), true), (Some("low"), false)] {
            let (owner, other, third) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
            let id = Uuid::new_v4();
            apply_page(&pool, &[row(id, owner, level, 0)])
                .await
                .unwrap();
            testkit::verdict(&pool, owner, Uuid::nil()).await;
            testkit::verdict(&pool, owner, Uuid::max()).await;
            testkit::verdict(&pool, other, third).await;

            let moved = ViewRow {
                category: "values".into(),
                ..row(id, owner, level, 1)
            };
            apply_page(&pool, &[moved]).await.unwrap();

            assert_eq!(
                testkit::verdicts_naming(&pool, owner).await,
                if cleared { 0 } else { 2 },
                "{level:?}"
            );
            assert_eq!(testkit::verdicts_naming(&pool, third).await, 1);
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_unknown_category_or_level_is_stored_as_it_came(pool: PgPool) {
        let (id, u) = (Uuid::new_v4(), Uuid::new_v4());
        let dream = |level, min| ViewRow {
            category: "dreams".into(),
            ..row(id, u, level, min)
        };
        apply_page(&pool, &[dream(Some("certain"), 0)])
            .await
            .unwrap();
        let stored = mirrored(&pool, id).await.unwrap();
        assert_eq!(stored.category, "dreams");
        assert_eq!(stored.level.as_deref(), Some("certain"));

        testkit::verdict(&pool, u, Uuid::new_v4()).await;
        apply_page(&pool, &[dream(Some("low"), 1)]).await.unwrap();
        assert_eq!(testkit::verdicts_naming(&pool, u).await, 1);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn views_for_the_judge_are_usable_ones_high_first_then_newest(pool: PgPool) {
        let u = Uuid::new_v4();
        let view = |user_id, category: &str, statement: &str, level, min| ViewRow {
            id: Uuid::new_v4(),
            user_id,
            category: category.into(),
            statement: statement.into(),
            level,
            updated_at: at(min),
        };
        let (mid, high) = (Some("mid".to_string()), Some("high".to_string()));
        // Two at the same level and time: id decides.
        let mut tied = [
            view(u, "taste", "tied", mid.clone(), 2),
            view(u, "taste", "tied", mid.clone(), 2),
        ];
        tied.sort_by_key(|v| v.id);
        tied[0].statement = "tied, lower id".into();
        tied[1].statement = "tied, higher id".into();
        let [tied_low, tied_high] = tied;
        apply_page(
            &pool,
            &[
                view(u, "love", "high, older", high.clone(), 0),
                view(u, "values", "high, newer", high.clone(), 1),
                tied_high,
                tied_low,
                view(u, "love", "mid, newest", mid.clone(), 5),
                view(u, "love", "low", Some("low".into()), 6),
                view(u, "love", "past", Some("past".into()), 6),
                view(u, "love", "no level", None, 6),
                view(u, "love", "unknown level", Some("certain".into()), 6),
                view(u, "kink", "closed category", high.clone(), 6),
                view(u, "dreams", "unknown category", high.clone(), 6),
                view(Uuid::new_v4(), "love", "someone else's", high, 6),
            ],
        )
        .await
        .unwrap();
        let mut open = Weights::default().open_categories();
        open.retain(|c| c != "kink");

        let got = for_judge(&pool, u, &open).await.unwrap();

        let read: Vec<(&str, &str, &str)> = got
            .iter()
            .map(|v| (v.category.as_str(), v.statement.as_str(), v.level.as_str()))
            .collect();
        assert_eq!(
            read,
            [
                ("values", "high, newer", "high"),
                ("love", "high, older", "high"),
                ("love", "mid, newest", "mid"),
                ("taste", "tied, lower id", "mid"),
                ("taste", "tied, higher id", "mid"),
            ]
        );
        assert!(for_judge(&pool, u, &[]).await.unwrap().is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_mirror_whose_views_all_lack_a_level_is_told_apart(pool: PgPool) {
        let u = Uuid::new_v4();
        assert!(!none_has_a_level(&pool).await.unwrap(), "an empty mirror");
        for _ in 0..2 {
            testkit::view(&pool, u, "love", "s", None).await;
        }
        assert!(none_has_a_level(&pool).await.unwrap());
        testkit::view(&pool, u, "love", "s", Some("past")).await;
        assert!(!none_has_a_level(&pool).await.unwrap(), "one has a level");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_empty_page_is_a_noop(pool: PgPool) {
        let (id, u) = (Uuid::new_v4(), Uuid::new_v4());
        apply_page(&pool, &[row(id, u, Some("mid"), 0)])
            .await
            .unwrap();
        let before = mirrored(&pool, id).await;
        apply_page(&pool, &[]).await.unwrap();
        assert_eq!(mirrored(&pool, id).await, before);
        assert_eq!(load_cursor(&pool).await.unwrap().cursor.unwrap().id, id);
    }
}
