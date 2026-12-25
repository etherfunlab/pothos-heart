//! pothos-heart — an open-source matchmaking engine.
//!
//! Subcommands: `serve` (default) · `migrate` · `print-openapi`.

mod auth;
mod concepts;
mod config;
mod db;
mod engine_client;
mod error;
mod judge;
mod llm;
mod openapi;
mod routes;
mod scoring;
mod state;
mod sweeper;

use std::sync::Arc;

/// The judge's reply can be long; the concept step keeps the 60 s default.
const LONG_CALL: std::time::Duration = std::time::Duration::from_secs(300);

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv();
    // Logs go to stderr so `print-openapi` keeps stdout clean.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cmd = std::env::args().nth(1).unwrap_or_else(|| "serve".into());
    let result = match cmd.as_str() {
        "migrate" => run_migrate().await,
        "serve" => run_serve().await,
        "print-openapi" => {
            run_print_openapi();
            Ok(())
        }
        other => {
            eprintln!(
                "unknown subcommand {other}; usage: pothos-heart [serve|migrate|print-openapi]"
            );
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        tracing::error!(error = %e, "fatal");
        std::process::exit(1);
    }
}

fn run_print_openapi() {
    use utoipa::OpenApi;
    let (_router, api) = routes::router_for_openapi().split_for_parts();
    let mut doc = openapi::ApiDoc::openapi();
    doc.merge(api);
    println!(
        "{}",
        serde_json::to_string_pretty(&doc).expect("openapi serialises")
    );
}

async fn run_migrate() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::var("DATABASE_URL")?;
    db::migrate(&url).await?;
    tracing::info!("migrations applied");
    Ok(())
}

async fn run_serve() -> Result<(), Box<dyn std::error::Error>> {
    let config = config::Config::from_env()?;
    let config::PothosFile {
        weights,
        label_language,
        judge_language,
    } = config::PothosFile::load(&config.weights_path)?;
    let pool = db::connect(&config.database_url).await?;
    // Without the current schema the routes and the sweeper could only fail.
    sqlx::query("SELECT 1 FROM pothos.applied_settings")
        .execute(&pool)
        .await
        .map_err(|e| {
            format!("cannot read pothos.applied_settings, which this version needs; run `migrate` first: {e}")
        })?;
    // Before the sweeper, so the judge starts on a cache that holds nothing
    // made under another set.
    let open = weights.open_categories();
    if let Some(reapplied) = db::settings::apply_open_categories(&pool, &open).await? {
        let previous = reapplied
            .previous
            .map_or_else(|| "none stored".to_string(), |set| format!("{set:?}"));
        tracing::info!(
            %previous,
            current = ?open,
            verdicts = reapplied.deleted,
            "the set of open categories changed; every verdict is cleared"
        );
    }
    let bind_addr = config.bind_addr.clone();
    let state = state::AppState {
        pool,
        config: Arc::new(config),
        weights: Arc::new(weights),
    };
    let concept_task = state.config.llm.as_ref().map(|llm| concepts::ConceptTask {
        client: llm::LlmClient::new(llm),
        label_language,
        max_per_tick: state.config.concept_max_per_tick,
        open: open.clone(),
    });
    // A per-tick cap of 0 turns the judge off.
    let judge_task = state
        .config
        .llm
        .as_ref()
        .filter(|_| state.config.judge_max_per_tick > 0)
        .map(|llm| judge::JudgeTask {
            client: llm::LlmClient::with_timeout(
                &llm.with_model(state.config.judge_model.as_deref()),
                LONG_CALL,
            ),
            language: judge_language,
            max_per_tick: state.config.judge_max_per_tick,
            open,
            max_memories_per_domain: state.config.judge_max_memories_per_domain,
        });
    match (&state.config.engine, state.config.sweep_interval) {
        (Some(engine), interval) if interval > std::time::Duration::ZERO => {
            let client = engine_client::EngineClient::new(engine);
            let models_on = concept_task.is_some();
            let views_on = client.has_views();
            tokio::spawn(sweeper::run_loop(
                state.pool.clone(),
                client,
                concept_task,
                judge_task,
                interval,
                state.config.views_rewalk,
            ));
            tracing::info!(every_secs = interval.as_secs(), engine = %engine.base_url, views = views_on, models = models_on, "mirror sweeper on");
            if !views_on {
                tracing::warn!(
                    "ENGINE_VIEWS_SECRET is not set: views are not read, and with none mirrored scores are geography only"
                );
            }
        }
        _ => tracing::info!(
            "mirror sweeper off (no ENGINE_* config or SWEEP_DISABLED); the model steps run only with it"
        ),
    }
    let app = routes::build_app(state);
    let listener = tokio::net::TcpListener::bind(&bind_addr).await?;
    tracing::info!(addr = %bind_addr, "pothos-heart listening");
    axum::serve(listener, app).await?;
    Ok(())
}
