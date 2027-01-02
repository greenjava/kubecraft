//! Pod listing.

use jiff::Timestamp;
use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, ListParams};

use crate::containers::{PodContainer, default_container, pod_containers};
use crate::error::CoreError;
use crate::scope::ListScope;

/// A port declared by a container of a pod.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodPort {
    pub container: String,
    pub name: Option<String>,
    pub port: u16,
    pub protocol: String,
}

/// The columns Kubecraft shows for a pod.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodRow {
    pub name: String,
    pub namespace: String,
    /// The unique identifier that the cluster gave to this pod.
    pub uid: Option<String>,
    pub phase: String,
    /// Ready containers over total containers, for example `2/3`.
    pub ready: String,
    pub restarts: i32,
    pub node: String,
    /// Compact age since creation, in kubectl style (`12s`, `4m`, `3h`, `8d`).
    pub age: String,
    /// Creation time in seconds since the Unix epoch.
    pub created: Option<i64>,
    /// Declared container ports, for port-forwarding suggestions.
    pub ports: Vec<PodPort>,
    pub containers: Vec<PodContainer>,
    /// The container used for logs and terminals when none was chosen.
    pub default_container: Option<String>,
}

impl PodRow {
    /// Converts a Kubernetes pod object into the row model.
    pub fn from_pod(pod: Pod) -> Self {
        let pod_containers = pod_containers(&pod);
        let default_container = default_container(&pod);
        let name = pod.metadata.name.unwrap_or_default();
        let namespace = pod.metadata.namespace.unwrap_or_default();
        let age = pod
            .metadata
            .creation_timestamp
            .as_ref()
            .map_or_else(String::new, |time| {
                format_age_secs(Timestamp::now().duration_since(time.0).as_secs())
            });
        let uid = pod.metadata.uid;
        let created = pod
            .metadata
            .creation_timestamp
            .as_ref()
            .map(|time| time.0.as_second());
        let declared = pod
            .spec
            .as_ref()
            .map(|spec| spec.containers.len())
            .unwrap_or(0);
        let node = pod
            .spec
            .as_ref()
            .and_then(|spec| spec.node_name.clone())
            .unwrap_or_default();
        let status = pod.status.unwrap_or_default();
        let containers = status.container_statuses.unwrap_or_default();
        let total = if containers.is_empty() {
            declared
        } else {
            containers.len()
        };
        let ready = containers
            .iter()
            .filter(|container| container.ready)
            .count();
        let restarts = containers
            .iter()
            .map(|container| container.restart_count)
            .sum();
        let ports = pod
            .spec
            .as_ref()
            .map(|spec| {
                spec.containers
                    .iter()
                    .chain(
                        spec.init_containers.iter().flatten().filter(|container| {
                            container.restart_policy.as_deref() == Some("Always")
                        }),
                    )
                    .flat_map(|container| {
                        container.ports.iter().flatten().filter_map(|port| {
                            let number = u16::try_from(port.container_port)
                                .ok()
                                .filter(|port| *port > 0)?;
                            Some(PodPort {
                                container: container.name.clone(),
                                name: port.name.clone().filter(|name| !name.is_empty()),
                                port: number,
                                protocol: port.protocol.clone().unwrap_or_else(|| "TCP".to_owned()),
                            })
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            name,
            namespace,
            uid,
            phase: status.phase.unwrap_or_else(|| "Unknown".to_owned()),
            ready: format!("{ready}/{total}"),
            restarts,
            node,
            age,
            created,
            ports,
            containers: pod_containers,
            default_container,
        }
    }
}

/// Formats an age in seconds the way `kubectl get` does.
pub fn format_age_secs(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 120 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else if secs < 365 * 86_400 {
        format!("{}d", secs / 86_400)
    } else {
        format!("{}y", secs / (365 * 86_400))
    }
}

/// Lists the pods of `scope`, sorted by namespace and name.
pub async fn list_pods(client: Client, scope: &ListScope) -> Result<Vec<PodRow>, CoreError> {
    let api: Api<Pod> = match scope.namespace() {
        Some(namespace) => Api::namespaced(client, namespace),
        None => Api::all(client),
    };
    let list = api
        .list(&ListParams::default())
        .await
        .map_err(CoreError::from_kube)?;
    let mut rows: Vec<PodRow> = list.items.into_iter().map(PodRow::from_pod).collect();
    rows.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(value: serde_json::Value) -> Pod {
        serde_json::from_value(value).expect("valid pod fixture")
    }

    #[test]
    fn ready_containers_and_restarts_come_from_container_statuses() {
        let row = PodRow::from_pod(pod(serde_json::json!({
            "metadata": { "name": "api-1", "namespace": "shop" },
            "spec": { "nodeName": "node-a", "containers": [{ "name": "api" }, { "name": "proxy" }] },
            "status": {
                "phase": "Running",
                "containerStatuses": [
                    { "name": "api", "ready": true, "restartCount": 3 },
                    { "name": "proxy", "ready": false, "restartCount": 1 }
                ]
            }
        })));
        assert_eq!(row.ready, "1/2");
        assert_eq!(row.restarts, 4);
        assert_eq!(row.node, "node-a");
        assert_eq!(row.phase, "Running");
        assert_eq!(row.namespace, "shop");
    }

    #[test]
    fn pending_pod_without_statuses_counts_declared_containers() {
        let row = PodRow::from_pod(pod(serde_json::json!({
            "metadata": { "name": "worker-0", "namespace": "batch" },
            "spec": { "containers": [{ "name": "worker" }] },
            "status": { "phase": "Pending" }
        })));
        assert_eq!(row.ready, "0/1");
        assert_eq!(row.restarts, 0);
        assert_eq!(row.node, "");
    }

    #[test]
    fn declared_container_ports_are_collected_for_forwarding_suggestions() {
        let row = PodRow::from_pod(pod(serde_json::json!({
            "metadata": { "name": "web-1", "namespace": "shop" },
            "spec": {
                "containers": [
                    {
                        "name": "web",
                        "ports": [
                            { "name": "http", "containerPort": 8080 },
                            { "containerPort": 8443, "protocol": "TCP" },
                            { "containerPort": 0 }
                        ]
                    },
                    {
                        "name": "sidecar",
                        "ports": [{ "name": "metrics", "containerPort": 9090, "protocol": "HTTP" }]
                    }
                ],
                "initContainers": [
                    {
                        "name": "setup",
                        "ports": [{ "name": "init-only", "containerPort": 9091 }]
                    },
                    {
                        "name": "init-sidecar",
                        "restartPolicy": "Always",
                        "ports": [{ "name": "init-tail", "containerPort": 9092 }]
                    }
                ]
            }
        })));
        assert_eq!(
            row.ports.len(),
            4,
            "one-shot init containers must not expose ports: {:?}",
            row.ports
        );
        assert_eq!(
            row.ports,
            vec![
                PodPort {
                    container: "web".to_owned(),
                    name: Some("http".to_owned()),
                    port: 8080,
                    protocol: "TCP".to_owned(),
                },
                PodPort {
                    container: "web".to_owned(),
                    name: None,
                    port: 8443,
                    protocol: "TCP".to_owned(),
                },
                PodPort {
                    container: "sidecar".to_owned(),
                    name: Some("metrics".to_owned()),
                    port: 9090,
                    protocol: "HTTP".to_owned(),
                },
                PodPort {
                    container: "init-sidecar".to_owned(),
                    name: Some("init-tail".to_owned()),
                    port: 9092,
                    protocol: "TCP".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn missing_status_falls_back_to_unknown() {
        let row = PodRow::from_pod(pod(serde_json::json!({
            "metadata": { "name": "orphan", "namespace": "default" },
            "spec": { "containers": [] }
        })));
        assert_eq!(row.phase, "Unknown");
        assert_eq!(row.ready, "0/0");
    }

    #[test]
    fn ages_use_kubectl_style_units() {
        assert_eq!(format_age_secs(-5), "0s");
        assert_eq!(format_age_secs(42), "42s");
        assert_eq!(format_age_secs(300), "5m");
        assert_eq!(format_age_secs(7200), "2h");
        assert_eq!(format_age_secs(3 * 86_400), "3d");
        assert_eq!(format_age_secs(400 * 86_400), "1y");
    }
}
