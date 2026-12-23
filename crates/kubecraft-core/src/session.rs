//! Client sessions built from kubeconfig contexts.

use std::path::Path;

use kube::Client;
use kube::config::{Config, KubeConfigOptions, Kubeconfig};

use crate::error::CoreError;
use crate::pods::{PodRow, list_pods};

/// Builds a client for `context` from `KUBECONFIG` (or the default kubeconfig).
pub async fn connect(context: &str) -> Result<Client, CoreError> {
    let kubeconfig =
        Kubeconfig::read().map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
    connect_with(kubeconfig, context).await
}

/// Builds a client for `context` from an explicit kubeconfig path.
pub async fn connect_from(path: &Path, context: &str) -> Result<Client, CoreError> {
    let kubeconfig =
        Kubeconfig::read_from(path).map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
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
