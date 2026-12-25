//! MCP access policy and cluster-facing helpers for the MCP server.
//!
//! The policy lives in `<config>/mcp.json` and is shared by the desktop app (which edits
//! it from the MCP page) and the stdio server (which re-reads it on every tool call, so
//! changes apply without restarting the MCP client). Contexts are disabled unless they
//! have an explicit server-bound `read-only` entry; `default_mode` is kept for
//! serialization compatibility but an entry-less context has no server binding and is
//! therefore denied by the MCP server.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{ContextInfo, load_inventory, load_inventory_from};
use crate::error::CoreError;
use crate::store::{KubeconfigStore, config_dir};

const FILE_NAME: &str = "mcp.json";
/// Upper bound on the policy file size read from disk.
pub const MAX_POLICY_BYTES: u64 = 1024 * 1024;

/// How much access the MCP server grants to a kubeconfig context.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpMode {
    /// No cluster request may be made for the context; `list_contexts` may still report
    /// its name, cluster and enabled flag without exposing its server URL.
    #[default]
    Disabled,
    /// Read-only tools (list, get, logs, metrics) are allowed.
    ReadOnly,
}

impl McpMode {
    /// Whether tools may read from a context in this mode.
    pub fn allows_read(self) -> bool {
        matches!(self, Self::ReadOnly)
    }
}

/// Access rules for one context.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextPolicy {
    #[serde(default)]
    pub mode: McpMode,
    /// Allowed namespaces; an empty list allows every namespace.
    #[serde(default)]
    pub namespaces: Vec<String>,
    /// Sanitized API server URL recorded when the policy was authored; access is denied
    /// unless the resolved context advertises the same server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
}

impl ContextPolicy {
    /// Whether `namespace` is allowed by the list (or the list is empty).
    pub fn allows_namespace(&self, namespace: &str) -> bool {
        self.namespaces.is_empty() || self.namespaces.iter().any(|allowed| allowed == namespace)
    }

    /// Whether the resolved context's sanitized server URL matches the recorded binding.
    pub fn server_matches(&self, server: Option<&str>) -> bool {
        match (self.server.as_deref(), server) {
            (Some(expected), Some(actual)) => expected == actual,
            _ => false,
        }
    }
}

/// Persisted MCP policy for every known and unknown context.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpPolicy {
    #[serde(default)]
    pub default_mode: McpMode,
    #[serde(default)]
    pub contexts: BTreeMap<String, ContextPolicy>,
}

impl McpPolicy {
    /// Effective policy for `context`: its entry, or `default_mode` with every namespace.
    pub fn policy_for(&self, context: &str) -> ContextPolicy {
        self.contexts
            .get(context)
            .cloned()
            .unwrap_or(ContextPolicy {
                mode: self.default_mode,
                namespaces: Vec::new(),
                server: None,
            })
    }

    /// Trims and deduplicates namespace names, rejecting a nonempty allowlist whose
    /// entries are all blank or not valid DNS labels instead of widening it.
    pub fn normalize(&mut self) -> Result<(), CoreError> {
        for (context, policy) in &mut self.contexts {
            let had_entries = !policy.namespaces.is_empty();
            let mut seen = HashSet::new();
            policy.namespaces = policy
                .namespaces
                .iter()
                .map(|namespace| namespace.trim().to_owned())
                .filter(|namespace| !namespace.is_empty() && seen.insert(namespace.clone()))
                .collect();
            if had_entries && policy.namespaces.is_empty() {
                return Err(CoreError::Store(format!(
                    "context `{context}` has a namespace allowlist with no valid namespace names"
                )));
            }
            if let Some(invalid) = policy
                .namespaces
                .iter()
                .find(|namespace| !is_valid_namespace(namespace))
            {
                return Err(CoreError::Store(format!(
                    "context `{context}` has invalid namespace `{invalid}`"
                )));
            }
        }
        Ok(())
    }
}

/// Whether `namespace` is a valid Kubernetes DNS label (lowercase alphanumeric or `-`).
pub fn is_valid_namespace(namespace: &str) -> bool {
    !namespace.is_empty()
        && namespace.len() <= 63
        && namespace
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && namespace
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && namespace
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
}

/// The policy file under the user configuration directory.
pub fn policy_path() -> Result<PathBuf, CoreError> {
    Ok(config_dir()?.join(FILE_NAME))
}

/// Loads the policy from the user configuration directory.
pub fn load_policy() -> Result<McpPolicy, CoreError> {
    load_policy_from(&policy_path()?)
}

/// Loads a policy file; a missing file means every context is disabled.
pub fn load_policy_from(path: &Path) -> Result<McpPolicy, CoreError> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(McpPolicy::default()),
        Err(error) => {
            return Err(CoreError::Store(format!("{}: {error}", path.display())));
        }
    };
    let mut bytes = Vec::new();
    file.take(MAX_POLICY_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))?;
    if bytes.len() as u64 > MAX_POLICY_BYTES {
        return Err(CoreError::Store(format!(
            "{}: policy file exceeds {MAX_POLICY_BYTES} bytes",
            path.display()
        )));
    }
    let text = String::from_utf8(bytes)
        .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))?;
    let mut policy: McpPolicy = serde_json::from_str(&text)
        .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))?;
    policy.normalize()?;
    Ok(policy)
}

/// Saves the policy to the user configuration directory.
pub fn save_policy(policy: &McpPolicy) -> Result<(), CoreError> {
    save_policy_to(&policy_path()?, policy)
}

/// Merges per-context updates into the latest on-disk policy under an interprocess lock.
///
/// Only the updated contexts are replaced, so another Kubecraft instance editing a
/// different context does not lose its change. Returns the merged policy that was saved.
pub fn update_context_policies(
    updates: &BTreeMap<String, ContextPolicy>,
) -> Result<McpPolicy, CoreError> {
    update_context_policies_at(&policy_path()?, updates)
}

/// Merges per-context updates into `path` under a lock file; used by the app worker and tests.
pub fn update_context_policies_at(
    path: &Path,
    updates: &BTreeMap<String, ContextPolicy>,
) -> Result<McpPolicy, CoreError> {
    ensure_parent(path)?;
    let lock_path = path.with_extension("lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| CoreError::Store(format!("{}: {error}", lock_path.display())))?;
    lock_with_deadline(&lock, &lock_path)?;
    let result = (|| {
        let mut policy = load_policy_from(path)?;
        for (context, update) in updates {
            policy.contexts.insert(context.clone(), update.clone());
        }
        policy.normalize()?;
        save_policy_to(path, &policy)?;
        Ok(policy)
    })();
    let _ = lock.unlock();
    result
}

fn lock_with_deadline(lock: &fs::File, path: &Path) -> Result<(), CoreError> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(CoreError::Store(format!(
                        "timed out waiting for the MCP policy lock {}",
                        path.display()
                    )));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(CoreError::Store(format!("{}: {error}", path.display())));
            }
        }
    }
}

fn ensure_parent(path: &Path) -> Result<(), CoreError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| CoreError::Store(format!("{}: {error}", parent.display())))?;
    }
    Ok(())
}

/// Saves a policy file atomically with owner-only permissions on Unix.
pub fn save_policy_to(path: &Path, policy: &McpPolicy) -> Result<(), CoreError> {
    let mut normalized = policy.clone();
    normalized.normalize()?;
    ensure_parent(path)?;
    let text = serde_json::to_string_pretty(&normalized)
        .map_err(|error| CoreError::Store(error.to_string()))?;
    let temp = write_temp_private(path, text.as_bytes())?;
    if let Err(error) = rename_over(&temp, path) {
        // Keep the temp file on failure so the latest policy is not lost.
        return Err(CoreError::Store(format!(
            "{}: {error} (new policy left at {})",
            path.display(),
            temp.display()
        )));
    }
    Ok(())
}

fn rename_over(temp: &Path, path: &Path) -> std::io::Result<()> {
    match fs::rename(temp, path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(error) => {
            // Windows refuses to replace an existing file with rename. Move the old
            // file aside first and restore it if installing the replacement fails.
            if !path.exists() {
                return Err(error);
            }
            let backup = (0..1000_u32)
                .map(|attempt| {
                    path.with_extension(if attempt == 0 {
                        format!("bak-{}", std::process::id())
                    } else {
                        format!("bak-{}-{attempt}", std::process::id())
                    })
                })
                .find(|candidate| !candidate.exists())
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "could not choose a policy backup path",
                    )
                })?;
            fs::rename(path, &backup)?;
            match fs::rename(temp, path) {
                Ok(()) => {
                    let _ = fs::remove_file(&backup);
                    Ok(())
                }
                Err(error) => {
                    let _ = fs::rename(&backup, path);
                    Err(error)
                }
            }
        }
        #[cfg(not(windows))]
        Err(error) => Err(error),
    }
}

fn write_temp_private(path: &Path, bytes: &[u8]) -> Result<PathBuf, CoreError> {
    for attempt in 0..1000_u32 {
        let temp = if attempt == 0 {
            path.with_extension(format!("tmp-{}", std::process::id()))
        } else {
            path.with_extension(format!("tmp-{}-{attempt}", std::process::id()))
        };
        match write_private_new(&temp, bytes) {
            Ok(()) => return Ok(temp),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(CoreError::Store(format!("{}: {error}", temp.display())));
            }
        }
    }
    Err(CoreError::Store(format!(
        "could not create a temporary policy file next to {}",
        path.display()
    )))
}

fn write_private_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()
}

/// One context visible to the MCP server, from the default kubeconfig or the app's store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpContext {
    pub info: ContextInfo,
    pub custom: bool,
    /// Stored kubeconfig file, or `None` for the default kubeconfig source.
    pub kubeconfig: Option<PathBuf>,
}

/// Contexts discovered for MCP, plus errors from kubeconfig files that could not be read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpContextList {
    pub contexts: Vec<McpContext>,
    pub errors: Vec<String>,
}

/// Lists every context from the main kubeconfig and the kubeconfigs added in Kubecraft.
///
/// Context names are deduplicated with the main kubeconfig taking precedence.
pub fn mcp_contexts() -> McpContextList {
    mcp_contexts_from(None)
}

/// Lists every context using an explicit main kubeconfig, or the default source when `None`.
///
/// The app's stored kubeconfigs are always appended and context names are deduplicated with
/// the main kubeconfig taking precedence. Unreadable files are reported in `errors` while
/// contexts from readable files remain available.
pub fn mcp_contexts_from(main: Option<&Path>) -> McpContextList {
    let mut contexts = Vec::new();
    let mut errors = Vec::new();
    let mut seen = HashSet::new();
    let inventory = match main {
        Some(path) => load_inventory_from(path),
        None => load_inventory(),
    };
    match inventory {
        Ok(inventory) if !inventory.ambiguous.is_empty() => {
            let prefix = main
                .map(|path| format!("{}: ", path.display()))
                .unwrap_or_default();
            for message in inventory.ambiguous {
                errors.push(format!("{prefix}{message}"));
            }
        }
        Ok(inventory) => {
            for info in inventory.contexts {
                if seen.insert(info.name.clone()) {
                    contexts.push(McpContext {
                        info,
                        custom: false,
                        kubeconfig: main.map(Path::to_path_buf),
                    });
                }
            }
        }
        Err(error) => errors.push(match main {
            Some(path) => format!("{}: {error}", path.display()),
            None => error.to_string(),
        }),
    }
    match KubeconfigStore::open_default() {
        Ok(store) => match store.files() {
            Ok(files) => {
                for path in files {
                    match load_inventory_from(&path) {
                        Ok(inventory) if !inventory.ambiguous.is_empty() => {
                            for message in inventory.ambiguous {
                                errors.push(format!("{}: {message}", path.display()));
                            }
                        }
                        Ok(inventory) => {
                            for info in inventory.contexts {
                                if seen.insert(info.name.clone()) {
                                    contexts.push(McpContext {
                                        info,
                                        custom: true,
                                        kubeconfig: Some(path.clone()),
                                    });
                                }
                            }
                        }
                        Err(error) => errors.push(format!("{}: {error}", path.display())),
                    }
                }
            }
            Err(error) => errors.push(error.to_string()),
        },
        Err(error) => errors.push(error.to_string()),
    }
    McpContextList { contexts, errors }
}

/// Finds the context named `name` across the main kubeconfig and the app's store.
pub fn locate_context(name: &str) -> Result<Option<McpContext>, CoreError> {
    locate_context_from(name, None)
}

/// Finds `name` using an explicit main kubeconfig, or the default source when `None`.
///
/// Unreadable kubeconfig files are surfaced as an error when no readable file defines the
/// requested context, so callers never mistake inaccessible data for an absent context.
pub fn locate_context_from(
    name: &str,
    main: Option<&Path>,
) -> Result<Option<McpContext>, CoreError> {
    let inventory = mcp_contexts_from(main);
    if let Some(found) = inventory
        .contexts
        .into_iter()
        .find(|context| context.info.name == name)
    {
        return Ok(Some(found));
    }
    if !inventory.errors.is_empty() {
        return Err(CoreError::Contexts(inventory.errors.join(" · ")));
    }
    Ok(None)
}

/// Replaces Secret values for a known resource kind, then redacts nested kind-tagged Secrets.
///
/// List responses may omit `kind` on their items, so callers that know the resource kind
/// (from [`crate::resources::ResourceDef`]) must use this instead of [`redact_sensitive`].
pub fn redact_resource(value: &mut Value, kind: &str) {
    if kind == "Secret" {
        redact_secret_object(value);
    }
    redact_sensitive(value);
}

fn redact_secret_object(value: &mut Value) {
    if let Value::Object(map) = value {
        redact_secret_fields(map);
    }
}

const LAST_APPLIED_ANNOTATION: &str = "kubectl.kubernetes.io/last-applied-configuration";

fn redact_secret_fields(map: &mut serde_json::Map<String, Value>) {
    for field in ["data", "stringData"] {
        if let Some(Value::Object(entries)) = map.get_mut(field) {
            for entry in entries.values_mut() {
                *entry = Value::String("<redacted>".to_owned());
            }
        }
    }
}

fn remove_last_applied_annotation(value: &mut Value) {
    if let Value::Object(map) = value
        && let Some(Value::Object(metadata)) = map.get_mut("metadata")
        && let Some(Value::Object(annotations)) = metadata.get_mut("annotations")
    {
        annotations.remove(LAST_APPLIED_ANNOTATION);
    }
}

/// Removes the last-applied annotation from any kind and replaces Secret values
/// (`data`/`stringData`) with a placeholder.
///
/// Objects carrying `"kind": "Secret"` are also redacted here; use [`redact_resource`]
/// for list items whose kind is known from the request.
pub fn redact_sensitive(value: &mut Value) {
    remove_last_applied_annotation(value);
    match value {
        Value::Object(map) => {
            if map.get("kind").and_then(Value::as_str) == Some("Secret") {
                redact_secret_fields(map);
            }
            for child in map.values_mut() {
                redact_sensitive(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_sensitive(item);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_policy_disables_every_context() {
        let dir = tempfile::tempdir().expect("temp dir");
        let policy = load_policy_from(&dir.path().join("mcp.json")).expect("policy");
        assert_eq!(policy, McpPolicy::default());
        assert_eq!(policy.policy_for("prod").mode, McpMode::Disabled);
        assert!(!policy.policy_for("prod").mode.allows_read());
    }

    #[test]
    fn policy_round_trips_and_normalizes_namespaces() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        let mut policy = McpPolicy::default();
        policy.contexts.insert(
            "prod".to_owned(),
            ContextPolicy {
                mode: McpMode::ReadOnly,
                namespaces: vec![
                    " payments ".to_owned(),
                    String::new(),
                    "payments".to_owned(),
                    "monitoring".to_owned(),
                ],
                server: None,
            },
        );
        save_policy_to(&path, &policy).expect("save");
        let loaded = load_policy_from(&path).expect("load");
        let prod = loaded.policy_for("prod");
        assert_eq!(prod.mode, McpMode::ReadOnly);
        assert_eq!(prod.namespaces, vec!["payments", "monitoring"]);
        assert!(prod.allows_namespace("payments"));
        assert!(!prod.allows_namespace("default"));
        assert_eq!(loaded.policy_for("dev").mode, McpMode::Disabled);
    }

    #[test]
    fn saving_over_an_existing_policy_replaces_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        let mut first = McpPolicy::default();
        first.contexts.insert(
            "dev".to_owned(),
            ContextPolicy {
                mode: McpMode::ReadOnly,
                namespaces: Vec::new(),
                server: None,
            },
        );
        save_policy_to(&path, &first).expect("first save");
        let second = McpPolicy {
            default_mode: McpMode::ReadOnly,
            ..McpPolicy::default()
        };
        save_policy_to(&path, &second).expect("second save");
        let loaded = load_policy_from(&path).expect("load");
        assert_eq!(loaded.default_mode, McpMode::ReadOnly);
        assert!(!loaded.contexts.contains_key("dev"));
        assert_eq!(loaded.policy_for("dev").mode, McpMode::ReadOnly);
    }

    #[test]
    fn server_binding_requires_an_exact_match() {
        let policy = ContextPolicy {
            mode: McpMode::ReadOnly,
            namespaces: Vec::new(),
            server: Some("https://prod.example.test:6443".to_owned()),
        };
        assert!(policy.server_matches(Some("https://prod.example.test:6443")));
        assert!(!policy.server_matches(Some("https://other.example.test:6443")));
        assert!(!policy.server_matches(None));
        let unbound = ContextPolicy::default();
        assert!(!unbound.server_matches(Some("https://prod.example.test:6443")));
    }

    #[test]
    fn blank_only_namespace_allowlist_is_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        let mut policy = McpPolicy::default();
        policy.contexts.insert(
            "prod".to_owned(),
            ContextPolicy {
                mode: McpMode::ReadOnly,
                namespaces: vec!["  ".to_owned()],
                server: None,
            },
        );
        assert!(save_policy_to(&path, &policy).is_err());
        fs::write(
            &path,
            r#"{"contexts":{"prod":{"mode":"read-only","namespaces":[" "]}}}"#,
        )
        .expect("write");
        assert!(load_policy_from(&path).is_err());
    }

    #[test]
    fn context_updates_merge_with_latest_on_disk_policy() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        let mut initial = McpPolicy::default();
        initial.contexts.insert(
            "prod".to_owned(),
            ContextPolicy {
                mode: McpMode::ReadOnly,
                namespaces: vec!["payments".to_owned()],
                server: None,
            },
        );
        save_policy_to(&path, &initial).expect("initial save");
        // Another instance disables prod.
        let mut other = load_policy_from(&path).expect("load");
        other.contexts.insert(
            "prod".to_owned(),
            ContextPolicy {
                mode: McpMode::Disabled,
                namespaces: Vec::new(),
                server: None,
            },
        );
        save_policy_to(&path, &other).expect("other save");
        // This instance only updates staging; merge must keep prod disabled.
        let mut updates = BTreeMap::new();
        updates.insert(
            "staging".to_owned(),
            ContextPolicy {
                mode: McpMode::ReadOnly,
                namespaces: Vec::new(),
                server: None,
            },
        );
        let merged = update_context_policies_at(&path, &updates).expect("merge");
        assert_eq!(merged.policy_for("prod").mode, McpMode::Disabled);
        assert_eq!(merged.policy_for("staging").mode, McpMode::ReadOnly);
        let loaded = load_policy_from(&path).expect("reload");
        assert_eq!(loaded.policy_for("prod").mode, McpMode::Disabled);
        assert_eq!(loaded.policy_for("staging").mode, McpMode::ReadOnly);
    }

    #[test]
    fn missing_policy_does_not_resurrect_leftover_backups() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        let backup = dir.path().join("mcp.bak-123");
        fs::write(
            &backup,
            r#"{"contexts":{"prod":{"mode":"read-only","namespaces":[]}}}"#,
        )
        .expect("write backup");
        let loaded = load_policy_from(&path).expect("missing policy loads default");
        assert_eq!(loaded, McpPolicy::default());
        assert_eq!(loaded.policy_for("prod").mode, McpMode::Disabled);
    }

    #[test]
    fn invalid_namespace_allowlist_entry_is_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        fs::write(
            &path,
            r#"{"contexts":{"prod":{"mode":"read-only","namespaces":["bad/ns"]}}}"#,
        )
        .expect("write");
        assert!(load_policy_from(&path).is_err());
        fs::write(
            &path,
            r#"{"contexts":{"prod":{"mode":"read-only","namespaces":["Upper"]}}}"#,
        )
        .expect("write");
        assert!(load_policy_from(&path).is_err());
    }

    #[test]
    fn oversized_policy_file_is_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        fs::write(&path, vec![b' '; (MAX_POLICY_BYTES as usize) + 1]).expect("write");
        assert!(load_policy_from(&path).is_err());
    }

    #[test]
    fn malformed_policy_is_an_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        fs::write(&path, "{not json").expect("write");
        assert!(load_policy_from(&path).is_err());
        fs::write(
            &path,
            r#"{"contexts":{"prod":{"mode":"read-only","namespace":["payments"]}}}"#,
        )
        .expect("write");
        assert!(load_policy_from(&path).is_err());
        fs::write(&path, r#"{"unknown_key": true}"#).expect("write");
        assert!(load_policy_from(&path).is_err());
    }

    #[test]
    fn empty_namespace_list_allows_every_namespace() {
        let policy = ContextPolicy {
            mode: McpMode::ReadOnly,
            namespaces: Vec::new(),
            server: None,
        };
        assert!(policy.allows_namespace("anything"));
    }

    #[test]
    fn secret_values_are_redacted_but_keys_stay_visible() {
        let mut value = serde_json::json!({
            "kind": "Secret",
            "metadata": {
                "name": "db",
                "namespace": "app",
                "annotations": {
                    "kubectl.kubernetes.io/last-applied-configuration": "{\"data\":{\"password\":\"c2VjcmV0\"}}",
                    "example.com/owner": "platform"
                }
            },
            "type": "Opaque",
            "data": { "password": "c2VjcmV0", "user": "YWRtaW4=" },
            "stringData": { "token": "plain" }
        });
        redact_sensitive(&mut value);
        assert_eq!(value["data"]["password"], "<redacted>");
        assert_eq!(value["data"]["user"], "<redacted>");
        assert_eq!(value["stringData"]["token"], "<redacted>");
        assert_eq!(value["metadata"]["name"], "db");
        assert_eq!(value["type"], "Opaque");
        assert!(
            value["metadata"]["annotations"]
                .get("kubectl.kubernetes.io/last-applied-configuration")
                .is_none()
        );
        assert_eq!(
            value["metadata"]["annotations"]["example.com/owner"],
            "platform"
        );
    }

    #[test]
    fn secrets_inside_lists_are_redacted() {
        let mut value = serde_json::json!({
            "items": [
                { "kind": "Secret", "data": { "key": "dmFsdWU=" } },
                { "kind": "ConfigMap", "data": { "key": "value" } }
            ]
        });
        redact_sensitive(&mut value);
        assert_eq!(value["items"][0]["data"]["key"], "<redacted>");
        assert_eq!(value["items"][1]["data"]["key"], "value");
    }

    #[test]
    fn last_applied_annotation_is_removed_for_every_kind() {
        let mut deployment = serde_json::json!({
            "kind": "Deployment",
            "metadata": {
                "name": "web",
                "annotations": {
                    "kubectl.kubernetes.io/last-applied-configuration": "{\"spec\":{\"env\":[{\"value\":\"secret\"}]}}",
                    "example.com/owner": "platform"
                }
            }
        });
        redact_resource(&mut deployment, "Deployment");
        assert!(
            deployment["metadata"]["annotations"]
                .get("kubectl.kubernetes.io/last-applied-configuration")
                .is_none()
        );
        assert_eq!(
            deployment["metadata"]["annotations"]["example.com/owner"],
            "platform"
        );
    }

    #[test]
    fn kindless_secret_list_items_are_redacted_from_the_resource_kind() {
        let mut items = serde_json::json!([
            {
                "metadata": {
                    "name": "db",
                    "namespace": "app",
                    "annotations": {
                        "kubectl.kubernetes.io/last-applied-configuration": "{\"data\":{\"password\":\"c2VjcmV0\"}}"
                    }
                },
                "type": "Opaque",
                "data": { "password": "c2VjcmV0" },
                "stringData": { "token": "plain" }
            },
            {
                "metadata": { "name": "tls", "namespace": "app" },
                "type": "kubernetes.io/tls",
                "data": { "tls.crt": "Y2VydA==" }
            }
        ]);
        for item in items.as_array_mut().expect("array") {
            redact_resource(item, "Secret");
        }
        assert_eq!(items[0]["data"]["password"], "<redacted>");
        assert_eq!(items[0]["stringData"]["token"], "<redacted>");
        assert_eq!(items[0]["metadata"]["name"], "db");
        assert!(
            items[0]["metadata"]["annotations"]
                .get("kubectl.kubernetes.io/last-applied-configuration")
                .is_none()
        );
        assert_eq!(items[1]["data"]["tls.crt"], "<redacted>");
    }
}
