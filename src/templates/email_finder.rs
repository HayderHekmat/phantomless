use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use async_trait::async_trait;
use regex::Regex;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{debug, warn};
use url::Url;

use crate::engine::{EngineError, ExecutionContext, Template, TemplateMetadata};

const MAX_URLS_PER_JOB: usize = 100;
const MAX_PAGES_PER_DOMAIN_CAP: usize = 20;

const CONTACT_KEYWORDS: &[&str] = &[
    "contact",
    "about",
    "team",
    "imprint",
    "impressum",
    "legal",
    "support",
    "press",
    "company",
    "help",
];

const IGNORED_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".ico", ".bmp", ".css", ".js", ".mjs",
    ".woff", ".woff2", ".ttf", ".eot", ".map", ".pdf", ".mp4", ".mp3", ".zip",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailFinderConfig {
    pub urls: Vec<String>,
    #[serde(default = "default_true")]
    pub follow_contact_links: bool,
    #[serde(default = "default_max_pages")]
    pub max_pages_per_domain: usize,
    #[serde(default = "default_true")]
    pub include_mailto: bool,
}

fn default_true() -> bool {
    true
}

fn default_max_pages() -> usize {
    5
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailRecord {
    pub email: String,
    pub domain: String,
    pub source_url: String,
    pub source_type: String,
}

#[derive(Debug, Default)]
pub struct EmailFinderTemplate;

#[async_trait]
impl Template for EmailFinderTemplate {
    fn metadata(&self) -> TemplateMetadata {
        TemplateMetadata {
            id: "email_finder".to_owned(),
            name: "Email Finder".to_owned(),
            description: "Fetches target web pages over HTTP, optionally follows same-origin contact/about links, and extracts deduplicated email addresses from mailto links and page text.".to_owned(),
            default_config: json!({
                "urls": ["https://example.com"],
                "follow_contact_links": true,
                "max_pages_per_domain": 5,
                "include_mailto": true
            }),
        }
    }

    fn validate_config(&self, config: &serde_json::Value) -> Result<(), EngineError> {
        let parsed: EmailFinderConfig = serde_json::from_value(config.clone()).map_err(|err| {
            EngineError::InvalidConfig(format!("invalid email_finder config: {err}"))
        })?;

        if parsed.urls.is_empty() {
            return Err(EngineError::InvalidConfig(
                "at least one URL must be provided in 'urls'".to_owned(),
            ));
        }

        if parsed.urls.len() > MAX_URLS_PER_JOB {
            return Err(EngineError::InvalidConfig(format!(
                "too many URLs ({}); maximum is {MAX_URLS_PER_JOB}",
                parsed.urls.len()
            )));
        }

        if parsed.max_pages_per_domain == 0
            || parsed.max_pages_per_domain > MAX_PAGES_PER_DOMAIN_CAP
        {
            return Err(EngineError::InvalidConfig(format!(
                "max_pages_per_domain must be between 1 and {MAX_PAGES_PER_DOMAIN_CAP}"
            )));
        }

        for raw in &parsed.urls {
            let trimmed = raw.trim();
            let url = Url::parse(trimmed).map_err(|err| {
                EngineError::InvalidConfig(format!("invalid URL '{trimmed}': {err}"))
            })?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(EngineError::InvalidConfig(format!(
                    "URL '{trimmed}' must use http:// or https://"
                )));
            }
        }

        Ok(())
    }

    async fn execute(
        &self,
        ctx: &ExecutionContext,
        config: &serde_json::Value,
    ) -> Result<Vec<serde_json::Value>, EngineError> {
        self.validate_config(config)?;
        let parsed: EmailFinderConfig = serde_json::from_value(config.clone())
            .map_err(|err| EngineError::InvalidConfig(err.to_string()))?;

        // Map email -> EmailRecord for deterministic deduplication (BTreeMap sorts by email).
        let mut found: BTreeMap<String, EmailRecord> = BTreeMap::new();
        let mut visited: HashSet<String> = HashSet::new();
        let mut successful_seeds = 0usize;
        let mut last_seed_error: Option<String> = None;

        for raw_seed in &parsed.urls {
            let seed_url = raw_seed.trim();
            if !visited.insert(normalize_url_key(seed_url)) {
                continue;
            }

            let resp = match ctx.http.get_text(seed_url).await {
                Ok(r) => {
                    successful_seeds += 1;
                    r
                }
                Err(err) => {
                    warn!(url = seed_url, error = %err, "failed to fetch seed URL");
                    last_seed_error = Some(err.to_string());
                    continue;
                }
            };

            visited.insert(normalize_url_key(&resp.final_url));
            let extracted =
                extract_emails_from_html(&resp.body, &resp.final_url, parsed.include_mailto);
            merge_records(&mut found, extracted);

            if parsed.follow_contact_links && parsed.max_pages_per_domain > 1 {
                let candidates = discover_contact_links(
                    &resp.body,
                    &resp.final_url,
                    parsed.max_pages_per_domain - 1,
                );

                for link in candidates {
                    if !visited.insert(normalize_url_key(&link)) {
                        continue;
                    }
                    debug!(url = %link, "following contact link");
                    match ctx.http.get_text(&link).await {
                        Ok(sub_resp) => {
                            visited.insert(normalize_url_key(&sub_resp.final_url));
                            let sub_emails = extract_emails_from_html(
                                &sub_resp.body,
                                &sub_resp.final_url,
                                parsed.include_mailto,
                            );
                            merge_records(&mut found, sub_emails);
                        }
                        Err(err) => {
                            debug!(url = %link, error = %err, "skipping unreachable contact link");
                        }
                    }
                }
            }
        }

        if successful_seeds == 0
            && let Some(err_msg) = last_seed_error
        {
            return Err(EngineError::Execution(format!(
                "all seed URLs failed; last error: {err_msg}"
            )));
        }

        let mut records: Vec<EmailRecord> = found.into_values().collect();
        records.sort_by(|a, b| {
            a.email
                .cmp(&b.email)
                .then_with(|| a.source_url.cmp(&b.source_url))
        });

        records
            .into_iter()
            .map(|r| serde_json::to_value(r).map_err(|e| EngineError::Execution(e.to_string())))
            .collect()
    }
}

fn merge_records(target: &mut BTreeMap<String, EmailRecord>, incoming: Vec<EmailRecord>) {
    for record in incoming {
        match target.get(&record.email) {
            Some(existing) if existing.source_type == "mailto" => {}
            Some(_) if record.source_type == "mailto" => {
                target.insert(record.email.clone(), record);
            }
            Some(_) => {}
            None => {
                target.insert(record.email.clone(), record);
            }
        }
    }
}

fn email_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b[a-z0-9._%+\-]+@[a-z0-9.\-]+\.[a-z]{2,24}\b")
            .expect("email regex is statically valid")
    })
}

fn anchor_selector() -> &'static Selector {
    static SEL: OnceLock<Selector> = OnceLock::new();
    SEL.get_or_init(|| Selector::parse("a[href]").expect("anchor selector is statically valid"))
}

/// Extracts normalized, filtered email records from a single HTML document.
pub fn extract_emails_from_html(
    html: &str,
    source_url: &str,
    include_mailto: bool,
) -> Vec<EmailRecord> {
    let document = Html::parse_document(html);
    let mut found: BTreeMap<String, EmailRecord> = BTreeMap::new();

    if include_mailto {
        for element in document.select(anchor_selector()) {
            let Some(href) = element.value().attr("href") else {
                continue;
            };
            let trimmed = href.trim();
            if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "mailto:") {
                let addr_part = rest.split('?').next().unwrap_or(rest);
                for candidate in addr_part.split([',', ';']) {
                    let decoded = decode_basic_percent(candidate.trim());
                    if let Some(email) = normalize_valid_email(&decoded) {
                        let domain = email_domain(&email);
                        found.insert(
                            email.clone(),
                            EmailRecord {
                                email,
                                domain,
                                source_url: source_url.to_owned(),
                                source_type: "mailto".to_owned(),
                            },
                        );
                    }
                }
            }
        }
    }

    // Collect visible text from the DOM (excluding script/style tags via root text traversal
    // and also scanning raw text nodes cleanly).
    let mut visible_text = String::with_capacity(html.len().min(65_536));
    for node in document.root_element().descendants() {
        if let Some(text) = node.value().as_text() {
            let is_ignored_parent = node
                .parent()
                .and_then(|p| p.value().as_element())
                .is_some_and(|el| {
                    let name = el.name();
                    name.eq_ignore_ascii_case("script")
                        || name.eq_ignore_ascii_case("style")
                        || name.eq_ignore_ascii_case("noscript")
                });
            if !is_ignored_parent {
                visible_text.push(' ');
                visible_text.push_str(text);
            }
        }
    }

    for mat in email_regex().find_iter(&visible_text) {
        if let Some(email) = normalize_valid_email(mat.as_str()) {
            found.entry(email.clone()).or_insert_with(|| {
                let domain = email_domain(&email);
                EmailRecord {
                    email,
                    domain,
                    source_url: source_url.to_owned(),
                    source_type: "text".to_owned(),
                }
            });
        }
    }

    found.into_values().collect()
}

/// Discovers up to `limit` same-origin links that look like contact/about/team/legal pages.
pub fn discover_contact_links(html: &str, base_url: &str, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }

    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let Some(base_host) = base.host_str().map(str::to_ascii_lowercase) else {
        return Vec::new();
    };

    let document = Html::parse_document(html);
    let mut seen = HashSet::new();
    seen.insert(normalize_url_key(base.as_str()));

    let mut links = Vec::new();

    for element in document.select(anchor_selector()) {
        let Some(href) = element.value().attr("href") else {
            continue;
        };
        let href = href.trim();
        if href.is_empty()
            || href.starts_with('#')
            || strip_prefix_ignore_ascii_case(href, "mailto:").is_some()
            || strip_prefix_ignore_ascii_case(href, "tel:").is_some()
            || strip_prefix_ignore_ascii_case(href, "javascript:").is_some()
        {
            continue;
        }

        let Ok(mut resolved) = base.join(href) else {
            continue;
        };
        if !matches!(resolved.scheme(), "http" | "https") {
            continue;
        }
        resolved.set_fragment(None);

        let Some(host) = resolved.host_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        if host != base_host {
            continue;
        }

        let path_lower = resolved.path().to_ascii_lowercase();
        let text_lower = element
            .text()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();

        let looks_relevant = CONTACT_KEYWORDS
            .iter()
            .any(|kw| path_lower.contains(kw) || text_lower.contains(kw));

        if !looks_relevant {
            continue;
        }

        let key = normalize_url_key(resolved.as_str());
        if seen.insert(key) {
            links.push(resolved.to_string());
            if links.len() >= limit {
                break;
            }
        }
    }

    links
}

fn normalize_valid_email(raw: &str) -> Option<String> {
    let cleaned = raw
        .trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '<' | '>' | '"' | '\'' | ',' | ';' | '.' | ':' | '(' | ')'
            )
        })
        .to_ascii_lowercase();

    if cleaned.len() > 254 || !email_regex().is_match(&cleaned) {
        return None;
    }

    let (local, domain) = cleaned.split_once('@')?;
    if local.is_empty() || local.len() > 64 || domain.len() < 4 || !domain.contains('.') {
        return None;
    }

    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return None;
    }

    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return None;
    }

    if IGNORED_EXTENSIONS.iter().any(|ext| cleaned.ends_with(ext)) {
        return None;
    }

    Some(cleaned)
}

fn email_domain(email: &str) -> String {
    email
        .split_once('@')
        .map(|(_, d)| d.to_owned())
        .unwrap_or_default()
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        s.get(prefix.len()..)
    } else {
        None
    }
}

fn decode_basic_percent(input: &str) -> String {
    input
        .replace("%40", "@")
        .replace("%20", " ")
        .replace("%2B", "+")
        .replace("%2b", "+")
}

fn normalize_url_key(raw: &str) -> String {
    if let Ok(mut url) = Url::parse(raw) {
        url.set_fragment(None);
        let s = url.to_string();
        return s.trim_end_matches('/').to_ascii_lowercase();
    }
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}
