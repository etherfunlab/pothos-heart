//! Autobio entries and the material they are written from. An entry is one
//! statement under a fixed section; revising it retires the row and adds one
//! that points back, so retired rows are the revision history.
//!
//! The material is the fact mirror and the memory mirror. `recorded_at` on
//! both is this service's clock (a fact's moves again when the engine row
//! changes). A run reads one window of it: the rows recorded after
//! `autobio_state.material_until` (the bound of the last window taken in
//! whole) and up to the window's own bound. A backlog too large for one call
//! keeps its window open, with a cursor into the sort order, and is taken in
//! batches until the window is done; only then does `material_until` move to
//! the window's bound. The sweeper is the only writer of both tables and runs
//! its steps in sequence, so every row recorded before the autobio step reads
//! the clock is already committed. Phrase-ledger rows are matching material,
//! not autobio material; `o:` refs survive only as the history of old entries.
//!
//! `autobio_state.failures` counts the failures in a row that the user's own
//! input can explain (an unreadable reply, a refused request, a reply that
//! did not arrive whole). Each one doubles the wait before the next try, up
//! to `2^MAX_BACKOFF_DOUBLINGS` times the interval, and a reply that is read
//! resets it. A user is never stopped for good.
//!
//! `autobio_state.window_live` is true only after a run whose reply was read
//! and that left more of its window to take in; that user's next batch does
//! not wait for the interval. Every failure clears it, counted or not, so an
//! open window whose last try failed waits like any other user.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::postgres::types::PgInterval;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// Fixed sections, in the order the owner sees them.
pub const SECTIONS: [&str; 7] = [
    "basics",
    "life",
    "personality",
    "love",
    "intimacy",
    "outlook",
    "roleplay",
];

pub const STATUSES: [&str; 3] = ["current", "past", "planned"];

/// A piece of material, as an entry cites it and the model sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceRef {
    /// A phrase-ledger row: history on pre-v0.4 entries, never new material.
    Observed(i64),
    Memory(Uuid),
    Fact(Uuid),
}

impl SourceRef {
    pub fn tag(&self) -> String {
        match self {
            Self::Observed(id) => format!("o:{id}"),
            Self::Memory(id) => format!("m:{id}"),
            Self::Fact(id) => format!("f:{id}"),
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let (kind, id) = s.split_once(':')?;
        match kind {
            "o" => id.parse().ok().map(Self::Observed),
            "m" => id.parse().ok().map(Self::Memory),
            "f" => id.parse().ok().map(Self::Fact),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Material {
    pub source: SourceRef,
    /// `fact/<category>` or `memory/<category>`.
    pub kind: String,
    pub text: String,
    /// A memory's extraction hints verbatim; a fact's labels, counters,
    /// `last_seen_at` and `seen_again`, built here.
    pub metadata: Option<serde_json::Value>,
    /// When the engine first said it: `first_seen_at` / `engine_created_at`.
    pub at: DateTime<Utc>,
    /// What material is ordered by: a fact's `last_seen_at`, a memory's
    /// `engine_created_at`. An old fact said again reads as recent.
    pub said: DateTime<Utc>,
}

impl Material {
    pub fn cursor(&self) -> Cursor {
        Cursor {
            at: self.said,
            tag: self.source.tag(),
        }
    }
}

/// A position in the order material is read in: when it was last said, then
/// its ref. Field order is the sort order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cursor {
    /// The material's `said` time (when it was last said), not `Material::at`.
    pub at: DateTime<Utc>,
    pub tag: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: i64,
    pub section: String,
    pub status: String,
    pub statement: String,
    /// The latest of its sources' times; `None` once every source is gone.
    pub as_of: Option<DateTime<Utc>>,
    pub sources: Vec<SourceRef>,
}

/// A failure doubles the wait at most this many times: 2^6 = 64x the interval.
pub const MAX_BACKOFF_DOUBLINGS: i32 = 6;

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct Due {
    pub user_id: Uuid,
    pub material_until: Option<DateTime<Utc>>,
    pub window_until: Option<DateTime<Utc>>,
    pub window_at: Option<DateTime<Utc>>,
    pub window_ref: Option<String>,
}

impl Due {
    /// How far the open window has been walked; `None` when there is no open
    /// window.
    pub fn cursor(&self) -> Option<Cursor> {
        Some(Cursor {
            at: self.window_at?,
            tag: self.window_ref.clone()?,
        })
    }
}

/// The database clock: every watermark compares with `recorded_at`, which
/// the database stamps.
pub async fn db_now(pool: &PgPool) -> sqlx::Result<DateTime<Utc>> {
    sqlx::query_scalar("SELECT now()").fetch_one(pool).await
}

/// Users whose autobio is due: they have a `match_profiles` row (any
/// `active`), material recorded after their watermark, and have waited long
/// enough since their last run. The wait is `min_interval` doubled once per
/// failure counted in a row (see `record_failure`), at most
/// `MAX_BACKOFF_DOUBLINGS` times. A user who has never run does not wait, and
/// neither does one whose window is live (see `Progress`): the last batch was
/// read and the next follows at the next tick. A window whose last try failed
/// is not live, so it waits like any other. Oldest pending material first.
pub async fn due_users(
    pool: &PgPool,
    now: DateTime<Utc>,
    min_interval: chrono::Duration,
    limit: i64,
) -> sqlx::Result<Vec<Due>> {
    sqlx::query_as(
        "WITH material AS ( \
            SELECT user_id, recorded_at FROM pothos.fact_mirror \
            UNION ALL \
            SELECT user_id, recorded_at FROM pothos.memory_mirror \
         ) \
         SELECT m.user_id, s.material_until, s.window_until, s.window_at, s.window_ref \
         FROM material m \
         JOIN pothos.match_profiles p USING (user_id) \
         LEFT JOIN pothos.autobio_state s USING (user_id) \
         WHERE (s.material_until IS NULL OR m.recorded_at > s.material_until) \
           AND (s.ran_at IS NULL \
                OR s.window_live \
                OR s.ran_at <= $1 - $2 * (1 << LEAST(s.failures, $3))) \
         GROUP BY m.user_id, s.material_until, s.window_until, s.window_at, s.window_ref \
         ORDER BY min(m.recorded_at), m.user_id \
         LIMIT $4",
    )
    .bind(now)
    .bind(PgInterval::try_from(min_interval).map_err(sqlx::Error::Encode)?)
    .bind(MAX_BACKOFF_DOUBLINGS)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// One user's material recorded after `after` (all of it when `None`) and up
/// to `until`, oldest last said first: facts order by `last_seen_at`,
/// memories by `engine_created_at`, so an old fact said again reads as
/// recent; equal times order by ref.
pub async fn material(
    pool: &PgPool,
    user_id: Uuid,
    after: Option<DateTime<Utc>>,
    until: DateTime<Utc>,
) -> sqlx::Result<Vec<Material>> {
    #[derive(sqlx::FromRow)]
    struct FactMaterial {
        id: Uuid,
        content: String,
        category: String,
        domain: String,
        evidence_type: String,
        temporality: String,
        persistence: String,
        confidence: String,
        occurrences: i32,
        session_count: i32,
        recurrence: String,
        first_seen_at: DateTime<Utc>,
        last_seen_at: DateTime<Utc>,
    }
    let facts: Vec<FactMaterial> = sqlx::query_as(
        "SELECT id, content, category, domain, evidence_type, temporality, persistence, \
                confidence, occurrences, session_count, recurrence, first_seen_at, last_seen_at \
         FROM pothos.fact_mirror \
         WHERE user_id = $1 AND ($2::timestamptz IS NULL OR recorded_at > $2) \
           AND recorded_at <= $3",
    )
    .bind(user_id)
    .bind(after)
    .bind(until)
    .fetch_all(pool)
    .await?;
    type MemoryRow = (
        Uuid,
        String,
        String,
        Option<serde_json::Value>,
        DateTime<Utc>,
    );
    let memories: Vec<MemoryRow> = sqlx::query_as(
        "SELECT id, category, content, metadata, engine_created_at FROM pothos.memory_mirror \
             WHERE user_id = $1 AND ($2::timestamptz IS NULL OR recorded_at > $2) \
               AND recorded_at <= $3",
    )
    .bind(user_id)
    .bind(after)
    .bind(until)
    .fetch_all(pool)
    .await?;
    let mut out: Vec<Material> = facts
        .into_iter()
        .map(|f| {
            // A fact first said before the watermark is back because it was
            // said again: it confirms, it is not news.
            let seen_again = after.is_some_and(|a| f.first_seen_at <= a);
            let metadata = serde_json::json!({
                "domain": f.domain,
                "evidence_type": f.evidence_type,
                "temporality": f.temporality,
                "persistence": f.persistence,
                "confidence": f.confidence,
                "recurrence": f.recurrence,
                "occurrences": f.occurrences,
                "session_count": f.session_count,
                "last_seen_at": f.last_seen_at
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "seen_again": seen_again,
            });
            Material {
                source: SourceRef::Fact(f.id),
                kind: format!("fact/{}", f.category),
                text: f.content,
                metadata: Some(metadata),
                at: f.first_seen_at,
                said: f.last_seen_at,
            }
        })
        .chain(
            memories
                .into_iter()
                .map(|(id, category, text, metadata, at)| Material {
                    source: SourceRef::Memory(id),
                    kind: format!("memory/{category}"),
                    text,
                    metadata,
                    at,
                    said: at,
                }),
        )
        .collect();
    out.sort_by_cached_key(Material::cursor);
    Ok(out)
}

/// One batch of a window, from material sorted as `material` returns it:
/// pieces at or before `after` are dropped, the first `limit` of the rest are
/// kept, and the flag says whether more remain past them.
pub fn next_batch(
    material: Vec<Material>,
    after: Option<&Cursor>,
    limit: usize,
) -> (Vec<Material>, bool) {
    let mut rest: Vec<Material> = material
        .into_iter()
        .filter(|m| after.is_none_or(|a| m.cursor() > *a))
        .collect();
    let more = rest.len() > limit;
    rest.truncate(limit);
    (rest, more)
}

/// A user's current entries with their sources, oldest first.
pub async fn current_entries(pool: &PgPool, user_id: Uuid) -> sqlx::Result<Vec<Entry>> {
    let rows: Vec<(i64, String, String, String)> = sqlx::query_as(
        "SELECT id, section, status, statement FROM pothos.autobio_entries \
         WHERE user_id = $1 AND retired_at IS NULL ORDER BY id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let observed: Vec<(i64, i64, DateTime<Utc>)> = sqlx::query_as(
        "SELECT s.entry_id, s.observed_id, o.first_seen_at \
         FROM pothos.autobio_observed_sources s \
         JOIN pothos.autobio_entries e ON e.id = s.entry_id \
         JOIN pothos.observed_phrases o ON o.id = s.observed_id \
         WHERE e.user_id = $1 AND e.retired_at IS NULL ORDER BY s.observed_id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let memories: Vec<(i64, Uuid, DateTime<Utc>)> = sqlx::query_as(
        "SELECT s.entry_id, s.memory_id, m.engine_created_at \
         FROM pothos.autobio_memory_sources s \
         JOIN pothos.autobio_entries e ON e.id = s.entry_id \
         JOIN pothos.memory_mirror m ON m.id = s.memory_id \
         WHERE e.user_id = $1 AND e.retired_at IS NULL ORDER BY s.memory_id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let facts: Vec<(i64, Uuid, DateTime<Utc>)> = sqlx::query_as(
        "SELECT s.entry_id, s.fact_id, f.first_seen_at \
         FROM pothos.autobio_fact_sources s \
         JOIN pothos.autobio_entries e ON e.id = s.entry_id \
         JOIN pothos.fact_mirror f ON f.id = s.fact_id \
         WHERE e.user_id = $1 AND e.retired_at IS NULL ORDER BY s.fact_id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let mut sources: HashMap<i64, Vec<(SourceRef, DateTime<Utc>)>> = HashMap::new();
    for (entry, id, at) in observed {
        sources
            .entry(entry)
            .or_default()
            .push((SourceRef::Observed(id), at));
    }
    for (entry, id, at) in memories {
        sources
            .entry(entry)
            .or_default()
            .push((SourceRef::Memory(id), at));
    }
    for (entry, id, at) in facts {
        sources
            .entry(entry)
            .or_default()
            .push((SourceRef::Fact(id), at));
    }
    Ok(rows
        .into_iter()
        .map(|(id, section, status, statement)| {
            let cited = sources.remove(&id).unwrap_or_default();
            Entry {
                id,
                section,
                status,
                statement,
                as_of: cited.iter().map(|(_, at)| *at).max(),
                sources: cited.into_iter().map(|(s, _)| s).collect(),
            }
        })
        .collect())
}

/// The labels the owner sees on a fact source.
#[derive(Debug, Clone, PartialEq)]
pub struct FactDetail {
    pub last_said_at: DateTime<Utc>,
    pub occurrences: i32,
    pub domain: String,
    pub roleplay: bool,
}

/// One cited source as the owner sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceDetail {
    pub source: SourceRef,
    pub content: String,
    /// When the engine first said it.
    pub said_at: DateTime<Utc>,
    /// Facts only.
    pub fact: Option<FactDetail>,
}

/// Sources behind each of a user's current entries, keyed by entry id,
/// newest `said_at` first (ties by `SourceRef::tag`). Rows gone from the
/// mirrors are gone from here.
pub async fn current_sources(
    pool: &PgPool,
    user_id: Uuid,
) -> sqlx::Result<HashMap<i64, Vec<SourceDetail>>> {
    let observed: Vec<(i64, i64, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT s.entry_id, s.observed_id, o.phrase, o.first_seen_at \
         FROM pothos.autobio_observed_sources s \
         JOIN pothos.autobio_entries e ON e.id = s.entry_id \
         JOIN pothos.observed_phrases o ON o.id = s.observed_id \
         WHERE e.user_id = $1 AND e.retired_at IS NULL",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let memories: Vec<(i64, Uuid, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT s.entry_id, s.memory_id, m.content, m.engine_created_at \
         FROM pothos.autobio_memory_sources s \
         JOIN pothos.autobio_entries e ON e.id = s.entry_id \
         JOIN pothos.memory_mirror m ON m.id = s.memory_id \
         WHERE e.user_id = $1 AND e.retired_at IS NULL",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    #[derive(sqlx::FromRow)]
    struct FactRow {
        entry_id: i64,
        fact_id: Uuid,
        content: String,
        first_seen_at: DateTime<Utc>,
        last_seen_at: DateTime<Utc>,
        occurrences: i32,
        domain: String,
        roleplay: bool,
    }
    let facts: Vec<FactRow> = sqlx::query_as(
        "SELECT s.entry_id, s.fact_id, f.content, f.first_seen_at, f.last_seen_at, \
                f.occurrences, f.domain, f.evidence_type = 'roleplay_expression' AS roleplay \
         FROM pothos.autobio_fact_sources s \
         JOIN pothos.autobio_entries e ON e.id = s.entry_id \
         JOIN pothos.fact_mirror f ON f.id = s.fact_id \
         WHERE e.user_id = $1 AND e.retired_at IS NULL",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    let mut out: HashMap<i64, Vec<SourceDetail>> = HashMap::new();
    for (entry, id, content, said_at) in observed {
        out.entry(entry).or_default().push(SourceDetail {
            source: SourceRef::Observed(id),
            content,
            said_at,
            fact: None,
        });
    }
    for (entry, id, content, said_at) in memories {
        out.entry(entry).or_default().push(SourceDetail {
            source: SourceRef::Memory(id),
            content,
            said_at,
            fact: None,
        });
    }
    for f in facts {
        out.entry(f.entry_id).or_default().push(SourceDetail {
            source: SourceRef::Fact(f.fact_id),
            content: f.content,
            said_at: f.first_seen_at,
            fact: Some(FactDetail {
                last_said_at: f.last_seen_at,
                occurrences: f.occurrences,
                domain: f.domain,
                roleplay: f.roleplay,
            }),
        });
    }
    for list in out.values_mut() {
        list.sort_by(|a, b| {
            b.said_at
                .cmp(&a.said_at)
                .then_with(|| a.source.tag().cmp(&b.source.tag()))
        });
    }
    Ok(out)
}

/// Statements the owner deleted, oldest first.
pub async fn vetoed_statements(pool: &PgPool, user_id: Uuid) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT statement FROM pothos.autobio_entries \
         WHERE user_id = $1 AND retired_reason = 'vetoed' ORDER BY id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
}

/// The owner deletes one of their current entries. `false` if it is not
/// theirs or no longer current.
pub async fn veto(pool: &PgPool, user_id: Uuid, entry: i64) -> sqlx::Result<bool> {
    let n = sqlx::query(
        "UPDATE pothos.autobio_entries SET retired_at = now(), retired_reason = 'vetoed' \
         WHERE id = $1 AND user_id = $2 AND retired_at IS NULL",
    )
    .bind(entry)
    .bind(user_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n > 0)
}

/// The autobio version of each listed user who has at least one current entry.
pub async fn versions(pool: &PgPool, users: &[Uuid]) -> sqlx::Result<HashMap<Uuid, DateTime<Utc>>> {
    let rows: Vec<(Uuid, DateTime<Utc>)> = sqlx::query_as(
        "SELECT user_id, version FROM pothos.autobio_versions \
         WHERE user_id = ANY($1) AND has_current",
    )
    .bind(users)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// One validated change from a model reply.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    Add {
        section: String,
        status: String,
        statement: String,
        sources: Vec<SourceRef>,
    },
    /// Keeps the entry's section and sources; `sources` are added to them.
    Revise {
        entry: i64,
        status: String,
        statement: String,
        sources: Vec<SourceRef>,
    },
    Retire {
        entry: i64,
    },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    pub added: usize,
    pub revised: usize,
    pub retired: usize,
}

/// Where a window stands once a batch has been applied.
#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    /// The window is taken in whole: the watermark moves to its bound.
    Done { until: DateTime<Utc> },
    /// Material remains past `after`: the window stays open at its bound and
    /// is live, so the next batch does not wait for the interval.
    More { until: DateTime<Utc>, after: Cursor },
}

/// Whether the user is still in the pool. Takes a share lock on the profile
/// row, so a concurrent leave waits until the caller's transaction ends.
async fn in_pool(conn: &mut PgConnection, user_id: Uuid) -> sqlx::Result<bool> {
    let row = sqlx::query("SELECT 1 FROM pothos.match_profiles WHERE user_id = $1 FOR SHARE")
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.is_some())
}

/// Whether the user is in the pool at this moment; no lock outlives the call.
pub async fn in_pool_now(pool: &PgPool, user_id: Uuid) -> sqlx::Result<bool> {
    in_pool(&mut *pool.acquire().await?, user_id).await
}

/// Whether every fact and memory source is still mirrored. An erasure
/// tombstone can remove them while the model is answering; an op citing a
/// vanished source is skipped, never a failed transaction.
async fn sources_exist(conn: &mut PgConnection, sources: &[SourceRef]) -> sqlx::Result<bool> {
    let ids =
        |f: fn(&SourceRef) -> Option<Uuid>| -> Vec<Uuid> { sources.iter().filter_map(f).collect() };
    for (table, column, wanted) in [
        (
            "fact_mirror",
            "id",
            ids(|s| match s {
                SourceRef::Fact(id) => Some(*id),
                _ => None,
            }),
        ),
        (
            "memory_mirror",
            "id",
            ids(|s| match s {
                SourceRef::Memory(id) => Some(*id),
                _ => None,
            }),
        ),
    ] {
        if wanted.is_empty() {
            continue;
        }
        let n: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM pothos.{table} WHERE {column} = ANY($1)"
        ))
        .bind(&wanted)
        .fetch_one(&mut *conn)
        .await?;
        if n as usize != wanted.len() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Apply one reply's operations, record the window's progress and reset the
/// failure count, in one transaction. A finished window moves the watermark
/// and is cleared; an open one is kept at its cursor and made live, and the
/// watermark stays.
/// An operation on an entry that is no longer current (the owner deleted it
/// while the model was answering) is dropped. A user who is no longer in
/// `match_profiles` (they left while the model was answering) gets nothing
/// written, not even the watermark; the row lock serialises it with a
/// concurrent leave.
pub async fn apply(
    pool: &PgPool,
    user_id: Uuid,
    ops: &[Op],
    progress: &Progress,
    model: &str,
) -> sqlx::Result<Applied> {
    let mut tx = pool.begin().await?;
    if !in_pool(&mut tx, user_id).await? {
        return Ok(Applied::default());
    }
    let mut done = Applied::default();
    for op in ops {
        match op {
            Op::Add {
                section,
                status,
                statement,
                sources,
            } => {
                if !sources_exist(&mut tx, sources).await? {
                    continue;
                }
                let id = insert_entry(&mut tx, user_id, section, status, statement, None).await?;
                link(&mut tx, id, sources).await?;
                done.added += 1;
            }
            Op::Revise {
                entry,
                status,
                statement,
                sources,
            } => {
                if !sources_exist(&mut tx, sources).await? {
                    continue;
                }
                let Some(section) = retire(&mut tx, user_id, *entry, "revised").await? else {
                    continue;
                };
                let id = insert_entry(&mut tx, user_id, &section, status, statement, Some(*entry))
                    .await?;
                carry_sources(&mut tx, *entry, id).await?;
                link(&mut tx, id, sources).await?;
                done.revised += 1;
            }
            Op::Retire { entry } => {
                if retire(&mut tx, user_id, *entry, "retracted")
                    .await?
                    .is_some()
                {
                    done.retired += 1;
                }
            }
        }
    }
    record(&mut tx, user_id, progress, model).await?;
    tx.commit().await?;
    Ok(done)
}

/// A run that wrote nothing: the time is stamped and the model recorded, and
/// the window stops being live, so the next try waits an interval at least.
/// The watermark and the window's bound and cursor stay: an open window is
/// retried from the same place (a first batch that fails has no window yet,
/// and its retry fixes a new bound). `counted` adds one to the user's failure
/// count, which lengthens the wait before that try: pass it for a failure the
/// user's own input can explain (an unreadable reply, a refused request, a
/// reply that did not arrive whole), not for an endpoint that is down or
/// refusing every request. Returns the count after the write; `0`, writing
/// nothing, for a user who is no longer in `match_profiles`.
pub async fn record_failure(
    pool: &PgPool,
    user_id: Uuid,
    model: &str,
    counted: bool,
) -> sqlx::Result<i32> {
    let mut tx = pool.begin().await?;
    if !in_pool(&mut tx, user_id).await? {
        return Ok(0);
    }
    let failures = sqlx::query_scalar(
        "INSERT INTO pothos.autobio_state (user_id, ran_at, model, failures) \
         VALUES ($1, now(), $2, $3) \
         ON CONFLICT (user_id) DO UPDATE SET \
            ran_at = now(), model = EXCLUDED.model, window_live = false, \
            failures = pothos.autobio_state.failures + EXCLUDED.failures \
         RETURNING failures",
    )
    .bind(user_id)
    .bind(model)
    .bind(i32::from(counted))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(failures)
}

/// A run whose reply was read: the window's progress is stored (live while
/// more of the window remains), the time is stamped, and the failure count
/// starts over.
async fn record(
    conn: &mut PgConnection,
    user_id: Uuid,
    progress: &Progress,
    model: &str,
) -> sqlx::Result<()> {
    match progress {
        Progress::Done { until } => {
            sqlx::query(
                "INSERT INTO pothos.autobio_state (user_id, material_until, ran_at, model) \
                 VALUES ($1, $2, now(), $3) \
                 ON CONFLICT (user_id) DO UPDATE SET \
                    material_until = EXCLUDED.material_until, \
                    window_until = NULL, window_at = NULL, window_ref = NULL, \
                    window_live = false, \
                    ran_at = now(), model = EXCLUDED.model, failures = 0",
            )
            .bind(user_id)
            .bind(until)
            .bind(model)
            .execute(&mut *conn)
            .await?;
        }
        Progress::More { until, after } => {
            sqlx::query(
                "INSERT INTO pothos.autobio_state \
                    (user_id, ran_at, model, window_until, window_at, window_ref, window_live) \
                 VALUES ($1, now(), $2, $3, $4, $5, true) \
                 ON CONFLICT (user_id) DO UPDATE SET \
                    window_until = EXCLUDED.window_until, \
                    window_at = EXCLUDED.window_at, window_ref = EXCLUDED.window_ref, \
                    window_live = true, \
                    ran_at = now(), model = EXCLUDED.model, failures = 0",
            )
            .bind(user_id)
            .bind(model)
            .bind(until)
            .bind(after.at)
            .bind(&after.tag)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}

/// Close an open window that has no material left: the watermark moves to
/// `until` (never backwards, so a window left behind by a version that moved
/// the watermark past it is dropped), the window is cleared and stops being
/// live, and nothing else is touched. A user with no state row gets none.
pub async fn close_window(pool: &PgPool, user_id: Uuid, until: DateTime<Utc>) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE pothos.autobio_state SET \
            material_until = GREATEST(material_until, $2), \
            window_until = NULL, window_at = NULL, window_ref = NULL, window_live = false \
         WHERE user_id = $1",
    )
    .bind(user_id)
    .bind(until)
    .execute(pool)
    .await?;
    Ok(())
}

/// Retire a current entry of this user; its section, or `None` if it was
/// not current.
async fn retire(
    conn: &mut PgConnection,
    user_id: Uuid,
    entry: i64,
    reason: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "UPDATE pothos.autobio_entries SET retired_at = now(), retired_reason = $3 \
         WHERE id = $1 AND user_id = $2 AND retired_at IS NULL RETURNING section",
    )
    .bind(entry)
    .bind(user_id)
    .bind(reason)
    .fetch_optional(&mut *conn)
    .await
}

async fn insert_entry(
    conn: &mut PgConnection,
    user_id: Uuid,
    section: &str,
    status: &str,
    statement: &str,
    supersedes: Option<i64>,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "INSERT INTO pothos.autobio_entries (user_id, section, status, statement, supersedes) \
         VALUES ($1, $2, $3, $4, $5) RETURNING id",
    )
    .bind(user_id)
    .bind(section)
    .bind(status)
    .bind(statement)
    .bind(supersedes)
    .fetch_one(&mut *conn)
    .await
}

async fn carry_sources(conn: &mut PgConnection, from: i64, to: i64) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO pothos.autobio_observed_sources (entry_id, observed_id) \
         SELECT $2, observed_id FROM pothos.autobio_observed_sources WHERE entry_id = $1",
    )
    .bind(from)
    .bind(to)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO pothos.autobio_memory_sources (entry_id, memory_id) \
         SELECT $2, memory_id FROM pothos.autobio_memory_sources WHERE entry_id = $1",
    )
    .bind(from)
    .bind(to)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO pothos.autobio_fact_sources (entry_id, fact_id) \
         SELECT $2, fact_id FROM pothos.autobio_fact_sources WHERE entry_id = $1",
    )
    .bind(from)
    .bind(to)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn link(conn: &mut PgConnection, entry: i64, sources: &[SourceRef]) -> sqlx::Result<()> {
    for s in sources {
        match s {
            SourceRef::Observed(id) => {
                sqlx::query(
                    "INSERT INTO pothos.autobio_observed_sources (entry_id, observed_id) \
                     VALUES ($1, $2) ON CONFLICT DO NOTHING",
                )
                .bind(entry)
                .bind(id)
                .execute(&mut *conn)
                .await?;
            }
            SourceRef::Memory(id) => {
                sqlx::query(
                    "INSERT INTO pothos.autobio_memory_sources (entry_id, memory_id) \
                     VALUES ($1, $2) ON CONFLICT DO NOTHING",
                )
                .bind(entry)
                .bind(id)
                .execute(&mut *conn)
                .await?;
            }
            SourceRef::Fact(id) => {
                sqlx::query(
                    "INSERT INTO pothos.autobio_fact_sources (entry_id, fact_id) \
                     VALUES ($1, $2) ON CONFLICT DO NOTHING",
                )
                .bind(entry)
                .bind(id)
                .execute(&mut *conn)
                .await?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use chrono::{DateTime, TimeZone, Utc};
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::*;
    use crate::db::mirror::{self, MirrorRow};
    use crate::db::profiles::{self, ProfileWrite};

    pub(crate) fn at(min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 15, 12, min, 0).unwrap()
    }

    pub(crate) async fn join_pool(pool: &PgPool, id: Uuid, active: bool) {
        profiles::upsert(
            pool,
            id,
            &ProfileWrite {
                gender: "f".into(),
                seeking_genders: vec!["m".into()],
                birth_date: None,
                country: None,
                region: None,
                city: None,
                age_min: None,
                age_max: None,
                active,
            },
        )
        .await
        .unwrap();
    }

    pub(crate) async fn export(pool: &PgPool, id: Uuid, t: DateTime<Utc>, interests: &[&str]) {
        mirror::upsert_one(
            pool,
            &MirrorRow {
                user_id: id,
                interests: interests.iter().map(|s| s.to_string()).collect(),
                personality_traits: vec![],
                deal_breakers: vec![],
                engine_updated_at: t,
            },
        )
        .await
        .unwrap();
    }

    /// One ledger fact mirrored as the sweeper would store it.
    pub(crate) async fn fact(
        pool: &PgPool,
        user: Uuid,
        content: &str,
        first: DateTime<Utc>,
        last: DateTime<Utc>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        crate::db::facts::apply_page(
            pool,
            &[crate::engine_client::FactRow {
                id,
                user_id: user,
                content: content.into(),
                category: "preference".into(),
                domain: "hobby".into(),
                evidence_type: "explicit_statement".into(),
                temporality: "current".into(),
                persistence: "ongoing".into(),
                confidence: "medium".into(),
                occurrences: 1,
                session_count: 1,
                recurrence: "once".into(),
                first_seen_at: first,
                last_seen_at: last,
            }],
        )
        .await
        .unwrap();
        id
    }

    /// The same fact seen again: counters up, `last_seen_at` moved.
    pub(crate) async fn fact_seen_again(pool: &PgPool, id: Uuid, user: Uuid, last: DateTime<Utc>) {
        sqlx::query(
            "UPDATE pothos.fact_mirror SET occurrences = occurrences + 1, session_count = 2, \
                recurrence = 'repeated_across_sessions', last_seen_at = $2, recorded_at = now() \
             WHERE id = $1 AND user_id = $3",
        )
        .bind(id)
        .bind(last)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    }

    pub(crate) async fn memory(pool: &PgPool, user: Uuid, content: &str, t: DateTime<Utc>) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO pothos.memory_mirror (id, user_id, content, category, metadata, engine_created_at) \
             VALUES ($1, $2, $3, 'preference', '{\"domain\":\"hobby\"}', $4)",
        )
        .bind(id)
        .bind(user)
        .bind(content)
        .bind(t)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    pub(crate) async fn observed_id(
        pool: &PgPool,
        user: Uuid,
        dimension: &str,
        phrase: &str,
    ) -> i64 {
        sqlx::query_scalar(
            "SELECT id FROM pothos.observed_phrases WHERE user_id = $1 AND dimension = $2 AND phrase = $3",
        )
        .bind(user)
        .bind(dimension)
        .bind(phrase)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// An entry written straight to the table, for fixtures.
    pub(crate) async fn entry(pool: &PgPool, user: Uuid, section: &str, statement: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO pothos.autobio_entries (user_id, section, status, statement) \
             VALUES ($1, $2, 'current', $3) RETURNING id",
        )
        .bind(user)
        .bind(section)
        .bind(statement)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    /// Links a source to an entry, for fixtures.
    pub(crate) async fn cite(pool: &PgPool, entry: i64, source: SourceRef) {
        let q = match source {
            SourceRef::Observed(id) => {
                sqlx::query("INSERT INTO pothos.autobio_observed_sources VALUES ($1, $2)")
                    .bind(entry)
                    .bind(id)
            }
            SourceRef::Memory(id) => {
                sqlx::query("INSERT INTO pothos.autobio_memory_sources VALUES ($1, $2)")
                    .bind(entry)
                    .bind(id)
            }
            SourceRef::Fact(id) => {
                sqlx::query("INSERT INTO pothos.autobio_fact_sources VALUES ($1, $2)")
                    .bind(entry)
                    .bind(id)
            }
        };
        q.execute(pool).await.unwrap();
    }

    #[test]
    fn source_refs_round_trip_and_reject_junk() {
        let m = Uuid::new_v4();
        for r in [
            SourceRef::Observed(12),
            SourceRef::Memory(m),
            SourceRef::Fact(m),
        ] {
            assert_eq!(SourceRef::parse(&r.tag()), Some(r));
        }
        assert_eq!(SourceRef::Observed(12).tag(), "o:12");
        assert_eq!(SourceRef::Fact(m).tag(), format!("f:{m}"));
        for junk in [
            "",
            "o:",
            "o:x",
            "m:not-a-uuid",
            "f:12",
            "x:1",
            "12",
            "o:1:2",
        ] {
            assert_eq!(SourceRef::parse(junk), None, "{junk}");
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn material_renders_a_fact_with_its_labels(pool: PgPool) {
        let a = Uuid::new_v4();
        let f = fact(&pool, a, "plays weekend jazz", at(0), at(3)).await;
        let other = Uuid::new_v4();
        fact(&pool, other, "not mine", at(0), at(0)).await;

        let all = material(&pool, a, None, db_now(&pool).await.unwrap())
            .await
            .unwrap();
        assert_eq!(all.len(), 1);
        let got = &all[0];
        assert_eq!(got.source, SourceRef::Fact(f));
        assert_eq!(got.kind, "fact/preference");
        assert_eq!(got.text, "plays weekend jazz");
        assert_eq!(got.at, at(0), "`at` is when it was first said");
        let meta = got.metadata.as_ref().unwrap();
        assert_eq!(meta["domain"], "hobby");
        assert_eq!(meta["evidence_type"], "explicit_statement");
        assert_eq!(meta["temporality"], "current");
        assert_eq!(meta["persistence"], "ongoing");
        assert_eq!(meta["confidence"], "medium");
        assert_eq!(meta["recurrence"], "once");
        assert_eq!(meta["occurrences"], 1);
        assert_eq!(meta["session_count"], 1);
        assert_eq!(
            meta["last_seen_at"],
            at(3).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        );
        assert_eq!(
            meta["seen_again"], false,
            "no watermark: nothing is a repeat"
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_fact_reseen_after_the_watermark_is_material_again_marked_seen_again(pool: PgPool) {
        let a = Uuid::new_v4();
        let f = fact(&pool, a, "plays weekend jazz", at(0), at(0)).await;
        let watermark = db_now(&pool).await.unwrap();
        assert!(
            material(&pool, a, Some(watermark), db_now(&pool).await.unwrap())
                .await
                .unwrap()
                .is_empty()
        );

        fact_seen_again(&pool, f, a, at(5)).await;
        let later = material(&pool, a, Some(watermark), db_now(&pool).await.unwrap())
            .await
            .unwrap();
        assert_eq!(later.len(), 1);
        assert_eq!(later[0].source, SourceRef::Fact(f));
        let meta = later[0].metadata.as_ref().unwrap();
        assert_eq!(meta["seen_again"], true);
        assert_eq!(meta["recurrence"], "repeated_across_sessions");
        assert_eq!(meta["occurrences"], 2);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn material_is_ordered_by_when_it_was_last_said(pool: PgPool) {
        let a = Uuid::new_v4();
        // An old fact re-seen at t9 sorts after a memory from t7, even though
        // the fact was first said at t0.
        let f = fact(&pool, a, "plays weekend jazz", at(0), at(9)).await;
        let m = memory(&pool, a, "likes hiking", at(7)).await;

        let all = material(&pool, a, None, db_now(&pool).await.unwrap())
            .await
            .unwrap();
        assert_eq!(
            all.iter().map(|x| x.source).collect::<Vec<_>>(),
            vec![SourceRef::Memory(m), SourceRef::Fact(f)]
        );
        assert_eq!(all[1].at, at(0), "`at` still shows the first time");
        assert_eq!(all[0].metadata.as_ref().unwrap()["domain"], "hobby");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn material_breaks_equal_said_times_by_ref(pool: PgPool) {
        let a = Uuid::new_v4();
        fact(&pool, a, "plays weekend jazz", at(0), at(0)).await;
        for text in ["likes hiking", "reads on trains", "cooks on sundays"] {
            memory(&pool, a, text, at(0)).await;
        }

        let all = material(&pool, a, None, db_now(&pool).await.unwrap())
            .await
            .unwrap();
        assert_eq!(all.len(), 4);
        assert!(all.iter().all(|x| x.said == at(0)));
        let tags: Vec<String> = all.iter().map(|x| x.source.tag()).collect();
        let mut sorted = tags.clone();
        sorted.sort();
        assert_eq!(tags, sorted);
        assert!(tags[0].starts_with("f:"));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn due_users_are_pool_members_with_new_material_past_the_interval(pool: PgPool) {
        let (fresh, waiting, outsider, inactive) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for (id, active) in [(fresh, true), (waiting, true), (inactive, false)] {
            join_pool(&pool, id, active).await;
        }
        for id in [fresh, waiting, outsider, inactive] {
            fact(&pool, id, "plays weekend jazz", at(0), at(0)).await;
        }
        // A phrase-ledger row is matching material, not autobio material.
        let ledger_only = Uuid::new_v4();
        join_pool(&pool, ledger_only, true).await;
        export(&pool, ledger_only, at(0), &["steady walks"]).await;
        // `waiting` ran a moment ago and has taken in everything so far.
        let now = db_now(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO pothos.autobio_state (user_id, material_until, ran_at, model) VALUES ($1, $2, $2, 'm')",
        )
        .bind(waiting)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();

        // Oldest pending material first; an active:false row still counts as joined.
        let due = due_users(
            &pool,
            now - chrono::Duration::hours(1),
            chrono::Duration::zero(),
            10,
        )
        .await
        .unwrap();
        let ids: Vec<Uuid> = due.iter().map(|d| d.user_id).collect();
        assert_eq!(ids, vec![fresh, inactive]);
        assert!(
            !ids.contains(&ledger_only),
            "ledger-only material does not make a user due"
        );
        assert!(due.iter().all(|d| d.material_until.is_none()));

        // The interval has passed for `waiting`, but nothing new has arrived: not due.
        let elapsed = db_now(&pool).await.unwrap();
        let idle = due_users(&pool, elapsed, chrono::Duration::zero(), 10)
            .await
            .unwrap();
        assert!(
            !idle.iter().any(|d| d.user_id == waiting),
            "no new material, not due"
        );

        // New material for `waiting`: still not due inside the interval, due after it.
        memory(&pool, waiting, "took up pottery", at(5)).await;
        let later = db_now(&pool).await.unwrap();
        let inside = due_users(
            &pool,
            now - chrono::Duration::hours(1),
            chrono::Duration::zero(),
            10,
        )
        .await
        .unwrap();
        assert!(!inside.iter().any(|d| d.user_id == waiting));
        let past = due_users(&pool, later, chrono::Duration::zero(), 10)
            .await
            .unwrap();
        let w = past.iter().find(|d| d.user_id == waiting).unwrap();
        assert_eq!(w.material_until, Some(now));

        assert_eq!(
            due_users(&pool, later, chrono::Duration::zero(), 1)
                .await
                .unwrap()
                .len(),
            1,
            "limit"
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn current_entries_carry_sources_and_the_latest_source_time(pool: PgPool) {
        let a = Uuid::new_v4();
        export(&pool, a, at(0), &["singapore nights"]).await;
        let o = observed_id(&pool, a, "interests", "singapore nights").await;
        let m = memory(&pool, a, "moved here in 2020", at(7)).await;
        let f = fact(&pool, a, "works near the marina", at(9), at(9)).await;
        let e = entry(&pool, a, "basics", "Lives in Singapore").await;
        sqlx::query("INSERT INTO pothos.autobio_observed_sources VALUES ($1, $2)")
            .bind(e)
            .bind(o)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO pothos.autobio_memory_sources VALUES ($1, $2)")
            .bind(e)
            .bind(m)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO pothos.autobio_fact_sources VALUES ($1, $2)")
            .bind(e)
            .bind(f)
            .execute(&pool)
            .await
            .unwrap();
        let bare = entry(&pool, a, "life", "No sources left").await;
        let gone = entry(&pool, a, "life", "Retired").await;
        sqlx::query(
            "UPDATE pothos.autobio_entries SET retired_at = now(), retired_reason = 'vetoed' WHERE id = $1",
        )
        .bind(gone)
        .execute(&pool)
        .await
        .unwrap();

        let got = current_entries(&pool, a).await.unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, e);
        assert_eq!(
            got[0].as_of,
            Some(at(9)),
            "the fact's first_seen_at is its anchor"
        );
        let mut sources = got[0].sources.clone();
        sources.sort_by_key(SourceRef::tag);
        let mut expected = vec![
            SourceRef::Observed(o),
            SourceRef::Memory(m),
            SourceRef::Fact(f),
        ];
        expected.sort_by_key(SourceRef::tag);
        assert_eq!(sources, expected);
        assert_eq!(
            (got[1].id, got[1].as_of, got[1].sources.len()),
            (bare, None, 0)
        );
        assert_eq!(vetoed_statements(&pool, a).await.unwrap(), vec!["Retired"]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn versions_cover_users_with_a_current_entry_and_move_on_every_change(pool: PgPool) {
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let e = entry(&pool, a, "life", "x").await;
        let only = entry(&pool, b, "life", "y").await;
        sqlx::query(
            "UPDATE pothos.autobio_entries SET retired_at = now(), retired_reason = 'vetoed' WHERE id = $1",
        )
        .bind(only)
        .execute(&pool)
        .await
        .unwrap();

        let v = versions(&pool, &[a, b, c]).await.unwrap();
        assert_eq!(
            v.keys().copied().collect::<Vec<_>>(),
            vec![a],
            "b has no current entry, c none at all"
        );
        let before = v[&a];
        sqlx::query(
            "UPDATE pothos.autobio_entries SET retired_at = clock_timestamp(), retired_reason = 'vetoed' WHERE id = $1",
        )
        .bind(e)
        .execute(&pool)
        .await
        .unwrap();
        entry(&pool, a, "life", "z").await;
        let after = versions(&pool, &[a]).await.unwrap()[&a];
        assert!(after > before);
    }

    async fn state(pool: &PgPool, user: Uuid) -> (Option<DateTime<Utc>>, String) {
        sqlx::query_as("SELECT material_until, model FROM pothos.autobio_state WHERE user_id = $1")
            .bind(user)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// `(material_until, window_until, window_ref, failures)`.
    pub(crate) async fn progress(
        pool: &PgPool,
        user: Uuid,
    ) -> (
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
        Option<String>,
        i32,
    ) {
        sqlx::query_as(
            "SELECT material_until, window_until, window_ref, failures \
             FROM pothos.autobio_state WHERE user_id = $1",
        )
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn apply_adds_revises_and_retires_and_moves_the_watermark(pool: PgPool) {
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        let f = fact(&pool, a, "single for two years", at(0), at(0)).await;
        let m = memory(&pool, a, "seeing someone lately", at(9)).await;
        let until = db_now(&pool).await.unwrap();

        let done = apply(
            &pool,
            a,
            &[Op::Add {
                section: "love".into(),
                status: "current".into(),
                statement: "Has been single for two years".into(),
                sources: vec![SourceRef::Fact(f)],
            }],
            &Progress::Done { until },
            "m1",
        )
        .await
        .unwrap();
        assert_eq!(
            done,
            Applied {
                added: 1,
                ..Default::default()
            }
        );
        assert_eq!(state(&pool, a).await, (Some(until), "m1".to_string()));
        let first = current_entries(&pool, a).await.unwrap().remove(0);

        let doomed = entry(&pool, a, "life", "Misread").await;
        let until2 = db_now(&pool).await.unwrap();
        let done = apply(
            &pool,
            a,
            &[
                Op::Revise {
                    entry: first.id,
                    status: "past".into(),
                    statement: "Was single for two years; now seeing someone".into(),
                    sources: vec![SourceRef::Memory(m)],
                },
                Op::Retire { entry: doomed },
            ],
            &Progress::Done { until: until2 },
            "m2",
        )
        .await
        .unwrap();
        assert_eq!(
            done,
            Applied {
                added: 0,
                revised: 1,
                retired: 1
            }
        );

        let now = current_entries(&pool, a).await.unwrap();
        assert_eq!(now.len(), 1);
        assert_eq!(now[0].section, "love", "a revision keeps the section");
        assert_eq!(now[0].status, "past");
        assert_eq!(
            now[0].sources,
            vec![SourceRef::Memory(m), SourceRef::Fact(f)],
            "old sources carried, new one added"
        );
        let (supersedes, reason): (Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT n.supersedes, o.retired_reason FROM pothos.autobio_entries n \
             JOIN pothos.autobio_entries o ON o.id = n.supersedes WHERE n.id = $1",
        )
        .bind(now[0].id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (supersedes, reason.as_deref()),
            (Some(first.id), Some("revised"))
        );
        let retracted: Option<String> =
            sqlx::query_scalar("SELECT retired_reason FROM pothos.autobio_entries WHERE id = $1")
                .bind(doomed)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(retracted.as_deref(), Some("retracted"));
        assert_eq!(state(&pool, a).await, (Some(until2), "m2".to_string()));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_revise_carries_pre_v04_observed_sources_to_the_new_entry(pool: PgPool) {
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        export(&pool, a, at(0), &["jazz nights"]).await;
        let o = observed_id(&pool, a, "interests", "jazz nights").await;
        let e = entry(&pool, a, "life", "Out for jazz most weekends").await;
        sqlx::query("INSERT INTO pothos.autobio_observed_sources VALUES ($1, $2)")
            .bind(e)
            .bind(o)
            .execute(&pool)
            .await
            .unwrap();
        let m = memory(&pool, a, "prefers quiet bars now", at(5)).await;
        let until = db_now(&pool).await.unwrap();

        apply(
            &pool,
            a,
            &[Op::Revise {
                entry: e,
                status: "past".into(),
                statement: "Used to go out for jazz".into(),
                sources: vec![SourceRef::Memory(m)],
            }],
            &Progress::Done { until },
            "m",
        )
        .await
        .unwrap();

        let got = current_entries(&pool, a).await.unwrap();
        assert_eq!(got.len(), 1);
        let mut sources = got[0].sources.clone();
        sources.sort_by_key(SourceRef::tag);
        let mut expected = vec![SourceRef::Memory(m), SourceRef::Observed(o)];
        expected.sort_by_key(SourceRef::tag);
        assert_eq!(sources, expected, "the o: history rides the revision");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_revise_of_an_entry_vetoed_mid_call_adds_nothing(pool: PgPool) {
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        let e = entry(&pool, a, "intimacy", "Something the owner removed").await;
        // The owner deletes it while the model is still answering.
        sqlx::query(
            "UPDATE pothos.autobio_entries SET retired_at = now(), retired_reason = 'vetoed' WHERE id = $1",
        )
        .bind(e)
        .execute(&pool)
        .await
        .unwrap();
        let until = db_now(&pool).await.unwrap();
        let done = apply(
            &pool,
            a,
            &[
                Op::Revise {
                    entry: e,
                    status: "current".into(),
                    statement: "The same thing, reworded".into(),
                    sources: vec![],
                },
                Op::Retire { entry: e },
            ],
            &Progress::Done { until },
            "m",
        )
        .await
        .unwrap();
        assert_eq!(done, Applied::default());
        assert!(current_entries(&pool, a).await.unwrap().is_empty());
        let reason: Option<String> =
            sqlx::query_scalar("SELECT retired_reason FROM pothos.autobio_entries WHERE id = $1")
                .bind(e)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reason.as_deref(), Some("vetoed"), "the veto stands");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_failed_run_stamps_the_time_and_keeps_the_watermark(pool: PgPool) {
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        record_failure(&pool, a, "m", true).await.unwrap();
        assert_eq!(state(&pool, a).await, (None, "m".to_string()));
        let until = db_now(&pool).await.unwrap();
        apply(&pool, a, &[], &Progress::Done { until }, "m")
            .await
            .unwrap();
        record_failure(&pool, a, "m2", true).await.unwrap();
        assert_eq!(state(&pool, a).await, (Some(until), "m2".to_string()));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn an_op_whose_source_was_erased_is_skipped_not_fatal(pool: PgPool) {
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        let f = fact(&pool, a, "plays weekend jazz", at(0), at(0)).await;
        let m = memory(&pool, a, "likes hiking", at(1)).await;
        let until = db_now(&pool).await.unwrap();
        // A tombstone lands between the material read and the write.
        sqlx::query("DELETE FROM pothos.fact_mirror WHERE id = $1")
            .bind(f)
            .execute(&pool)
            .await
            .unwrap();

        let add = |statement: &str, source: SourceRef| Op::Add {
            section: "life".into(),
            status: "current".into(),
            statement: statement.into(),
            sources: vec![source],
        };
        let done = apply(
            &pool,
            a,
            &[
                add("Plays jazz on weekends", SourceRef::Fact(f)),
                add("Likes hiking", SourceRef::Memory(m)),
            ],
            &Progress::Done { until },
            "m",
        )
        .await
        .unwrap();
        assert_eq!(
            done,
            Applied {
                added: 1,
                ..Default::default()
            },
            "the erased source's op is skipped, its sibling lands"
        );
        let got = current_entries(&pool, a).await.unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].statement, "Likes hiking");
        assert_eq!(state(&pool, a).await, (Some(until), "m".to_string()));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn nothing_is_written_for_a_user_who_left_the_pool(pool: PgPool) {
        let a = Uuid::new_v4();
        let f = fact(&pool, a, "single for two years", at(0), at(0)).await;
        // No match_profiles row: the user left while the model was answering.
        let until = db_now(&pool).await.unwrap();

        let done = apply(
            &pool,
            a,
            &[Op::Add {
                section: "love".into(),
                status: "current".into(),
                statement: "Has been single for two years".into(),
                sources: vec![SourceRef::Fact(f)],
            }],
            &Progress::Done { until },
            "m",
        )
        .await
        .unwrap();
        assert_eq!(done, Applied::default());
        assert!(current_entries(&pool, a).await.unwrap().is_empty());
        let entries: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pothos.autobio_entries WHERE user_id = $1")
                .bind(a)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(entries, 0);
        let states: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pothos.autobio_state WHERE user_id = $1")
                .bind(a)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(states, 0, "apply leaves no watermark");

        record_failure(&pool, a, "m", true).await.unwrap();
        let states: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pothos.autobio_state WHERE user_id = $1")
                .bind(a)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(states, 0, "record_failure leaves no state row");
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_counted_failure_doubles_the_wait_up_to_the_cap(pool: PgPool) {
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        fact(&pool, a, "plays weekend jazz", at(0), at(0)).await;
        for n in 1..=3 {
            assert_eq!(record_failure(&pool, a, "m", true).await.unwrap(), n);
        }
        let ran: DateTime<Utc> =
            sqlx::query_scalar("SELECT ran_at FROM pothos.autobio_state WHERE user_id = $1")
                .bind(a)
                .fetch_one(&pool)
                .await
                .unwrap();
        let hour = chrono::Duration::hours(1);
        let sec = chrono::Duration::seconds(1);
        let due = |now, interval| {
            let pool = pool.clone();
            async move {
                due_users(&pool, now, interval, 10)
                    .await
                    .unwrap()
                    .iter()
                    .any(|d| d.user_id == a)
            }
        };
        assert!(!due(ran + hour * 8 - sec, hour).await, "three failures: 8x");
        assert!(due(ran + hour * 8, hour).await);

        sqlx::query("UPDATE pothos.autobio_state SET failures = 1000 WHERE user_id = $1")
            .bind(a)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!due(ran + hour * 64 - sec, hour).await, "capped at 64x");
        assert!(due(ran + hour * 64, hour).await);
        assert!(
            due(ran, chrono::Duration::zero()).await,
            "a zero interval never waits"
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn only_a_counted_failure_counts_and_a_read_reply_resets_it(pool: PgPool) {
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        assert_eq!(record_failure(&pool, a, "m", false).await.unwrap(), 0);
        assert_eq!(record_failure(&pool, a, "m", true).await.unwrap(), 1);
        assert_eq!(record_failure(&pool, a, "m", false).await.unwrap(), 1);
        assert_eq!(progress(&pool, a).await.3, 1);
        let until = db_now(&pool).await.unwrap();
        apply(&pool, a, &[], &Progress::Done { until }, "m")
            .await
            .unwrap();
        assert_eq!(progress(&pool, a).await, (Some(until), None, None, 0));

        let gone = Uuid::new_v4();
        assert_eq!(
            record_failure(&pool, gone, "m", true).await.unwrap(),
            0,
            "not in the pool"
        );
    }

    /// `(window_until, window_at, window_ref)`.
    async fn window_columns(
        pool: &PgPool,
        user: Uuid,
    ) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>, Option<String>) {
        sqlx::query_as(
            "SELECT window_until, window_at, window_ref FROM pothos.autobio_state WHERE user_id = $1",
        )
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn window_live(pool: &PgPool, user: Uuid) -> bool {
        sqlx::query_scalar("SELECT window_live FROM pothos.autobio_state WHERE user_id = $1")
            .bind(user)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn ran_at(pool: &PgPool, user: Uuid) -> DateTime<Utc> {
        sqlx::query_scalar("SELECT ran_at FROM pothos.autobio_state WHERE user_id = $1")
            .bind(user)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn only_a_live_window_skips_the_wait(pool: PgPool) {
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        fact(&pool, a, "plays weekend jazz", at(0), at(0)).await;
        let now = db_now(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO pothos.autobio_state \
                (user_id, ran_at, model, window_until, window_at, window_ref, window_live) \
             VALUES ($1, $2, 'm', $2, $3, 'f:x', true)",
        )
        .bind(a)
        .bind(now)
        .bind(at(0))
        .execute(&pool)
        .await
        .unwrap();
        let hour = chrono::Duration::hours(1);
        let sec = chrono::Duration::seconds(1);
        let due_at = |t| {
            let pool = pool.clone();
            async move {
                due_users(&pool, t, hour, 10)
                    .await
                    .unwrap()
                    .iter()
                    .any(|d| d.user_id == a)
            }
        };

        let due = due_users(&pool, now, hour, 10).await.unwrap();
        assert_eq!(
            due.len(),
            1,
            "ran a moment ago, but its last batch was read"
        );
        assert_eq!(
            (
                due[0].material_until,
                due[0].window_until,
                due[0].window_at,
                due[0].window_ref.as_deref()
            ),
            (None, Some(now), Some(at(0)), Some("f:x"))
        );

        // A failure that is not counted still ends the free pass; the window stays.
        assert_eq!(record_failure(&pool, a, "m", false).await.unwrap(), 0);
        assert!(!window_live(&pool, a).await);
        assert_eq!(
            window_columns(&pool, a).await,
            (Some(now), Some(at(0)), Some("f:x".into()))
        );
        let ran = ran_at(&pool, a).await;
        assert!(!due_at(ran + hour - sec).await, "waits one interval");
        assert!(due_at(ran + hour).await);

        // A counted one lengthens the wait as well.
        assert_eq!(record_failure(&pool, a, "m", true).await.unwrap(), 1);
        let ran = ran_at(&pool, a).await;
        assert!(!due_at(ran + hour * 2 - sec).await, "waits two intervals");
        assert!(due_at(ran + hour * 2).await);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_window_is_whole_or_absent(pool: PgPool) {
        let half = sqlx::query(
            "INSERT INTO pothos.autobio_state (user_id, ran_at, model, window_until) \
             VALUES ($1, now(), 'm', now())",
        )
        .bind(Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap_err();
        assert_eq!(
            half.as_database_error().and_then(|e| e.constraint()),
            Some("autobio_state_window_whole")
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_live_window_needs_a_window(pool: PgPool) {
        let live = sqlx::query(
            "INSERT INTO pothos.autobio_state (user_id, ran_at, model, window_live) \
             VALUES ($1, now(), 'm', true)",
        )
        .bind(Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap_err();
        assert_eq!(
            live.as_database_error().and_then(|e| e.constraint()),
            Some("autobio_state_window_live_has_window")
        );
    }

    fn mem_at(n: u128, said: DateTime<Utc>) -> Material {
        Material {
            source: SourceRef::Memory(Uuid::from_u128(n)),
            kind: "memory/preference".into(),
            text: n.to_string(),
            metadata: None,
            at: said,
            said,
        }
    }

    fn texts(m: &[Material]) -> Vec<&str> {
        m.iter().map(|x| x.text.as_str()).collect()
    }

    #[test]
    fn next_batch_cuts_after_the_cursor_and_splits_equal_times_by_ref() {
        // A bulk import: every piece said at the same moment.
        let all: Vec<Material> = (1..=5).map(|n| mem_at(n, at(0))).collect();
        let (first, more) = next_batch(all.clone(), None, 2);
        assert_eq!((texts(&first), more), (vec!["1", "2"], true));
        let (second, more) = next_batch(all.clone(), Some(&first[1].cursor()), 2);
        assert_eq!((texts(&second), more), (vec!["3", "4"], true));
        let (third, more) = next_batch(all.clone(), Some(&second[1].cursor()), 2);
        assert_eq!((texts(&third), more), (vec!["5"], false));
        // A different limit mid-window carries on from the cursor.
        let (rest, more) = next_batch(all.clone(), Some(&first[1].cursor()), 10);
        assert_eq!((texts(&rest), more), (vec!["3", "4", "5"], false));
        // Exactly the limit left: nothing more.
        let (exact, more) = next_batch(all, Some(&first[1].cursor()), 3);
        assert_eq!((texts(&exact), more), (vec!["3", "4", "5"], false));
        assert_eq!(next_batch(vec![], None, 2), (vec![], false));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn material_stops_at_the_window_bound_and_carries_its_sort_time(pool: PgPool) {
        let a = Uuid::new_v4();
        let f = fact(&pool, a, "plays weekend jazz", at(0), at(3)).await;
        let until = db_now(&pool).await.unwrap();
        let m = memory(&pool, a, "likes hiking", at(7)).await;

        let window = material(&pool, a, None, until).await.unwrap();
        assert_eq!(window.len(), 1, "the memory was mirrored after the bound");
        assert_eq!((window[0].at, window[0].said), (at(0), at(3)));
        assert_eq!(
            window[0].cursor(),
            Cursor {
                at: at(3),
                tag: format!("f:{f}")
            }
        );

        let both = material(&pool, a, None, db_now(&pool).await.unwrap())
            .await
            .unwrap();
        assert_eq!(
            both[1].cursor(),
            Cursor {
                at: at(7),
                tag: format!("m:{m}")
            }
        );
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn apply_keeps_the_watermark_while_the_window_is_open_and_moves_it_when_done(
        pool: PgPool,
    ) {
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        fact(&pool, a, "plays weekend jazz", at(0), at(3)).await;
        let until = db_now(&pool).await.unwrap();
        let after = Cursor {
            at: at(3),
            tag: "f:x".into(),
        };

        apply(
            &pool,
            a,
            &[],
            &Progress::More {
                until,
                after: after.clone(),
            },
            "m",
        )
        .await
        .unwrap();
        assert_eq!(
            progress(&pool, a).await,
            (None, Some(until), Some("f:x".into()), 0)
        );
        assert!(
            window_live(&pool, a).await,
            "its batch was read, more waits"
        );
        let due = due_users(&pool, until, chrono::Duration::hours(1), 10)
            .await
            .unwrap();
        assert_eq!(due[0].cursor(), Some(after.clone()));

        // A failure leaves the window where it is, but the next batch waits.
        assert_eq!(record_failure(&pool, a, "m", true).await.unwrap(), 1);
        assert_eq!(
            progress(&pool, a).await,
            (None, Some(until), Some("f:x".into()), 1)
        );
        assert!(!window_live(&pool, a).await);

        apply(
            &pool,
            a,
            &[],
            &Progress::More {
                until,
                after: after.clone(),
            },
            "m",
        )
        .await
        .unwrap();
        assert!(
            window_live(&pool, a).await,
            "a read reply makes it live again"
        );

        apply(&pool, a, &[], &Progress::Done { until }, "m")
            .await
            .unwrap();
        assert_eq!(progress(&pool, a).await, (Some(until), None, None, 0));
        assert!(!window_live(&pool, a).await);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn close_window_moves_the_watermark_and_touches_nothing_else(pool: PgPool) {
        let a = Uuid::new_v4();
        join_pool(&pool, a, true).await;
        let until = db_now(&pool).await.unwrap();
        let after = Cursor {
            at: at(3),
            tag: "f:x".into(),
        };
        apply(&pool, a, &[], &Progress::More { until, after }, "m")
            .await
            .unwrap();
        sqlx::query("UPDATE pothos.autobio_state SET failures = 2, ran_at = $2 WHERE user_id = $1")
            .bind(a)
            .bind(at(1))
            .execute(&pool)
            .await
            .unwrap();

        assert!(window_live(&pool, a).await);

        close_window(&pool, a, until).await.unwrap();
        assert_eq!(progress(&pool, a).await, (Some(until), None, None, 2));
        assert!(!window_live(&pool, a).await);
        let ran: DateTime<Utc> =
            sqlx::query_scalar("SELECT ran_at FROM pothos.autobio_state WHERE user_id = $1")
                .bind(a)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(ran, at(1));

        // A window left behind by an older version that moved the watermark past it.
        let stale = until - chrono::Duration::hours(1);
        let after = Cursor {
            at: at(3),
            tag: "f:x".into(),
        };
        apply(
            &pool,
            a,
            &[],
            &Progress::More {
                until: stale,
                after,
            },
            "m",
        )
        .await
        .unwrap();
        assert!(window_live(&pool, a).await);
        close_window(&pool, a, stale).await.unwrap();
        assert_eq!(
            progress(&pool, a).await,
            (Some(until), None, None, 0),
            "never backwards"
        );
        assert!(!window_live(&pool, a).await);

        let stranger = Uuid::new_v4();
        close_window(&pool, stranger, until).await.unwrap();
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM pothos.autobio_state WHERE user_id = $1")
                .bind(stranger)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(rows, 0);
    }
}
