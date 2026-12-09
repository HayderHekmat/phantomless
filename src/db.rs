use std::path::Path;
use std::str::FromStr;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{FromRow, SqlitePool};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),

    #[error("migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),

    #[error("failed to create database directory: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("record not found: {0}")]
    NotFound(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub template: String,
    pub config: serde_json::Value,
    pub schedule_seconds: Option<i64>,
    pub webhook_url: Option<String>,
    pub proxy_url: Option<String>,
    pub enabled: bool,
    pub next_run_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobWithLatestRun {
    #[serde(flatten)]
    pub job: Job,
    pub latest_run: Option<Run>,
}

#[derive(Debug, Clone)]
pub struct CreateJob {
    pub name: String,
    pub template: String,
    pub config: serde_json::Value,
    pub schedule_seconds: Option<i64>,
    pub webhook_url: Option<String>,
    pub proxy_url: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Succeeded,
    Failed,
}

impl RunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Run {
    pub id: String,
    pub job_id: String,
    pub status: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub item_count: i64,
    pub error: Option<String>,
    pub webhook_status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunResult {
    pub id: i64,
    pub run_id: String,
    pub job_id: String,
    pub data: serde_json::Value,
    pub created_at: String,
}

#[derive(Debug, FromRow)]
struct JobRow {
    id: String,
    name: String,
    template: String,
    config_json: String,
    schedule_seconds: Option<i64>,
    webhook_url: Option<String>,
    proxy_url: Option<String>,
    enabled: i64,
    next_run_at: Option<String>,
    created_at: String,
    updated_at: String,
}

impl TryFrom<JobRow> for Job {
    type Error = DbError;

    fn try_from(row: JobRow) -> Result<Self, Self::Error> {
        let config: serde_json::Value = serde_json::from_str(&row.config_json)?;
        Ok(Self {
            id: row.id,
            name: row.name,
            template: row.template,
            config,
            schedule_seconds: row.schedule_seconds,
            webhook_url: row.webhook_url,
            proxy_url: row.proxy_url,
            enabled: row.enabled != 0,
            next_run_at: row.next_run_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(Debug, FromRow)]
struct RunResultRow {
    id: i64,
    run_id: String,
    job_id: String,
    data_json: String,
    created_at: String,
}

impl TryFrom<RunResultRow> for RunResult {
    type Error = DbError;

    fn try_from(row: RunResultRow) -> Result<Self, Self::Error> {
        let data: serde_json::Value = serde_json::from_str(&row.data_json)?;
        Ok(Self {
            id: row.id,
            run_id: row.run_id,
            job_id: row.job_id,
            data,
            created_at: row.created_at,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Db {
    pool: SqlitePool,
}

impl Db {
    /// Connects to SQLite at `database_url` (e.g. `sqlite://./data/phantomless.db` or `sqlite::memory:`),
    /// auto-creating parent directories and the database file when needed, and runs embedded migrations.
    pub async fn connect(database_url: &str) -> Result<Self, DbError> {
        ensure_sqlite_parent_dir(database_url)?;

        let options = SqliteConnectOptions::from_str(database_url)?
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal);

        let max_conns = if database_url.contains(":memory:") {
            1
        } else {
            8
        };

        let pool = SqlitePoolOptions::new()
            .max_connections(max_conns)
            .connect_with(options)
            .await?;

        sqlx::migrate!("./migrations").run(&pool).await?;

        Ok(Self { pool })
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn create_job(&self, input: CreateJob) -> Result<Job, DbError> {
        let id = Uuid::new_v4().to_string();
        let now = Timestamp::now();
        let now_str = now.to_string();
        let config_json = serde_json::to_string(&input.config)?;

        let next_run_at = match (input.enabled, input.schedule_seconds) {
            (true, Some(secs)) if secs > 0 => now
                .checked_add(SignedDuration::from_secs(secs))
                .ok()
                .map(|t| t.to_string()),
            _ => None,
        };

        sqlx::query(
            r#"
            INSERT INTO jobs (
                id, name, template, config_json, schedule_seconds,
                webhook_url, proxy_url, enabled, next_run_at, created_at, updated_at
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            "#,
        )
        .bind(&id)
        .bind(&input.name)
        .bind(&input.template)
        .bind(&config_json)
        .bind(input.schedule_seconds)
        .bind(&input.webhook_url)
        .bind(&input.proxy_url)
        .bind(i64::from(input.enabled))
        .bind(&next_run_at)
        .bind(&now_str)
        .bind(&now_str)
        .execute(&self.pool)
        .await?;

        self.get_job(&id).await
    }

    pub async fn get_job(&self, id: &str) -> Result<Job, DbError> {
        let row = sqlx::query_as::<_, JobRow>(
            r#"
            SELECT id, name, template, config_json, schedule_seconds,
                   webhook_url, proxy_url, enabled, next_run_at, created_at, updated_at
            FROM jobs
            WHERE id = ?1
            "#,
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| DbError::NotFound(format!("job {id}")))?;

        row.try_into()
    }

    pub async fn list_jobs(&self) -> Result<Vec<Job>, DbError> {
        let rows = sqlx::query_as::<_, JobRow>(
            r#"
            SELECT id, name, template, config_json, schedule_seconds,
                   webhook_url, proxy_url, enabled, next_run_at, created_at, updated_at
            FROM jobs
            ORDER BY created_at DESC
            "#,
        )
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(Job::try_from).collect()
    }

    pub async fn list_jobs_with_latest_run(&self) -> Result<Vec<JobWithLatestRun>, DbError> {
        let jobs = self.list_jobs().await?;
        let mut out = Vec::with_capacity(jobs.len());
        for job in jobs {
            let latest_run = self.latest_run_for_job(&job.id).await?;
            out.push(JobWithLatestRun { job, latest_run });
        }
        Ok(out)
    }

    pub async fn toggle_job(&self, id: &str) -> Result<Job, DbError> {
        let existing = self.get_job(id).await?;
        let new_enabled = !existing.enabled;
        let now = Timestamp::now();
        let now_str = now.to_string();
        let next_run_at = match (new_enabled, existing.schedule_seconds) {
            (true, Some(secs)) if secs > 0 => now
                .checked_add(SignedDuration::from_secs(secs))
                .ok()
                .map(|t| t.to_string()),
            _ => None,
        };

        sqlx::query(
            r#"
            UPDATE jobs
            SET enabled = ?1, next_run_at = ?2, updated_at = ?3
            WHERE id = ?4
            "#,
        )
        .bind(i64::from(new_enabled))
        .bind(&next_run_at)
        .bind(&now_str)
        .bind(id)
        .execute(&self.pool)
        .await?;

        self.get_job(id).await
    }

    pub async fn delete_job(&self, id: &str) -> Result<(), DbError> {
        let result = sqlx::query("DELETE FROM jobs WHERE id = ?1")
            .bind(id)
            .execute(&self.pool)
            .await?;

        if result.rows_affected() == 0 {
            return Err(DbError::NotFound(format!("job {id}")));
        }

        Ok(())
    }

    pub async fn due_jobs(&self, now_rfc3339: &str) -> Result<Vec<Job>, DbError> {
        let rows = sqlx::query_as::<_, JobRow>(
            r#"
            SELECT id, name, template, config_json, schedule_seconds,
                   webhook_url, proxy_url, enabled, next_run_at, created_at, updated_at
            FROM jobs
            WHERE enabled = 1
              AND schedule_seconds IS NOT NULL
              AND schedule_seconds > 0
              AND next_run_at IS NOT NULL
              AND next_run_at <= ?1
            ORDER BY next_run_at ASC
            "#,
        )
        .bind(now_rfc3339)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(Job::try_from).collect()
    }

    pub async fn advance_job_schedule(&self, job: &Job) -> Result<(), DbError> {
        let Some(secs) = job.schedule_seconds.filter(|&s| s > 0) else {
            return Ok(());
        };
        let now = Timestamp::now();
        let next = now
            .checked_add(SignedDuration::from_secs(secs))
            .unwrap_or(now)
            .to_string();
        let now_str = now.to_string();

        sqlx::query(
            r#"
            UPDATE jobs
            SET next_run_at = ?1, updated_at = ?2
            WHERE id = ?3
            "#,
        )
        .bind(&next)
        .bind(&now_str)
        .bind(&job.id)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    pub async fn create_run(&self, job_id: &str) -> Result<Run, DbError> {
        let id = Uuid::new_v4().to_string();
        let started_at = Timestamp::now().to_string();

        sqlx::query(
            r#"
            INSERT INTO runs (id, job_id, status, started_at, item_count)
            VALUES (?1, ?2, ?3, ?4, 0)
            "#,
        )
        .bind(&id)
        .bind(job_id)
        .bind(RunStatus::Running.as_str())
        .bind(&started_at)
        .execute(&self.pool)
        .await?;

        self.get_run(&id).await
    }

    pub async fn complete_run(&self, run_id: &str, item_count: i64) -> Result<Run, DbError> {
        let finished_at = Timestamp::now().to_string();

        sqlx::query(
            r#"
            UPDATE runs
            SET status = ?1, finished_at = ?2, item_count = ?3, error = NULL
            WHERE id = ?4
            "#,
        )
        .bind(RunStatus::Succeeded.as_str())
        .bind(&finished_at)
        .bind(item_count)
        .bind(run_id)
        .execute(&self.pool)
        .await?;

        self.get_run(run_id).await
    }

    pub async fn fail_run(&self, run_id: &str, error_msg: &str) -> Result<Run, DbError> {
        let finished_at = Timestamp::now().to_string();

        sqlx::query(
            r#"
            UPDATE runs
            SET status = ?1, finished_at = ?2, error = ?3
            WHERE id = ?4
            "#,
        )
        .bind(RunStatus::Failed.as_str())
        .bind(&finished_at)
        .bind(error_msg)
        .bind(run_id)
        .execute(&self.pool)
        .await?;

        self.get_run(run_id).await
    }

    pub async fn set_run_webhook_status(&self, run_id: &str, status: &str) -> Result<(), DbError> {
        sqlx::query("UPDATE runs SET webhook_status = ?1 WHERE id = ?2")
            .bind(status)
            .bind(run_id)
            .execute(&self.pool)
            .await?;

        Ok(())
    }

    pub async fn get_run(&self, run_id: &str) -> Result<Run, DbError> {
        sqlx::query_as::<_, Run>(
            r#"
            SELECT id, job_id, status, started_at, finished_at, item_count, error, webhook_status
            FROM runs
            WHERE id = ?1
            "#,
        )
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| DbError::NotFound(format!("run {run_id}")))
    }

    pub async fn latest_run_for_job(&self, job_id: &str) -> Result<Option<Run>, DbError> {
        let run = sqlx::query_as::<_, Run>(
            r#"
            SELECT id, job_id, status, started_at, finished_at, item_count, error, webhook_status
            FROM runs
            WHERE job_id = ?1
            ORDER BY started_at DESC
            LIMIT 1
            "#,
        )
        .bind(job_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(run)
    }

    pub async fn list_runs_for_job(&self, job_id: &str, limit: i64) -> Result<Vec<Run>, DbError> {
        let runs = sqlx::query_as::<_, Run>(
            r#"
            SELECT id, job_id, status, started_at, finished_at, item_count, error, webhook_status
            FROM runs
            WHERE job_id = ?1
            ORDER BY started_at DESC
            LIMIT ?2
            "#,
        )
        .bind(job_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;

        Ok(runs)
    }

    pub async fn insert_run_results(
        &self,
        run_id: &str,
        job_id: &str,
        items: &[serde_json::Value],
    ) -> Result<(), DbError> {
        if items.is_empty() {
            return Ok(());
        }

        let created_at = Timestamp::now().to_string();
        let mut tx = self.pool.begin().await?;

        for item in items {
            let data_json = serde_json::to_string(item)?;
            sqlx::query(
                r#"
                INSERT INTO run_results (run_id, job_id, data_json, created_at)
                VALUES (?1, ?2, ?3, ?4)
                "#,
            )
            .bind(run_id)
            .bind(job_id)
            .bind(&data_json)
            .bind(&created_at)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    pub async fn list_results_for_run(&self, run_id: &str) -> Result<Vec<RunResult>, DbError> {
        let rows = sqlx::query_as::<_, RunResultRow>(
            r#"
            SELECT id, run_id, job_id, data_json, created_at
            FROM run_results
            WHERE run_id = ?1
            ORDER BY id ASC
            "#,
        )
        .bind(run_id)
        .fetch_all(&self.pool)
        .await?;

        rows.into_iter().map(RunResult::try_from).collect()
    }
}

fn ensure_sqlite_parent_dir(database_url: &str) -> Result<(), DbError> {
    if database_url.contains(":memory:") {
        return Ok(());
    }

    let raw_path = database_url
        .strip_prefix("sqlite://")
        .or_else(|| database_url.strip_prefix("sqlite:"))
        .unwrap_or(database_url);

    let path_without_query = raw_path.split('?').next().unwrap_or(raw_path);
    if path_without_query.is_empty() {
        return Ok(());
    }

    let path = Path::new(path_without_query);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    Ok(())
}
