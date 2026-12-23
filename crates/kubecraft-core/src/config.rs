//! Kubeconfig inventory: the contexts a user can choose from, with their cluster target.

use std::collections::HashMap;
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

fn inventory_from(kubeconfig: Kubeconfig) -> Inventory {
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
            let server = servers.get(&context.cluster).cloned().flatten();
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
}
