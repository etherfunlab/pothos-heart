//! `pothos.match_profiles` — hard attributes pushed by the product layer.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::PgPool;
use uuid::Uuid;

// Whole-row read model: the match handler reads only the geo columns and `active`.
#[allow(dead_code)]
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MatchProfile {
    pub user_id: Uuid,
    pub gender: String,
    pub seeking_genders: Vec<String>,
    pub birth_date: Option<NaiveDate>,
    pub country: Option<String>,
    pub region: Option<String>,
    pub city: Option<String>,
    pub age_min: Option<i32>,
    pub age_max: Option<i32>,
    pub active: bool,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct ProfileWrite {
    pub gender: String,
    pub seeking_genders: Vec<String>,
    pub birth_date: Option<NaiveDate>,
    pub country: Option<String>,
    pub region: Option<String>,
    pub city: Option<String>,
    pub age_min: Option<i32>,
    pub age_max: Option<i32>,
    pub active: bool,
}

/// Whole-row replace. PUT semantics: a field absent from the body becomes NULL.
pub async fn upsert(pool: &PgPool, user_id: Uuid, w: &ProfileWrite) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO pothos.match_profiles \
            (user_id, gender, seeking_genders, birth_date, country, region, city, age_min, age_max, active, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, now()) \
         ON CONFLICT (user_id) DO UPDATE SET \
            gender = EXCLUDED.gender, seeking_genders = EXCLUDED.seeking_genders, \
            birth_date = EXCLUDED.birth_date, country = EXCLUDED.country, \
            region = EXCLUDED.region, city = EXCLUDED.city, \
            age_min = EXCLUDED.age_min, age_max = EXCLUDED.age_max, \
            active = EXCLUDED.active, updated_at = now()",
    )
    .bind(user_id)
    .bind(&w.gender)
    .bind(&w.seeking_genders)
    .bind(w.birth_date)
    .bind(&w.country)
    .bind(&w.region)
    .bind(&w.city)
    .bind(w.age_min)
    .bind(w.age_max)
    .bind(w.active)
    .execute(pool)
    .await?;
    Ok(())
}

/// Leave the pool. The concept decisions of the user's views and every verdict
/// or queued pair naming them are deleted in the same transaction, whether or
/// not a profile row was there, so a repeated DELETE still clears leftovers.
/// The mirrors stay. `true` if a profile row was removed.
pub async fn delete(pool: &PgPool, user_id: Uuid) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    let n = sqlx::query("DELETE FROM pothos.match_profiles WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    for sql in [
        // Decisions before verdicts, the order the sweeper's pages take them in.
        "DELETE FROM pothos.view_decisions \
         WHERE view_id IN (SELECT id FROM pothos.view_mirror WHERE user_id = $1)",
        "DELETE FROM pothos.pair_verdicts WHERE user_lo = $1 OR user_hi = $1",
        "DELETE FROM pothos.judge_queue WHERE user_lo = $1 OR user_hi = $1",
    ] {
        sqlx::query(sql).bind(user_id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(n > 0)
}

/// Whether the user is in the pool: a profile row with `active = true`.
pub async fn in_pool_now(pool: &PgPool, user: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pothos.match_profiles WHERE user_id = $1 AND active)",
    )
    .bind(user)
    .fetch_one(pool)
    .await
}

pub async fn load(pool: &PgPool, user_id: Uuid) -> sqlx::Result<Option<MatchProfile>> {
    sqlx::query_as::<_, MatchProfile>(
        "SELECT user_id, gender, seeking_genders, birth_date, country, region, city, age_min, age_max, active, updated_at \
         FROM pothos.match_profiles WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
}
