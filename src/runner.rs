use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::Client;
use scraper::{ElementRef, Html, Selector};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::process::Command;
use tokio::time::sleep;

#[derive(Debug, Error)]
pub enum RunnerError {
    #[error("invalid URL (must start with http:// or https://): {0}")]
    InvalidUrl(String),
    #[error("invalid CSS selector '{selector}': {reason}")]
    InvalidSelector { selector: String, reason: String },
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("HTTP status {0}")]
    HttpStatus(u16),
    #[error("headless browser failed: {0}")]
    Browser(String),
    #[error("webhook failed after retries: {0}")]
    Webhook(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FetchMode {
    #[default]
    Http,
    Browser,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldSpec {
    pub name: String,
    pub selector: String,
    #[serde(default)]
    pub attr: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub mode: FetchMode,
    #[serde(default)]
    pub item_selector: String,
    #[serde(default)]
    pub fields: Vec<FieldSpec>,
    #[serde(default)]
    pub interval_secs: u64,
    #[serde(default)]
    pub webhook_url: Option<String>,
    #[serde(default = "default_retries")]
    pub max_retries: u32,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_retries() -> u32 {
    2
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOutcome {
    pub ran_at: u64,
    pub duration_ms: u64,
    pub row_count: usize,
    pub used_proxy: Option<String>,
    pub webhook_delivered: Option<bool>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrapeOutput {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub csv: String,
    pub outcome: RunOutcome,
}

/// Optional round-robin proxy pool populated from `PROXY_URLS` (comma-separated).
/// Self-hosted runs work with an empty pool; managed cloud sets `PROXY_URLS`.
#[derive(Debug, Default)]
pub struct ProxyPool {
    proxies: Vec<String>,
    cursor: AtomicUsize,
}

impl ProxyPool {
    pub fn from_csv(raw: &str) -> Self {
        let proxies = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        Self {
            proxies,
            cursor: AtomicUsize::new(0),
        }
    }

    pub fn from_env() -> Self {
        std::env::var("PROXY_URLS")
            .map(|v| Self::from_csv(&v))
            .unwrap_or_default()
    }

    pub fn next(&self) -> Option<&str> {
        if self.proxies.is_empty() {
            return None;
        }
        let idx = self.cursor.fetch_add(1, Ordering::Relaxed) % self.proxies.len();
        self.proxies.get(idx).map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.proxies.len()
    }
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn validate_http_url(url: &str) -> Result<(), RunnerError> {
    let trimmed = url.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Ok(())
    } else {
        Err(RunnerError::InvalidUrl(trimmed.to_owned()))
    }
}

pub async fn run_job(job: &JobSpec, proxies: &ProxyPool) -> Result<ScrapeOutput, RunnerError> {
    validate_http_url(&job.url)?;
    if let Some(ref wh) = job.webhook_url
        && !wh.trim().is_empty()
    {
        validate_http_url(wh)?;
    }

    let started = Instant::now();
    let ran_at = unix_now();
    let (html, used_proxy) = fetch_with_retries(job, proxies).await?;
    let (headers, rows) = extract_rows(&html, Some(&job.url), &job.item_selector, &job.fields)?;
    let csv = to_csv(&headers, &rows);

    let webhook_delivered = match job.webhook_url.as_deref().map(str::trim) {
        Some(url) if !url.is_empty() => {
            deliver_webhook(url, job, ran_at, &headers, &rows, job.max_retries).await?;
            Some(true)
        }
        _ => None,
    };

    let outcome = RunOutcome {
        ran_at,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        row_count: rows.len(),
        used_proxy,
        webhook_delivered,
        error: None,
    };

    Ok(ScrapeOutput {
        headers,
        rows,
        csv,
        outcome,
    })
}

async fn fetch_with_retries(
    job: &JobSpec,
    proxies: &ProxyPool,
) -> Result<(String, Option<String>), RunnerError> {
    let attempts = job.max_retries.saturating_add(1);
    let mut last_err = None;

    for attempt in 0..attempts {
        let proxy = proxies.next().map(ToOwned::to_owned);
        let result = match job.mode {
            FetchMode::Http => fetch_http(&job.url, proxy.as_deref()).await,
            FetchMode::Browser => fetch_browser(&job.url, proxy.as_deref()).await,
        };

        match result {
            Ok(html) => return Ok((html, proxy)),
            Err(err) => {
                let retryable = is_retryable(&err);
                last_err = Some(err);
                if !retryable || attempt + 1 >= attempts {
                    break;
                }
                let backoff =
                    Duration::from_millis(250_u64.saturating_mul(1_u64 << attempt.min(5)));
                sleep(backoff).await;
            }
        }
    }

    Err(last_err.unwrap_or(RunnerError::HttpStatus(0)))
}

fn is_retryable(err: &RunnerError) -> bool {
    match err {
        RunnerError::Http(_) | RunnerError::Browser(_) => true,
        RunnerError::HttpStatus(code) => *code == 429 || *code >= 500,
        RunnerError::InvalidUrl(_)
        | RunnerError::InvalidSelector { .. }
        | RunnerError::Webhook(_) => false,
    }
}

async fn fetch_http(url: &str, proxy: Option<&str>) -> Result<String, RunnerError> {
    let mut builder = Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("phantomless/0.1 (+https://github.com/opensourceplant/phantomless)");
    if let Some(proxy_url) = proxy {
        builder = builder.proxy(reqwest::Proxy::all(proxy_url)?);
    }
    let client = builder.build()?;
    let resp = client.get(url).send().await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(RunnerError::HttpStatus(status.as_u16()));
    }
    Ok(resp.text().await?)
}

// ponytail: shells out to local Chromium/Edge `--dump-dom` instead of a 50-crate CDP driver.
// Ceiling: no interactive login/click steps; swap in `chromiumoxide` or a Playwright sidecar if needed.
async fn fetch_browser(url: &str, proxy: Option<&str>) -> Result<String, RunnerError> {
    let bin = find_browser_binary().ok_or_else(|| {
        RunnerError::Browser(
            "no Chromium/Chrome/Edge binary found; set BROWSER_BIN env var".to_owned(),
        )
    })?;

    let mut cmd = Command::new(&bin);
    cmd.arg("--headless=new")
        .arg("--disable-gpu")
        .arg("--no-sandbox")
        .arg("--dump-dom");
    if let Some(proxy_url) = proxy {
        cmd.arg(format!("--proxy-server={proxy_url}"));
    }
    cmd.arg(url);

    let output = tokio::time::timeout(Duration::from_secs(45), cmd.output())
        .await
        .map_err(|_| RunnerError::Browser("timed out after 45s".to_owned()))?
        .map_err(|e| RunnerError::Browser(format!("failed to spawn {bin}: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(RunnerError::Browser(format!(
            "exit {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn find_browser_binary() -> Option<String> {
    if let Ok(env_bin) = std::env::var("BROWSER_BIN")
        && !env_bin.trim().is_empty()
    {
        return Some(env_bin);
    }

    #[cfg(target_os = "windows")]
    let candidates = [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
    ];
    #[cfg(target_os = "macos")]
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ];
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let candidates = [
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/google-chrome",
    ];

    candidates
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
        .map(ToOwned::to_owned)
}

pub fn extract_rows(
    html: &str,
    base_url: Option<&str>,
    item_selector: &str,
    fields: &[FieldSpec],
) -> Result<(Vec<String>, Vec<Vec<String>>), RunnerError> {
    let doc = Html::parse_document(html);
    let base = base_url.and_then(|u| reqwest::Url::parse(u).ok());
    let parsed_fields: Vec<(&FieldSpec, Selector)> = fields
        .iter()
        .map(|f| {
            let sel = parse_selector(&f.selector)?;
            Ok((f, sel))
        })
        .collect::<Result<Vec<_>, RunnerError>>()?;

    let headers: Vec<String> = if parsed_fields.is_empty() {
        vec!["text".to_owned()]
    } else {
        parsed_fields.iter().map(|(f, _)| f.name.clone()).collect()
    };

    let items: Vec<ElementRef<'_>> = if item_selector.trim().is_empty() {
        vec![doc.root_element()]
    } else {
        let item_sel = parse_selector(item_selector)?;
        doc.select(&item_sel).collect()
    };

    let rows = items
        .into_iter()
        .map(|item| {
            if parsed_fields.is_empty() {
                vec![collapse_whitespace(&item.text().collect::<String>())]
            } else {
                parsed_fields
                    .iter()
                    .map(|(spec, sel)| {
                        extract_field(item, sel, spec.attr.as_deref(), base.as_ref())
                    })
                    .collect()
            }
        })
        .collect();

    Ok((headers, rows))
}

fn parse_selector(raw: &str) -> Result<Selector, RunnerError> {
    Selector::parse(raw).map_err(|e| RunnerError::InvalidSelector {
        selector: raw.to_owned(),
        reason: format!("{e:?}"),
    })
}

fn extract_field(
    root: ElementRef<'_>,
    sel: &Selector,
    attr: Option<&str>,
    base_url: Option<&reqwest::Url>,
) -> String {
    let Some(el) = root.select(sel).next() else {
        return String::new();
    };
    match attr.map(str::trim).filter(|a| !a.is_empty()) {
        Some(attr_name) => {
            let raw = el.value().attr(attr_name).unwrap_or_default().trim();
            if !raw.is_empty()
                && (attr_name.eq_ignore_ascii_case("href") || attr_name.eq_ignore_ascii_case("src"))
                && let Some(base) = base_url
                && let Ok(resolved) = base.join(raw)
            {
                return resolved.to_string();
            }
            raw.to_owned()
        }
        None => collapse_whitespace(&el.text().collect::<String>()),
    }
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Deterministic RFC 4180 CSV encoder (no external `csv` crate needed).
pub fn to_csv(headers: &[String], rows: &[Vec<String>]) -> String {
    let mut out = String::new();
    write_csv_row(&mut out, headers);
    for row in rows {
        write_csv_row(&mut out, row);
    }
    out
}

fn write_csv_row(out: &mut String, cols: &[String]) {
    for (idx, col) in cols.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        if col.contains([',', '"', '\n', '\r']) {
            out.push('"');
            for ch in col.chars() {
                if ch == '"' {
                    out.push('"');
                }
                out.push(ch);
            }
            out.push('"');
        } else {
            out.push_str(col);
        }
    }
    out.push('\n');
}

async fn deliver_webhook(
    url: &str,
    job: &JobSpec,
    ran_at: u64,
    headers: &[String],
    rows: &[Vec<String>],
    max_retries: u32,
) -> Result<(), RunnerError> {
    let client = Client::builder().timeout(Duration::from_secs(15)).build()?;
    let payload = serde_json::json!({
        "job_id": job.id,
        "job_name": job.name,
        "ran_at": ran_at,
        "headers": headers,
        "rows": rows,
    });

    let attempts = max_retries.saturating_add(1);
    let mut last_err = String::new();

    for attempt in 0..attempts {
        match client.post(url).json(&payload).send().await {
            Ok(resp) if resp.status().is_success() => return Ok(()),
            Ok(resp) => last_err = format!("HTTP {}", resp.status().as_u16()),
            Err(err) => last_err = err.to_string(),
        }
        if attempt + 1 < attempts {
            let backoff = Duration::from_millis(250_u64.saturating_mul(1_u64 << attempt.min(5)));
            sleep(backoff).await;
        }
    }

    Err(RunnerError::Webhook(last_err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_fields_and_attributes_deterministically() {
        let html = r#"
            <ul>
              <li class="card"><h2>  Alpha &amp; Co </h2><a href="https://a.test">Visit</a></li>
              <li class="card"><h2>Beta</h2><a href="item?id=123">Ask</a></li>
            </ul>
        "#;
        let fields = vec![
            FieldSpec {
                name: "title".to_owned(),
                selector: "h2".to_owned(),
                attr: None,
            },
            FieldSpec {
                name: "link".to_owned(),
                selector: "a".to_owned(),
                attr: Some("href".to_owned()),
            },
        ];

        let (headers, rows) = extract_rows(
            html,
            Some("https://news.ycombinator.com/"),
            "li.card",
            &fields,
        )
        .expect("valid selectors");
        assert_eq!(headers, vec!["title", "link"]);
        assert_eq!(
            rows,
            vec![
                vec!["Alpha & Co".to_owned(), "https://a.test/".to_owned()],
                vec![
                    "Beta".to_owned(),
                    "https://news.ycombinator.com/item?id=123".to_owned()
                ],
            ]
        );
    }

    #[test]
    fn encodes_rfc4180_csv() {
        let headers = vec!["name".to_owned(), "note".to_owned()];
        let rows = vec![vec!["Acme, Inc.".to_owned(), "said \"hi\"\nnow".to_owned()]];
        assert_eq!(
            to_csv(&headers, &rows),
            "name,note\n\"Acme, Inc.\",\"said \"\"hi\"\"\nnow\"\n"
        );
    }

    #[test]
    fn validates_http_urls_only() {
        assert!(validate_http_url("https://example.com").is_ok());
        assert!(validate_http_url("http://127.0.0.1:8080/x").is_ok());
        assert!(validate_http_url("file:///etc/passwd").is_err());
        assert!(validate_http_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn rotates_proxies_round_robin() {
        let pool = ProxyPool::from_csv("http://p1:8080, http://p2:8080 ,");
        assert_eq!(pool.len(), 2);
        assert_eq!(pool.next(), Some("http://p1:8080"));
        assert_eq!(pool.next(), Some("http://p2:8080"));
        assert_eq!(pool.next(), Some("http://p1:8080"));
    }
}
