//! Containers of a pod and the one used when none was chosen.

use k8s_openapi::api::core::v1::{ContainerStatus, Pod};
use kube::api::Api;

use crate::error::CoreError;

/// Annotation that names the container `kubectl logs` and `kubectl exec` use by default.
pub const DEFAULT_CONTAINER_ANNOTATION: &str = "kubectl.kubernetes.io/default-container";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerKind {
    Regular,
    Init,
    Ephemeral,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodContainer {
    pub name: String,
    pub kind: ContainerKind,
    /// Whether the container runs now, so a command can be started in it.
    pub running: bool,
}

/// Lists the regular, then init, then ephemeral containers of a pod.
pub fn pod_containers(pod: &Pod) -> Vec<PodContainer> {
    let Some(spec) = pod.spec.as_ref() else {
        return Vec::new();
    };
    let status = pod.status.as_ref();
    let container = |name: &str, kind, statuses: Option<&Vec<ContainerStatus>>| PodContainer {
        name: name.to_owned(),
        kind,
        running: statuses
            .into_iter()
            .flatten()
            .find(|status| status.name == name)
            .and_then(|status| status.state.as_ref())
            .is_some_and(|state| state.running.is_some()),
    };
    let regular = status.and_then(|status| status.container_statuses.as_ref());
    let init = status.and_then(|status| status.init_container_statuses.as_ref());
    let ephemeral = status.and_then(|status| status.ephemeral_container_statuses.as_ref());
    spec.containers
        .iter()
        .map(|entry| container(&entry.name, ContainerKind::Regular, regular))
        .chain(
            spec.init_containers
                .iter()
                .flatten()
                .map(|entry| container(&entry.name, ContainerKind::Init, init)),
        )
        .chain(
            spec.ephemeral_containers
                .iter()
                .flatten()
                .map(|entry| container(&entry.name, ContainerKind::Ephemeral, ephemeral)),
        )
        .collect()
}

/// The container named by [`DEFAULT_CONTAINER_ANNOTATION`] when the pod has it, otherwise the
/// first regular container.
pub fn default_container(pod: &Pod) -> Option<String> {
    let containers = pod_containers(pod);
    let annotated = pod
        .metadata
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get(DEFAULT_CONTAINER_ANNOTATION));
    annotated
        .and_then(|name| containers.iter().find(|container| container.name == *name))
        .or_else(|| {
            containers
                .iter()
                .find(|container| container.kind == ContainerKind::Regular)
        })
        .map(|container| container.name.clone())
}

/// Reads a pod to list its containers.
///
/// Returns `None` when RBAC forbids the read: access to the logs or exec subresource does not
/// imply access to the pod itself, so callers go on and let that request decide.
pub(crate) async fn read_pod(api: &Api<Pod>, name: &str) -> Result<Option<Pod>, CoreError> {
    match api.get(name).await {
        Ok(pod) => Ok(Some(pod)),
        Err(kube::Error::Api(status)) if status.code == 403 => Ok(None),
        Err(error) => Err(CoreError::from_kube(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(annotation: Option<&str>) -> Pod {
        let annotations = annotation.map_or_else(
            || serde_json::json!({}),
            |name| serde_json::json!({ DEFAULT_CONTAINER_ANNOTATION: name }),
        );
        serde_json::from_value(serde_json::json!({
            "metadata": { "name": "web", "annotations": annotations },
            "spec": {
                "initContainers": [{ "name": "setup" }, { "name": "mesh", "restartPolicy": "Always" }],
                "containers": [{ "name": "app" }, { "name": "proxy" }],
                "ephemeralContainers": [{ "name": "debugger" }]
            },
            "status": {
                "initContainerStatuses": [
                    { "name": "setup", "state": { "terminated": { "exitCode": 0 } } },
                    { "name": "mesh", "state": { "running": {} } }
                ],
                "containerStatuses": [
                    { "name": "app", "state": { "running": {} } },
                    { "name": "proxy", "state": { "waiting": { "reason": "CrashLoopBackOff" } } }
                ],
                "ephemeralContainerStatuses": [{ "name": "debugger", "state": { "running": {} } }]
            }
        }))
        .expect("valid pod fixture")
    }

    #[test]
    fn lists_every_kind_with_its_running_state() {
        let containers: Vec<_> = pod_containers(&pod(None))
            .into_iter()
            .map(|container| (container.name, container.kind, container.running))
            .collect();
        assert_eq!(
            containers,
            vec![
                ("app".to_owned(), ContainerKind::Regular, true),
                ("proxy".to_owned(), ContainerKind::Regular, false),
                ("setup".to_owned(), ContainerKind::Init, false),
                ("mesh".to_owned(), ContainerKind::Init, true),
                ("debugger".to_owned(), ContainerKind::Ephemeral, true),
            ]
        );
    }

    #[test]
    fn default_is_the_annotated_container_then_the_first_regular_one() {
        assert_eq!(default_container(&pod(None)).as_deref(), Some("app"));
        assert_eq!(
            default_container(&pod(Some("proxy"))).as_deref(),
            Some("proxy")
        );
        assert_eq!(
            default_container(&pod(Some("mesh"))).as_deref(),
            Some("mesh")
        );
        assert_eq!(
            default_container(&pod(Some("removed"))).as_deref(),
            Some("app"),
            "an annotation naming a missing container is ignored"
        );
        assert_eq!(default_container(&Pod::default()), None);
    }
}
