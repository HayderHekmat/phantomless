use std::collections::BTreeSet;
use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::time::sleep;
use tracing::{debug, warn};

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),

    #[error("CSV serialization failed: {0}")]
    Csv(#[from] csv::Error),

    #[error("UTF-8 conversion failed: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),

    #[error("webhook POST to {url} failed after {attempts} attempt(s): {message}")]
    WebhookFailed {
        url: String,
        attempts: usize,
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookPayload {
    pub job_id: String,
    pub job_name: String,
    pub template: String,
    pub run_id: String,
    pub status: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub item_count: i64,
    pub results: Vec<serde_json::Value>,
}

/// Serializes extracted results to pretty-printed JSON.
pub fn results_to_json(results: &[serde_json::Value]) -> Result<String, ExportError> {
    Ok(serde_json::to_string_pretty(results)?)
}

/// Serializes extracted JSON results to RFC 4180 CSV with deterministic column ordering.
pub fn results_to_csv(results: &[serde_json::Value]) -> Result<String, ExportError> {
    if results.is_empty() {
        return Ok(String::new());
    }

    let mut key_set = BTreeSet::new();
    let mut has_non_object = false;

    for item in results {
        if let Some(obj) = item.as_object() {
            for key in obj.keys() {
                key_set.insert(key.clone());
            }
        } else {
            has_non_object = true;
        }
    }

    let mut headers: Vec<String> = key_set.into_iter().collect();
    if has_non_object && !headers.iter().any(|h| h == "value") {
        headers.push("value".to_owned());
    }

    let mut writer = csv::Writer::from_writer(Vec::new());
    writer.write_record(&headers)?;

    for item in results {
        let row: Vec<String> = match item.as_object() {
            Some(obj) => headers
                .iter()
                .map(|key| obj.get(key).map(json_value_to_cell).unwrap_or_default())
                .collect(),
            None => headers
                .iter()
                .map(|key| {
                    if key == "value" {
                        json_value_to_cell(item)
                    } else {
                        String::new()
                    }
                })
                .collect(),
        };
        writer.write_record(&row)?;
    }

    let bytes = writer.into_inner().map_err(|err| {
        ExportError::Csv(csv::Error::from(std::io::Error::other(err.to_string())))
    })?;

    Ok(String::from_utf8(bytes)?)
}

fn json_value_to_cell(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Delivers a JSON webhook POST with bounded exponential-backoff retries on 5xx, 429, or network errors.
pub async fn deliver_webhook(
    client: &Client,
    url: &str,
    payload: &WebhookPayload,
    max_retries: usize,
) -> Result<u16, ExportError> {
    let total_attempts = max_retries + 1;
    let mut last_error = String::new();

    for attempt in 1..=total_attempts {
        debug!(url, attempt, total_attempts, "delivering webhook");

        match client
            .post(url)
            .header("X-Phantomless-Event", "run.completed")
            .json(payload)
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(status.as_u16());
                }

                last_error = format!("HTTP {status}");
                let retryable = status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
                if retryable && attempt < total_attempts {
                    warn!(url, status = status.as_u16(), attempt, "retrying webhook");
                    backoff(attempt).await;
                    continue;
                }

                return Err(ExportError::WebhookFailed {
                    url: url.to_owned(),
                    attempts: attempt,
                    message: last_error,
                });
            }
            Err(err) => {
                last_error = err.to_string();
                if attempt < total_attempts {
                    warn!(url, attempt, error = %err, "webhook network error; retrying");
                    backoff(attempt).await;
                    continue;
                }

                return Err(ExportError::WebhookFailed {
                    url: url.to_owned(),
                    attempts: attempt,
                    message: last_error,
                });
            }
        }
    }

    Err(ExportError::WebhookFailed {
        url: url.to_owned(),
        attempts: total_attempts,
        message: last_error,
    })
}

async fn backoff(attempt: usize) {
    let shift = u32::try_from(attempt.saturating_sub(1)).unwrap_or(0).min(5);
    let delay_ms = 400u64.saturating_mul(1u64 << shift);
    sleep(Duration::from_millis(delay_ms)).await;
}
