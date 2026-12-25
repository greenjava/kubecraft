//! Kubecraft's interface text in the chosen language.
//!
//! Messages live in Fluent catalogs under `locales/<language>/`; English (`locales/en/`) is
//! the source. Code names a message by its id with [`tr!`]; a missing message falls back to
//! English and then to its id.

use fluent_bundle::FluentResource;
use fluent_bundle::concurrent::FluentBundle;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use unic_langid::LanguageIdentifier;

mod catalogs {
    include!(concat!(env!("OUT_DIR"), "/locales.rs"));
}

const FALLBACK: &str = "en";

fn languages() -> &'static [(&'static str, &'static [(&'static str, &'static str)])] {
    catalogs::LOCALES
}

fn cache() -> &'static Mutex<HashMap<String, FluentBundle<FluentResource>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, FluentBundle<FluentResource>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn selected() -> &'static Mutex<String> {
    static SELECTED: OnceLock<Mutex<String>> = OnceLock::new();
    SELECTED.get_or_init(|| Mutex::new(FALLBACK.to_owned()))
}

/// The language codes that have a catalog.
pub fn offered_languages() -> Vec<&'static str> {
    languages().iter().map(|(language, _)| *language).collect()
}

/// The active language code.
pub fn current_language() -> String {
    selected()
        .lock()
        .map(|language| language.clone())
        .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
}

/// Selects a language for subsequent lookups; returns false when no catalog exists for it.
pub fn set_language(code: &str) -> bool {
    if !languages().iter().any(|(language, _)| *language == code) {
        return false;
    }
    match selected().lock() {
        Ok(mut language) => {
            *language = code.to_owned();
            true
        }
        Err(poisoned) => {
            *poisoned.into_inner() = code.to_owned();
            true
        }
    }
}

fn format_in(language: &str, id: &str) -> Option<String> {
    let mut cache = cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !cache.contains_key(language) {
        let (_, files) = languages().iter().find(|(code, _)| *code == language)?;
        let locale: LanguageIdentifier = language.parse().unwrap_or_default();
        let mut bundle = FluentBundle::new_concurrent(vec![locale]);
        for (_, source) in *files {
            let resource = FluentResource::try_new((*source).to_owned()).ok()?;
            // A malformed entry must not take the rest of the catalog down.
            let _ = bundle.add_resource(resource);
        }
        cache.insert(language.to_owned(), bundle);
    }
    let bundle = cache.get(language)?;
    let message = bundle.get_message(id)?;
    let pattern = message.value()?;
    let mut errors = Vec::new();
    let value = bundle.format_pattern(pattern, None, &mut errors);
    Some(value.into_owned())
}

/// Looks up `id` in the active language, falling back to English and then to the id itself.
pub fn text(id: &str) -> String {
    let current = current_language();
    format_in(&current, id)
        .or_else(|| format_in(FALLBACK, id))
        .unwrap_or_else(|| id.to_owned())
}

/// A message id in the active language.
#[macro_export]
macro_rules! tr {
    ($id:literal $(,)?) => {
        $crate::text($id)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_catalog_resolves_known_messages() {
        assert!(set_language("en"));
        assert_eq!(text("app-title"), "Kubecraft");
        assert_ne!(text("contexts-heading"), "contexts-heading");
        assert_eq!(text("mcp-title"), "MCP server");
    }

    #[test]
    fn unknown_message_falls_back_to_its_id() {
        assert_eq!(text("no-such-message-id"), "no-such-message-id");
    }

    #[test]
    fn unknown_language_is_refused() {
        assert!(!set_language("xx-missing"));
        assert_eq!(current_language(), "en");
    }
}
