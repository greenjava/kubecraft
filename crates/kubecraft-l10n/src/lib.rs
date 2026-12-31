//! Kubecraft's interface text in the chosen language.
//!
//! Messages live in Fluent catalogs under `locales/<language>/`; English (`locales/en/`) is
//! the source. Code names a message by its id with [`tr!`]; a missing message falls back to
//! English and then to its id.

use fluent_bundle::concurrent::FluentBundle;
use fluent_bundle::{FluentArgs, FluentResource};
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

/// Human-readable name of a language code, in that language.
pub fn language_name(code: &str) -> &str {
    match code {
        "en" => "English",
        "fr" => "Français",
        other => other,
    }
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
    format_in_with_args(language, id, None)
}

fn format_in_with_args(language: &str, id: &str, args: Option<&FluentArgs>) -> Option<String> {
    let mut cache = cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !cache.contains_key(language) {
        let (_, files) = languages().iter().find(|(code, _)| *code == language)?;
        let locale: LanguageIdentifier = language.parse().unwrap_or_default();
        let mut bundle = FluentBundle::new_concurrent(vec![locale]);
        // Avoid invisible bidi isolation marks around placeables in immediate-mode UI text.
        bundle.set_use_isolating(false);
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
    let value = bundle.format_pattern(pattern, args, &mut errors);
    Some(value.into_owned())
}

/// Looks up `id` in the active language, falling back to English and then to the id itself.
pub fn text(id: &str) -> String {
    let current = current_language();
    format_in(&current, id)
        .or_else(|| format_in(FALLBACK, id))
        .unwrap_or_else(|| id.to_owned())
}

/// Looks up `id` with Fluent placeable arguments and numeric arguments (for plural selectors).
pub fn text_with_args_and_numbers(
    id: &str,
    args: &[(&str, String)],
    numbers: &[(&str, i64)],
) -> String {
    let mut fluent_args = FluentArgs::new();
    for (name, value) in args {
        fluent_args.set(*name, value.as_str());
    }
    for (name, value) in numbers {
        fluent_args.set(*name, *value);
    }
    let current = current_language();
    format_in_with_args(&current, id, Some(&fluent_args))
        .or_else(|| format_in_with_args(FALLBACK, id, Some(&fluent_args)))
        .unwrap_or_else(|| id.to_owned())
}

/// Looks up `id` with Fluent placeable arguments, falling back to English then the id.
pub fn text_with_args(id: &str, args: &[(&str, String)]) -> String {
    let mut fluent_args = FluentArgs::new();
    for (name, value) in args {
        fluent_args.set(*name, value.as_str());
    }
    let current = current_language();
    format_in_with_args(&current, id, Some(&fluent_args))
        .or_else(|| format_in_with_args(FALLBACK, id, Some(&fluent_args)))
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
    fn placeable_arguments_format_messages() {
        assert!(set_language("en"));
        let value = text_with_args(
            "graph-legend-value",
            &[
                ("label", "Usage".to_owned()),
                ("value", "1.50 cores".to_owned()),
            ],
        );
        assert_eq!(value, "Usage: 1.50 cores");
    }

    #[test]
    fn numeric_arguments_drive_plural_selectors() {
        assert!(set_language("en"));
        assert_eq!(
            text_with_args_and_numbers("portforward-items-count", &[], &[("count", 1)]),
            "1 item"
        );
        assert_eq!(
            text_with_args_and_numbers("portforward-items-count", &[], &[("count", 2)]),
            "2 items"
        );
    }

    #[test]
    fn every_catalog_shows_the_version_it_is_given() {
        let mut args = FluentArgs::new();
        args.set("version", "9.8.7");
        for language in offered_languages() {
            assert_eq!(
                format_in_with_args(language, "app-version", Some(&args)).as_deref(),
                Some("Kubecraft 9.8.7"),
                "{language}"
            );
        }
    }

    #[test]
    fn unknown_message_falls_back_to_its_id() {
        assert_eq!(text("no-such-message-id"), "no-such-message-id");
    }

    #[test]
    fn french_catalog_parses_all_files_and_formats_arguments() {
        assert_eq!(
            format_in("fr", "settings-title").as_deref(),
            Some("Paramètres")
        );
        assert_eq!(
            format_in("fr", "overview-title").as_deref(),
            Some("Cluster")
        );
        assert_eq!(format_in("fr", "col-name").as_deref(), Some("Nom"));
        assert_eq!(format_in("fr", "mcp-title").as_deref(), Some("Serveur MCP"));
        assert_eq!(format_in("fr", "nav-favorites").as_deref(), Some("Favoris"));
        assert_eq!(
            format_in("fr", "portforward-title").as_deref(),
            Some("Redirection de ports")
        );
        let mut args = FluentArgs::new();
        args.set("path", "/tmp/ext");
        assert_eq!(
            format_in_with_args("fr", "settings-extensions-active", Some(&args)).as_deref(),
            Some("Dossier actif : /tmp/ext")
        );
        let mut count = FluentArgs::new();
        count.set("count", 2_i64);
        assert_eq!(
            format_in_with_args("fr", "portforward-items-count", Some(&count)).as_deref(),
            Some("2 éléments")
        );
    }

    #[test]
    fn shipped_languages_have_display_names() {
        let languages = offered_languages();
        assert!(languages.contains(&"en"));
        assert!(languages.contains(&"fr"));
        assert_eq!(language_name("en"), "English");
        assert_eq!(language_name("fr"), "Français");
        assert_eq!(language_name("xx"), "xx");
    }

    #[test]
    fn unknown_language_is_refused() {
        assert!(!set_language("xx-missing"));
        assert_eq!(current_language(), "en");
    }
}
