mod runner;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Context;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::runner::{
    FetchMode, FieldSpec, JobSpec, ProxyPool, RunOutcome, extract_rows, run_job, unix_now,
    validate_http_url,
};

const UI_HTML: &str = include_str!("ui.html");

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JobRecord {
    spec: JobSpec,
    last_run: Option<RunOutcome>,
    next_run_at: Option<u64>,
    #[serde(skip)]
    running: bool,
}

#[derive(Debug, Deserialize)]
struct CreateJobRequest {
    name: String,
    url: String,
    #[serde(default)]
    mode: FetchMode,
    #[serde(default)]
    item_selector: String,
    #[serde(default)]
    fields: Vec<FieldSpec>,
    #[serde(default)]
    interval_secs: u64,
    #[serde(default)]
    webhook_url: Option<String>,
    #[serde(default = "default_retries")]
    max_retries: u32,
}

fn default_retries() -> u32 {
    2
}

#[derive(Debug, Serialize)]
struct StatusResponse {
    proxy_count: usize,
    data_dir: String,
}

// ponytail: flat JSON file + per-job CSV files under `DATA_DIR` instead of SQLite/ORM.
// Ceiling: single-process writer; move to SQLite/Postgres if horizontal replicas or >1k jobs are needed.
struct AppState {
    jobs: RwLock<BTreeMap<String, JobRecord>>,
    proxies: ProxyPool,
    data_dir: PathBuf,
    id_seq: AtomicU64,
}

impl AppState {
    fn jobs_file(&self) -> PathBuf {
        self.data_dir.join("jobs.json")
    }

    fn csv_file(&self, id: &str) -> PathBuf {
        self.data_dir.join(format!("{id}.csv"))
    }

    fn next_id(&self) -> String {
        let seq = self.id_seq.fetch_add(1, Ordering::Relaxed);
        format!("{:x}-{:x}", unix_now(), seq)
    }

    async fn persist_jobs(&self) -> std::io::Result<()> {
        let snapshot: Vec<JobRecord> = {
            let guard = self.jobs.read().await;
            guard.values().cloned().collect()
        };
        let bytes = serde_json::to_vec_pretty(&snapshot).map_err(std::io::Error::other)?;
        let tmp = self.data_dir.join("jobs.json.tmp");
        tokio::fs::write(&tmp, bytes).await?;
        tokio::fs::rename(&tmp, self.jobs_file()).await
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let data_dir = PathBuf::from(std::env::var("DATA_DIR").unwrap_or_else(|_| "data".to_owned()));
    tokio::fs::create_dir_all(&data_dir)
        .await
        .with_context(|| format!("failed to create data dir {}", data_dir.display()))?;

    let jobs = load_jobs(&data_dir.join("jobs.json")).await?;
    let proxies = ProxyPool::from_env();
    let bind = std::env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".to_owned());

    let state = Arc::new(AppState {
        jobs: RwLock::new(jobs),
        proxies,
        data_dir,
        id_seq: AtomicU64::new(1),
    });

    spawn_scheduler(Arc::clone(&state));

    let app = Router::new()
        .route("/", get(|| async { Html(UI_HTML) }))
        .route("/api/status", get(get_status))
        .route("/api/jobs", get(list_jobs).post(create_job))
        .route("/api/jobs/{id}", delete(delete_job))
        .route("/api/jobs/{id}/run", post(trigger_run))
        .route("/api/jobs/{id}/toggle", post(toggle_job))
        .route("/api/jobs/{id}/csv", get(download_csv))
        .with_state(Arc::clone(&state));

    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .with_context(|| format!("failed to bind {bind}"))?;
    println!(
        "phantomless listening on http://{bind} (proxies: {})",
        state.proxies.len()
    );
    axum::serve(listener, app)
        .await
        .context("HTTP server failed")
}

async fn load_jobs(path: &PathBuf) -> anyhow::Result<BTreeMap<String, JobRecord>> {
    match tokio::fs::read(path).await {
        Ok(bytes) => {
            let records: Vec<JobRecord> = serde_json::from_slice(&bytes)
                .with_context(|| format!("failed to parse {}", path.display()))?;
            Ok(records
                .into_iter()
                .map(|r| (r.spec.id.clone(), r))
                .collect())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
    }
}

// ponytail: 1-second tick loop over fixed `interval_secs` instead of a cron parser crate.
// Ceiling: no calendar expressions (e.g. "Mondays 9am"); add `cron` crate if needed.
fn spawn_scheduler(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        loop {
            ticker.tick().await;
            let now = unix_now();
            let due_ids: Vec<String> = {
                let mut jobs = state.jobs.write().await;
                jobs.values_mut()
                    .filter_map(|rec| {
                        let due = rec.spec.enabled
                            && rec.spec.interval_secs > 0
                            && !rec.running
                            && rec.next_run_at.is_some_and(|t| now >= t);
                        if due {
                            rec.running = true;
                            rec.next_run_at = Some(now.saturating_add(rec.spec.interval_secs));
                            Some(rec.spec.id.clone())
                        } else {
                            None
                        }
                    })
                    .collect()
            };

            for id in due_ids {
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    let _ = execute_job(&st, &id, false).await;
                });
            }
        }
    });
}

async fn execute_job(state: &Arc<AppState>, id: &str, claim_running: bool) -> Option<RunOutcome> {
    let spec = {
        let mut jobs = state.jobs.write().await;
        let rec = jobs.get_mut(id)?;
        if claim_running {
            if rec.running {
                return rec.last_run.clone();
            }
            rec.running = true;
        }
        rec.spec.clone()
    };

    let outcome = match run_job(&spec, &state.proxies).await {
        Ok(output) => {
            if let Err(err) = tokio::fs::write(state.csv_file(id), &output.csv).await {
                RunOutcome {
                    error: Some(format!("failed to write CSV: {err}")),
                    ..output.outcome
                }
            } else {
                output.outcome
            }
        }
        Err(err) => RunOutcome {
            ran_at: unix_now(),
            duration_ms: 0,
            row_count: 0,
            used_proxy: None,
            webhook_delivered: None,
            error: Some(err.to_string()),
        },
    };

    {
        let mut jobs = state.jobs.write().await;
        if let Some(rec) = jobs.get_mut(id) {
            rec.running = false;
            rec.last_run = Some(outcome.clone());
        }
    }
    let _ = state.persist_jobs().await;
    Some(outcome)
}

async fn get_status(State(state): State<Arc<AppState>>) -> Json<StatusResponse> {
    Json(StatusResponse {
        proxy_count: state.proxies.len(),
        data_dir: state.data_dir.display().to_string(),
    })
}

async fn list_jobs(State(state): State<Arc<AppState>>) -> Json<Vec<JobRecord>> {
    let jobs = state.jobs.read().await;
    Json(jobs.values().cloned().collect())
}

async fn create_job(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CreateJobRequest>,
) -> Result<(StatusCode, Json<JobRecord>), (StatusCode, String)> {
    let name = req.name.trim().to_owned();
    if name.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "job name is required".to_owned()));
    }
    validate_http_url(&req.url).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    if let Some(ref wh) = req.webhook_url
        && !wh.trim().is_empty()
    {
        validate_http_url(wh).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    }
    // Validate CSS selectors up front against an empty document so bad jobs fail on creation.
    extract_rows("", None, &req.item_selector, &req.fields)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    let id = state.next_id();
    let next_run_at = (req.interval_secs > 0).then(|| unix_now().saturating_add(req.interval_secs));
    let record = JobRecord {
        spec: JobSpec {
            id: id.clone(),
            name,
            url: req.url.trim().to_owned(),
            mode: req.mode,
            item_selector: req.item_selector.trim().to_owned(),
            fields: req.fields,
            interval_secs: req.interval_secs,
            webhook_url: req.webhook_url.filter(|s| !s.trim().is_empty()),
            max_retries: req.max_retries.min(10),
            enabled: true,
        },
        last_run: None,
        next_run_at,
        running: false,
    };

    state.jobs.write().await.insert(id, record.clone());
    state
        .persist_jobs()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok((StatusCode::CREATED, Json(record)))
}

async fn trigger_run(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<RunOutcome>, (StatusCode, String)> {
    execute_job(&state, &id, true)
        .await
        .map(Json)
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("job '{id}' not found")))
}

async fn toggle_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<JobRecord>, (StatusCode, String)> {
    let updated = {
        let mut jobs = state.jobs.write().await;
        let Some(rec) = jobs.get_mut(&id) else {
            return Err((StatusCode::NOT_FOUND, format!("job '{id}' not found")));
        };
        rec.spec.enabled = !rec.spec.enabled;
        rec.next_run_at = (rec.spec.enabled && rec.spec.interval_secs > 0)
            .then(|| unix_now().saturating_add(rec.spec.interval_secs));
        rec.clone()
    };
    state
        .persist_jobs()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(updated))
}

async fn delete_job(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let removed = state.jobs.write().await.remove(&id);
    if removed.is_none() {
        return Err((StatusCode::NOT_FOUND, format!("job '{id}' not found")));
    }
    let _ = tokio::fs::remove_file(state.csv_file(&id)).await;
    state
        .persist_jobs()
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn download_csv(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Response, (StatusCode, String)> {
    if !state.jobs.read().await.contains_key(&id) {
        return Err((StatusCode::NOT_FOUND, format!("job '{id}' not found")));
    }
    let csv = tokio::fs::read_to_string(state.csv_file(&id))
        .await
        .map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                "no CSV yet — run the job first".to_owned(),
            )
        })?;

    let mut resp = csv.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    if let Ok(val) = HeaderValue::from_str(&format!("attachment; filename=\"{id}.csv\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, val);
    }
    Ok(resp)
}
