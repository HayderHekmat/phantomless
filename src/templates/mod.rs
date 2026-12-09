pub mod email_finder;

use std::sync::Arc;

use crate::engine::Template;
use crate::templates::email_finder::EmailFinderTemplate;

/// Returns all built-in templates registered in Phantomless v0.1.
pub fn builtin_templates() -> Vec<Arc<dyn Template>> {
    vec![Arc::new(EmailFinderTemplate)]
}
