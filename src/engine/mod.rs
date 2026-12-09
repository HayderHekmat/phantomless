pub mod http;

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

use crate::db::{Db, DbError, Job, Run};
use crate::engine::http::{HttpClient, HttpConfig, HttpError};
use crate::export::{WebhookPayload, deliver_webhook};

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("unknown template '{0}'")]
    UnknownTemplate(String),

    #[error("invalid template configuration: {0}")]
    InvalidConfig(String),

    #[error("HTTP error: {0}")]
    Http(#[from] HttpError),

    #[error("database error: {0}")]
    Db(#[from] DbError),

    #[error("template execution failed: {0}")]
    Execution(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplateMetadata {
    pub id: String,
    pub name: String,
    pub description: String,
    pub default_config: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct ExecutionContext {
    pub http: HttpClient,
    pub job_id: String,
    pub run_id: String,
}

#[async_trait]
pub trait Template: Send + Sync {
    fn metadata(&self) -> TemplateMetadata;

    fn validate_config(&self, config: &serde_json::Value) -> Result<(), EngineError>;

    async fn execute(
        &self,
        ctx: &ExecutionContext,
        config: &serde_json::Value,
    ) -> Result<Vec<serde_json::Value>, EngineError>;
}

#[derive(Clone)]
pub struct Engine {
    db: Db,
    templates: Arc<HashMap<String, Arc<dyn Template>>>,
    default_http: HttpConfig,
    concurrency: Arc<Semaphore>,
}

impl Engine {
    pub fn new(
        db: Db,
        templates: Vec<Arc<dyn Template>>,
        default_http: HttpConfig,
        max_concurrent_runs: usize,
    ) -> Self {
        let mut map = HashMap::with_capacity(templates.len());
        for tpl in templates {
            let id = tpl.metadata().id;
            map.insert(id, tpl);
        }

        Self {
            db,
            templates: Arc::new(map),
            default_http,
            concurrency: Arc::new(Semaphore::new(max_concurrent_runs.max(1))),
        }
    }

    pub fn list_templates(&self) -> Vec<TemplateMetadata> {
        let mut items: Vec<TemplateMetadata> =
            self.templates.values().map(|tpl| tpl.metadata()).collect();
        items.sort_by(|a, b| a.id.cmp(&b.id));
        items
    }

    pub fn validate_job_config(
        &self,
        template_id: &str,
        config: &serde_json::Value,
    ) -> Result<(), EngineError> {
        let tpl = self
            .templates
            .get(template_id)
            .ok_or_else(|| EngineError::UnknownTemplate(template_id.to_owned()))?;
        tpl.validate_config(config)
    }

    /// Creates a new `Run` record and executes the job end-to-end, returning the finished `Run`.
    pub async fn execute_job(&self, job: &Job) -> Result<Run, EngineError> {
        let run = self.db.create_run(&job.id).await?;
        self.execute_existing_run(job, &run.id).await
    }

    /// Creates a new `Run` record immediately and spawns execution in the background.
    pub async fn trigger_job_async(&self, job: Job) -> Result<Run, EngineError> {
        let run = self.db.create_run(&job.id).await?;
        let engine = self.clone();
        let run_id = run.id.clone();

        tokio::spawn(async move {
            if let Err(err) = engine.execute_existing_run(&job, &run_id).await {
                error!(job_id = %job.id, run_id = %run_id, error = %err, "background run failed");
            }
        });

        Ok(run)
    }

    pub async fn execute_existing_run(&self, job: &Job, run_id: &str) -> Result<Run, EngineError> {
        let _permit = self
            .concurrency
            .clone()
            .acquire_owned()
            .await
            .map_err(|err| EngineError::Execution(format!("scheduler closed: {err}")))?;

        let Some(tpl) = self.templates.get(&job.template) else {
            let msg = format!("unknown template '{}'", job.template);
            let run = self.db.fail_run(run_id, &msg).await?;
            return Ok(run);
        };

        let mut http_cfg = self.default_http.clone();
        if let Some(job_proxy) = job
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            http_cfg.proxy_url = Some(job_proxy.to_owned());
        }

        let http = match HttpClient::build(&http_cfg) {
            Ok(client) => client,
            Err(err) => {
                let msg = err.to_string();
                let run = self.db.fail_run(run_id, &msg).await?;
                return Ok(run);
            }
        };

        let ctx = ExecutionContext {
            http: http.clone(),
            job_id: job.id.clone(),
            run_id: run_id.to_owned(),
        };

        info!(job_id = %job.id, run_id, template = %job.template, "starting job run");

        match tpl.execute(&ctx, &job.config).await {
            Ok(results) => {
                self.db
                    .insert_run_results(run_id, &job.id, &results)
                    .await?;
                let item_count = i64::try_from(results.len()).unwrap_or(i64::MAX);
                let finished = self.db.complete_run(run_id, item_count).await?;
                info!(job_id = %job.id, run_id, item_count, "job run succeeded");

                if let Some(webhook_url) = job
                    .webhook_url
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let payload = WebhookPayload {
                        job_id: job.id.clone(),
                        job_name: job.name.clone(),
                        template: job.template.clone(),
                        run_id: finished.id.clone(),
                        status: finished.status.clone(),
                        started_at: finished.started_at.clone(),
                        finished_at: finished.finished_at.clone(),
                        item_count: finished.item_count,
                        results,
                    };

                    let status_note = match deliver_webhook(http.raw(), webhook_url, &payload, 2)
                        .await
                    {
                        Ok(code) => format!("delivered ({code})"),
                        Err(err) => {
                            warn!(job_id = %job.id, run_id, webhook_url, error = %err, "webhook delivery failed");
                            format!("failed: {err}")
                        }
                    };

                    let _ = self.db.set_run_webhook_status(run_id, &status_note).await;
                    return self.db.get_run(run_id).await.map_err(EngineError::from);
                }

                Ok(finished)
            }
            Err(err) => {
                let msg = err.to_string();
                warn!(job_id = %job.id, run_id, error = %msg, "job run failed");
                let failed = self.db.fail_run(run_id, &msg).await?;
                Ok(failed)
            }
        }
    }
}
