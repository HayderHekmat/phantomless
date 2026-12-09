use std::collections::BTreeMap;

use async_trait::async_trait;
use scraper::{ElementRef, Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tracing::warn;
use url::Url;

use crate::engine::{EngineError, ExecutionContext, Template, TemplateMetadata};

const MAX_URLS_PER_JOB: usize = 100;
const DEFAULT_MAX_ITEMS_PER_URL: usize = 100;
const MAX_ITEMS_PER_URL_CAP: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CssScraperConfig {
    pub urls: Vec<String>,
    pub item_selector: String,
    pub fields: BTreeMap<String, String>,
    #[serde(default = "default_max_items")]
    pub max_items_per_url: usize,
}

fn default_max_items() -> usize {
    DEFAULT_MAX_ITEMS_PER_URL
}

#[derive(Debug)]
struct CompiledField {
    name: String,
    selector: Option<Selector>,
    attr: Option<String>,
}

#[derive(Debug, Default)]
pub struct CssScraperTemplate;

#[async_trait]
impl Template for CssScraperTemplate {
    fn metadata(&self) -> TemplateMetadata {
        TemplateMetadata {
            id: "css_scraper".to_owned(),
            name: "CSS Scraper".to_owned(),
            description: "Extracts structured rows from HTML pages using CSS selectors and optional @attr attributes (resolving relative href/src URLs).".to_owned(),
            default_config: json!({
                "urls": ["https://news.ycombinator.com"],
                "item_selector": "tr.athing",
                "fields": {
                    "title": ".titleline > a",
                    "link": ".titleline > a@href"
                },
                "max_items_per_url": 50
            }),
        }
    }

    fn validate_config(&self, config: &Value) -> Result<(), EngineError> {
        let parsed: CssScraperConfig = serde_json::from_value(config.clone()).map_err(|err| {
            EngineError::InvalidConfig(format!("invalid css_scraper config: {err}"))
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
        if parsed.max_items_per_url == 0 || parsed.max_items_per_url > MAX_ITEMS_PER_URL_CAP {
            return Err(EngineError::InvalidConfig(format!(
                "max_items_per_url must be between 1 and {MAX_ITEMS_PER_URL_CAP}"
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

        let item_sel = parsed.item_selector.trim();
        if item_sel.is_empty() {
            return Err(EngineError::InvalidConfig(
                "item_selector cannot be empty".to_owned(),
            ));
        }
        Selector::parse(item_sel).map_err(|err| {
            EngineError::InvalidConfig(format!("invalid item_selector '{item_sel}': {err:?}"))
        })?;

        if parsed.fields.is_empty() {
            return Err(EngineError::InvalidConfig(
                "at least one field mapping must be provided in 'fields'".to_owned(),
            ));
        }

        compile_fields(&parsed.fields)?;
        Ok(())
    }

    async fn execute(
        &self,
        ctx: &ExecutionContext,
        config: &Value,
    ) -> Result<Vec<Value>, EngineError> {
        self.validate_config(config)?;
        let parsed: CssScraperConfig = serde_json::from_value(config.clone())
            .map_err(|err| EngineError::InvalidConfig(err.to_string()))?;

        let item_selector = Selector::parse(parsed.item_selector.trim())
            .map_err(|err| EngineError::InvalidConfig(format!("invalid item_selector: {err:?}")))?;
        let compiled_fields = compile_fields(&parsed.fields)?;

        let mut rows = Vec::new();
        let mut successful_urls = 0usize;
        let mut last_error: Option<String> = None;

        for raw_url in &parsed.urls {
            let target = raw_url.trim();
            let resp = match ctx.http.get_text(target).await {
                Ok(r) => {
                    successful_urls += 1;
                    r
                }
                Err(err) => {
                    warn!(url = target, error = %err, "css_scraper failed to fetch URL");
                    last_error = Some(err.to_string());
                    continue;
                }
            };

            let base_url = Url::parse(&resp.final_url).ok();
            let document = Html::parse_document(&resp.body);

            for element in document
                .select(&item_selector)
                .take(parsed.max_items_per_url)
            {
                let mut record = Map::new();
                for field in &compiled_fields {
                    let extracted = extract_field(element, field, base_url.as_ref());
                    record.insert(field.name.clone(), Value::String(extracted));
                }
                record.insert(
                    "source_url".to_owned(),
                    Value::String(resp.final_url.clone()),
                );
                rows.push(Value::Object(record));
            }
        }

        if successful_urls == 0
            && let Some(err_msg) = last_error
        {
            return Err(EngineError::Execution(format!(
                "all target URLs failed; last error: {err_msg}"
            )));
        }

        Ok(rows)
    }
}

fn compile_fields(fields: &BTreeMap<String, String>) -> Result<Vec<CompiledField>, EngineError> {
    let mut out = Vec::with_capacity(fields.len());
    for (name, raw_spec) in fields {
        let field_name = name.trim();
        if field_name.is_empty() {
            return Err(EngineError::InvalidConfig(
                "field name cannot be empty".to_owned(),
            ));
        }

        let spec = raw_spec.trim();
        if spec.is_empty() {
            return Err(EngineError::InvalidConfig(format!(
                "selector for field '{field_name}' cannot be empty"
            )));
        }

        let (sel_part, attr_part) = match spec.rsplit_once('@') {
            Some((sel, attr)) if !attr.trim().is_empty() => {
                (sel.trim(), Some(attr.trim().to_owned()))
            }
            _ => (spec, None),
        };

        let selector = if sel_part.is_empty() || sel_part == "." {
            None
        } else {
            let compiled = Selector::parse(sel_part).map_err(|err| {
                EngineError::InvalidConfig(format!(
                    "invalid CSS selector '{sel_part}' for field '{field_name}': {err:?}"
                ))
            })?;
            Some(compiled)
        };

        out.push(CompiledField {
            name: field_name.to_owned(),
            selector,
            attr: attr_part,
        });
    }
    Ok(out)
}

fn extract_field(root: ElementRef<'_>, field: &CompiledField, base_url: Option<&Url>) -> String {
    let target = match &field.selector {
        Some(sel) => match root.select(sel).next() {
            Some(el) => el,
            None => return String::new(),
        },
        None => root,
    };

    if let Some(attr_name) = &field.attr {
        let raw = target.value().attr(attr_name).unwrap_or_default().trim();
        if raw.is_empty() {
            return String::new();
        }
        if matches!(attr_name.as_str(), "href" | "src")
            && let Some(base) = base_url
            && let Ok(joined) = base.join(raw)
        {
            return joined.to_string();
        }
        return raw.to_owned();
    }

    collapse_whitespace(&target.text().collect::<Vec<_>>().join(" "))
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
