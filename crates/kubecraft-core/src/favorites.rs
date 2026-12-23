//! Pinned sidebar pages persisted in the user configuration directory.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::CoreError;
use crate::store::config_dir;

const FILE_NAME: &str = "favorites.json";

fn favorites_path() -> Result<PathBuf, CoreError> {
    Ok(config_dir()?.join(FILE_NAME))
}

/// Loads pinned page keys; an absent or unreadable file yields an empty list.
pub fn load_favorites() -> Vec<String> {
    favorites_path()
        .ok()
        .map(|path| load_from(&path))
        .unwrap_or_default()
}

/// Saves pinned page keys to the configuration directory.
pub fn save_favorites(keys: &[String]) -> Result<(), CoreError> {
    let path = favorites_path()?;
    save_to(&path, keys)
}

fn load_from(path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut keys: Vec<String> = serde_json::from_str(&text).unwrap_or_default();
    keys.retain(|key| !key.trim().is_empty());
    keys.dedup();
    keys
}

fn save_to(path: &Path, keys: &[String]) -> Result<(), CoreError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| CoreError::Store(format!("{}: {error}", parent.display())))?;
    }
    let mut unique: Vec<String> = Vec::new();
    for key in keys {
        if !key.trim().is_empty() && !unique.contains(key) {
            unique.push(key.clone());
        }
    }
    let text = serde_json::to_string_pretty(&unique)
        .map_err(|error| CoreError::Store(error.to_string()))?;
    fs::write(path, text).map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favorites_round_trip_and_deduplicate() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("favorites.json");
        save_to(
            &path,
            &[
                "nav-pods".to_owned(),
                "nav-pods".to_owned(),
                "nav-services".to_owned(),
            ],
        )
        .expect("save");
        assert_eq!(load_from(&path), vec!["nav-pods", "nav-services"]);
    }

    #[test]
    fn missing_or_broken_file_reads_empty() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert!(load_from(&dir.path().join("missing.json")).is_empty());
        let path = dir.path().join("broken.json");
        fs::write(&path, "not json").expect("write");
        assert!(load_from(&path).is_empty());
    }
}
