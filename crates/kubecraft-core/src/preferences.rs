//! Application preferences persisted in the user configuration directory.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::store::config_dir;

const FILE_NAME: &str = "preferences.json";
const MAX_PREFERENCES_BYTES: usize = 16 * 1024;

pub const DEFAULT_ZOOM_PERCENT: u16 = 100;
pub const MIN_ZOOM_PERCENT: u16 = 80;
pub const MAX_ZOOM_PERCENT: u16 = 160;
pub const DEFAULT_EDITOR_FONT_SIZE: u16 = 13;
pub const MIN_EDITOR_FONT_SIZE: u16 = 9;
pub const MAX_EDITOR_FONT_SIZE: u16 = 32;
pub const DEFAULT_TERMINAL_FONT_SIZE: u16 = 13;
pub const MIN_TERMINAL_FONT_SIZE: u16 = 8;
pub const MAX_TERMINAL_FONT_SIZE: u16 = 32;
pub const DEFAULT_TERMINAL_SCROLLBACK: usize = 2_000;
pub const MIN_TERMINAL_SCROLLBACK: usize = 100;
pub const MAX_TERMINAL_SCROLLBACK: usize = 50_000;
pub const DEFAULT_TERMINAL_SHELL: &str = "/bin/sh";

/// Appearance mode selected in preferences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    /// Follow the operating system's light or dark preference.
    #[default]
    System,
    /// Always use the dark palette.
    Dark,
    /// Always use the light palette.
    Light,
}

/// User preferences stored between runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    /// Merge the system title bar into the application's top bar.
    pub integrated_titlebar: bool,
    /// Interface language code; unknown codes fall back to English.
    pub language: String,
    /// Follow the system appearance or force dark/light.
    pub theme: ThemeMode,
    /// Maximize the main window on launch.
    pub start_maximized: bool,
    /// IANA timezone name for displayed timestamps; empty follows the system.
    pub timezone: String,
    /// Interface zoom percentage.
    pub zoom_percent: u16,
    /// Font size in YAML and kubeconfig editors.
    pub editor_font_size: u16,
    /// Show line numbers beside code editors.
    pub editor_line_numbers: bool,
    /// Path to a Helm binary; empty uses `helm` from `PATH`.
    pub helm_path: String,
    /// Shell executable used for new pod terminal sessions.
    pub terminal_shell: String,
    /// Terminal font size.
    pub terminal_font_size: u16,
    /// Scrollback lines kept by new terminal sessions.
    pub terminal_scrollback: usize,
    /// Extensions directory; empty uses the default location.
    pub extensions_dir: String,
    /// Ask GitHub for a newer Kubecraft release at startup and once a day.
    pub check_updates: bool,
    /// Version the user chose not to be told about; empty when none.
    pub skipped_update: String,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            integrated_titlebar: false,
            language: "en".to_owned(),
            theme: ThemeMode::System,
            start_maximized: false,
            timezone: String::new(),
            zoom_percent: DEFAULT_ZOOM_PERCENT,
            editor_font_size: DEFAULT_EDITOR_FONT_SIZE,
            editor_line_numbers: true,
            helm_path: String::new(),
            terminal_shell: DEFAULT_TERMINAL_SHELL.to_owned(),
            terminal_font_size: DEFAULT_TERMINAL_FONT_SIZE,
            terminal_scrollback: DEFAULT_TERMINAL_SCROLLBACK,
            extensions_dir: String::new(),
            check_updates: true,
            skipped_update: String::new(),
        }
    }
}

impl Preferences {
    /// Clamps numeric fields so a hand-edited or older preferences file cannot
    /// break layout, editor, terminal or zoom rendering.
    pub fn sanitized(mut self) -> Self {
        self.zoom_percent = self.zoom_percent.clamp(MIN_ZOOM_PERCENT, MAX_ZOOM_PERCENT);
        self.editor_font_size = self
            .editor_font_size
            .clamp(MIN_EDITOR_FONT_SIZE, MAX_EDITOR_FONT_SIZE);
        self.terminal_font_size = self
            .terminal_font_size
            .clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE);
        self.terminal_scrollback = self
            .terminal_scrollback
            .clamp(MIN_TERMINAL_SCROLLBACK, MAX_TERMINAL_SCROLLBACK);
        self
    }

    /// Validated zoom multiplier for egui.
    pub fn zoom_factor(&self) -> f32 {
        f32::from(self.zoom_percent.clamp(MIN_ZOOM_PERCENT, MAX_ZOOM_PERCENT)) / 100.0
    }

    /// Validated editor font size in points.
    pub fn editor_font_pt(&self) -> f32 {
        f32::from(
            self.editor_font_size
                .clamp(MIN_EDITOR_FONT_SIZE, MAX_EDITOR_FONT_SIZE),
        )
    }

    /// Validated terminal font size in points.
    pub fn terminal_font_pt(&self) -> f32 {
        f32::from(
            self.terminal_font_size
                .clamp(MIN_TERMINAL_FONT_SIZE, MAX_TERMINAL_FONT_SIZE),
        )
    }

    /// Validated scrollback line count for new terminal sessions.
    pub fn terminal_scrollback_lines(&self) -> usize {
        self.terminal_scrollback
            .clamp(MIN_TERMINAL_SCROLLBACK, MAX_TERMINAL_SCROLLBACK)
    }

    /// Helm executable name or path.
    pub fn helm_binary(&self) -> &str {
        let trimmed = self.helm_path.trim();
        if trimmed.is_empty() { "helm" } else { trimmed }
    }

    /// Shell executable used for new pod terminal sessions.
    pub fn terminal_shell_path(&self) -> &str {
        let trimmed = self.terminal_shell.trim();
        if trimmed.is_empty() {
            DEFAULT_TERMINAL_SHELL
        } else {
            trimmed
        }
    }

    /// Custom extensions directory, when set.
    pub fn extensions_directory(&self) -> Option<&Path> {
        let trimmed = self.extensions_dir.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(Path::new(trimmed))
        }
    }

    /// Configured IANA timezone name, when set.
    pub fn timezone_name(&self) -> Option<&str> {
        let trimmed = self.timezone.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }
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
    let preferences: Preferences = serde_json::from_str(&text).map_err(|error| {
        CoreError::Preferences(format!("{}: invalid preferences: {error}", path.display()))
    })?;
    Ok(preferences.sanitized())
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
    let text = serde_json::to_string_pretty(&preferences.clone().sanitized())
        .map_err(|error| CoreError::Preferences(error.to_string()))?;
    if text.len().saturating_add(1) > MAX_PREFERENCES_BYTES {
        return Err(CoreError::Preferences(format!(
            "{}: preferences file exceeds {MAX_PREFERENCES_BYTES} bytes",
            path.display()
        )));
    }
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

fn resolve_timezone(name: &str) -> jiff::tz::TimeZone {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return jiff::tz::TimeZone::system();
    }
    jiff::tz::TimeZone::get(trimmed).unwrap_or_else(|_| jiff::tz::TimeZone::system())
}

/// Whether `name` is empty (system timezone) or a known IANA timezone.
pub fn timezone_is_known(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty() || jiff::tz::TimeZone::get(trimmed).is_ok()
}

/// Formats the current clock in the configured timezone.
pub fn current_clock(timezone: &str) -> String {
    format_clock(timezone, Timestamp::now())
}

/// Age and local date of an RFC 3339 time, for example `3d` and `2026-01-02 04:04`.
pub fn age_and_clock(timezone: &str, time: &str) -> Option<(String, String)> {
    let timestamp: Timestamp = time.parse().ok()?;
    let age = crate::pods::format_age_secs(Timestamp::now().duration_since(timestamp).as_secs());
    Some((age, format_clock(timezone, timestamp)))
}

/// Formats a Unix time like [`format_clock`]; one out of range reads as empty.
pub fn format_unix_clock(timezone: &str, unix_secs: i64) -> String {
    Timestamp::from_second(unix_secs)
        .map(|timestamp| format_clock(timezone, timestamp))
        .unwrap_or_default()
}

/// Formats `timestamp` as `YYYY-MM-DD HH:MM` in the configured timezone,
/// falling back to the system timezone when the name is unknown.
pub fn format_clock(timezone: &str, timestamp: Timestamp) -> String {
    let zoned = timestamp.to_zoned(resolve_timezone(timezone));
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        zoned.year(),
        zoned.month(),
        zoned.day(),
        zoned.hour(),
        zoned.minute()
    )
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
            language: "fr".to_owned(),
            theme: ThemeMode::Light,
            start_maximized: true,
            timezone: "Europe/Paris".to_owned(),
            zoom_percent: 125,
            editor_font_size: 16,
            editor_line_numbers: false,
            helm_path: "/opt/helm".to_owned(),
            terminal_shell: "/bin/bash".to_owned(),
            terminal_font_size: 15,
            terminal_scrollback: 5_000,
            extensions_dir: "/tmp/extensions".to_owned(),
            check_updates: false,
            skipped_update: "9.8.7".to_owned(),
        };
        save_to(&path, &preferences).expect("save");
        assert_eq!(load_from(&path).expect("load"), preferences);
        let updated = Preferences {
            theme: ThemeMode::Dark,
            integrated_titlebar: false,
            ..preferences.clone()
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
        fs::write(&partial, r#"{"integrated_titlebar":true}"#).expect("write");
        let loaded = load_from(&partial).expect("load");
        assert!(loaded.integrated_titlebar);
        assert_eq!(loaded.language, "en");
        assert_eq!(loaded.theme, Preferences::default().theme);
        assert_eq!(loaded.terminal_shell, DEFAULT_TERMINAL_SHELL);
        assert!(loaded.check_updates);
        let broken = dir.path().join("broken.json");
        fs::write(&broken, "not json").expect("write");
        let error = load_from(&broken).expect_err("broken json should be reported");
        assert!(
            error.to_string().starts_with("preferences:"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn invalid_numeric_values_are_clamped() {
        let preferences = Preferences {
            zoom_percent: 10,
            editor_font_size: 1,
            terminal_font_size: 999,
            terminal_scrollback: 1,
            ..Preferences::default()
        }
        .sanitized();
        assert_eq!(preferences.zoom_percent, MIN_ZOOM_PERCENT);
        assert_eq!(preferences.editor_font_size, MIN_EDITOR_FONT_SIZE);
        assert_eq!(preferences.terminal_font_size, MAX_TERMINAL_FONT_SIZE);
        assert_eq!(preferences.terminal_scrollback, MIN_TERMINAL_SCROLLBACK);
    }

    #[test]
    fn binary_and_shell_helpers_fall_back_to_defaults() {
        let preferences = Preferences::default();
        assert_eq!(preferences.helm_binary(), "helm");
        assert_eq!(preferences.terminal_shell_path(), "/bin/sh");
        assert!(preferences.extensions_directory().is_none());
        let custom = Preferences {
            helm_path: "/opt/helm".to_owned(),
            terminal_shell: "  ".to_owned(),
            extensions_dir: "/tmp/ext".to_owned(),
            ..Preferences::default()
        };
        assert_eq!(custom.helm_binary(), "/opt/helm");
        assert_eq!(custom.terminal_shell_path(), "/bin/sh");
        assert_eq!(custom.extensions_directory(), Some(Path::new("/tmp/ext")));
    }

    #[test]
    fn clock_formats_in_requested_timezone() {
        let timestamp: Timestamp = "2026-12-26T20:05:00Z".parse().expect("timestamp");
        assert_eq!(format_clock("UTC", timestamp), "2026-12-26 20:05");
        assert_eq!(format_clock("Europe/Paris", timestamp), "2026-12-26 21:05");
        assert!(timezone_is_known(""));
        assert!(timezone_is_known("UTC"));
        assert!(!timezone_is_known("Not/AZone"));
        // Unknown names fall back to the system timezone instead of panicking.
        assert!(!format_clock("Not/AZone", timestamp).is_empty());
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
    fn oversized_save_is_refused_and_preserves_existing_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("preferences.json");
        let previous = Preferences {
            integrated_titlebar: true,
            ..Preferences::default()
        };
        save_to(&path, &previous).expect("initial save");
        let oversized = Preferences {
            timezone: "x".repeat(MAX_PREFERENCES_BYTES),
            ..Preferences::default()
        };
        let error = save_to(&path, &oversized).expect_err("oversized save should fail");
        assert!(
            error.to_string().contains("exceeds"),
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

    #[test]
    fn failed_save_preserves_previous_preferences_and_removes_temp() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("preferences.json");
        let previous = Preferences {
            integrated_titlebar: true,
            ..Preferences::default()
        };
        save_to(&path, &previous).expect("initial save");
        let replacement = Preferences {
            integrated_titlebar: false,
            ..Preferences::default()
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
