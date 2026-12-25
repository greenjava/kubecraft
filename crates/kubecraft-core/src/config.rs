//! Kubeconfig inventory: the contexts a user can choose from, with their cluster target.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use kube::config::{Kubeconfig, NamedCluster};

use crate::error::CoreError;

/// One context of the merged kubeconfig.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextInfo {
    pub name: String,
    pub cluster: String,
    /// API server URL of the context's cluster, when the cluster entry is present.
    pub server: Option<String>,
    pub user: Option<String>,
    pub namespace: Option<String>,
    pub is_current: bool,
}

/// All contexts found in the kubeconfig, in file order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inventory {
    pub contexts: Vec<ContextInfo>,
    pub current_context: Option<String>,
    /// Duplicate context or cluster names found in the kubeconfig, if any.
    pub ambiguous: Vec<String>,
}

impl Inventory {
    /// The context named `name`, if present.
    pub fn context(&self, name: &str) -> Option<&ContextInfo> {
        self.contexts.iter().find(|context| context.name == name)
    }
}

/// Reads the kubeconfig from `KUBECONFIG` or the default location.
pub fn load_inventory() -> Result<Inventory, CoreError> {
    let kubeconfig =
        Kubeconfig::read().map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
    Ok(inventory_from(kubeconfig))
}

/// Parses a kubeconfig YAML document into the inventory of contexts it defines.
pub fn inventory_from_yaml(yaml: &str) -> Result<Inventory, CoreError> {
    let kubeconfig =
        Kubeconfig::from_yaml(yaml).map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
    Ok(inventory_from(kubeconfig))
}

/// Reads the kubeconfig from an explicit path.
pub fn load_inventory_from(path: &Path) -> Result<Inventory, CoreError> {
    let kubeconfig =
        Kubeconfig::read_from(path).map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
    Ok(inventory_from(kubeconfig))
}

fn sanitize_server_url(server: &str) -> Option<String> {
    let without_query = &server[..server.find(['?', '#']).unwrap_or(server.len())];
    let Some(scheme_end) = without_query.find("://") else {
        if without_query.contains('@') || !looks_like_host_port(without_query) {
            return None;
        }
        return Some(without_query.to_owned());
    };
    if without_query[..scheme_end].contains('@') {
        return None;
    }
    let authority_start = scheme_end + 3;
    let rest = &without_query[authority_start..];
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let path = &rest[authority_end..];
    let host = if let Some(at) = authority.rfind('@') {
        &authority[at + 1..]
    } else {
        if path.contains('@') && !looks_like_host_port(authority) {
            return None;
        }
        authority
    };
    if host.is_empty() || !looks_like_host_port(host) {
        return None;
    }
    Some(format!(
        "{}://{}{}",
        &without_query[..scheme_end],
        host,
        path
    ))
}

fn looks_like_host_port(authority: &str) -> bool {
    if authority.is_empty() {
        return false;
    }
    if let Some(bracketed) = authority.strip_prefix('[') {
        let Some(end) = bracketed.find(']') else {
            return false;
        };
        let rest = &bracketed[end + 1..];
        return rest.is_empty()
            || rest.strip_prefix(':').is_some_and(|port| {
                !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
            });
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if let Some(port) = port
        && (port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return false;
    }
    !host.is_empty()
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
}

/// Returns the sanitized server URL for `context` from an already-read kubeconfig snapshot.
pub fn context_server(kubeconfig: &Kubeconfig, context: &str) -> Result<Option<String>, CoreError> {
    let inventory = inventory_from(kubeconfig.clone());
    if !inventory.ambiguous.is_empty() {
        return Err(CoreError::Contexts(inventory.ambiguous.join(" · ")));
    }
    Ok(inventory
        .contexts
        .into_iter()
        .find(|info| info.name == context)
        .and_then(|info| info.server))
}

fn inventory_from(kubeconfig: Kubeconfig) -> Inventory {
    let mut cluster_names = HashSet::new();
    let mut duplicate_clusters = BTreeSet::new();
    for named in &kubeconfig.clusters {
        if !cluster_names.insert(named.name.clone()) {
            duplicate_clusters.insert(named.name.clone());
        }
    }
    let mut context_names = HashSet::new();
    let mut duplicate_contexts = BTreeSet::new();
    for named in &kubeconfig.contexts {
        if !context_names.insert(named.name.clone()) {
            duplicate_contexts.insert(named.name.clone());
        }
    }
    let mut ambiguous: Vec<String> = duplicate_clusters
        .into_iter()
        .map(|name| format!("duplicate cluster name `{name}`"))
        .collect();
    ambiguous.extend(
        duplicate_contexts
            .into_iter()
            .map(|name| format!("duplicate context name `{name}`")),
    );
    let servers: HashMap<String, Option<String>> = kubeconfig
        .clusters
        .into_iter()
        .map(|NamedCluster { name, cluster, .. }| {
            (name, cluster.and_then(|cluster| cluster.server))
        })
        .collect();
    let current = kubeconfig.current_context;
    let contexts = kubeconfig
        .contexts
        .into_iter()
        .filter_map(|named| {
            let context = named.context?;
            let server = servers
                .get(&context.cluster)
                .cloned()
                .flatten()
                .and_then(|server| sanitize_server_url(&server));
            Some(ContextInfo {
                is_current: current.as_deref() == Some(named.name.as_str()),
                name: named.name,
                cluster: context.cluster,
                server,
                user: context.user,
                namespace: context.namespace,
            })
        })
        .collect();
    Inventory {
        contexts,
        current_context: current,
        ambiguous,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KUBECONFIG: &str = r#"
apiVersion: v1
kind: Config
current-context: prod
clusters:
  - name: prod-cluster
    cluster:
      server: https://prod.example.test:6443
  - name: staging-cluster
    cluster:
      server: https://staging.example.test:6443
contexts:
  - name: prod
    context:
      cluster: prod-cluster
      user: prod-user
      namespace: payments
  - name: staging
    context:
      cluster: staging-cluster
      user: staging-user
users:
  - name: prod-user
    user: {}
  - name: staging-user
    user: {}
"#;

    #[test]
    fn contexts_carry_cluster_server_and_current_flag() {
        let kubeconfig = Kubeconfig::from_yaml(KUBECONFIG).expect("fixture parses");
        let inventory = inventory_from(kubeconfig);
        assert_eq!(inventory.current_context.as_deref(), Some("prod"));
        assert_eq!(inventory.contexts.len(), 2);
        let prod = inventory.context("prod").expect("prod context");
        assert!(prod.is_current);
        assert_eq!(
            prod.server.as_deref(),
            Some("https://prod.example.test:6443")
        );
        assert_eq!(prod.namespace.as_deref(), Some("payments"));
        assert_eq!(prod.user.as_deref(), Some("prod-user"));
        let staging = inventory.context("staging").expect("staging context");
        assert!(!staging.is_current);
        assert_eq!(staging.namespace, None);
    }

    #[test]
    fn pasted_yaml_is_parsed_and_malformed_yaml_is_refused() {
        let inventory = inventory_from_yaml(KUBECONFIG).expect("fixture parses");
        assert_eq!(inventory.contexts.len(), 2);
        assert!(inventory_from_yaml("clusters: [unterminated").is_err());
    }

    #[test]
    fn server_userinfo_and_query_are_not_exposed() {
        assert_eq!(
            sanitize_server_url("https://user:token@prod.example.test:6443/path"),
            Some("https://prod.example.test:6443/path".to_owned())
        );
        assert_eq!(
            sanitize_server_url("https://prod.example.test:6443/path?token=secret#frag"),
            Some("https://prod.example.test:6443/path".to_owned())
        );
        assert_eq!(
            sanitize_server_url("https://host:6443/prefix/@tenant"),
            Some("https://host:6443/prefix/@tenant".to_owned())
        );
        assert_eq!(
            sanitize_server_url("https://host:6443?token=a@b"),
            Some("https://host:6443".to_owned())
        );
        assert_eq!(sanitize_server_url("https://user:pa/ss@host:6443"), None);
        assert_eq!(sanitize_server_url("user@host:6443"), None);
        assert_eq!(sanitize_server_url("user:password@host/path://x"), None);
        assert_eq!(
            sanitize_server_url("api.example.com:6443?token=secret#frag"),
            Some("api.example.com:6443".to_owned())
        );
        assert_eq!(sanitize_server_url("not a url"), None);
        assert_eq!(sanitize_server_url("/path"), None);
        assert_eq!(
            sanitize_server_url("https://prod.example.test:6443"),
            Some("https://prod.example.test:6443".to_owned())
        );
    }

    #[test]
    fn duplicate_context_and_cluster_names_are_reported() {
        let yaml = r#"
apiVersion: v1
kind: Config
clusters:
  - name: shared
    cluster:
      server: https://a.example.test:6443
  - name: shared
    cluster:
      server: https://b.example.test:6443
contexts:
  - name: prod
    context:
      cluster: shared
      user: u
  - name: prod
    context:
      cluster: shared
      user: u
users: []
"#;
        let inventory = inventory_from_yaml(yaml).expect("fixture parses");
        assert_eq!(inventory.ambiguous.len(), 2);
        assert!(
            inventory
                .ambiguous
                .iter()
                .any(|item| item.contains("cluster"))
        );
        assert!(
            inventory
                .ambiguous
                .iter()
                .any(|item| item.contains("context"))
        );
    }
}
