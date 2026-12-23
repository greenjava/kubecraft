//! Private storage for kubeconfigs added from the application.
//!
//! Files live under the user's Kubecraft configuration directory and are never merged
//! into `~/.kube/config`. Each added YAML document becomes one file with owner-only
//! permissions on Unix.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use directories::ProjectDirs;

use crate::error::CoreError;

const KUBECONFIG_DIR: &str = "kubeconfigs";

/// The directory holding kubeconfigs added inside Kubecraft.
#[derive(Clone, Debug)]
pub struct KubeconfigStore {
    dir: PathBuf,
}

/// The user configuration directory of Kubecraft.
pub fn config_dir() -> Result<PathBuf, CoreError> {
    let dirs = ProjectDirs::from("app", "kubecraft", "Kubecraft").ok_or_else(|| {
        CoreError::Store("cannot determine the user configuration directory".to_owned())
    })?;
    Ok(dirs.config_dir().to_path_buf())
}

impl KubeconfigStore {
    /// Opens the store under the user's configuration directory.
    pub fn open_default() -> Result<Self, CoreError> {
        Ok(Self {
            dir: config_dir()?.join(KUBECONFIG_DIR),
        })
    }

    /// Opens a store at an explicit directory, for tests and portable setups.
    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The directory holding the stored kubeconfigs.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Creates the store directory if it does not exist yet.
    pub fn ensure(&self) -> Result<(), CoreError> {
        fs::create_dir_all(&self.dir)
            .map_err(|error| CoreError::Store(format!("{}: {error}", self.dir.display())))
    }

    /// Writes a new kubeconfig file and returns its path.
    pub fn add(&self, yaml: &str) -> Result<PathBuf, CoreError> {
        self.ensure()?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        for attempt in 0..1000_u32 {
            let name = if attempt == 0 {
                format!("kubeconfig-{stamp}.yaml")
            } else {
                format!("kubeconfig-{stamp}-{attempt}.yaml")
            };
            let path = self.dir.join(name);
            match write_new_private(&path, yaml) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(CoreError::Store(format!("{}: {error}", path.display())));
                }
            }
        }
        Err(CoreError::Store(
            "could not choose a file name for the new kubeconfig".to_owned(),
        ))
    }

    /// Lists stored kubeconfig files in stable order.
    pub fn files(&self) -> Result<Vec<PathBuf>, CoreError> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(CoreError::Store(format!("{}: {error}", self.dir.display())));
            }
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_file() && has_kubeconfig_extension(path))
            .collect();
        files.sort();
        Ok(files)
    }
}

fn has_kubeconfig_extension(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("yaml" | "yml" | "conf" | "config")
    ) || path.extension().is_none()
}

fn write_new_private(path: &Path, yaml: &str) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(yaml.as_bytes())?;
    if !yaml.ends_with('\n') {
        file.write_all(b"\n")?;
    }
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KUBECONFIG: &str = r#"apiVersion: v1
kind: Config
current-context: added
clusters:
  - name: added-cluster
    cluster:
      server: https://added.example.test:6443
contexts:
  - name: added
    context:
      cluster: added-cluster
      user: added-user
users:
  - name: added-user
    user: {}
"#;

    #[test]
    fn missing_directory_lists_no_files_and_add_creates_it() {
        let root = tempfile::tempdir().expect("temp dir");
        let store = KubeconfigStore::at(root.path().join("kubeconfigs"));
        assert!(store.files().expect("files").is_empty());
        let path = store.add(KUBECONFIG).expect("stored");
        assert!(path.exists());
        assert_eq!(store.files().expect("files"), vec![path.clone()]);
        let content = fs::read_to_string(&path).expect("read");
        assert_eq!(content, KUBECONFIG);
    }

    #[test]
    fn two_adds_create_two_distinct_files() {
        let root = tempfile::tempdir().expect("temp dir");
        let store = KubeconfigStore::at(root.path().join("kubeconfigs"));
        let first = store.add(KUBECONFIG).expect("first");
        let second = store.add(KUBECONFIG).expect("second");
        assert_ne!(first, second);
        assert_eq!(store.files().expect("files").len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn stored_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("temp dir");
        let store = KubeconfigStore::at(root.path().join("kubeconfigs"));
        let path = store.add(KUBECONFIG).expect("stored");
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
