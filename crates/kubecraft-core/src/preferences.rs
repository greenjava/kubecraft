//! Application preferences persisted in the user configuration directory.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::store::config_dir;

const FILE_NAME: &str = "preferences.json";
const MAX_PREFERENCES_BYTES: usize = 16 * 1024;

/// User preferences stored between runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    /// Merge the system title bar into the application's top bar.
    pub integrated_titlebar: bool,
}

fn preferences_path() -> Result<PathBuf, CoreError> {
    config_dir()
        .map(|dir| dir.join(FILE_NAME))
        .map_err(|error| CoreError::Preferences(error.to_string()))
}

/// Loads preferences from the configuration directory.
///
/// A missing file or missing fields yield the defaults; read and parse errors are
/// returned so callers can surface them instead of silently overwriting the file.
pub fn load_preferences() -> Result<Preferences, CoreError> {
    let path = preferences_path()?;
    load_from(&path)
}

/// Saves preferences to the configuration directory.
pub fn save_preferences(preferences: &Preferences) -> Result<(), CoreError> {
    let path = preferences_path()?;
    save_to(&path, preferences)
}

fn load_from(path: &Path) -> Result<Preferences, CoreError> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Ok(Preferences::default());
        }
        Err(error) => {
            return Err(CoreError::Preferences(format!(
                "{}: {error}",
                path.display()
            )));
        }
    };
    let metadata = file
        .metadata()
        .map_err(|error| CoreError::Preferences(format!("{}: {error}", path.display())))?;
    if metadata.len() > MAX_PREFERENCES_BYTES as u64 {
        return Err(CoreError::Preferences(format!(
            "{}: preferences file exceeds {MAX_PREFERENCES_BYTES} bytes",
            path.display()
        )));
    }
    let mut text = String::new();
    Read::by_ref(&mut file)
        .take(MAX_PREFERENCES_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|error| CoreError::Preferences(format!("{}: {error}", path.display())))?;
    if text.len() > MAX_PREFERENCES_BYTES {
        return Err(CoreError::Preferences(format!(
            "{}: preferences file exceeds {MAX_PREFERENCES_BYTES} bytes",
            path.display()
        )));
    }
    serde_json::from_str(&text).map_err(|error| {
        CoreError::Preferences(format!("{}: invalid preferences: {error}", path.display()))
    })
}

fn save_to(path: &Path, preferences: &Preferences) -> Result<(), CoreError> {
    save_with(path, preferences, replace_file)
}

fn save_with(
    path: &Path,
    preferences: &Preferences,
    replace: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), CoreError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| CoreError::Preferences(format!("{}: {error}", parent.display())))?;
    }
    let text = serde_json::to_string_pretty(preferences)
        .map_err(|error| CoreError::Preferences(error.to_string()))?;
    let temp = write_temp(path, text.as_bytes())?;
    if let Err(error) = replace(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(CoreError::Preferences(format!(
            "{}: {error}",
            path.display()
        )));
    }
    Ok(())
}

fn write_temp(path: &Path, bytes: &[u8]) -> Result<PathBuf, CoreError> {
    for attempt in 0..1000_u32 {
        let temp = if attempt == 0 {
            path.with_extension(format!("tmp-{}", std::process::id()))
        } else {
            path.with_extension(format!("tmp-{}-{attempt}", std::process::id()))
        };
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temp) {
            Ok(mut file) => {
                let write_result = file
                    .write_all(bytes)
                    .and_then(|()| file.write_all(b"\n"))
                    .and_then(|()| file.sync_all());
                if let Err(error) = write_result {
                    drop(file);
                    let _ = fs::remove_file(&temp);
                    return Err(CoreError::Preferences(format!(
                        "{}: {error}",
                        temp.display()
                    )));
                }
                return Ok(temp);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(CoreError::Preferences(format!(
                    "{}: {error}",
                    temp.display()
                )));
            }
        }
    }
    Err(CoreError::Preferences(format!(
        "could not create a temporary preferences file next to {}",
        path.display()
    )))
}

fn replace_file(temp: &Path, path: &Path) -> std::io::Result<()> {
    fs::rename(temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_round_trip() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("preferences.json");
        assert_eq!(
            load_from(&path).expect("missing file"),
            Preferences::default()
        );
        let preferences = Preferences {
            integrated_titlebar: true,
        };
        save_to(&path, &preferences).expect("save");
        assert_eq!(load_from(&path).expect("load"), preferences);
        let updated = Preferences {
            integrated_titlebar: false,
        };
        save_to(&path, &updated).expect("replace saved preferences");
        assert_eq!(load_from(&path).expect("load updated"), updated);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn missing_fields_use_defaults_and_broken_files_report_errors() {
        let dir = tempfile::tempdir().expect("temp dir");
        let partial = dir.path().join("partial.json");
        fs::write(&partial, "{}").expect("write");
        assert!(!load_from(&partial).expect("load").integrated_titlebar);
        let broken = dir.path().join("broken.json");
        fs::write(&broken, "not json").expect("write");
        let error = load_from(&broken).expect_err("broken json should be reported");
        assert!(
            error.to_string().starts_with("preferences:"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn unreadable_file_returns_preferences_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("preferences.json");
        fs::create_dir(&path).expect("create directory at file path");
        let error = load_from(&path).expect_err("reading a directory should fail");
        assert!(
            error.to_string().starts_with("preferences:"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn oversized_file_returns_preferences_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("preferences.json");
        fs::write(&path, vec![b' '; MAX_PREFERENCES_BYTES + 1]).expect("write oversized");
        let error = load_from(&path).expect_err("oversized file should fail");
        assert!(
            error.to_string().contains("exceeds"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn failed_save_preserves_previous_preferences_and_removes_temp() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("preferences.json");
        let previous = Preferences {
            integrated_titlebar: true,
        };
        save_to(&path, &previous).expect("initial save");
        let replacement = Preferences {
            integrated_titlebar: false,
        };
        let error = save_with(&path, &replacement, |_temp, _path| {
            Err(std::io::Error::other("simulated replace failure"))
        })
        .expect_err("replace should fail");
        assert!(
            error.to_string().starts_with("preferences:"),
            "unexpected error: {error}"
        );
        assert_eq!(load_from(&path).expect("load previous"), previous);
        let entries: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("preferences.json")]);
    }
}
