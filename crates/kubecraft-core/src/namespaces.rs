//! Namespaces typed by the user, remembered for each context.
//!
//! They stand in for the namespace list when the credentials cannot read it.

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
pub use crate::mcp::is_valid_namespace;
use crate::portforward::{rename_over, write_temp_private};
use crate::store::config_dir;

const FILE_NAME: &str = "namespaces.json";
const MAX_CONTEXTS: usize = 1000;
/// Most namespaces remembered for one context.
pub const MAX_NAMESPACES: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ContextNamespaces {
    context: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kubeconfig: Option<PathBuf>,
    namespaces: Vec<String>,
}

impl ContextNamespaces {
    fn is_for(&self, context: &str, kubeconfig: Option<&Path>) -> bool {
        self.context == context && self.kubeconfig.as_deref() == kubeconfig
    }
}

/// Loads the namespaces remembered for one context, sorted.
pub fn load_namespaces(context: &str, kubeconfig: Option<&Path>) -> Result<Vec<String>, CoreError> {
    load_from(&config_dir()?.join(FILE_NAME), context, kubeconfig)
}

/// Replaces the namespaces remembered for one context, keeping those of the others.
pub fn save_namespaces(
    context: &str,
    kubeconfig: Option<&Path>,
    namespaces: &[String],
) -> Result<(), CoreError> {
    save_to(
        &config_dir()?.join(FILE_NAME),
        context,
        kubeconfig,
        namespaces,
    )
}

fn store_error(path: &Path, error: &dyn fmt::Display) -> CoreError {
    CoreError::Store(format!("{}: {error}", path.display()))
}

fn read_all(path: &Path) -> Result<Vec<ContextNamespaces>, CoreError> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| store_error(path, &error)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(store_error(path, &error)),
    }
}

fn load_from(
    path: &Path,
    context: &str,
    kubeconfig: Option<&Path>,
) -> Result<Vec<String>, CoreError> {
    let mut namespaces = read_all(path)?
        .into_iter()
        .find(|entry| entry.is_for(context, kubeconfig))
        .map(|entry| entry.namespaces)
        .unwrap_or_default();
    // The file can be edited by hand, and these names end up in API paths.
    namespaces.retain(|namespace| is_valid_namespace(namespace));
    namespaces.sort();
    namespaces.dedup();
    namespaces.truncate(MAX_NAMESPACES);
    Ok(namespaces)
}

fn save_to(
    path: &Path,
    context: &str,
    kubeconfig: Option<&Path>,
    namespaces: &[String],
) -> Result<(), CoreError> {
    if let Some(invalid) = namespaces.iter().find(|name| !is_valid_namespace(name)) {
        return Err(CoreError::Invalid(format!(
            "`{invalid}` is not a valid namespace name"
        )));
    }
    let mut namespaces = namespaces.to_vec();
    namespaces.sort();
    namespaces.dedup();
    if namespaces.len() > MAX_NAMESPACES {
        return Err(store_error(
            path,
            &format!("more than {MAX_NAMESPACES} namespaces for one context"),
        ));
    }
    // An unreadable store is reported rather than replaced, so other contexts keep theirs.
    let mut entries = read_all(path)?;
    entries.retain(|entry| !entry.is_for(context, kubeconfig));
    if !namespaces.is_empty() {
        entries.push(ContextNamespaces {
            context: context.to_owned(),
            kubeconfig: kubeconfig.map(Path::to_path_buf),
            namespaces,
        });
    }
    if entries.len() > MAX_CONTEXTS {
        return Err(store_error(
            path,
            &format!("more than {MAX_CONTEXTS} contexts"),
        ));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| store_error(path, &error))?;
    }
    let text = serde_json::to_string_pretty(&entries).map_err(|error| store_error(path, &error))?;
    let temp = write_temp_private(path, text.as_bytes())?;
    rename_over(&temp, path).map_err(|error| {
        let _ = fs::remove_file(&temp);
        store_error(path, &error)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn each_context_keeps_its_own_namespaces() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("nested").join(FILE_NAME);
        let file = Path::new("/tmp/example-kubeconfig");
        save_to(&path, "dev", None, &names(&["shop", "batch", "shop"])).expect("save");
        save_to(&path, "dev", Some(file), &names(&["other"])).expect("save");
        assert_eq!(
            load_from(&path, "dev", None).expect("load"),
            ["batch", "shop"]
        );
        assert_eq!(
            load_from(&path, "dev", Some(file)).expect("load"),
            ["other"]
        );
        assert!(load_from(&path, "prod", None).expect("load").is_empty());

        save_to(&path, "dev", None, &[]).expect("clear");
        assert!(load_from(&path, "dev", None).expect("load").is_empty());
        assert_eq!(
            load_from(&path, "dev", Some(file)).expect("load"),
            ["other"]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn invalid_names_are_rejected_and_ignored() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(FILE_NAME);
        for invalid in ["", "Shop", "a/b", "-a", "a b"] {
            assert!(save_to(&path, "dev", None, &names(&[invalid])).is_err());
        }
        assert!(!path.exists());
        fs::write(&path, r#"[{"context":"dev","namespaces":["../x","shop"]}]"#).expect("write");
        assert_eq!(load_from(&path, "dev", None).expect("load"), ["shop"]);
    }

    #[test]
    fn a_broken_store_is_reported_and_kept() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(FILE_NAME);
        assert!(load_from(&path, "dev", None).expect("missing").is_empty());
        fs::write(&path, "not json").expect("write");
        assert!(load_from(&path, "dev", None).is_err());
        assert!(save_to(&path, "dev", None, &names(&["shop"])).is_err());
        assert_eq!(fs::read_to_string(&path).expect("read"), "not json");
    }
}
