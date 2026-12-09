use std::env;
use std::time::Duration;

use anyhow::{Context, Result};
use jiff::Timestamp;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use phantomless::api::{AppState, router};
use phantomless::db::Db;
use phantomless::engine::Engine;
use phantomless::engine::http::HttpConfig;
use phantomless::templates::builtin_templates;

const DEFAULT_BIND_ADDR: &str = "0.0.0.0:3000";
const DEFAULT_DATABASE_URL: &str = "sqlite://./data/phantomless.db";
const SCHEDULER_POLL_INTERVAL_SECS: u64 = 5;

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("phantomless=info,sqlx=warn"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let bind_addr = env::var("BIND_ADDR").unwrap_or_else(|_| DEFAULT_BIND_ADDR.to_owned());
    let database_url = env::var("DATABASE_URL").unwrap_or_else(|_| DEFAULT_DATABASE_URL.to_owned());

    let http_timeout_secs: u64 = env::var("HTTP_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15);

    let max_concurrent_runs: usize = env::var("MAX_CONCURRENT_RUNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8);

    let proxy_url = env::var("PROXY_URL")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());

    let db = Db::connect(&database_url)
        .await
        .with_context(|| format!("failed to initialize SQLite database at '{database_url}'"))?;

    let http_cfg = HttpConfig {
        timeout: Duration::from_secs(http_timeout_secs),
        proxy_url,
        ..HttpConfig::default()
    };

    let engine = Engine::new(
        db.clone(),
        builtin_templates(),
        http_cfg,
        max_concurrent_runs,
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let scheduler_handle =
        tokio::spawn(run_scheduler_loop(db.clone(), engine.clone(), shutdown_rx));

    let app = router(AppState { db, engine });
    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("failed to bind HTTP server on '{bind_addr}'"))?;

    info!(
        addr = %bind_addr,
        database = %database_url,
        "Phantomless v{} listening",
        env!("CARGO_PKG_VERSION")
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("HTTP server error")?;

    let _ = shutdown_tx.send(true);
    let _ = scheduler_handle.await;
    info!("Phantomless shut down cleanly");

    Ok(())
}

async fn run_scheduler_loop(db: Db, engine: Engine, mut shutdown: watch::Receiver<bool>) {
    let mut ticker = tokio::time::interval(Duration::from_secs(SCHEDULER_POLL_INTERVAL_SECS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let now = Timestamp::now().to_string();
                match db.due_jobs(&now).await {
                    Ok(jobs) => {
                        for job in jobs {
                            if let Err(err) = db.advance_job_schedule(&job).await {
                                warn!(job_id = %job.id, error = %err, "failed to advance job schedule");
                                continue;
                            }
                            info!(job_id = %job.id, name = %job.name, "scheduler triggering due job");
                            if let Err(err) = engine.trigger_job_async(job).await {
                                error!(error = %err, "scheduler failed to trigger job");
                            }
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "scheduler failed to query due jobs");
                    }
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    info!("background scheduler stopping");
                    break;
                }
            }
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            error!(error = %err, "failed to install Ctrl+C handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                error!(error = %err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
