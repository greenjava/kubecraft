//! Client sessions built from kubeconfig contexts.

use std::path::Path;

use kube::Client;
use kube::config::{Config, KubeConfigOptions, Kubeconfig};

use crate::error::CoreError;
use crate::pods::{PodRow, list_pods};

/// Builds a client for `context` from `KUBECONFIG` (or the default kubeconfig).
pub async fn connect(context: &str) -> Result<Client, CoreError> {
    let kubeconfig = tokio::task::spawn_blocking(Kubeconfig::read)
        .await
        .map_err(|error| CoreError::Connect(format!("kubeconfig task failed: {error}")))?
        .map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
    connect_with(kubeconfig, context).await
}

/// Builds a client for `context` from an explicit kubeconfig path.
pub async fn connect_from(path: &Path, context: &str) -> Result<Client, CoreError> {
    let path = path.to_path_buf();
    let kubeconfig = tokio::task::spawn_blocking(move || Kubeconfig::read_from(&path))
        .await
        .map_err(|error| CoreError::Connect(format!("kubeconfig task failed: {error}")))?
        .map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
    connect_with(kubeconfig, context).await
}

async fn connect_with(kubeconfig: Kubeconfig, context: &str) -> Result<Client, CoreError> {
    let options = KubeConfigOptions {
        context: Some(context.to_owned()),
        ..KubeConfigOptions::default()
    };
    let config = Config::from_custom_kubeconfig(kubeconfig, &options)
        .await
        .map_err(|error| CoreError::Connect(error.to_string()))?;
    Client::try_from(config).map_err(|error| CoreError::Connect(error.to_string()))
}

/// Connects to `context` after verifying that the same kubeconfig snapshot still binds
/// `expected_server` to it, preventing a file replacement race between discovery and connect.
pub async fn connect_verified(
    context: &str,
    kubeconfig_path: Option<&Path>,
    expected_server: Option<&str>,
) -> Result<Client, CoreError> {
    let path = kubeconfig_path.map(Path::to_path_buf);
    let context_name = context.to_owned();
    let expected = expected_server.map(str::to_owned);
    let kubeconfig = tokio::task::spawn_blocking(move || -> Result<Kubeconfig, CoreError> {
        let kubeconfig = match &path {
            Some(path) => Kubeconfig::read_from(path),
            None => Kubeconfig::read(),
        }
        .map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
        let server = crate::config::context_server(&kubeconfig, &context_name)?;
        if server.as_deref() != expected.as_deref() {
            return Err(CoreError::Connect(format!(
                "context `{context_name}` server changed between discovery and connect; refusing access"
            )));
        }
        Ok(kubeconfig)
    })
    .await
    .map_err(|error| CoreError::Connect(format!("kubeconfig task failed: {error}")))??;
    connect_with(kubeconfig, context).await
}

/// Connects to `context` and lists pods in every namespace.
pub async fn fetch_pods(context: &str) -> Result<Vec<PodRow>, CoreError> {
    let client = connect(context).await?;
    list_pods(client).await
}

/// Connects to `context` using an explicit kubeconfig path and lists pods in every namespace.
pub async fn fetch_pods_from(path: &Path, context: &str) -> Result<Vec<PodRow>, CoreError> {
    let client = connect_from(path, context).await?;
    list_pods(client).await
}
