//! The judge's verdicts, cached per pair with the version of each user the
//! judge read, and the queue of pairs waiting for one.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;
use utoipa::ToSchema;
use uuid::Uuid;

use super::views::CONFIDENT;

/// The stored key of an unordered pair: lower id first. Postgres orders
/// `uuid` bytewise, as `Uuid`'s `Ord` does, so this matches `user_lo < user_hi`.
#[cfg(test)]
pub(crate) fn pair(a: Uuid, b: Uuid) -> (Uuid, Uuid) {
    if a < b {
        (a, b)
    } else {
        (b, a)
    }
}

/// The judge's grade for a pair: a few absolute levels, never a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Grade {
    /// Concrete, complementary fit and no visible conflict.
    Strong,
    /// More fits than conflicts.
    Promising,
    /// Not enough to judge, or good and bad balance out.
    Unclear,
    /// A clear conflict.
    Poor,
}

impl Grade {
    pub const ALL: [Grade; 4] = [Grade::Strong, Grade::Promising, Grade::Unclear, Grade::Poor];

    pub fn as_str(self) -> &'static str {
        match self {
            Grade::Strong => "strong",
            Grade::Promising => "promising",
            Grade::Unclear => "unclear",
            Grade::Poor => "poor",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|g| g.as_str() == s)
    }

    /// Sort key for the candidate list. An unjudged pair ranks with
    /// `unclear`; `poor` goes last but stays in the list.
    pub fn rank(g: Option<Self>) -> u8 {
        match g {
            Some(Grade::Strong) => 0,
            Some(Grade::Promising) => 1,
            None | Some(Grade::Unclear) => 2,
            Some(Grade::Poor) => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    pub grade: Grade,
    /// Both users are still at the versions the judge read.
    pub fresh: bool,
}

/// Each user's version: the latest `recorded_at` among what the judge would
/// read of them, their usable views and their usable memories. A user without
/// a usable view has none. `open` holds the categories that are switched on.
pub async fn versions(
    pool: &PgPool,
    users: &[Uuid],
    open: &[String],
) -> sqlx::Result<HashMap<Uuid, DateTime<Utc>>> {
    let rows: Vec<(Uuid, DateTime<Utc>)> = sqlx::query_as(
        "SELECT v.user_id, GREATEST(max(v.recorded_at), \
                (SELECT max(m.recorded_at) FROM pothos.usable_memories m \
                 WHERE m.user_id = v.user_id)) \
         FROM pothos.view_mirror v \
         WHERE v.user_id = ANY($1) AND v.level = ANY($3) AND v.category = ANY($2) \
         GROUP BY v.user_id",
    )
    .bind(users)
    .bind(open)
    .bind(&CONFIDENT[..])
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// One stored verdict, seen from one of its two users.
#[derive(sqlx::FromRow)]
struct StoredVerdict {
    other: Uuid,
    grade: String,
    user_lo: Uuid,
    lo_version: DateTime<Utc>,
    hi_version: DateTime<Utc>,
}

/// The verdicts between `me` and each of `others`, keyed by the other user.
/// A verdict is fresh when both stored versions equal the ones in `versions`;
/// a user missing from `versions` makes it stale.
pub async fn for_candidates(
    pool: &PgPool,
    me: Uuid,
    others: &[Uuid],
    versions: &HashMap<Uuid, DateTime<Utc>>,
) -> sqlx::Result<HashMap<Uuid, Verdict>> {
    let rows: Vec<StoredVerdict> = sqlx::query_as(
        "SELECT CASE WHEN user_lo = $1 THEN user_hi ELSE user_lo END AS other, grade, \
                user_lo, lo_version, hi_version \
         FROM pothos.pair_verdicts \
         WHERE (user_lo = $1 AND user_hi = ANY($2)) \
            OR (user_hi = $1 AND user_lo = ANY($2))",
    )
    .bind(me)
    .bind(others)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|v| {
            let user_hi = if v.user_lo == me { v.other } else { me };
            let fresh = versions.get(&v.user_lo) == Some(&v.lo_version)
                && versions.get(&user_hi) == Some(&v.hi_version);
            Grade::parse(&v.grade).map(|grade| (v.other, Verdict { grade, fresh }))
        })
        .collect())
}

/// Queue (me, other) pairs for the judge. A pair already queued keeps its
/// place; `me` itself is skipped. Only users in the pool are queued: the
/// active profile rows of `me` and `others` are share-locked first, as `store`
/// does, so a concurrent leave either waits for this transaction and then
/// clears the rows, or has committed and is seen as gone. If `me` is not in
/// the pool, nothing is queued; an other user who is not is left out.
pub async fn enqueue(pool: &PgPool, me: Uuid, others: &[Uuid]) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    let mut ids = others.to_vec();
    ids.push(me);
    let in_pool: Vec<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM pothos.match_profiles WHERE user_id = ANY($1) AND active FOR SHARE",
    )
    .bind(ids)
    .fetch_all(&mut *tx)
    .await?;
    if in_pool.contains(&me) {
        let others: Vec<Uuid> = others
            .iter()
            .copied()
            .filter(|o| in_pool.contains(o))
            .collect();
        sqlx::query(
            "INSERT INTO pothos.judge_queue (user_lo, user_hi) \
             SELECT LEAST($1, o), GREATEST($1, o) FROM unnest($2::uuid[]) AS o WHERE o <> $1 \
             ON CONFLICT DO NOTHING",
        )
        .bind(me)
        .bind(others)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// The oldest queued pairs; they stay queued until stored or dequeued.
pub async fn take(pool: &PgPool, limit: i64) -> sqlx::Result<Vec<(Uuid, Uuid)>> {
    sqlx::query_as(
        "SELECT user_lo, user_hi FROM pothos.judge_queue \
         ORDER BY requested_at, user_lo, user_hi LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
}

pub async fn dequeue(pool: &PgPool, lo: Uuid, hi: Uuid) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM pothos.judge_queue WHERE user_lo = $1 AND user_hi = $2")
        .bind(lo)
        .bind(hi)
        .execute(pool)
        .await?;
    Ok(())
}

/// Move a queued pair to the back, so a pair whose call keeps failing does
/// not head the queue every tick.
pub async fn requeue(pool: &PgPool, lo: Uuid, hi: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE pothos.judge_queue SET requested_at = now() WHERE user_lo = $1 AND user_hi = $2",
    )
    .bind(lo)
    .bind(hi)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn is_fresh(
    pool: &PgPool,
    lo: Uuid,
    hi: Uuid,
    lo_version: DateTime<Utc>,
    hi_version: DateTime<Utc>,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pothos.pair_verdicts \
         WHERE user_lo = $1 AND user_hi = $2 AND lo_version = $3 AND hi_version = $4)",
    )
    .bind(lo)
    .bind(hi)
    .bind(lo_version)
    .bind(hi_version)
    .fetch_one(pool)
    .await
}

/// What `store` did with a verdict.
#[derive(Debug, PartialEq, Eq)]
pub enum StoreOutcome {
    Stored,
    /// Refused: one of the two users is not in the pool.
    NotInPool,
    /// Refused: the applied set is not the judge's own. Holds the applied one,
    /// `None` when no start has stored one.
    OtherSet(Option<Vec<String>>),
}

/// Record a verdict with the versions it read and drop the pair from the
/// queue, in one transaction. `open` is the set of open categories the judge
/// read under. Two refusals write no verdict:
/// - `open` is not the applied set (never applied counts as not). The pair
///   stays queued for a judge on the applied set.
/// - Either user is not in the pool (the rationale quotes what the judge read
///   about both). The pair leaves the queue.
///
/// Two share locks come first, always in this order: the `applied_settings`
/// row, so a start that changes the set waits and then deletes what was
/// written here; then both users' active profile rows, so a concurrent leave
/// or pause waits.
#[allow(clippy::too_many_arguments)] // one row's columns, and the set it was made under
pub async fn store(
    pool: &PgPool,
    lo: Uuid,
    hi: Uuid,
    lo_version: DateTime<Utc>,
    hi_version: DateTime<Utc>,
    grade: Grade,
    rationale: &str,
    model: &str,
    open: &[String],
) -> sqlx::Result<StoreOutcome> {
    let mut tx = pool.begin().await?;
    let applied: Option<Vec<String>> = sqlx::query_scalar(
        "SELECT open_categories FROM pothos.applied_settings WHERE id = 1 FOR SHARE",
    )
    .fetch_one(&mut *tx)
    .await?;
    if applied.as_deref() != Some(open) {
        tx.commit().await?;
        return Ok(StoreOutcome::OtherSet(applied));
    }
    let in_pool: Vec<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM pothos.match_profiles WHERE user_id = ANY($1) AND active FOR SHARE",
    )
    .bind(vec![lo, hi])
    .fetch_all(&mut *tx)
    .await?;
    if in_pool.len() < 2 {
        sqlx::query("DELETE FROM pothos.judge_queue WHERE user_lo = $1 AND user_hi = $2")
            .bind(lo)
            .bind(hi)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(StoreOutcome::NotInPool);
    }
    sqlx::query(
        "INSERT INTO pothos.pair_verdicts \
            (user_lo, user_hi, lo_version, hi_version, grade, rationale, model) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (user_lo, user_hi) DO UPDATE SET \
            lo_version = EXCLUDED.lo_version, hi_version = EXCLUDED.hi_version, \
            grade = EXCLUDED.grade, rationale = EXCLUDED.rationale, \
            model = EXCLUDED.model, judged_at = now()",
    )
    .bind(lo)
    .bind(hi)
    .bind(lo_version)
    .bind(hi_version)
    .bind(grade.as_str())
    .bind(rationale)
    .bind(model)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM pothos.judge_queue WHERE user_lo = $1 AND user_hi = $2")
        .bind(lo)
        .bind(hi)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StoreOutcome::Stored)
}

/// Drop every verdict that names any of `users`. Queued pairs stay.
pub async fn delete_for_users(conn: &mut sqlx::PgConnection, users: &[Uuid]) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM pothos.pair_verdicts WHERE user_lo = ANY($1) OR user_hi = ANY($1)")
        .bind(users)
        .execute(conn)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::*;
    use crate::config::Weights;
    use crate::db::testkit::{self, join_pool};
    use crate::db::{settings, views};
    use crate::engine_client::ViewRow;

    fn at(min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 20, 12, min, 0).unwrap()
    }

    fn set(categories: &[&str]) -> Vec<String> {
        categories.iter().map(|c| c.to_string()).collect()
    }

    /// The set `store` is called under, applied as a `serve` start does.
    async fn applied(pool: &PgPool, categories: &[&str]) -> Vec<String> {
        let open = set(categories);
        settings::apply_open_categories(pool, &open).await.unwrap();
        open
    }

    #[test]
    fn grades_parse_and_rank_with_unjudged_beside_unclear() {
        for g in Grade::ALL {
            assert_eq!(Grade::parse(g.as_str()), Some(g));
        }
        assert_eq!(Grade::parse("Strong"), None);
        let order: Vec<u8> = [
            Some(Grade::Strong),
            Some(Grade::Promising),
            None,
            Some(Grade::Unclear),
            Some(Grade::Poor),
        ]
        .into_iter()
        .map(Grade::rank)
        .collect();
        assert_eq!(order, vec![0, 1, 2, 2, 3]);
        assert_eq!(serde_json::to_value(Grade::Promising).unwrap(), "promising");
    }

    #[test]
    fn pair_orders_both_ways_the_same() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        assert_eq!(pair(a, b), pair(b, a));
        let (lo, hi) = pair(a, b);
        assert!(lo < hi);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_verdict_is_fresh_while_both_versions_stand(pool: PgPool) {
        let open = applied(&pool, &["love"]).await;
        let (me, him, other) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for id in [me, him] {
            join_pool(&pool, id, true).await;
        }
        let v = HashMap::from([(me, at(0)), (him, at(1))]);
        let (lo, hi) = pair(me, him);
        let grade = Grade::Strong;
        let stored = store(&pool, lo, hi, v[&lo], v[&hi], grade, "r", "m", &open)
            .await
            .unwrap();
        assert_eq!(stored, StoreOutcome::Stored);

        let got = for_candidates(&pool, me, &[him, other], &v).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[&him],
            Verdict {
                grade: Grade::Strong,
                fresh: true
            }
        );
        assert!(is_fresh(&pool, lo, hi, v[&lo], v[&hi]).await.unwrap());
        // Seen from the other side, the same verdict.
        assert_eq!(
            for_candidates(&pool, him, &[me], &v).await.unwrap()[&me],
            got[&him]
        );

        // Either side at another version makes it stale; the grade stays.
        for moved in [me, him] {
            let mut later = v.clone();
            later.insert(moved, at(5));
            let got = for_candidates(&pool, me, &[him], &later).await.unwrap();
            assert_eq!(
                got[&him],
                Verdict {
                    grade: Grade::Strong,
                    fresh: false
                }
            );
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_user_without_a_version_makes_the_verdict_stale(pool: PgPool) {
        let open = applied(&pool, &["love"]).await;
        let (me, him) = (Uuid::new_v4(), Uuid::new_v4());
        for id in [me, him] {
            join_pool(&pool, id, true).await;
        }
        let v = HashMap::from([(me, at(0)), (him, at(1))]);
        let (lo, hi) = pair(me, him);
        let grade = Grade::Promising;
        let stored = store(&pool, lo, hi, v[&lo], v[&hi], grade, "r", "m", &open)
            .await
            .unwrap();
        assert_eq!(stored, StoreOutcome::Stored);

        for missing in [me, him] {
            let mut versions = v.clone();
            versions.remove(&missing);
            let got = for_candidates(&pool, me, &[him], &versions).await.unwrap();
            assert!(!got[&him].fresh);
            assert_eq!(got[&him].grade, Grade::Promising);
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn the_queue_dedupes_pairs_and_store_clears_its_row(pool: PgPool) {
        let open = applied(&pool, &["love"]).await;
        let (me, a, b) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for id in [me, a, b] {
            join_pool(&pool, id, true).await;
        }
        enqueue(&pool, me, &[a, b, me]).await.unwrap();
        enqueue(&pool, a, &[me]).await.unwrap();
        let queued = take(&pool, 10).await.unwrap();
        assert_eq!(queued.len(), 2, "self skipped, (a, me) is (me, a)");
        assert!(queued.contains(&pair(me, a)));
        assert_eq!(take(&pool, 1).await.unwrap().len(), 1);

        let (lo, hi) = pair(me, a);
        let t = at(0);
        for (grade, rationale, model) in [(Grade::Poor, "r", "m"), (Grade::Unclear, "r2", "m2")] {
            let stored = store(&pool, lo, hi, t, t, grade, rationale, model, &open)
                .await
                .unwrap();
            assert_eq!(stored, StoreOutcome::Stored);
        }
        assert_eq!(take(&pool, 10).await.unwrap(), vec![pair(me, b)]);
        let (grade, rationale): (String, String) = sqlx::query_as(
            "SELECT grade, rationale FROM pothos.pair_verdicts WHERE user_lo = $1 AND user_hi = $2",
        )
        .bind(lo)
        .bind(hi)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((grade.as_str(), rationale.as_str()), ("unclear", "r2"));

        let (lo, hi) = pair(me, b);
        dequeue(&pool, lo, hi).await.unwrap();
        assert!(take(&pool, 10).await.unwrap().is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn enqueue_names_only_users_who_are_in_the_pool(pool: PgPool) {
        let (me, inside, outside) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        join_pool(&pool, me, true).await;
        join_pool(&pool, inside, true).await;
        enqueue(&pool, me, &[inside, outside]).await.unwrap();
        assert_eq!(take(&pool, 10).await.unwrap(), vec![pair(me, inside)]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn enqueue_from_a_user_outside_the_pool_queues_nothing(pool: PgPool) {
        let (me, inside) = (Uuid::new_v4(), Uuid::new_v4());
        join_pool(&pool, inside, true).await;
        enqueue(&pool, me, &[inside]).await.unwrap();
        assert!(take(&pool, 10).await.unwrap().is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn enqueue_takes_only_active_users(pool: PgPool) {
        let (me, inside, paused) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for (user, active) in [(me, true), (inside, true), (paused, false)] {
            join_pool(&pool, user, active).await;
        }
        enqueue(&pool, paused, &[me, inside]).await.unwrap();
        assert!(take(&pool, 10).await.unwrap().is_empty());
        enqueue(&pool, me, &[inside, paused]).await.unwrap();
        assert_eq!(take(&pool, 10).await.unwrap(), vec![pair(me, inside)]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn store_writes_nothing_when_a_side_is_paused_or_gone(pool: PgPool) {
        let open = applied(&pool, &["love"]).await;
        let t = at(0);
        for gone in [false, true] {
            // Once for each side of the stored pair.
            for lo_leaves in [true, false] {
                let (lo, hi) = pair(Uuid::new_v4(), Uuid::new_v4());
                join_pool(&pool, lo, true).await;
                join_pool(&pool, hi, true).await;
                enqueue(&pool, lo, &[hi]).await.unwrap();
                let leaver = if lo_leaves { lo } else { hi };
                if gone {
                    sqlx::query("DELETE FROM pothos.match_profiles WHERE user_id = $1")
                        .bind(leaver)
                        .execute(&pool)
                        .await
                        .unwrap();
                } else {
                    join_pool(&pool, leaver, false).await;
                }

                let stored = store(&pool, lo, hi, t, t, Grade::Strong, "r", "m", &open)
                    .await
                    .unwrap();

                let case = format!("gone {gone}, lo {lo_leaves}");
                assert_eq!(stored, StoreOutcome::NotInPool, "{case}");
                assert_eq!(testkit::verdicts_naming(&pool, leaver).await, 0, "{case}");
                assert!(take(&pool, 10).await.unwrap().is_empty(), "{case}");
            }
        }
    }

    /// Queue a pair of pool members and store a verdict made under `open`.
    /// Returns what `store` answered, how many verdicts name the pair, and
    /// whether it is still queued.
    async fn store_queued_pair(pool: &PgPool, open: &[String]) -> (StoreOutcome, i64, bool) {
        let (lo, hi) = pair(Uuid::new_v4(), Uuid::new_v4());
        join_pool(pool, lo, true).await;
        join_pool(pool, hi, true).await;
        enqueue(pool, lo, &[hi]).await.unwrap();
        let t = at(0);
        let stored = store(pool, lo, hi, t, t, Grade::Strong, "r", "m", open)
            .await
            .unwrap();
        let queued = take(pool, 10).await.unwrap().contains(&(lo, hi));
        (stored, testkit::verdicts_naming(pool, lo).await, queued)
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn store_writes_nothing_under_a_set_that_is_not_the_applied_one(pool: PgPool) {
        let open = applied(&pool, &["love"]).await;
        let other = set(&["love", "kink"]);
        assert_eq!(
            store_queued_pair(&pool, &other).await,
            (StoreOutcome::OtherSet(Some(open.clone())), 0, true)
        );
        assert_eq!(
            store_queued_pair(&pool, &open).await,
            (StoreOutcome::Stored, 1, false)
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn store_writes_nothing_before_any_set_is_applied(pool: PgPool) {
        for open in [set(&["love"]), set(&[])] {
            assert_eq!(
                store_queued_pair(&pool, &open).await,
                (StoreOutcome::OtherSet(None), 0, true)
            );
        }
    }

    /// Wait until `n` backends of this database wait for a lock, or `task` has
    /// ended without waiting. Panics when neither happens within a few seconds.
    async fn until_blocked<T>(pool: &PgPool, n: i64, task: &tokio::task::JoinHandle<T>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !task.is_finished() {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting >= n {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{waiting} backends wait for a lock, not {n}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// `store` for (lo, hi) under `open`, on its own task.
    fn spawn_store(
        pool: &PgPool,
        lo: Uuid,
        hi: Uuid,
        open: Vec<String>,
    ) -> tokio::task::JoinHandle<StoreOutcome> {
        let pool = pool.clone();
        tokio::spawn(async move {
            let t = at(0);
            store(&pool, lo, hi, t, t, Grade::Strong, "r", "m", &open)
                .await
                .unwrap()
        })
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_store_waits_for_a_start_that_is_changing_the_set(pool: PgPool) {
        let open = applied(&pool, &["love"]).await;
        let (lo, hi) = pair(Uuid::new_v4(), Uuid::new_v4());
        join_pool(&pool, lo, true).await;
        join_pool(&pool, hi, true).await;

        let mut start = pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM pothos.applied_settings WHERE id = 1 FOR UPDATE")
            .execute(&mut *start)
            .await
            .unwrap();
        sqlx::query("UPDATE pothos.applied_settings SET open_categories = $1 WHERE id = 1")
            .bind(set(&["love", "kink"]))
            .execute(&mut *start)
            .await
            .unwrap();
        let storing = spawn_store(&pool, lo, hi, open);
        until_blocked(&pool, 1, &storing).await;
        start.commit().await.unwrap();

        assert_eq!(
            storing.await.unwrap(),
            StoreOutcome::OtherSet(Some(set(&["love", "kink"])))
        );
        assert_eq!(testkit::verdicts_naming(&pool, lo).await, 0);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_start_that_changes_the_set_waits_for_a_store_and_deletes_its_verdict(pool: PgPool) {
        let open = applied(&pool, &["love"]).await;
        let (lo, hi) = pair(Uuid::new_v4(), Uuid::new_v4());
        join_pool(&pool, lo, true).await;
        join_pool(&pool, hi, true).await;

        // Holds the store between its check of the set and its write.
        let mut profile = pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM pothos.match_profiles WHERE user_id = $1 FOR UPDATE")
            .bind(lo)
            .execute(&mut *profile)
            .await
            .unwrap();
        let storing = spawn_store(&pool, lo, hi, open);
        until_blocked(&pool, 1, &storing).await;
        let starting = tokio::spawn({
            let pool = pool.clone();
            async move { applied(&pool, &["love", "kink"]).await }
        });
        until_blocked(&pool, 2, &starting).await;
        profile.commit().await.unwrap();

        // The set it read under still stood.
        assert_eq!(storing.await.unwrap(), StoreOutcome::Stored);
        starting.await.unwrap();
        assert_eq!(testkit::verdicts_naming(&pool, lo).await, 0);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn versions_exist_only_with_a_usable_view(pool: PgPool) {
        let (usable, low_only, memories_only, closed_only, not_asked) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for (user, category, level) in [
            (usable, "love", "mid"),
            (low_only, "love", "low"),
            (closed_only, "kink", "high"),
            (not_asked, "love", "high"),
        ] {
            testkit::view(&pool, user, category, "s", Some(level)).await;
        }
        for user in [low_only, memories_only, closed_only] {
            testkit::memory(&pool, user, Some("romance"), "c").await;
        }

        let mut open = Weights::default().open_categories();
        open.retain(|c| c != "kink");
        let asked = [usable, low_only, memories_only, closed_only];
        let got = versions(&pool, &asked, &open).await.unwrap();
        assert_eq!(got.keys().collect::<Vec<_>>(), vec![&usable]);
        assert!(versions(&pool, &asked, &[]).await.unwrap().is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_version_moves_with_usable_material_only(pool: PgPool) {
        let user = Uuid::new_v4();
        let mut open = Weights::default().open_categories();
        open.retain(|c| c != "kink");
        let version = || async { versions(&pool, &[user], &open).await.unwrap()[&user] };
        let row = |id: Uuid, statement: &str, level: &str| ViewRow {
            id,
            user_id: user,
            category: "love".into(),
            statement: statement.into(),
            level: Some(level.into()),
            updated_at: at(0),
        };

        testkit::view(&pool, user, "love", "Believes in marriage.", Some("mid")).await;
        let v0 = version().await;

        let rising = Uuid::new_v4();
        views::apply_page(&pool, &[row(rising, "Wants children.", "low")])
            .await
            .unwrap();
        assert_eq!(version().await, v0, "a low view");
        testkit::memory(&pool, user, Some("career"), "c").await;
        assert_eq!(version().await, v0, "an unused memory");
        testkit::view(&pool, user, "kink", "s", Some("high")).await;
        assert_eq!(version().await, v0, "a view in a closed category");

        testkit::memory(&pool, user, Some("romance"), "c").await;
        let v1 = version().await;
        assert!(v1 > v0, "a usable memory");

        views::apply_page(&pool, &[row(rising, "Wants children.", "mid")])
            .await
            .unwrap();
        let v2 = version().await;
        assert!(v2 > v1, "a view raised to mid");

        views::apply_page(&pool, &[row(rising, "Wants two children.", "mid")])
            .await
            .unwrap();
        assert!(version().await > v2, "a usable view restated");
    }
}
