//! What the match reads: the hard filter, one statement over the profiles
//! (gender and age, each both ways; nothing a view says excludes anyone), and
//! the topics the soft score compares.

use std::collections::HashMap;

use sqlx::PgPool;
use uuid::Uuid;

use super::views::CONFIDENT;
use crate::scoring::Topics;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CandidateRow {
    pub user_id: Uuid,
    pub country: Option<String>,
    pub region: Option<String>,
    pub city: Option<String>,
}

/// Everyone in the pool who survives the hard filter against `me`. Missing
/// data never excludes: an age rule only fires when the preference and the
/// birth date both exist. Geo is not a filter. Returns nothing if `me` has no
/// profile row.
pub async fn hard_filtered(pool: &PgPool, me: Uuid) -> sqlx::Result<Vec<CandidateRow>> {
    sqlx::query_as::<_, CandidateRow>(
        "SELECT c.user_id, c.country, c.region, c.city \
         FROM pothos.match_profiles c, pothos.match_profiles me \
         WHERE me.user_id = $1 \
           AND c.active \
           AND c.user_id <> me.user_id \
           AND c.gender = ANY(me.seeking_genders) \
           AND me.gender = ANY(c.seeking_genders) \
           AND (me.age_min IS NULL OR c.birth_date IS NULL \
                OR extract(year from age(current_date, c.birth_date)) >= me.age_min) \
           AND (me.age_max IS NULL OR c.birth_date IS NULL \
                OR extract(year from age(current_date, c.birth_date)) <= me.age_max) \
           AND (c.age_min IS NULL OR me.birth_date IS NULL \
                OR extract(year from age(current_date, me.birth_date)) >= c.age_min) \
           AND (c.age_max IS NULL OR me.birth_date IS NULL \
                OR extract(year from age(current_date, me.birth_date)) <= c.age_max) \
         ORDER BY c.user_id",
    )
    .bind(me)
    .fetch_all(pool)
    .await
}

/// Per user, per open category, the concepts their usable views are filed
/// under, each once. A user with none is absent. `open` holds the categories
/// that are switched on.
pub async fn topics(
    pool: &PgPool,
    users: &[Uuid],
    open: &[String],
) -> sqlx::Result<HashMap<Uuid, Topics>> {
    let rows: Vec<(Uuid, String, Vec<String>)> = sqlx::query_as(
        "SELECT v.user_id, v.category, array_agg(DISTINCT c.concept ORDER BY c.concept) \
         FROM pothos.view_mirror v JOIN pothos.view_concepts c ON c.view_id = v.id \
         WHERE v.user_id = ANY($1) AND v.level = ANY($3) AND v.category = ANY($2) \
         GROUP BY v.user_id, v.category",
    )
    .bind(users)
    .bind(open)
    .bind(&CONFIDENT[..])
    .fetch_all(pool)
    .await?;
    let mut topics: HashMap<Uuid, Topics> = HashMap::new();
    for (user, category, concepts) in rows {
        topics.entry(user).or_default().insert(category, concepts);
    }
    Ok(topics)
}

#[cfg(test)]
mod tests {
    use chrono::{Datelike, NaiveDate, Utc};
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::{hard_filtered, topics};
    use crate::config::Weights;
    use crate::db::profiles::{self, ProfileWrite};
    use crate::db::testkit;

    fn years_ago(n: i32) -> NaiveDate {
        let today = Utc::now().date_naive();
        NaiveDate::from_ymd_opt(today.year() - n, 6, 15).unwrap()
    }

    async fn profile(
        pool: &PgPool,
        gender: &str,
        seeking: &[&str],
        birth: Option<NaiveDate>,
        active: bool,
    ) -> Uuid {
        let id = Uuid::new_v4();
        profiles::upsert(
            pool,
            id,
            &ProfileWrite {
                gender: gender.into(),
                seeking_genders: seeking.iter().map(|s| s.to_string()).collect(),
                birth_date: birth,
                country: Some("SG".into()),
                region: None,
                city: None,
                age_min: None,
                age_max: None,
                active,
            },
        )
        .await
        .unwrap();
        id
    }

    /// The user's own age window, as the product layer would have pushed it.
    async fn age_prefs(pool: &PgPool, id: Uuid, min: i32, max: i32) {
        sqlx::query(
            "UPDATE pothos.match_profiles SET age_min = $2, age_max = $3 WHERE user_id = $1",
        )
        .bind(id)
        .bind(min)
        .bind(max)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn ids(pool: &PgPool, me: Uuid) -> Vec<Uuid> {
        let mut v: Vec<Uuid> = hard_filtered(pool, me)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.user_id)
            .collect();
        v.sort();
        v
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn gender_is_bidirectional_and_self_and_inactive_are_excluded(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None, true).await;
        let wants_f = profile(&pool, "m", &["f"], None, true).await;
        let wants_m_only = profile(&pool, "m", &["m"], None, true).await;
        let other_f = profile(&pool, "f", &["m"], None, true).await;
        let inactive = profile(&pool, "m", &["f"], None, false).await;

        let got = ids(&pool, me).await;
        assert_eq!(got, vec![wants_f]);
        for excluded in [me, wants_m_only, other_f, inactive] {
            assert!(!got.contains(&excluded));
        }
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn age_filters_both_ways_only_when_both_sides_have_data(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], Some(years_ago(30)), true).await;
        age_prefs(&pool, me, 25, 35).await;

        let in_range = profile(&pool, "m", &["f"], Some(years_ago(28)), true).await;
        let too_old = profile(&pool, "m", &["f"], Some(years_ago(40)), true).await;
        let no_birth_date = profile(&pool, "m", &["f"], None, true).await;
        let his_prefs_exclude_me = profile(&pool, "m", &["f"], Some(years_ago(28)), true).await;
        age_prefs(&pool, his_prefs_exclude_me, 18, 24).await;
        let his_prefs_include_me = profile(&pool, "m", &["f"], Some(years_ago(28)), true).await;
        age_prefs(&pool, his_prefs_include_me, 25, 40).await;

        let got = ids(&pool, me).await;
        let mut expected = vec![in_range, no_birth_date, his_prefs_include_me];
        expected.sort();
        assert_eq!(got, expected);
        assert!(!got.contains(&too_old));
        assert!(!got.contains(&his_prefs_exclude_me));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn self_is_excluded_even_when_the_gender_rule_would_admit_it(pool: PgPool) {
        // me and the other user are both "f" seeking "f", so the gender rule
        // alone would let me match myself; only the id check removes me.
        let me = profile(&pool, "f", &["f", "m"], None, true).await;
        let other_f = profile(&pool, "f", &["f"], None, true).await;

        let got = ids(&pool, me).await;
        assert_eq!(got, vec![other_f]);
        assert!(!got.contains(&me));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn age_lower_bounds_and_the_candidates_own_range_are_checked_against_the_right_person(
        pool: PgPool,
    ) {
        // me: 29-30 years old, wants 25-35.
        let me = profile(&pool, "f", &["m"], Some(years_ago(30)), true).await;
        age_prefs(&pool, me, 25, 35).await;

        let control = profile(&pool, "m", &["f"], Some(years_ago(28)), true).await;

        // Below MY age_min.
        let too_young = profile(&pool, "m", &["f"], Some(years_ago(22)), true).await;

        // Inside my range, but I am below HIS age_min; his own age (32-33)
        // would satisfy his own minimum, so only my age can exclude him.
        let his_min_above_me = profile(&pool, "m", &["f"], Some(years_ago(33)), true).await;
        age_prefs(&pool, his_min_above_me, 32, 45).await;

        // Inside my range, but I am above HIS age_max; his own age (26-27)
        // would satisfy his own maximum, so only my age can exclude him.
        let his_max_below_me = profile(&pool, "m", &["f"], Some(years_ago(27)), true).await;
        age_prefs(&pool, his_max_below_me, 18, 28).await;

        let got = ids(&pool, me).await;
        assert_eq!(got, vec![control]);
        assert!(!got.contains(&too_young));
        assert!(!got.contains(&his_min_above_me));
        assert!(!got.contains(&his_max_below_me));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn me_without_birth_date_is_not_excluded_by_a_candidates_age_prefs(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None, true).await;
        let him = profile(&pool, "m", &["f"], Some(years_ago(21)), true).await;
        age_prefs(&pool, him, 18, 24).await;

        assert_eq!(ids(&pool, me).await, vec![him]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn me_without_age_prefs_does_not_filter_on_age(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], Some(years_ago(30)), true).await;
        let any_age = profile(&pool, "m", &["f"], Some(years_ago(60)), true).await;
        assert_eq!(ids(&pool, me).await, vec![any_age]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_view_never_excludes_a_candidate(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None, true).await;
        let him = profile(&pool, "m", &["f"], None, true).await;
        let refusal =
            testkit::view(&pool, me, "love", "will never date a smoker", Some("high")).await;
        testkit::decide(&pool, refusal, &["smoking"]).await;
        let habit = testkit::view(&pool, him, "life", "smokes a pack a day", Some("high")).await;
        testkit::decide(&pool, habit, &["smoking"]).await;

        assert_eq!(ids(&pool, me).await, vec![him]);
        assert_eq!(ids(&pool, him).await, vec![me]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn a_user_with_views_and_no_profile_never_surfaces(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None, true).await;
        let ghost = Uuid::new_v4(); // mirrored from the engine, never pushed by the product layer
        testkit::view(&pool, ghost, "taste", "likes old jazz", Some("high")).await;
        assert!(ids(&pool, me).await.is_empty());
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn candidate_rows_carry_geo_for_scoring(pool: PgPool) {
        let me = profile(&pool, "f", &["m"], None, true).await;
        let him = profile(&pool, "m", &["f"], None, true).await;
        sqlx::query(
            "UPDATE pothos.match_profiles SET region = 'Central', city = 'Jurong' WHERE user_id = $1",
        )
        .bind(him)
        .execute(&pool)
        .await
        .unwrap();
        let rows = hard_filtered(&pool, me).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].user_id, him);
        assert_eq!(rows[0].country.as_deref(), Some("SG"));
        assert_eq!(rows[0].region.as_deref(), Some("Central"));
        assert_eq!(rows[0].city.as_deref(), Some("Jurong"));
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn topics_collect_the_concepts_of_usable_views_by_category(pool: PgPool) {
        let (me, him, bare, not_asked) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        for (user, category, level, concepts) in [
            (me, "love", "mid", vec!["marriage", "trust"]),
            (me, "love", "high", vec!["marriage", "children"]),
            (me, "taste", "high", vec!["jazz"]),
            (me, "love", "low", vec!["jealousy"]),
            (me, "kink", "high", vec!["bondage"]),
            (me, "life", "high", vec![]),
            (him, "love", "mid", vec!["marriage"]),
            (bare, "love", "past", vec!["marriage"]),
            (bare, "values", "mid", vec![]),
            (not_asked, "love", "mid", vec!["marriage"]),
        ] {
            let id = testkit::view(&pool, user, category, "s", Some(level)).await;
            testkit::decide(&pool, id, &concepts).await;
        }
        for user in [me, bare] {
            testkit::view(&pool, user, "world", "undecided", Some("high")).await;
        }

        let mut open = Weights::default().open_categories();
        open.retain(|c| c != "kink");
        let got = topics(&pool, &[me, him, bare], &open).await.unwrap();
        assert_eq!(
            serde_json::to_value(&got).unwrap(),
            serde_json::json!({
                me.to_string(): {"love": ["children", "marriage", "trust"], "taste": ["jazz"]},
                him.to_string(): {"love": ["marriage"]},
            })
        );
        assert!(topics(&pool, &[me, him], &[]).await.unwrap().is_empty());
    }
}
