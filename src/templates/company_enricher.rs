use std::collections::{BTreeSet, HashSet};
use std::sync::OnceLock;

use async_trait::async_trait;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{debug, warn};
use url::Url;

use crate::engine::{EngineError, ExecutionContext, Template, TemplateMetadata};
use crate::templates::email_finder::{discover_contact_links, extract_emails_from_html};

const MAX_URLS_PER_JOB: usize = 100;
const MAX_PAGES_PER_DOMAIN_CAP: usize = 10;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompanyEnricherConfig {
    pub urls: Vec<String>,
    #[serde(default = "default_true")]
    pub follow_contact_links: bool,
    #[serde(default = "default_max_pages")]
    pub max_pages_per_domain: usize,
}

fn default_true() -> bool {
    true
}

fn default_max_pages() -> usize {
    3
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanyProfile {
    pub domain: String,
    pub url: String,
    pub title: String,
    pub description: String,
    pub emails: String,
    pub linkedin: String,
    pub twitter: String,
    pub github: String,
}

#[derive(Debug, Default)]
pub struct CompanyEnricherTemplate;

#[async_trait]
impl Template for CompanyEnricherTemplate {
    fn metadata(&self) -> TemplateMetadata {
        TemplateMetadata {
            id: "company_enricher".to_owned(),
            name: "Company Enricher".to_owned(),
            description: "Fetches company homepages (and optional contact pages) to extract title, description, contact emails, and social profile links (LinkedIn, X/Twitter, GitHub).".to_owned(),
            default_config: json!({
                "urls": ["https://example.com"],
                "follow_contact_links": true,
                "max_pages_per_domain": 3
            }),
        }
    }

    fn validate_config(&self, config: &Value) -> Result<(), EngineError> {
        let parsed: CompanyEnricherConfig =
            serde_json::from_value(config.clone()).map_err(|err| {
                EngineError::InvalidConfig(format!("invalid company_enricher config: {err}"))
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
        config: &Value,
    ) -> Result<Vec<Value>, EngineError> {
        self.validate_config(config)?;
        let parsed: CompanyEnricherConfig = serde_json::from_value(config.clone())
            .map_err(|err| EngineError::InvalidConfig(err.to_string()))?;

        let mut profiles = Vec::new();
        let mut successful = 0usize;
        let mut last_error: Option<String> = None;

        for raw_seed in &parsed.urls {
            let seed = raw_seed.trim();
            let resp = match ctx.http.get_text(seed).await {
                Ok(r) => {
                    successful += 1;
                    r
                }
                Err(err) => {
                    warn!(url = seed, error = %err, "company_enricher failed to fetch seed URL");
                    last_error = Some(err.to_string());
                    continue;
                }
            };

            let domain = Url::parse(&resp.final_url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                .unwrap_or_default();

            let (title, description) = extract_meta(&resp.body);
            let mut emails: BTreeSet<String> =
                extract_emails_from_html(&resp.body, &resp.final_url, true)
                    .into_iter()
                    .map(|r| r.email)
                    .collect();
            let mut socials = extract_social_links(&resp.body, &resp.final_url);

            if parsed.follow_contact_links && parsed.max_pages_per_domain > 1 {
                let mut visited = HashSet::new();
                visited.insert(resp.final_url.trim_end_matches('/').to_ascii_lowercase());
                let links = discover_contact_links(
                    &resp.body,
                    &resp.final_url,
                    parsed.max_pages_per_domain - 1,
                );
                for link in links {
                    let key = link.trim_end_matches('/').to_ascii_lowercase();
                    if !visited.insert(key) {
                        continue;
                    }
                    debug!(url = %link, "company_enricher following contact link");
                    if let Ok(sub) = ctx.http.get_text(&link).await {
                        for rec in extract_emails_from_html(&sub.body, &sub.final_url, true) {
                            emails.insert(rec.email);
                        }
                        let sub_socials = extract_social_links(&sub.body, &sub.final_url);
                        if socials.linkedin.is_empty() {
                            socials.linkedin = sub_socials.linkedin;
                        }
                        if socials.twitter.is_empty() {
                            socials.twitter = sub_socials.twitter;
                        }
                        if socials.github.is_empty() {
                            socials.github = sub_socials.github;
                        }
                    }
                }
            }

            let profile = CompanyProfile {
                domain,
                url: resp.final_url,
                title,
                description,
                emails: emails.into_iter().collect::<Vec<_>>().join(", "),
                linkedin: socials.linkedin,
                twitter: socials.twitter,
                github: socials.github,
            };

            profiles.push(
                serde_json::to_value(profile)
                    .map_err(|err| EngineError::Execution(err.to_string()))?,
            );
        }

        if successful == 0
            && let Some(err_msg) = last_error
        {
            return Err(EngineError::Execution(format!(
                "all target URLs failed; last error: {err_msg}"
            )));
        }

        Ok(profiles)
    }
}

#[derive(Default)]
struct SocialLinks {
    linkedin: String,
    twitter: String,
    github: String,
}

fn title_selector() -> &'static Selector {
    static SEL: OnceLock<Selector> = OnceLock::new();
    SEL.get_or_init(|| Selector::parse("title").expect("valid selector"))
}

fn meta_selector() -> &'static Selector {
    static SEL: OnceLock<Selector> = OnceLock::new();
    SEL.get_or_init(|| Selector::parse("meta[content]").expect("valid selector"))
}

fn anchor_selector() -> &'static Selector {
    static SEL: OnceLock<Selector> = OnceLock::new();
    SEL.get_or_init(|| Selector::parse("a[href]").expect("valid selector"))
}

fn extract_meta(html: &str) -> (String, String) {
    let doc = Html::parse_document(html);
    let mut title = doc
        .select(title_selector())
        .next()
        .map(|el| collapse_ws(&el.text().collect::<Vec<_>>().join(" ")))
        .unwrap_or_default();

    let mut description = String::new();

    for meta in doc.select(meta_selector()) {
        let Some(content) = meta.value().attr("content").map(collapse_ws) else {
            continue;
        };
        if content.is_empty() {
            continue;
        }
        let name = meta
            .value()
            .attr("name")
            .or_else(|| meta.value().attr("property"))
            .unwrap_or_default()
            .to_ascii_lowercase();

        if title.is_empty() && name == "og:title" {
            title = content;
        } else if description.is_empty() && (name == "description" || name == "og:description") {
            description = content;
        }
    }

    (title, description)
}

fn extract_social_links(html: &str, base_url: &str) -> SocialLinks {
    let doc = Html::parse_document(html);
    let base = Url::parse(base_url).ok();
    let mut links = SocialLinks::default();

    for anchor in doc.select(anchor_selector()) {
        let Some(href) = anchor.value().attr("href").map(str::trim) else {
            continue;
        };
        let resolved = match &base {
            Some(b) => match b.join(href) {
                Ok(u) => u,
                Err(_) => continue,
            },
            None => match Url::parse(href) {
                Ok(u) => u,
                Err(_) => continue,
            },
        };

        let Some(host) = resolved.host_str().map(str::to_ascii_lowercase) else {
            continue;
        };
        let clean_url = resolved.as_str().trim_end_matches('/').to_owned();

        if links.linkedin.is_empty()
            && (host == "linkedin.com" || host.ends_with(".linkedin.com"))
            && (resolved.path().starts_with("/company/") || resolved.path().starts_with("/in/"))
        {
            links.linkedin = clean_url;
        } else if links.twitter.is_empty()
            && matches!(
                host.as_str(),
                "x.com" | "www.x.com" | "twitter.com" | "www.twitter.com"
            )
            && resolved.path().len() > 1
            && !resolved.path().starts_with("/intent/")
            && !resolved.path().starts_with("/share")
        {
            links.twitter = clean_url;
        } else if links.github.is_empty()
            && (host == "github.com" || host == "www.github.com")
            && resolved.path().len() > 1
        {
            links.github = clean_url;
        }
    }

    links
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
