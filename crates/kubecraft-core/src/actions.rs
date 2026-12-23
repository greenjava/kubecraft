//! Write actions on cluster resources.

use std::path::Path;

use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, ApiResource, DeleteParams, DynamicObject, Patch, PatchParams, PostParams};
use kube::discovery::Scope;

use crate::error::CoreError;
use crate::resources::resource_def;

/// Deletes a pod from the default kubeconfig.
pub async fn delete_pod(context: &str, namespace: &str, name: &str) -> Result<(), CoreError> {
    let client = crate::session::connect(context).await?;
    delete_pod_with(client, namespace, name).await
}

/// Deletes a pod from an explicit kubeconfig path.
pub async fn delete_pod_from(
    path: &Path,
    context: &str,
    namespace: &str,
    name: &str,
) -> Result<(), CoreError> {
    let client = crate::session::connect_from(path, context).await?;
    delete_pod_with(client, namespace, name).await
}

async fn delete_pod_with(client: Client, namespace: &str, name: &str) -> Result<(), CoreError> {
    let api: Api<Pod> = Api::namespaced(client, namespace);
    api.delete(name, &DeleteParams::default())
        .await
        .map(|_| ())
        .map_err(|error| CoreError::Api(error.to_string()))
}

/// Deletes a built-in resource from the default kubeconfig.
pub async fn delete_resource(
    context: &str,
    title_key: &'static str,
    namespace: Option<&str>,
    name: &str,
) -> Result<(), CoreError> {
    let client = crate::session::connect(context).await?;
    delete_resource_with(client, title_key, namespace, name).await
}

/// Deletes a built-in resource from an explicit kubeconfig path.
pub async fn delete_resource_from(
    path: &Path,
    context: &str,
    title_key: &'static str,
    namespace: Option<&str>,
    name: &str,
) -> Result<(), CoreError> {
    let client = crate::session::connect_from(path, context).await?;
    delete_resource_with(client, title_key, namespace, name).await
}

async fn delete_resource_with(
    client: Client,
    title_key: &'static str,
    namespace: Option<&str>,
    name: &str,
) -> Result<(), CoreError> {
    let def = resource_def(title_key)
        .ok_or_else(|| CoreError::Api(format!("resource `{title_key}` is not supported")))?;
    let api = dynamic_api(client, def, namespace)?;
    api.delete(name, &DeleteParams::default())
        .await
        .map(|_| ())
        .map_err(|error| CoreError::Api(error.to_string()))
}

/// Replaces a resource from an edited YAML document using the default kubeconfig.
pub async fn replace_resource(
    context: &str,
    title_key: &'static str,
    namespace: Option<&str>,
    name: &str,
    yaml: &str,
) -> Result<(), CoreError> {
    let client = crate::session::connect(context).await?;
    replace_resource_with(client, title_key, namespace, name, yaml).await
}

/// Replaces a resource from an edited YAML document using an explicit kubeconfig path.
pub async fn replace_resource_from(
    path: &Path,
    context: &str,
    title_key: &'static str,
    namespace: Option<&str>,
    name: &str,
    yaml: &str,
) -> Result<(), CoreError> {
    let client = crate::session::connect_from(path, context).await?;
    replace_resource_with(client, title_key, namespace, name, yaml).await
}

async fn replace_resource_with(
    client: Client,
    title_key: &'static str,
    namespace: Option<&str>,
    name: &str,
    yaml: &str,
) -> Result<(), CoreError> {
    let def = resource_def(title_key)
        .ok_or_else(|| CoreError::Api(format!("resource `{title_key}` is not supported")))?;
    let value: serde_json::Value = serde_yaml::from_str(yaml)
        .map_err(|error| CoreError::Api(format!("invalid YAML: {error}")))?;
    let mut object: DynamicObject = serde_json::from_value(value)
        .map_err(|error| CoreError::Api(format!("invalid resource object: {error}")))?;
    object.metadata.name = Some(name.to_owned());
    if def.namespaced
        && let Some(namespace) = namespace
    {
        object.metadata.namespace = Some(namespace.to_owned());
    }
    let api = dynamic_api(client, def, namespace)?;
    api.replace(name, &PostParams::default(), &object)
        .await
        .map(|_| ())
        .map_err(|error| CoreError::Api(error.to_string()))
}

/// Whether the resource kind can be scaled through [`scale_resource`].
pub fn supports_scale(title_key: &str) -> bool {
    matches!(
        title_key,
        "nav-deployments" | "nav-statefulsets" | "nav-replicasets" | "nav-replicationcontrollers"
    )
}

/// Scales a workload resource through a merge patch on `spec.replicas`.
pub async fn scale_resource(
    context: &str,
    title_key: &'static str,
    namespace: &str,
    name: &str,
    replicas: i32,
) -> Result<(), CoreError> {
    let client = crate::session::connect(context).await?;
    scale_resource_with(client, title_key, namespace, name, replicas).await
}

/// Scales a workload resource using an explicit kubeconfig path.
pub async fn scale_resource_from(
    path: &Path,
    context: &str,
    title_key: &'static str,
    namespace: &str,
    name: &str,
    replicas: i32,
) -> Result<(), CoreError> {
    let client = crate::session::connect_from(path, context).await?;
    scale_resource_with(client, title_key, namespace, name, replicas).await
}

async fn scale_resource_with(
    client: Client,
    title_key: &'static str,
    namespace: &str,
    name: &str,
    replicas: i32,
) -> Result<(), CoreError> {
    if !supports_scale(title_key) {
        return Err(CoreError::Api(format!(
            "resource `{title_key}` cannot be scaled"
        )));
    }
    let def = resource_def(title_key)
        .ok_or_else(|| CoreError::Api(format!("resource `{title_key}` is not supported")))?;
    let api = dynamic_api(client, def, Some(namespace))?;
    api.patch(
        name,
        &PatchParams::default(),
        &Patch::Merge(serde_json::json!({"spec": {"replicas": replicas}})),
    )
    .await
    .map(|_| ())
    .map_err(|error| CoreError::Api(error.to_string()))
}

fn dynamic_api(
    client: Client,
    def: crate::resources::ResourceDef,
    namespace: Option<&str>,
) -> Result<Api<DynamicObject>, CoreError> {
    let resource = ApiResource {
        group: def.group.to_owned(),
        version: def.version.to_owned(),
        api_version: def.api_version.to_owned(),
        kind: def.kind.to_owned(),
        plural: def.plural.to_owned(),
    };
    let scope = if def.namespaced {
        Scope::Namespaced
    } else {
        Scope::Cluster
    };
    let api: Api<DynamicObject> = Api::dynamic(client, &resource, &scope);
    if def.namespaced {
        let namespace = namespace.ok_or_else(|| {
            CoreError::Api("a namespace is required for this resource".to_owned())
        })?;
        Ok(api.constrain(namespace))
    } else {
        Ok(api)
    }
}
