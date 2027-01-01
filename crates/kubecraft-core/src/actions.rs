//! Write actions on cluster resources.

use std::path::Path;

use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{
    Api, ApiResource, DeleteParams, DynamicObject, Patch, PatchParams, PostParams, Preconditions,
};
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
        .map_err(CoreError::from_kube)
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
        .ok_or_else(|| CoreError::Invalid(format!("resource `{title_key}` is not supported")))?;
    let api = dynamic_api(client, def, namespace)?;
    api.delete(name, &DeleteParams::default())
        .await
        .map(|_| ())
        .map_err(CoreError::from_kube)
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
        .ok_or_else(|| CoreError::Invalid(format!("resource `{title_key}` is not supported")))?;
    let value: serde_json::Value = serde_yaml::from_str(yaml)
        .map_err(|error| CoreError::Invalid(format!("invalid YAML: {error}")))?;
    let mut object: DynamicObject = serde_json::from_value(value)
        .map_err(|error| CoreError::Invalid(format!("invalid resource object: {error}")))?;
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
        .map_err(CoreError::from_kube)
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
        return Err(CoreError::Invalid(format!(
            "resource `{title_key}` cannot be scaled"
        )));
    }
    let def = resource_def(title_key)
        .ok_or_else(|| CoreError::Invalid(format!("resource `{title_key}` is not supported")))?;
    let api = dynamic_api(client, def, Some(namespace))?;
    api.patch(
        name,
        &PatchParams::default(),
        &Patch::Merge(serde_json::json!({"spec": {"replicas": replicas}})),
    )
    .await
    .map(|_| ())
    .map_err(CoreError::from_kube)
}

pub(crate) fn dynamic_api(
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
            CoreError::Invalid("a namespace is required for this resource".to_owned())
        })?;
        Ok(api.constrain(namespace))
    } else {
        Ok(api)
    }
}

/// Result of creating or replacing one resource through the MCP write tools.
#[derive(Clone, Debug)]
pub struct ApplyOutcome {
    /// Whether the resource was created rather than replaced.
    pub created: bool,
    /// The stored object as raw JSON.
    pub object: serde_json::Value,
}

/// Removes server-owned fields copied from a fetched object before creating it.
fn strip_create_fields(value: &mut serde_json::Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    if let Some(serde_json::Value::Object(metadata)) = object.get_mut("metadata") {
        for field in [
            "uid",
            "resourceVersion",
            "generation",
            "creationTimestamp",
            "deletionTimestamp",
            "deletionGracePeriodSeconds",
            "managedFields",
            "selfLink",
        ] {
            metadata.remove(field);
        }
    }
    object.remove("status");
}

/// Builds the merge patch used to scale a workload, optionally carrying optimistic
/// concurrency preconditions from the approved state.
pub(crate) fn scale_merge_patch(
    replicas: i32,
    expected_uid: Option<&str>,
    expected_resource_version: Option<&str>,
) -> serde_json::Value {
    let mut metadata = serde_json::Map::new();
    if let Some(uid) = expected_uid {
        metadata.insert("uid".to_owned(), uid.into());
    }
    if let Some(version) = expected_resource_version {
        metadata.insert("resourceVersion".to_owned(), version.into());
    }
    if metadata.is_empty() {
        serde_json::json!({"spec": {"replicas": replicas}})
    } else {
        serde_json::json!({"metadata": metadata, "spec": {"replicas": replicas}})
    }
}

/// Normalizes a manifest into the object an apply sends: identity fields are forced to
/// the target and, when creating, server-owned metadata and status are removed.
///
/// Approval previews must be built from this value so they match the applied write.
pub fn normalize_apply_manifest(
    def: crate::resources::ResourceDef,
    namespace: Option<&str>,
    name: &str,
    mut value: serde_json::Value,
    create: bool,
) -> Result<serde_json::Value, CoreError> {
    let object = value.as_object_mut().ok_or_else(|| {
        CoreError::Invalid("the resource manifest must be a JSON/YAML object".to_owned())
    })?;
    if let Some(kind) = object.get("kind").and_then(|kind| kind.as_str())
        && kind != def.kind
    {
        return Err(CoreError::Invalid(format!(
            "manifest kind `{kind}` does not match resource `{}`",
            def.plural
        )));
    }
    object.insert("kind".to_owned(), def.kind.into());
    object.insert("apiVersion".to_owned(), def.api_version.into());
    let metadata = object
        .entry("metadata")
        .or_insert_with(|| serde_json::json!({}));
    if metadata.is_null() {
        *metadata = serde_json::json!({});
    }
    let metadata = metadata
        .as_object_mut()
        .ok_or_else(|| CoreError::Invalid("the manifest metadata must be an object".to_owned()))?;
    metadata.insert("name".to_owned(), name.into());
    // The UID comes from the object being replaced, never from the client.
    metadata.remove("uid");
    match (def.namespaced, namespace) {
        (true, Some(namespace)) => {
            metadata.insert("namespace".to_owned(), namespace.into());
        }
        (true, None) => {
            return Err(CoreError::Invalid(format!(
                "a namespace is required for {}",
                def.plural
            )));
        }
        (false, Some(_)) => {
            return Err(CoreError::Invalid(format!(
                "{} is cluster-scoped and does not take a namespace",
                def.plural
            )));
        }
        (false, None) => {
            metadata.remove("namespace");
        }
    }
    if create {
        strip_create_fields(&mut value);
    }
    Ok(value)
}

/// Creates or replaces a built-in resource using an already connected client.
///
/// The caller enforces the MCP policy and passes the resourceVersion it approved for an
/// update (`None` creates a new object) with the UID of that object. Kubernetes rejects a replace whose approved
/// resourceVersion is stale or a create whose name already exists, so the approved diff
/// cannot overwrite a concurrent or recreated object. Server-owned metadata and status
/// are stripped on create so manifests copied from a fetched object can be re-created.
pub async fn apply_raw_resource_with_client(
    client: Client,
    def: crate::resources::ResourceDef,
    namespace: Option<&str>,
    name: &str,
    value: serde_json::Value,
    expected_uid: Option<&str>,
    expected_resource_version: Option<&str>,
) -> Result<ApplyOutcome, CoreError> {
    let create = expected_resource_version.is_none();
    let value = normalize_apply_manifest(def, namespace, name, value, create)?;
    let mut object: DynamicObject = serde_json::from_value(value)
        .map_err(|error| CoreError::Invalid(format!("invalid resource object: {error}")))?;
    let api = dynamic_api(client, def, namespace)?;
    let (created, stored) = match expected_resource_version {
        Some(resource_version) => {
            object.metadata.uid = expected_uid.map(str::to_owned);
            object.metadata.resource_version = Some(resource_version.to_owned());
            let result = api
                .replace(name, &PostParams::default(), &object)
                .await
                .map_err(CoreError::from_kube)?;
            (false, result)
        }
        None => {
            let result = api
                .create(&PostParams::default(), &object)
                .await
                .map_err(CoreError::from_kube)?;
            (true, result)
        }
    };
    let value = serde_json::to_value(&stored)
        .map_err(|error| CoreError::Invalid(format!("invalid resource object: {error}")))?;
    Ok(ApplyOutcome {
        created,
        object: value,
    })
}

/// Deletes a built-in resource using an already connected client and optional optimistic
/// preconditions approved by the user.
pub async fn delete_raw_resource_with_client(
    client: Client,
    def: crate::resources::ResourceDef,
    namespace: Option<&str>,
    name: &str,
    expected_uid: Option<&str>,
    expected_resource_version: Option<&str>,
) -> Result<(), CoreError> {
    let api = dynamic_api(client, def, namespace)?;
    let mut params = DeleteParams::default();
    if expected_uid.is_some() || expected_resource_version.is_some() {
        params.preconditions = Some(Preconditions {
            uid: expected_uid.map(str::to_owned),
            resource_version: expected_resource_version.map(str::to_owned),
        });
    }
    api.delete(name, &params)
        .await
        .map(|_| ())
        .map_err(CoreError::from_kube)
}

/// Scales a workload resource using an already connected client.
///
/// Scaling always sends a merge patch on `spec.replicas`. When an approved
/// UID/resourceVersion is supplied, the patch carries them in `metadata` so the API server
/// rejects a concurrent change or recreated object instead of silently overwriting it.
pub async fn scale_raw_resource_with_client(
    client: Client,
    def: crate::resources::ResourceDef,
    namespace: Option<&str>,
    name: &str,
    replicas: i32,
    expected_uid: Option<&str>,
    expected_resource_version: Option<&str>,
) -> Result<(), CoreError> {
    if !matches!(
        def.kind,
        "Deployment" | "StatefulSet" | "ReplicaSet" | "ReplicationController"
    ) {
        return Err(CoreError::Invalid(format!(
            "resource `{}` cannot be scaled",
            def.plural
        )));
    }
    let namespace = namespace.ok_or_else(|| {
        CoreError::Invalid("a namespace is required to scale this resource".to_owned())
    })?;
    if expected_uid.is_some() && expected_resource_version.is_none() {
        return Err(CoreError::Invalid(
            "scaling requires the approved resourceVersion".to_owned(),
        ));
    }
    let api = dynamic_api(client, def, Some(namespace))?;
    let patch = scale_merge_patch(replicas, expected_uid, expected_resource_version);
    api.patch(name, &PatchParams::default(), &Patch::Merge(patch))
        .await
        .map(|_| ())
        .map_err(CoreError::from_kube)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_create_fields_removes_server_metadata_and_status() {
        let mut create = serde_json::json!({
            "metadata": {
                "name": "api",
                "uid": "uid-1",
                "resourceVersion": "7",
                "generation": 2,
                "creationTimestamp": "2026-01-01T00:00:00Z",
                "deletionTimestamp": "2026-01-01T00:01:00Z",
                "deletionGracePeriodSeconds": 3,
                "managedFields": [],
                "selfLink": "/api/v1/pods/api",
                "labels": {"app": "api"}
            },
            "status": {"ready": true},
            "spec": {"replicas": 1}
        });
        strip_create_fields(&mut create);
        let metadata = create["metadata"].as_object().expect("metadata");
        for field in [
            "uid",
            "resourceVersion",
            "generation",
            "creationTimestamp",
            "deletionTimestamp",
            "deletionGracePeriodSeconds",
            "managedFields",
            "selfLink",
        ] {
            assert!(!metadata.contains_key(field), "{field} should be stripped");
        }
        assert_eq!(metadata["name"], "api");
        assert_eq!(metadata["labels"]["app"], "api");
        assert!(create.get("status").is_none());
        assert_eq!(create["spec"]["replicas"], 1);
    }

    #[test]
    fn apply_manifests_are_forced_to_the_requested_target() {
        let def = crate::resources::resource_def_by_plural("configmaps").expect("def");
        let manifest = serde_json::json!({
            "metadata": {"name": "other", "namespace": "elsewhere", "uid": "u"},
            "data": {"k": "v"}
        });
        let created = normalize_apply_manifest(def, Some("app"), "cfg", manifest.clone(), true)
            .expect("create");
        assert_eq!(
            created,
            serde_json::json!({
                "apiVersion": "v1",
                "kind": "ConfigMap",
                "metadata": {"name": "cfg", "namespace": "app"},
                "data": {"k": "v"}
            })
        );
        let replaced = normalize_apply_manifest(def, Some("app"), "cfg", manifest.clone(), false)
            .expect("replace");
        assert!(replaced["metadata"].get("uid").is_none());
        assert_eq!(replaced["metadata"]["name"], "cfg");
        assert!(normalize_apply_manifest(def, None, "cfg", manifest, true).is_err());
        let wrong_kind = serde_json::json!({"kind": "Secret"});
        assert!(normalize_apply_manifest(def, Some("app"), "cfg", wrong_kind, true).is_err());
    }

    #[test]
    fn scale_merge_patch_includes_approved_preconditions() {
        assert_eq!(
            scale_merge_patch(3, None, None),
            serde_json::json!({"spec": {"replicas": 3}})
        );
        assert_eq!(
            scale_merge_patch(3, Some("uid-1"), Some("42")),
            serde_json::json!({
                "metadata": {"uid": "uid-1", "resourceVersion": "42"},
                "spec": {"replicas": 3}
            })
        );
    }
}
