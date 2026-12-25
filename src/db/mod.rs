//! Postgres access. Everything under the `pothos` schema; nothing here refers
//! to any other schema, so the service runs against the engine's database or
//! its own.

use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

pub mod candidates;
pub mod concepts;
pub mod erasures;
pub mod memories;
pub mod profiles;
pub mod row_deletions;
pub mod settings;
pub mod verdicts;
pub mod views;

pub async fn connect(url: &str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new().max_connections(8).connect(url).await
}

/// Run embedded migrations, tracking them in `pothos._sqlx_migrations`.
///
/// The service may share a database with another service that already owns
/// `public._sqlx_migrations`. The migrator creates its bookkeeping table in the
/// first schema of the connection's `search_path`, so a one-connection pool
/// with `pothos` first keeps ours separate. The migration SQL itself is
/// schema-qualified, so the serve path needs no `search_path`.
pub async fn migrate(url: &str) -> Result<(), Box<dyn std::error::Error>> {
    use sqlx::postgres::PgConnectOptions;
    use std::str::FromStr;

    let opts = PgConnectOptions::from_str(url)?.options([("search_path", "pothos,public")]);
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?;
    // Load-bearing: the migrator creates its bookkeeping table before migration
    // 0001 runs. Without the `pothos` schema, Postgres skips the missing
    // `search_path` entry and the table lands in `public`.
    sqlx::query("CREATE SCHEMA IF NOT EXISTS pothos")
        .execute(&pool)
        .await?;
    sqlx::migrate!("./migrations").run(&pool).await?;
    Ok(())
}

/// Rows that the tests of several modules seed the same way.
#[cfg(test)]
pub(crate) mod testkit {
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::profiles::{self, ProfileWrite};

    /// A profile row: gender "f", seeking ["m"], nothing else.
    pub async fn join_pool(pool: &PgPool, user: Uuid, active: bool) {
        profiles::upsert(
            pool,
            user,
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

    /// A mirrored view, exported and recorded now. Returns its id.
    pub async fn view(
        pool: &PgPool,
        user: Uuid,
        category: &str,
        statement: &str,
        level: Option<&str>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO pothos.view_mirror (id, user_id, category, statement, level, engine_updated_at) \
             VALUES ($1, $2, $3, $4, $5, now())",
        )
        .bind(id)
        .bind(user)
        .bind(category)
        .bind(statement)
        .bind(level)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    /// A mirrored memory whose metadata is `{"domain": d}`, or NULL without
    /// one. Returns its id.
    pub async fn memory(pool: &PgPool, user: Uuid, domain: Option<&str>, content: &str) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO pothos.memory_mirror (id, user_id, content, category, metadata, engine_created_at) \
             VALUES ($1, $2, $3, 'preference', $4, now())",
        )
        .bind(id)
        .bind(user)
        .bind(content)
        .bind(domain.map(|d| serde_json::json!({ "domain": d })))
        .execute(pool)
        .await
        .unwrap();
        id
    }

    /// The concept decision of a view, by model "test": filed under
    /// `concepts`, or under none.
    pub async fn decide(pool: &PgPool, view_id: Uuid, concepts: &[&str]) {
        sqlx::query("INSERT INTO pothos.view_decisions (view_id, model) VALUES ($1, 'test')")
            .bind(view_id)
            .execute(pool)
            .await
            .unwrap();
        for concept in concepts {
            sqlx::query("INSERT INTO pothos.concepts (label) VALUES ($1) ON CONFLICT DO NOTHING")
                .bind(concept)
                .execute(pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO pothos.view_concepts (view_id, concept) VALUES ($1, $2)")
                .bind(view_id)
                .bind(concept)
                .execute(pool)
                .await
                .unwrap();
        }
    }

    /// A `promising` verdict for the pair, both versions now.
    pub async fn verdict(pool: &PgPool, a: Uuid, b: Uuid) {
        sqlx::query(
            "INSERT INTO pothos.pair_verdicts (user_lo, user_hi, lo_version, hi_version, grade, rationale, model) \
             VALUES (LEAST($1, $2), GREATEST($1, $2), now(), now(), 'promising', 'r', 'm')",
        )
        .bind(a)
        .bind(b)
        .execute(pool)
        .await
        .unwrap();
    }

    /// How many verdicts name `user`.
    pub async fn verdicts_naming(pool: &PgPool, user: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM pothos.pair_verdicts WHERE user_lo = $1 OR user_hi = $1",
        )
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::testkit;

    #[sqlx::test(migrations = "./migrations")]
    async fn schema_has_the_v08_tables_views_and_foreign_keys(pool: PgPool) {
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT tablename FROM pg_tables WHERE schemaname = 'pothos' ORDER BY tablename",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            tables,
            vec![
                "applied_settings",
                "concepts",
                "erasure_cursor",
                "judge_queue",
                "match_profiles",
                "memory_cursor",
                "memory_mirror",
                "pair_verdicts",
                "row_deletion_cursor",
                "row_tombstones",
                "view_concepts",
                "view_cursor",
                "view_decisions",
                "view_mirror"
            ]
        );

        let views: Vec<String> = sqlx::query_scalar(
            "SELECT viewname FROM pg_views WHERE schemaname = 'pothos' ORDER BY viewname",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(views, vec!["usable_memories"]);

        // (child, parent, on delete, on update)
        let fks: Vec<(String, String, String, String)> = sqlx::query_as(
            "SELECT c.conrelid::regclass::text, c.confrelid::regclass::text, \
                    c.confdeltype::text, c.confupdtype::text \
             FROM pg_constraint c JOIN pg_namespace n ON n.oid = c.connamespace \
             WHERE n.nspname = 'pothos' AND c.contype = 'f' ORDER BY 1, 2",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let fk = |c: &str, p: &str, d: &str, u: &str| {
            (
                format!("pothos.{c}"),
                format!("pothos.{p}"),
                d.to_string(),
                u.to_string(),
            )
        };
        assert_eq!(
            fks,
            vec![
                fk("view_concepts", "concepts", "c", "c"),
                fk("view_concepts", "view_decisions", "c", "a"),
                fk("view_decisions", "view_mirror", "c", "a"),
            ]
        );

        // The FK column that no primary key leads with has its own index.
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_index i \
             JOIN pg_class t ON t.oid = i.indrelid \
             JOIN pg_namespace n ON n.oid = t.relnamespace \
             JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = i.indkey[0] \
             WHERE n.nspname = 'pothos' AND t.relname = 'view_concepts' AND a.attname = 'concept'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(n >= 1, "view_concepts.concept has no leading index");

        for table in ["applied_settings", "memory_cursor", "view_cursor"] {
            let rows: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM pothos.{table}"))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(rows, 1, "{table}");
        }
    }

    #[sqlx::test(migrations = false)]
    async fn migration_0007_drops_the_retired_data_and_keeps_profiles_and_memories(pool: PgPool) {
        for sql in [
            include_str!("../../migrations/0001_init.sql"),
            include_str!("../../migrations/0002_phrase_ledger_and_concepts.sql"),
            include_str!("../../migrations/0003_autobio_and_judge.sql"),
            include_str!("../../migrations/0004_facts_erasures_age.sql"),
            include_str!("../../migrations/0005_row_deletions.sql"),
            include_str!("../../migrations/0006_autobio_batches.sql"),
        ] {
            sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        }
        let (a, b) = (Uuid::nil(), Uuid::max());
        let (memory, fact) = (Uuid::new_v4(), Uuid::new_v4());
        for sql in [
            "INSERT INTO pothos.match_profiles (user_id, gender, seeking_genders, country, age_min) \
             VALUES ($1, 'f', '{m}', 'SG', 25)",
            "INSERT INTO pothos.memory_mirror (id, user_id, content, category, metadata, engine_created_at) \
             VALUES ($3, $1, 'likes jazz', 'preference', '{\"domain\":\"hobby\"}', now())",
            "INSERT INTO pothos.insight_mirror (user_id, engine_updated_at) VALUES ($1, now())",
            "INSERT INTO pothos.observed_phrases (user_id, dimension, phrase, first_seen_at, last_seen_at) \
             VALUES ($1, 'interests', 'weekend jazz bars', now(), now())",
            "INSERT INTO pothos.concepts (label) VALUES ('jazz')",
            "INSERT INTO pothos.phrase_decisions (dimension, phrase, model) \
             VALUES ('interests', 'weekend jazz bars', 'm')",
            "INSERT INTO pothos.phrase_concepts (dimension, phrase, concept) \
             VALUES ('interests', 'weekend jazz bars', 'jazz')",
            "INSERT INTO pothos.fact_mirror \
                (id, user_id, content, category, domain, evidence_type, temporality, \
                 persistence, confidence, occurrences, session_count, recurrence, \
                 first_seen_at, last_seen_at) \
             VALUES ($4, $1, 'likes jazz', 'fact', 'hobby', 'explicit_statement', 'current', \
                     'stable', 'high', 1, 1, 'once', now(), now())",
            "INSERT INTO pothos.autobio_entries (user_id, section, status, statement) \
             VALUES ($1, 'life', 'current', 'Likes jazz.')",
            "INSERT INTO pothos.pair_verdicts (user_lo, user_hi, lo_version, hi_version, grade, rationale, model) \
             VALUES ($1, $2, now(), now(), 'promising', 'r', 'm')",
            "INSERT INTO pothos.judge_queue (user_lo, user_hi) VALUES ($1, $2)",
            "INSERT INTO pothos.row_tombstones (kind, id, deleted_at) \
             VALUES ('fact', $4, now()), ('memory', $3, now())",
        ] {
            sqlx::query(sql)
                .bind(a)
                .bind(b)
                .bind(memory)
                .bind(fact)
                .execute(&pool)
                .await
                .unwrap();
        }
        let kept = |pool: PgPool| async move {
            let profiles: Vec<serde_json::Value> =
                sqlx::query_scalar("SELECT to_jsonb(p) FROM pothos.match_profiles p")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            let memories: Vec<serde_json::Value> =
                sqlx::query_scalar("SELECT to_jsonb(m) FROM pothos.memory_mirror m")
                    .fetch_all(&pool)
                    .await
                    .unwrap();
            (profiles, memories)
        };
        let before = kept(pool.clone()).await;
        assert_eq!((before.0.len(), before.1.len()), (1, 1));

        sqlx::raw_sql(include_str!("../../migrations/0007_views.sql"))
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(kept(pool.clone()).await, before);
        for table in ["concepts", "pair_verdicts", "judge_queue"] {
            let rows: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM pothos.{table}"))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(rows, 0, "{table}");
        }
        let tombstones: Vec<(String, Uuid)> =
            sqlx::query_as("SELECT kind, id FROM pothos.row_tombstones")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(tombstones, vec![("memory".to_string(), memory)]);
        for table in [
            "autobio_entries",
            "insight_mirror",
            "fact_mirror",
            "observed_phrases",
        ] {
            let gone: bool =
                sqlx::query_scalar(&format!("SELECT to_regclass('pothos.{table}') IS NULL"))
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert!(gone, "{table}");
        }
    }

    #[sqlx::test(migrations = false)]
    async fn migration_0008_adds_one_table_and_touches_nothing_else(pool: PgPool) {
        for sql in [
            include_str!("../../migrations/0001_init.sql"),
            include_str!("../../migrations/0002_phrase_ledger_and_concepts.sql"),
            include_str!("../../migrations/0003_autobio_and_judge.sql"),
            include_str!("../../migrations/0004_facts_erasures_age.sql"),
            include_str!("../../migrations/0005_row_deletions.sql"),
            include_str!("../../migrations/0006_autobio_batches.sql"),
            include_str!("../../migrations/0007_views.sql"),
        ] {
            sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        }
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        testkit::join_pool(&pool, a, true).await;
        testkit::view(&pool, a, "love", "s", Some("high")).await;
        testkit::verdict(&pool, a, b).await;
        let rows = |pool: PgPool| async move {
            let mut all: Vec<serde_json::Value> = Vec::new();
            for table in ["match_profiles", "view_mirror", "pair_verdicts"] {
                all.extend(
                    sqlx::query_scalar::<_, serde_json::Value>(&format!(
                        "SELECT to_jsonb(t) FROM pothos.{table} t"
                    ))
                    .fetch_all(&pool)
                    .await
                    .unwrap(),
                );
            }
            all
        };
        let before = rows(pool.clone()).await;
        assert_eq!(before.len(), 3);

        sqlx::raw_sql(include_str!("../../migrations/0008_applied_settings.sql"))
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(rows(pool.clone()).await, before);
        let never_stored: Vec<bool> =
            sqlx::query_scalar("SELECT open_categories IS NULL FROM pothos.applied_settings")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(never_stored, vec![true]);
    }

    #[sqlx::test(migrations = "./migrations")]
    async fn usable_memories_maps_each_stored_label(pool: PgPool) {
        let u = Uuid::new_v4();
        let used = [
            ("romance", "romance"),
            ("limit", "limit"),
            ("other", "other"),
            ("everyday", "everyday"),
            ("lifestyle", "everyday"),
            ("hobby", "everyday"),
            ("communication", "everyday"),
            ("technology", "everyday"),
            (" Hobby ", "everyday"),
        ];
        for (label, domain) in used {
            let id = testkit::memory(&pool, u, Some(label), "c").await;
            let got: Option<String> =
                sqlx::query_scalar("SELECT domain FROM pothos.usable_memories WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&pool)
                    .await
                    .unwrap();
            assert_eq!(got.as_deref(), Some(domain), "{label:?}");
        }

        for label in [
            "career",
            "health",
            "mental_health",
            "family",
            "kink",
            "sexuality",
            "politics",
            "circumstance",
            "weather",
        ] {
            testkit::memory(&pool, u, Some(label), "c").await;
        }
        testkit::memory(&pool, u, None, "c").await;
        for metadata in [
            serde_json::json!({ "evidence_type": "explicit_statement" }),
            serde_json::json!({ "domain": 7 }),
        ] {
            sqlx::query(
                "INSERT INTO pothos.memory_mirror (id, user_id, content, category, metadata, engine_created_at) \
                 VALUES ($1, $2, 'c', 'preference', $3, now())",
            )
            .bind(Uuid::new_v4())
            .bind(u)
            .bind(metadata)
            .execute(&pool)
            .await
            .unwrap();
        }
        let mirrored: i64 = sqlx::query_scalar("SELECT count(*) FROM pothos.memory_mirror")
            .fetch_one(&pool)
            .await
            .unwrap();
        let usable: i64 = sqlx::query_scalar("SELECT count(*) FROM pothos.usable_memories")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!((mirrored, usable), (21, used.len() as i64));
    }
}
