//! Pod log retrieval.

use std::path::Path;

use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, LogParams};

use crate::error::CoreError;

/// Fetches the last lines of a pod's log from the default kubeconfig.
pub async fn fetch_pod_logs(
    context: &str,
    namespace: &str,
    name: &str,
    container: Option<&str>,
) -> Result<String, CoreError> {
    fetch_pod_logs_tail(context, namespace, name, container, Some(1000)).await
}

/// Fetches the last `tail_lines` lines of a pod's log from the default kubeconfig.
pub async fn fetch_pod_logs_tail(
    context: &str,
    namespace: &str,
    name: &str,
    container: Option<&str>,
    tail_lines: Option<i64>,
) -> Result<String, CoreError> {
    let client = crate::session::connect(context).await?;
    pod_logs(client, namespace, name, container, tail_lines).await
}

/// Fetches the last lines of a pod's log from an explicit kubeconfig path.
pub async fn fetch_pod_logs_from(
    path: &Path,
    context: &str,
    namespace: &str,
    name: &str,
    container: Option<&str>,
) -> Result<String, CoreError> {
    fetch_pod_logs_from_tail(path, context, namespace, name, container, Some(1000)).await
}

/// Fetches the last `tail_lines` lines of a pod's log from an explicit kubeconfig path.
pub async fn fetch_pod_logs_from_tail(
    path: &Path,
    context: &str,
    namespace: &str,
    name: &str,
    container: Option<&str>,
    tail_lines: Option<i64>,
) -> Result<String, CoreError> {
    let client = crate::session::connect_from(path, context).await?;
    pod_logs(client, namespace, name, container, tail_lines).await
}

async fn pod_logs(
    client: Client,
    namespace: &str,
    name: &str,
    container: Option<&str>,
    tail_lines: Option<i64>,
) -> Result<String, CoreError> {
    let api: Api<Pod> = Api::namespaced(client, namespace);
    let params = LogParams {
        container: container.map(str::to_owned),
        tail_lines: tail_lines.or(Some(1000)),
        ..LogParams::default()
    };
    api.logs(name, &params)
        .await
        .map_err(|error| CoreError::Api(error.to_string()))
}
