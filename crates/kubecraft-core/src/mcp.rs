//! MCP access policy and cluster-facing helpers for the MCP server.
//!
//! The policy lives in `<config>/mcp.json` and is shared by the desktop app (which edits
//! it from the MCP page) and the stdio server (which re-reads it on every tool call, so
//! changes apply without restarting the MCP client). Contexts are disabled unless they
//! are enabled with a server-bound entry. Each context has a default access level, an
//! optional list of namespace rules (exact names or `prefix-*` patterns), data exposure
//! flags and write safeguards. The most specific namespace rule wins: exact name, then
//! longest wildcard prefix, then the default rule.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{ContextInfo, load_inventory, load_inventory_from};
use crate::error::CoreError;
use crate::store::{KubeconfigStore, config_dir};

const FILE_NAME: &str = "mcp.json";
/// Upper bound on the policy file size read from disk.
pub const MAX_POLICY_BYTES: u64 = 1024 * 1024;
/// Namespace rules accepted for one context; comparing policies is quadratic in them.
pub const MAX_NAMESPACE_RULES: usize = 1000;
/// Blocked client names accepted in a policy; every tool call scans them.
pub const MAX_BLOCKED_CLIENTS: usize = 1000;
/// Longest blocked client name in bytes; the server truncates declared names to this.
pub const MAX_CLIENT_NAME_BYTES: usize = 128;

/// Current Unix time in seconds, saturating at zero before the epoch.
pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Access level granted to the MCP server for a context or a namespace rule.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpMode {
    /// Blocked: no cluster request may be made for this scope.
    #[default]
    Disabled,
    /// Read-only tools (list, get, logs, metrics) are allowed.
    ReadOnly,
    /// Read plus create/update/patch/scale (no deletion).
    #[serde(alias = "read-write")]
    Modify,
    /// Everything Modify allows plus deletion.
    Full,
}

impl McpMode {
    /// Whether tools may read from a scope in this mode.
    pub fn allows_read(self) -> bool {
        self >= Self::ReadOnly
    }

    /// Whether create/update/patch/scale tools may run in this mode.
    pub fn allows_modify(self) -> bool {
        self >= Self::Modify
    }

    /// Whether deletion is allowed in this mode.
    pub fn allows_delete(self) -> bool {
        self == Self::Full
    }

    /// Whether the mode requires the write safeguards.
    pub fn is_write(self) -> bool {
        self >= Self::Modify
    }

    /// Removes write access while keeping read access: the expiry downgrade.
    pub fn downgrade_write(self) -> Self {
        if self.is_write() {
            Self::ReadOnly
        } else {
            self
        }
    }

    /// Stable short name used in tool output and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::ReadOnly => "read-only",
            Self::Modify => "modify",
            Self::Full => "full",
        }
    }
}

/// A quick access profile that can be applied to a context.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpProfile {
    /// Read namespaced resources and metrics; logs and cluster-scoped resources are off.
    Observation,
    /// Observation plus pod logs and read-only cluster-scoped resources.
    Debug,
}

/// One namespace access rule. `pattern` is either an exact namespace (DNS label) or a
/// `prefix-*` wildcard whose literal prefix ends in `-`, such as `dev-*`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamespaceRule {
    pub pattern: String,
    #[serde(default)]
    pub mode: McpMode,
}

impl NamespaceRule {
    /// Whether this rule matches `namespace`.
    pub fn matches(&self, namespace: &str) -> bool {
        match self.pattern.strip_suffix('*') {
            Some(prefix) => namespace.starts_with(prefix),
            None => self.pattern == namespace,
        }
    }

    /// Whether this rule is an exact namespace rather than a wildcard pattern.
    pub fn is_exact(&self) -> bool {
        !self.pattern.ends_with('*')
    }

    /// Number of literal characters used to order wildcard rules; exact rules win first.
    fn specificity(&self) -> (u8, usize) {
        if self.is_exact() {
            (1, self.pattern.len())
        } else {
            (0, self.pattern.len().saturating_sub(1))
        }
    }
}

/// Access rules and safeguards for one context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ContextPolicy {
    /// Whether MCP access is enabled for the context.
    pub enabled: bool,
    /// Default rule for namespaces without a more specific rule.
    pub mode: McpMode,
    /// Legacy v1 namespace allowlist. Migrated into `namespace_rules` on load.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub namespaces: Vec<String>,
    /// Namespace-specific rules. The most specific matching rule wins.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub namespace_rules: Vec<NamespaceRule>,
    /// Sanitized API server URL recorded when the policy was authored; access is denied
    /// unless the resolved context advertises the same server.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Whether `get_pod_logs` is allowed for this context.
    pub logs: bool,
    /// Whether cluster-scoped resources may be read (never written).
    pub cluster_resources: bool,
    /// Whether non-delete writes require interactive approval.
    pub confirm_writes: bool,
    /// Whether pod exec is allowed (for namespaces with Modify or Full).
    pub allow_exec: bool,
    /// Whether port-forwarding is allowed (for namespaces with Modify or Full).
    pub allow_port_forward: bool,
    /// Absolute Unix deadline for write access; when reached, write levels downgrade to
    /// read-only. `None` disables expiry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub write_expires_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawContextPolicy {
    /// Absent only in legacy files: an explicit `null` is an error, not a legacy entry.
    #[serde(default, deserialize_with = "present_bool")]
    enabled: Option<bool>,
    #[serde(default)]
    mode: Option<McpMode>,
    #[serde(default)]
    namespaces: Vec<String>,
    #[serde(default)]
    namespace_rules: Vec<NamespaceRule>,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    logs: Option<bool>,
    #[serde(default)]
    cluster_resources: Option<bool>,
    #[serde(default)]
    confirm_writes: Option<bool>,
    #[serde(default)]
    allow_exec: Option<bool>,
    #[serde(default)]
    allow_port_forward: Option<bool>,
    #[serde(default)]
    write_expires_at: Option<i64>,
}

fn present_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bool::deserialize(deserializer).map(Some)
}

impl<'de> Deserialize<'de> for ContextPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = RawContextPolicy::deserialize(deserializer)?;
        let legacy = raw.enabled.is_none();
        let mode = raw.mode.unwrap_or_default();
        let has_read_rule = raw
            .namespace_rules
            .iter()
            .any(|rule| rule.mode.allows_read());
        // Legacy v1 files had no `enabled`, `logs` or `cluster_resources` fields. Only they
        // keep a permissive default (cluster-scoped access for readable contexts only): a
        // newer entry that omits a flag must not gain the access it guards.
        let cluster_resources = raw
            .cluster_resources
            .unwrap_or(legacy && (mode.allows_read() || has_read_rule));
        Ok(Self {
            enabled: raw.enabled.unwrap_or(true),
            mode,
            namespaces: raw.namespaces,
            namespace_rules: raw.namespace_rules,
            server: raw.server,
            logs: raw.logs.unwrap_or(legacy),
            cluster_resources,
            confirm_writes: raw.confirm_writes.unwrap_or(true),
            allow_exec: raw.allow_exec.unwrap_or(false),
            allow_port_forward: raw.allow_port_forward.unwrap_or(false),
            write_expires_at: raw.write_expires_at,
        })
    }
}

impl Default for ContextPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: McpMode::Disabled,
            namespaces: Vec::new(),
            namespace_rules: Vec::new(),
            server: None,
            logs: false,
            cluster_resources: false,
            confirm_writes: true,
            allow_exec: false,
            allow_port_forward: false,
            write_expires_at: None,
        }
    }
}

impl ContextPolicy {
    /// A disabled policy bound to `server` with the safe defaults used by the app.
    pub fn new(server: Option<String>) -> Self {
        Self {
            server,
            ..Self::default()
        }
    }

    /// Whether the resolved context's sanitized server URL matches the recorded binding.
    pub fn server_matches(&self, server: Option<&str>) -> bool {
        match (self.server.as_deref(), server) {
            (Some(expected), Some(actual)) => expected == actual,
            _ => false,
        }
    }

    /// Whether write access has expired at `now`.
    pub fn is_expired_at(&self, now: i64) -> bool {
        self.write_expires_at
            .is_some_and(|deadline| now >= deadline)
    }

    fn effective_mode(&self, mode: McpMode, now: i64) -> McpMode {
        if self.is_expired_at(now) {
            mode.downgrade_write()
        } else {
            mode
        }
    }

    /// Effective default mode at `now`, after applying write expiry.
    pub fn effective_default_mode(&self, now: i64) -> McpMode {
        self.effective_mode(self.mode, now)
    }

    /// Effective access level for `namespace` at `now`.
    pub fn access_for_namespace(&self, namespace: &str, now: i64) -> McpMode {
        let mut best: Option<((u8, usize), McpMode)> = None;
        for rule in &self.namespace_rules {
            if rule.matches(namespace) {
                let specificity = rule.specificity();
                if best.is_none_or(|(current, _)| specificity > current) {
                    best = Some((specificity, self.effective_mode(rule.mode, now)));
                }
            }
        }
        best.map_or_else(|| self.effective_default_mode(now), |(_, mode)| mode)
    }

    /// Whether the context has any readable scope at `now`.
    pub fn has_any_access_at(&self, now: i64) -> bool {
        self.enabled
            && (self.cluster_resources
                || self.effective_default_mode(now).allows_read()
                || self
                    .namespace_rules
                    .iter()
                    .any(|rule| self.effective_mode(rule.mode, now).allows_read()))
    }

    /// Whether the context has any write scope at `now`.
    pub fn has_write_access_at(&self, now: i64) -> bool {
        self.enabled
            && (self.effective_default_mode(now).is_write()
                || self
                    .namespace_rules
                    .iter()
                    .any(|rule| self.effective_mode(rule.mode, now).is_write()))
    }

    /// Highest effective access across the default rule and namespace rules.
    pub fn summary_mode_at(&self, now: i64) -> McpMode {
        if !self.enabled {
            return McpMode::Disabled;
        }
        let mut summary = self.effective_default_mode(now);
        for rule in &self.namespace_rules {
            summary = summary.max(self.effective_mode(rule.mode, now));
        }
        if summary.allows_read() {
            summary
        } else if self.cluster_resources {
            McpMode::ReadOnly
        } else {
            McpMode::Disabled
        }
    }

    /// Whether the policy matches `profile`, ignoring blocked (`Disabled`) namespace
    /// rules which profiles preserve.
    pub fn profile(&self) -> Option<McpProfile> {
        if !self.enabled
            || self.mode != McpMode::ReadOnly
            || self.allow_exec
            || self.allow_port_forward
            || !self.confirm_writes
            || self.write_expires_at.is_some()
            || self
                .namespace_rules
                .iter()
                .any(|rule| rule.mode != McpMode::Disabled)
        {
            return None;
        }
        match (self.logs, self.cluster_resources) {
            (false, false) => Some(McpProfile::Observation),
            (true, true) => Some(McpProfile::Debug),
            _ => None,
        }
    }

    /// Applies a read-only profile, preserving blocked (`Disabled`) namespace rules and
    /// resetting every other rule and safeguard to the profile defaults.
    pub fn apply_profile(&mut self, profile: McpProfile) {
        self.enabled = true;
        self.mode = McpMode::ReadOnly;
        self.namespaces.clear();
        self.namespace_rules
            .retain(|rule| rule.mode == McpMode::Disabled);
        self.logs = profile == McpProfile::Debug;
        self.cluster_resources = profile == McpProfile::Debug;
        self.confirm_writes = true;
        self.allow_exec = false;
        self.allow_port_forward = false;
        self.write_expires_at = None;
    }

    /// Validates and normalizes this context policy, migrating legacy namespace lists.
    pub fn normalize(&mut self, context: &str) -> Result<(), CoreError> {
        if self
            .namespaces
            .len()
            .saturating_add(self.namespace_rules.len())
            > MAX_NAMESPACE_RULES
        {
            return Err(CoreError::Store(format!(
                "context `{context}` has more than {MAX_NAMESPACE_RULES} namespace rules"
            )));
        }
        if !self.namespaces.is_empty() {
            let had_entries = true;
            let mut legacy = Vec::new();
            for namespace in &self.namespaces {
                let namespace = namespace.trim();
                if namespace.is_empty() {
                    continue;
                }
                if !is_valid_namespace(namespace) {
                    return Err(CoreError::Store(format!(
                        "context `{context}` has invalid namespace `{namespace}`"
                    )));
                }
                if !legacy.iter().any(|existing| existing == namespace) {
                    legacy.push(namespace.to_owned());
                }
            }
            if had_entries && legacy.is_empty() {
                return Err(CoreError::Store(format!(
                    "context `{context}` has a namespace allowlist with no valid namespace names"
                )));
            }
            if self.mode.allows_read() {
                for namespace in legacy {
                    if !self
                        .namespace_rules
                        .iter()
                        .any(|rule| rule.pattern == namespace)
                    {
                        self.namespace_rules.push(NamespaceRule {
                            pattern: namespace,
                            mode: self.mode,
                        });
                    }
                }
                // The legacy allowlist restricted every other namespace.
                self.mode = McpMode::Disabled;
            }
            self.namespaces.clear();
        }
        let mut seen = HashSet::new();
        let mut rules = Vec::new();
        for rule in &self.namespace_rules {
            let pattern = rule.pattern.trim();
            if !is_valid_namespace_pattern(pattern) {
                return Err(CoreError::Store(format!(
                    "context `{context}` has invalid namespace pattern `{}`",
                    rule.pattern
                )));
            }
            if seen.insert(pattern.to_owned()) {
                rules.push(NamespaceRule {
                    pattern: pattern.to_owned(),
                    mode: rule.mode,
                });
            }
        }
        self.namespace_rules = rules;
        if self.enabled
            && !self.cluster_resources
            && self.mode == McpMode::Disabled
            && self
                .namespace_rules
                .iter()
                .all(|rule| rule.mode == McpMode::Disabled)
        {
            self.enabled = false;
        }
        Ok(())
    }

    /// Whether normalized policy contains any active scope; used by tests and summaries.
    pub fn has_any_access(&self) -> bool {
        self.has_any_access_at(now_unix())
    }
}

/// Clients one app instance blocked (`true`) or unblocked (`false`). Saving a change rather
/// than the whole list keeps what other instances did in the meantime.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockedClientsChange(pub BTreeMap<String, bool>);

impl BlockedClientsChange {
    /// The change that turns `before` into `after`.
    pub fn between(before: &[String], after: &[String]) -> Self {
        let blocked = after.iter().filter(|name| !before.contains(name));
        let unblocked = before.iter().filter(|name| !after.contains(name));
        Self(
            blocked
                .map(|name| (name.clone(), true))
                .chain(unblocked.map(|name| (name.clone(), false)))
                .collect(),
        )
    }

    pub fn apply(&self, clients: &mut Vec<String>) {
        clients.retain(|name| self.0.get(name) != Some(&false));
        for (name, blocked) in &self.0 {
            if *blocked && !clients.contains(name) {
                clients.push(name.clone());
            }
        }
    }

    /// Whether `clients` already reflects every part of the change.
    pub fn is_applied(&self, clients: &[String]) -> bool {
        self.0
            .iter()
            .all(|(name, blocked)| clients.contains(name) == *blocked)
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
    /// Client names refused by the server. Client names are self-declared, so this is a
    /// local guardrail rather than a security boundary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_clients: Vec<String>,
}

impl McpPolicy {
    /// Effective policy for `context`: its entry, or `default_mode` without a binding.
    pub fn policy_for(&self, context: &str) -> ContextPolicy {
        self.contexts
            .get(context)
            .cloned()
            .unwrap_or(ContextPolicy {
                enabled: self.default_mode.allows_read(),
                mode: self.default_mode,
                server: None,
                ..ContextPolicy::default()
            })
    }

    /// Whether `client` is in the blocked client list.
    pub fn is_client_blocked(&self, client: &str) -> bool {
        self.blocked_clients.iter().any(|blocked| blocked == client)
    }

    /// Trims and normalizes namespace names and rules across every context.
    pub fn normalize(&mut self) -> Result<(), CoreError> {
        for (context, policy) in &mut self.contexts {
            policy.normalize(context)?;
        }
        let mut seen = HashSet::new();
        self.blocked_clients = self
            .blocked_clients
            .iter()
            .map(|client| client.trim().to_owned())
            .filter(|client| !client.is_empty() && seen.insert(client.clone()))
            .collect();
        if self.blocked_clients.len() > MAX_BLOCKED_CLIENTS {
            return Err(CoreError::Invalid(format!(
                "the policy blocks more than {MAX_BLOCKED_CLIENTS} clients"
            )));
        }
        if self
            .blocked_clients
            .iter()
            .any(|client| client.len() > MAX_CLIENT_NAME_BYTES)
        {
            return Err(CoreError::Invalid(format!(
                "a blocked client name exceeds {MAX_CLIENT_NAME_BYTES} bytes"
            )));
        }
        Ok(())
    }
}

/// Whether `pattern` is an exact DNS namespace or a `prefix-*` wildcard pattern.
pub fn is_valid_namespace_pattern(pattern: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        prefix.ends_with('-')
            && prefix.len() <= 63
            && prefix
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            && prefix
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
    } else {
        is_valid_namespace(pattern)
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
    let path = policy_path()?;
    // A directory another user can write would let them choose what is granted.
    if let Some(dir) = path.parent().filter(|dir| dir.exists()) {
        crate::mcp_runtime::ensure_private_dir(dir)?;
    }
    load_policy_from(&path)
}

/// Loads a policy file; a missing file means every context is disabled.
pub fn load_policy_from(path: &Path) -> Result<McpPolicy, CoreError> {
    // The policy grants access, so it is only trusted from a file of the current user.
    let Some(file) = crate::mcp_runtime::open_owned(path)? else {
        return Ok(McpPolicy::default());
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
    update_policy_parts(updates, None)
}

/// Merges per-context and optional blocked-client updates under the policy lock.
pub fn update_policy_parts(
    updates: &BTreeMap<String, ContextPolicy>,
    blocked_clients: Option<&BlockedClientsChange>,
) -> Result<McpPolicy, CoreError> {
    update_policy_parts_at(&policy_path()?, updates, blocked_clients)
}

/// [`update_policy_parts`] that writes nothing when `cancelled` is true once the policy lock
/// is held, so a save abandoned while it waited does not land later.
pub fn update_policy_parts_unless(
    updates: &BTreeMap<String, ContextPolicy>,
    blocked_clients: Option<&BlockedClientsChange>,
    cancelled: &dyn Fn() -> bool,
) -> Result<McpPolicy, CoreError> {
    merge_policy_parts(&policy_path()?, updates, blocked_clients, cancelled)
}

/// Merges per-context updates into `path` under a lock file; used by the app worker and tests.
pub fn update_context_policies_at(
    path: &Path,
    updates: &BTreeMap<String, ContextPolicy>,
) -> Result<McpPolicy, CoreError> {
    update_policy_parts_at(path, updates, None)
}

/// Merges per-context and optional blocked-client updates into `path` under a lock file.
pub fn update_policy_parts_at(
    path: &Path,
    updates: &BTreeMap<String, ContextPolicy>,
    blocked_clients: Option<&BlockedClientsChange>,
) -> Result<McpPolicy, CoreError> {
    merge_policy_parts(path, updates, blocked_clients, &|| false)
}

fn merge_policy_parts(
    path: &Path,
    updates: &BTreeMap<String, ContextPolicy>,
    blocked_clients: Option<&BlockedClientsChange>,
    cancelled: &dyn Fn() -> bool,
) -> Result<McpPolicy, CoreError> {
    ensure_parent(path)?;
    let lock = crate::mcp_runtime::acquire_lock(&path.with_extension("lock"))?;
    let result = (|| {
        let mut policy = load_policy_from(path)?;
        for (context, update) in updates {
            policy.contexts.insert(context.clone(), update.clone());
        }
        if let Some(change) = blocked_clients {
            change.apply(&mut policy.blocked_clients);
        }
        policy.normalize()?;
        if cancelled() {
            return Err(CoreError::Store("the policy save was discarded".to_owned()));
        }
        save_policy_to(path, &policy)?;
        Ok(policy)
    })();
    drop(lock);
    result
}

fn ensure_parent(path: &Path) -> Result<(), CoreError> {
    match path.parent() {
        Some(parent) => crate::mcp_runtime::ensure_private_dir(parent),
        None => Ok(()),
    }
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

/// Removes every last-applied annotation, including those of embedded templates. Previews
/// never show it, so a manifest sent to the cluster must not carry one.
pub fn strip_last_applied(value: &mut Value) {
    remove_last_applied_annotation(value);
    match value {
        Value::Object(map) => map.values_mut().for_each(strip_last_applied),
        Value::Array(items) => items.iter_mut().for_each(strip_last_applied),
        _ => {}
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
    fn last_applied_annotations_are_stripped_at_every_level() {
        let annotated = |extra: Value| {
            let mut metadata = serde_json::json!({"annotations": {"keep": "1"}});
            metadata["annotations"][LAST_APPLIED_ANNOTATION] = extra;
            metadata
        };
        let mut value = serde_json::json!({
            "metadata": annotated("top".into()),
            "spec": {"template": {"metadata": annotated("nested".into())}},
        });
        strip_last_applied(&mut value);
        let kept = serde_json::json!({"annotations": {"keep": "1"}});
        assert_eq!(value["metadata"], kept);
        assert_eq!(value["spec"]["template"]["metadata"], kept);
    }

    fn rule(pattern: &str, mode: McpMode) -> NamespaceRule {
        NamespaceRule {
            pattern: pattern.to_owned(),
            mode,
        }
    }

    fn context_policy(server: Option<&str>) -> ContextPolicy {
        ContextPolicy {
            server: server.map(str::to_owned),
            ..ContextPolicy::default()
        }
    }

    #[test]
    fn missing_policy_disables_every_context() {
        let dir = tempfile::tempdir().expect("temp dir");
        let policy = load_policy_from(&dir.path().join("mcp.json")).expect("policy");
        assert_eq!(policy, McpPolicy::default());
        assert_eq!(policy.policy_for("prod").mode, McpMode::Disabled);
        assert!(!policy.policy_for("prod").mode.allows_read());
    }

    #[test]
    fn policy_round_trips_rules_and_blocked_clients() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        let mut policy = McpPolicy {
            blocked_clients: vec![" Cursor ".to_owned(), "Cursor".to_owned(), "".to_owned()],
            ..McpPolicy::default()
        };
        let mut prod = context_policy(None);
        prod.enabled = true;
        prod.mode = McpMode::ReadOnly;
        prod.logs = true;
        prod.cluster_resources = true;
        prod.namespace_rules = vec![
            rule("payments", McpMode::Modify),
            rule("dev-*", McpMode::Full),
            rule("kube-system", McpMode::Disabled),
        ];
        policy.contexts.insert("prod".to_owned(), prod);
        save_policy_to(&path, &policy).expect("save");
        let loaded = load_policy_from(&path).expect("load");
        let prod = loaded.policy_for("prod");
        assert_eq!(prod.mode, McpMode::ReadOnly);
        assert!(loaded.is_client_blocked("Cursor"));
        assert_eq!(prod.namespace_rules.len(), 3);
        assert_eq!(prod.access_for_namespace("payments", 0), McpMode::Modify);
        assert_eq!(prod.access_for_namespace("dev-web", 0), McpMode::Full);
        assert_eq!(
            prod.access_for_namespace("kube-system", 0),
            McpMode::Disabled
        );
        assert_eq!(loaded.policy_for("dev").mode, McpMode::Disabled);
    }

    #[test]
    fn legacy_namespace_allowlist_migrates_to_read_only_rules() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        fs::write(
            &path,
            r#"{"contexts":{"prod":{"mode":"read-only","namespaces":["payments","monitoring"]}}}"#,
        )
        .expect("write");
        let loaded = load_policy_from(&path).expect("load");
        let prod = loaded.policy_for("prod");
        assert!(prod.enabled);
        assert_eq!(prod.mode, McpMode::Disabled);
        assert_eq!(prod.access_for_namespace("payments", 0), McpMode::ReadOnly);
        assert_eq!(prod.access_for_namespace("default", 0), McpMode::Disabled);
        // Legacy fields missing from old files keep the old permissive defaults.
        assert!(prod.logs);
        assert!(prod.cluster_resources);
        assert!(prod.confirm_writes);
        assert!(prod.has_any_access());
    }

    #[test]
    fn old_disabled_policy_normalizes_to_disabled_context() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        fs::write(&path, r#"{"contexts":{"prod":{"mode":"disabled"}}}"#).expect("write");
        let loaded = load_policy_from(&path).expect("load");
        let prod = loaded.policy_for("prod");
        assert!(!prod.enabled);
        assert!(!prod.has_any_access());
    }

    #[test]
    fn cluster_only_access_is_preserved_and_reported_as_read_only() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        fs::write(
            &path,
            r#"{"contexts":{"prod":{"enabled":true,"mode":"disabled","cluster_resources":true}}}"#,
        )
        .expect("write");
        let loaded = load_policy_from(&path).expect("load");
        let prod = loaded.policy_for("prod");
        assert!(prod.enabled);
        assert_eq!(prod.mode, McpMode::Disabled);
        assert!(prod.cluster_resources);
        assert!(prod.has_any_access_at(now_unix()));
        assert_eq!(prod.summary_mode_at(now_unix()), McpMode::ReadOnly);

        let mut empty = context_policy(Some("https://prod:6443"));
        empty.enabled = true;
        empty.cluster_resources = true;
        empty.normalize("prod").expect("normalize");
        assert!(empty.enabled);
        assert_eq!(empty.summary_mode_at(now_unix()), McpMode::ReadOnly);
    }

    #[test]
    fn saving_over_an_existing_policy_replaces_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        let mut first = McpPolicy::default();
        first
            .contexts
            .insert("dev".to_owned(), context_policy(None));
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
        let policy = context_policy(Some("https://prod.example.test:6443"));
        assert!(policy.server_matches(Some("https://prod.example.test:6443")));
        assert!(!policy.server_matches(Some("https://other.example.test:6443")));
        assert!(!policy.server_matches(None));
        let unbound = ContextPolicy::default();
        assert!(!unbound.server_matches(Some("https://prod.example.test:6443")));
    }

    #[test]
    fn blank_only_legacy_allowlist_is_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        let mut policy = McpPolicy::default();
        let mut prod = context_policy(None);
        prod.mode = McpMode::ReadOnly;
        prod.namespaces = vec!["  ".to_owned()];
        policy.contexts.insert("prod".to_owned(), prod);
        assert!(save_policy_to(&path, &policy).is_err());
        fs::write(
            &path,
            r#"{"contexts":{"prod":{"mode":"read-only","namespaces":[" "]}}}"#,
        )
        .expect("write");
        assert!(load_policy_from(&path).is_err());
    }

    #[test]
    fn context_and_blocked_client_updates_merge_with_latest_disk_policy() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        let mut initial = McpPolicy::default();
        let mut prod = context_policy(None);
        prod.enabled = true;
        prod.mode = McpMode::ReadOnly;
        initial.contexts.insert("prod".to_owned(), prod.clone());
        save_policy_to(&path, &initial).expect("initial save");
        let mut other = load_policy_from(&path).expect("load");
        other.contexts.get_mut("prod").expect("prod").enabled = false;
        save_policy_to(&path, &other).expect("other save");
        let mut updates = BTreeMap::new();
        let mut staging = context_policy(None);
        staging.enabled = true;
        staging.mode = McpMode::ReadOnly;
        updates.insert("staging".to_owned(), staging);
        let merged = update_policy_parts_at(
            &path,
            &updates,
            Some(&BlockedClientsChange::between(&[], &["Cursor".to_owned()])),
        )
        .expect("merge");
        assert!(!merged.policy_for("prod").enabled);
        assert!(merged.policy_for("staging").enabled);
        assert_eq!(merged.blocked_clients, vec!["Cursor"]);
        let loaded = load_policy_from(&path).expect("reload");
        assert!(!loaded.policy_for("prod").enabled);
        assert!(loaded.is_client_blocked("Cursor"));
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
        assert!(!loaded.policy_for("prod").enabled);
    }

    #[test]
    fn invalid_namespace_entries_and_patterns_are_rejected() {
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
        for pattern in ["*", "dev*", "dev-*x", "Upper*", "bad-*/x"] {
            let mut policy = McpPolicy::default();
            let mut prod = context_policy(None);
            prod.enabled = true;
            prod.namespace_rules = vec![rule(pattern, McpMode::ReadOnly)];
            policy.contexts.insert("prod".to_owned(), prod);
            assert!(
                save_policy_to(&path, &policy).is_err(),
                "pattern {pattern} should be rejected"
            );
        }
        assert!(is_valid_namespace_pattern("dev-*"));
        assert!(is_valid_namespace_pattern("payments"));
        assert!(!is_valid_namespace_pattern("*"));
        assert!(!is_valid_namespace_pattern("dev*"));
    }

    #[test]
    fn oversized_and_malformed_policy_files_are_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        fs::write(&path, vec![b' '; (MAX_POLICY_BYTES as usize) + 1]).expect("write");
        assert!(load_policy_from(&path).is_err());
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
    fn namespace_rule_precedence_prefers_exact_then_longest_prefix() {
        let mut policy = context_policy(None);
        policy.enabled = true;
        policy.mode = McpMode::ReadOnly;
        policy.namespace_rules = vec![
            rule("dev-*", McpMode::Modify),
            rule("dev-web-*", McpMode::Full),
            rule("dev-web", McpMode::Disabled),
            rule("kube-*", McpMode::Disabled),
        ];
        assert_eq!(policy.access_for_namespace("dev-web", 0), McpMode::Disabled);
        assert_eq!(policy.access_for_namespace("dev-web-2", 0), McpMode::Full);
        assert_eq!(policy.access_for_namespace("dev-api", 0), McpMode::Modify);
        assert_eq!(
            policy.access_for_namespace("kube-system", 0),
            McpMode::Disabled
        );
        assert_eq!(
            policy.access_for_namespace("payments", 0),
            McpMode::ReadOnly
        );
    }

    #[test]
    fn write_expiry_downgrades_write_rules_but_keeps_blocks() {
        let mut policy = context_policy(None);
        policy.enabled = true;
        policy.mode = McpMode::ReadOnly;
        policy.namespace_rules = vec![
            rule("payments", McpMode::Full),
            rule("kube-system", McpMode::Disabled),
        ];
        policy.write_expires_at = Some(1_000);
        assert_eq!(policy.access_for_namespace("payments", 999), McpMode::Full);
        assert!(policy.has_write_access_at(999));
        assert_eq!(
            policy.access_for_namespace("payments", 1_000),
            McpMode::ReadOnly
        );
        assert_eq!(
            policy.access_for_namespace("kube-system", 1_000),
            McpMode::Disabled
        );
        assert!(!policy.has_write_access_at(1_000));
        assert!(policy.has_any_access_at(1_000));
    }

    #[test]
    fn profiles_preserve_blocked_rules_and_become_custom_after_edits() {
        let mut policy = context_policy(None);
        policy.enabled = true;
        policy.mode = McpMode::Modify;
        policy.namespace_rules = vec![
            rule("staging", McpMode::Full),
            rule("kube-system", McpMode::Disabled),
            rule("dev-*", McpMode::Modify),
        ];
        policy.allow_exec = true;
        policy.allow_port_forward = true;
        policy.write_expires_at = Some(now_unix() + 100);
        policy.apply_profile(McpProfile::Observation);
        assert_eq!(policy.profile(), Some(McpProfile::Observation));
        assert_eq!(policy.mode, McpMode::ReadOnly);
        assert!(!policy.logs);
        assert!(!policy.cluster_resources);
        assert_eq!(
            policy.namespace_rules,
            vec![rule("kube-system", McpMode::Disabled)]
        );
        assert!(!policy.allow_exec);
        assert!(!policy.allow_port_forward);
        assert!(policy.write_expires_at.is_none());
        assert_eq!(
            policy.access_for_namespace("kube-system", 0),
            McpMode::Disabled
        );
        assert_eq!(policy.access_for_namespace("staging", 0), McpMode::ReadOnly);

        policy.apply_profile(McpProfile::Debug);
        assert_eq!(policy.profile(), Some(McpProfile::Debug));
        assert!(policy.logs);
        assert!(policy.cluster_resources);
        policy.logs = false;
        assert_eq!(policy.profile(), None);
        policy.logs = true;
        policy
            .namespace_rules
            .push(rule("staging", McpMode::Modify));
        assert_eq!(policy.profile(), None);
    }

    #[test]
    fn secrets_and_last_applied_annotation_are_redacted() {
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
    fn null_enabled_is_not_a_legacy_entry() {
        serde_json::from_str::<ContextPolicy>(r#"{"enabled":null,"mode":"read-only"}"#)
            .expect_err("null enabled");
    }

    #[cfg(unix)]
    #[test]
    fn saving_refuses_a_linked_lock_and_restricts_the_directory() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o777)).expect("chmod");
        let path = dir.path().join("mcp.json");
        std::os::unix::fs::symlink(dir.path().join("target"), path.with_extension("lock"))
            .expect("link");
        assert!(update_context_policies_at(&path, &BTreeMap::new()).is_err());
        assert!(!path.exists());
        assert!(!dir.path().join("target").exists());
        let mode = fs::metadata(dir.path()).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_discarded_save_writes_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp.json");
        let updates = BTreeMap::from([("a".to_owned(), ContextPolicy::default())]);
        assert!(merge_policy_parts(&path, &updates, None, &|| true).is_err());
        assert!(!path.exists());
        assert!(merge_policy_parts(&path, &updates, None, &|| false).is_ok());
        assert!(path.exists());
    }

    #[test]
    fn blocked_client_changes_merge_with_other_instances() {
        let change = |names: &[(&str, bool)]| {
            BlockedClientsChange(
                names
                    .iter()
                    .map(|(name, blocked)| ((*name).to_owned(), *blocked))
                    .collect(),
            )
        };
        let mut blocked = vec!["Cursor".to_owned(), "Other".to_owned()];
        change(&[("Claude", true), ("Cursor", false)]).apply(&mut blocked);
        assert_eq!(blocked, ["Other", "Claude"]);
        assert!(change(&[("Claude", true), ("Cursor", false)]).is_applied(&blocked));
        assert!(!change(&[("Cursor", true)]).is_applied(&blocked));
    }

    #[test]
    fn oversized_rule_lists_are_refused() {
        let mut policy = context_policy(Some("https://prod:6443"));
        policy.namespace_rules = (0..=MAX_NAMESPACE_RULES)
            .map(|index| NamespaceRule {
                pattern: format!("ns-{index}"),
                mode: McpMode::ReadOnly,
            })
            .collect();
        policy.normalize("prod").expect_err("too many rules");
    }

    #[test]
    fn oversized_blocked_client_lists_and_names_are_refused() {
        let blocking = |clients: Vec<String>| McpPolicy {
            blocked_clients: clients,
            ..McpPolicy::default()
        };
        let names = |count| (0..count).map(|index| format!("c{index}")).collect();
        blocking(names(MAX_BLOCKED_CLIENTS))
            .normalize()
            .expect("at the limit");
        blocking(names(MAX_BLOCKED_CLIENTS + 1))
            .normalize()
            .expect_err("too many clients");
        blocking(vec!["x".repeat(MAX_CLIENT_NAME_BYTES + 1)])
            .normalize()
            .expect_err("name too long");
    }

    #[test]
    fn omitted_logs_flag_is_only_permissive_for_legacy_entries() {
        let logs = |json: &str| {
            serde_json::from_str::<ContextPolicy>(json)
                .expect("policy")
                .logs
        };
        assert!(logs(r#"{"mode":"read-only"}"#));
        assert!(!logs(r#"{"enabled":true,"mode":"read-only"}"#));
        assert!(logs(r#"{"enabled":true,"mode":"read-only","logs":true}"#));
    }

    #[test]
    fn omitted_cluster_flag_is_only_permissive_for_legacy_readable_contexts() {
        let parse = |text: &str| serde_json::from_str::<ContextPolicy>(text).expect("policy");
        assert!(parse(r#"{"mode":"read-only"}"#).cluster_resources);
        assert!(!parse(r#"{"mode":"disabled"}"#).cluster_resources);
        assert!(!parse(r#"{"enabled":true,"mode":"disabled"}"#).cluster_resources);
        assert!(!parse(r#"{"enabled":true,"mode":"read-only"}"#).cluster_resources);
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
        let annotations = &deployment["metadata"]["annotations"];
        assert!(
            annotations
                .get("kubectl.kubernetes.io/last-applied-configuration")
                .is_none()
        );
        assert_eq!(annotations["example.com/owner"], "platform");
    }

    #[test]
    fn kindless_secret_list_items_are_redacted_from_the_resource_kind() {
        let mut item = serde_json::json!({
            "metadata": { "name": "db", "namespace": "app" },
            "type": "Opaque",
            "data": { "password": "c2VjcmV0" }
        });
        redact_resource(&mut item, "Secret");
        assert_eq!(item["data"]["password"], "<redacted>");
        assert_eq!(item["metadata"]["name"], "db");
    }
}
