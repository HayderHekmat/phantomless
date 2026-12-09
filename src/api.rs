use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;

use crate::db::{CreateJob, Db, DbError, Job, Run, RunResult};
use crate::engine::{Engine, EngineError};
use crate::export::{ExportError, results_to_csv, results_to_json};

const EMBEDDED_UI: &str = include_str!("ui.html");

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub engine: Engine,
}

#[derive(Debug)]
pub enum ApiError {
    BadRequest(String),
    NotFound(String),
    Internal(String),
}

impl From<DbError> for ApiError {
    fn from(err: DbError) -> Self {
        match err {
            DbError::NotFound(msg) => Self::NotFound(msg),
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<EngineError> for ApiError {
    fn from(err: EngineError) -> Self {
        match err {
            EngineError::UnknownTemplate(msg) | EngineError::InvalidConfig(msg) => {
                Self::BadRequest(msg)
            }
            EngineError::Db(db_err) => db_err.into(),
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<ExportError> for ApiError {
    fn from(err: ExportError) -> Self {
        Self::Internal(err.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
            Self::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
            Self::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(ui_index))
        .route("/health", get(health))
        .route("/api/templates", get(list_templates))
        .route("/api/jobs", get(list_jobs).post(create_job))
        .route("/api/jobs/{id}", get(get_job).delete(delete_job))
        .route("/api/jobs/{id}/run", post(run_job))
        .route("/api/jobs/{id}/toggle", post(toggle_job))
        .route("/api/jobs/{id}/runs", get(list_job_runs))
        .route("/api/runs/{run_id}", get(get_run_detail))
        .route("/api/runs/{run_id}/export", get(export_run))
        .with_state(state)
}

async fn ui_index() -> Html<&'static str> {
    Html(EMBEDDED_UI)
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let templates: Vec<String> = state
        .engine
        .list_templates()
        .into_iter()
        .map(|t| t.id)
        .collect();
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "templates": templates,
    }))
}

async fn list_templates(State(state): State<AppState>) -> impl IntoResponse {
    Json(state.engine.list_templates())
}

async fn list_jobs(State(state): State<AppState>) -> Result<impl IntoResponse, ApiError> {
    let jobs = state.db.list_jobs_with_latest_run().await?;
    Ok(Json(jobs))
}

#[derive(Debug, Deserialize)]
struct CreateJobRequest {
    name: String,
    template: String,
    config: serde_json::Value,
    #[serde(default)]
    schedule_seconds: Option<i64>,
    #[serde(default)]
    webhook_url: Option<String>,
    #[serde(default)]
    proxy_url: Option<String>,
    #[serde(default = "default_enabled")]
    enabled: bool,
}

fn default_enabled() -> bool {
    true
}

async fn create_job(
    State(state): State<AppState>,
    Json(req): Json<CreateJobRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let name = req.name.trim().to_owned();
    if name.is_empty() {
        return Err(ApiError::BadRequest("job name cannot be empty".to_owned()));
    }

    let template = req.template.trim().to_owned();
    state.engine.validate_job_config(&template, &req.config)?;

    if let Some(secs) = req.schedule_seconds
        && secs < 10
    {
        return Err(ApiError::BadRequest(
            "schedule_seconds must be at least 10 seconds".to_owned(),
        ));
    }

    let webhook_url = normalize_optional_http_url(req.webhook_url, "webhook_url")?;
    let proxy_url = normalize_optional_proxy_url(req.proxy_url)?;

    let job = state
        .db
        .create_job(CreateJob {
            name,
            template,
            config: req.config,
            schedule_seconds: req.schedule_seconds,
            webhook_url,
            proxy_url,
            enabled: req.enabled,
        })
        .await?;

    Ok((StatusCode::CREATED, Json(job)))
}

#[derive(Debug, Serialize)]
struct JobDetailResponse {
    job: Job,
    runs: Vec<Run>,
}

async fn get_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let job = state.db.get_job(&id).await?;
    let runs = state.db.list_runs_for_job(&id, 20).await?;
    Ok(Json(JobDetailResponse { job, runs }))
}

#[derive(Debug, Default, Deserialize)]
struct RunJobQuery {
    #[serde(default)]
    sync: bool,
}

async fn run_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<RunJobQuery>,
) -> Result<Response, ApiError> {
    let job = state.db.get_job(&id).await?;
    if query.sync {
        let run = state.engine.execute_job(&job).await?;
        Ok((StatusCode::OK, Json(run)).into_response())
    } else {
        let run = state.engine.trigger_job_async(job).await?;
        Ok((StatusCode::ACCEPTED, Json(run)).into_response())
    }
}

async fn toggle_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let job = state.db.toggle_job(&id).await?;
    Ok(Json(job))
}

async fn delete_job(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    state.db.delete_job(&id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_job_runs(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let _ = state.db.get_job(&id).await?;
    let runs = state.db.list_runs_for_job(&id, 50).await?;
    Ok(Json(runs))
}

#[derive(Debug, Serialize)]
struct RunDetailResponse {
    run: Run,
    results: Vec<RunResult>,
}

async fn get_run_detail(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let run = state.db.get_run(&run_id).await?;
    let results = state.db.list_results_for_run(&run_id).await?;
    Ok(Json(RunDetailResponse { run, results }))
}

#[derive(Debug, Default, Deserialize)]
struct ExportQuery {
    #[serde(default)]
    format: Option<String>,
}

async fn export_run(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
    Query(query): Query<ExportQuery>,
) -> Result<Response, ApiError> {
    let _run = state.db.get_run(&run_id).await?;
    let rows = state.db.list_results_for_run(&run_id).await?;
    let items: Vec<serde_json::Value> = rows.into_iter().map(|r| r.data).collect();

    let fmt = query
        .format
        .as_deref()
        .unwrap_or("json")
        .trim()
        .to_ascii_lowercase();

    let mut headers = HeaderMap::new();
    match fmt.as_str() {
        "csv" => {
            let body = results_to_csv(&items)?;
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/csv; charset=utf-8"),
            );
            let disp = format!("attachment; filename=\"phantomless-{run_id}.csv\"");
            if let Ok(val) = HeaderValue::from_str(&disp) {
                headers.insert(header::CONTENT_DISPOSITION, val);
            }
            Ok((StatusCode::OK, headers, body).into_response())
        }
        "json" => {
            let body = results_to_json(&items)?;
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            );
            let disp = format!("attachment; filename=\"phantomless-{run_id}.json\"");
            if let Ok(val) = HeaderValue::from_str(&disp) {
                headers.insert(header::CONTENT_DISPOSITION, val);
            }
            Ok((StatusCode::OK, headers, body).into_response())
        }
        other => Err(ApiError::BadRequest(format!(
            "unsupported export format '{other}' (expected 'json' or 'csv')"
        ))),
    }
}

fn normalize_optional_http_url(
    raw: Option<String>,
    field: &str,
) -> Result<Option<String>, ApiError> {
    let Some(s) = raw.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };

    let parsed = Url::parse(&s)
        .map_err(|err| ApiError::BadRequest(format!("invalid {field} '{s}': {err}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::BadRequest(format!(
            "{field} must use http:// or https://"
        )));
    }
    Ok(Some(s))
}

fn normalize_optional_proxy_url(raw: Option<String>) -> Result<Option<String>, ApiError> {
    let Some(s) = raw.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };

    let parsed = Url::parse(&s)
        .map_err(|err| ApiError::BadRequest(format!("invalid proxy_url '{s}': {err}")))?;
    if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h") {
        return Err(ApiError::BadRequest(
            "proxy_url must use http://, https://, socks5://, or socks5h://".to_owned(),
        ));
    }
    Ok(Some(s))
}
