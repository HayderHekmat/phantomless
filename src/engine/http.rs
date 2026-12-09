use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::{Client, Proxy, StatusCode};
use thiserror::Error;
use tokio::time::sleep;
use tracing::{debug, warn};

pub const DEFAULT_USER_AGENT: &str =
    "Phantomless/0.1 (+https://github.com/HayderHekmat/phantomless)";
const DEFAULT_MAX_BODY_BYTES: usize = 5 * 1024 * 1024; // 5 MiB

#[derive(Debug, Error)]
pub enum HttpError {
    #[error("invalid proxy URL '{url}': {source}")]
    InvalidProxy {
        url: String,
        #[source]
        source: reqwest::Error,
    },

    #[error("failed to build HTTP client: {0}")]
    ClientBuild(#[from] reqwest::Error),

    #[error("request to {url} failed after {attempts} attempt(s): {message}")]
    RequestFailed {
        url: String,
        attempts: usize,
        message: String,
    },

    #[error("response from {url} exceeded {limit} byte limit")]
    BodyTooLarge { url: String, limit: usize },
}

#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub user_agent: String,
    pub proxy_url: Option<String>,
    pub max_retries: usize,
    pub retry_backoff_ms: u64,
    pub max_body_bytes: usize,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(15),
            connect_timeout: Duration::from_secs(10),
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            proxy_url: None,
            max_retries: 2,
            retry_backoff_ms: 300,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub final_url: String,
    pub status: u16,
    pub content_type: Option<String>,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct HttpClient {
    client: Client,
    max_retries: usize,
    retry_backoff_ms: u64,
    max_body_bytes: usize,
}

impl HttpClient {
    pub fn build(config: &HttpConfig) -> Result<Self, HttpError> {
        let mut builder = Client::builder()
            .user_agent(&config.user_agent)
            .timeout(config.timeout)
            .connect_timeout(config.connect_timeout)
            .redirect(Policy::limited(5))
            .pool_max_idle_per_host(8);

        if let Some(proxy_url) = config
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let proxy = Proxy::all(proxy_url).map_err(|source| HttpError::InvalidProxy {
                url: proxy_url.to_owned(),
                source,
            })?;
            builder = builder.proxy(proxy);
        }

        let client = builder.build()?;

        Ok(Self {
            client,
            max_retries: config.max_retries,
            retry_backoff_ms: config.retry_backoff_ms,
            max_body_bytes: config.max_body_bytes,
        })
    }

    pub fn raw(&self) -> &Client {
        &self.client
    }

    /// Fetches a URL via HTTP GET with bounded retries on transient errors, 429, and 5xx statuses.
    pub async fn get_text(&self, url: &str) -> Result<HttpResponse, HttpError> {
        let total_attempts = self.max_retries + 1;
        let mut last_error = String::new();

        for attempt in 1..=total_attempts {
            debug!(url, attempt, total_attempts, "fetching URL");

            match self.client.get(url).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let final_url = resp.url().to_string();
                    let content_type = resp
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);

                    if should_retry_status(status) && attempt < total_attempts {
                        last_error = format!("HTTP {status}");
                        warn!(
                            url,
                            status = status.as_u16(),
                            attempt,
                            "retryable HTTP status"
                        );
                        self.backoff(attempt).await;
                        continue;
                    }

                    if !status.is_success() {
                        return Err(HttpError::RequestFailed {
                            url: final_url,
                            attempts: attempt,
                            message: format!("HTTP {status}"),
                        });
                    }

                    if let Some(len) = resp.content_length()
                        && usize::try_from(len).is_ok_and(|n| n > self.max_body_bytes)
                    {
                        return Err(HttpError::BodyTooLarge {
                            url: final_url,
                            limit: self.max_body_bytes,
                        });
                    }

                    let bytes = resp.bytes().await.map_err(|err| HttpError::RequestFailed {
                        url: final_url.clone(),
                        attempts: attempt,
                        message: err.to_string(),
                    })?;

                    if bytes.len() > self.max_body_bytes {
                        return Err(HttpError::BodyTooLarge {
                            url: final_url,
                            limit: self.max_body_bytes,
                        });
                    }

                    let body = String::from_utf8_lossy(&bytes).into_owned();
                    return Ok(HttpResponse {
                        final_url,
                        status: status.as_u16(),
                        content_type,
                        body,
                    });
                }
                Err(err) => {
                    last_error = err.to_string();
                    let retryable = err.is_timeout() || err.is_connect() || err.is_request();
                    if retryable && attempt < total_attempts {
                        warn!(url, attempt, error = %err, "transient HTTP error; retrying");
                        self.backoff(attempt).await;
                        continue;
                    }
                    return Err(HttpError::RequestFailed {
                        url: url.to_owned(),
                        attempts: attempt,
                        message: last_error,
                    });
                }
            }
        }

        Err(HttpError::RequestFailed {
            url: url.to_owned(),
            attempts: total_attempts,
            message: last_error,
        })
    }

    async fn backoff(&self, attempt: usize) {
        let shift = u32::try_from(attempt.saturating_sub(1)).unwrap_or(0).min(6);
        let delay_ms = self.retry_backoff_ms.saturating_mul(1u64 << shift);
        sleep(Duration::from_millis(delay_ms)).await;
    }
}

fn should_retry_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.is_server_error()
}
