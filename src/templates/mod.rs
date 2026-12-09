pub mod company_enricher;
pub mod css_scraper;
pub mod email_finder;

use std::sync::Arc;

use crate::engine::Template;
use crate::templates::company_enricher::CompanyEnricherTemplate;
use crate::templates::css_scraper::CssScraperTemplate;
use crate::templates::email_finder::EmailFinderTemplate;

/// Returns all built-in templates registered in Phantomless.
pub fn builtin_templates() -> Vec<Arc<dyn Template>> {
    vec![
        Arc::new(EmailFinderTemplate),
        Arc::new(CssScraperTemplate),
        Arc::new(CompanyEnricherTemplate),
    ]
}
