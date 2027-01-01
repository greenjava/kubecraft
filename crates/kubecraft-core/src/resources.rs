//! Generic listing for built-in Kubernetes resources.
//!
//! Each supported sidebar page maps to an [`ResourceDef`]: its group, version, kind and
//! plural, whether it is namespaced, the localized column keys, and a cell extractor over
//! the raw JSON object.

use std::collections::BTreeMap;
use std::path::Path;

use jiff::Timestamp;
use kube::Client;
use kube::api::{Api, ApiResource, DynamicObject, ListParams};
use kube::discovery::Scope;
use serde_json::Value;

use crate::details::DetailLabel;
use crate::error::CoreError;
use crate::pods::format_age_secs;
use crate::scope::{ListScope, ScopeRequest, Scoped, ScopedError, namespaced_api, with_fallback};

/// Semantic tone of a cell, mapped to theme colours by the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Normal,
    Muted,
    Success,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceCell {
    pub text: String,
    pub tone: Tone,
}

#[derive(Clone, Debug)]
pub struct ResourceRow {
    pub name: String,
    pub namespace: Option<String>,
    pub age: String,
    pub cells: Vec<ResourceCell>,
    /// The whole object as JSON, for the details pane.
    pub raw: Value,
}

#[derive(Clone, Debug)]
pub struct ResourceList {
    /// The kind-specific columns, between Name/Namespace and Age. Custom resources name
    /// theirs; those of built-in kinds are localization keys.
    pub columns: Vec<DetailLabel>,
    pub namespaced: bool,
    /// Whether rows carry a creation age column.
    pub has_age: bool,
    pub rows: Vec<ResourceRow>,
}

/// A built-in resource kind Kubecraft can list.
#[derive(Clone, Copy)]
pub struct ResourceDef {
    pub title_key: &'static str,
    pub group: &'static str,
    pub version: &'static str,
    pub api_version: &'static str,
    pub kind: &'static str,
    pub plural: &'static str,
    pub namespaced: bool,
    pub columns: &'static [&'static str],
    pub cells: fn(&Value) -> Vec<ResourceCell>,
}

impl ResourceDef {
    /// The API coordinates of this kind.
    pub fn api_resource(&self) -> ApiResource {
        ApiResource {
            group: self.group.to_owned(),
            version: self.version.to_owned(),
            api_version: self.api_version.to_owned(),
            kind: self.kind.to_owned(),
            plural: self.plural.to_owned(),
        }
    }

    pub(crate) fn column_labels(&self) -> Vec<DetailLabel> {
        self.columns.iter().copied().map(DetailLabel::Key).collect()
    }
}

/// Whether the sidebar page `title_key` maps to a listable resource.
pub fn resource_supported(title_key: &'static str) -> bool {
    resource_def(title_key).is_some()
}

/// Looks up the resource definition for a sidebar page.
pub fn resource_def(title_key: &'static str) -> Option<ResourceDef> {
    let def = match title_key {
        "nav-pods" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "Pod",
            plural: "pods",
            namespaced: true,
            columns: &[],
            cells: no_cells,
        },
        "nav-nodes" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "Node",
            plural: "nodes",
            namespaced: false,
            columns: &["col-status", "col-scheduling", "col-roles", "col-version"],
            cells: nodes_cells,
        },
        "nav-namespaces" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "Namespace",
            plural: "namespaces",
            namespaced: false,
            columns: &["col-status"],
            cells: namespace_cells,
        },
        "nav-deployments" => ResourceDef {
            title_key,
            group: "apps",
            version: "v1",
            api_version: "apps/v1",
            kind: "Deployment",
            plural: "deployments",
            namespaced: true,
            columns: &["col-ready", "col-up-to-date", "col-available"],
            cells: deployment_cells,
        },
        "nav-daemonsets" => ResourceDef {
            title_key,
            group: "apps",
            version: "v1",
            api_version: "apps/v1",
            kind: "DaemonSet",
            plural: "daemonsets",
            namespaced: true,
            columns: &[
                "col-desired",
                "col-current",
                "col-ready",
                "col-up-to-date",
                "col-available",
            ],
            cells: daemonset_cells,
        },
        "nav-statefulsets" => ResourceDef {
            title_key,
            group: "apps",
            version: "v1",
            api_version: "apps/v1",
            kind: "StatefulSet",
            plural: "statefulsets",
            namespaced: true,
            columns: &["col-ready"],
            cells: statefulset_cells,
        },
        "nav-replicasets" => ResourceDef {
            title_key,
            group: "apps",
            version: "v1",
            api_version: "apps/v1",
            kind: "ReplicaSet",
            plural: "replicasets",
            namespaced: true,
            columns: &["col-desired", "col-current", "col-ready"],
            cells: replicaset_cells,
        },
        "nav-replicationcontrollers" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "ReplicationController",
            plural: "replicationcontrollers",
            namespaced: true,
            columns: &["col-desired", "col-current", "col-ready"],
            cells: replicationcontroller_cells,
        },
        "nav-jobs" => ResourceDef {
            title_key,
            group: "batch",
            version: "v1",
            api_version: "batch/v1",
            kind: "Job",
            plural: "jobs",
            namespaced: true,
            columns: &[
                "col-completions",
                "col-succeeded",
                "col-active",
                "col-failed",
            ],
            cells: job_cells,
        },
        "nav-cronjobs" => ResourceDef {
            title_key,
            group: "batch",
            version: "v1",
            api_version: "batch/v1",
            kind: "CronJob",
            plural: "cronjobs",
            namespaced: true,
            columns: &[
                "col-schedule",
                "col-suspend",
                "col-active",
                "col-last-schedule",
            ],
            cells: cronjob_cells,
        },
        "nav-configmaps" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "ConfigMap",
            plural: "configmaps",
            namespaced: true,
            columns: &["col-data"],
            cells: configmap_cells,
        },
        "nav-secrets" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "Secret",
            plural: "secrets",
            namespaced: true,
            columns: &["col-type", "col-data"],
            cells: secret_cells,
        },
        "nav-resourcequotas" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "ResourceQuota",
            plural: "resourcequotas",
            namespaced: true,
            columns: &[],
            cells: no_cells,
        },
        "nav-limitranges" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "LimitRange",
            plural: "limitranges",
            namespaced: true,
            columns: &[],
            cells: no_cells,
        },
        "nav-hpa" => ResourceDef {
            title_key,
            group: "autoscaling",
            version: "v2",
            api_version: "autoscaling/v2",
            kind: "HorizontalPodAutoscaler",
            plural: "horizontalpodautoscalers",
            namespaced: true,
            columns: &["col-reference", "col-min", "col-max", "col-replicas"],
            cells: hpa_cells,
        },
        "nav-pdb" => ResourceDef {
            title_key,
            group: "policy",
            version: "v1",
            api_version: "policy/v1",
            kind: "PodDisruptionBudget",
            plural: "poddisruptionbudgets",
            namespaced: true,
            columns: &[
                "col-min-available",
                "col-max-unavailable",
                "col-allowed-disruptions",
            ],
            cells: pdb_cells,
        },
        "nav-priorityclasses" => ResourceDef {
            title_key,
            group: "scheduling.k8s.io",
            version: "v1",
            api_version: "scheduling.k8s.io/v1",
            kind: "PriorityClass",
            plural: "priorityclasses",
            namespaced: false,
            columns: &["col-value", "col-default"],
            cells: priorityclass_cells,
        },
        "nav-runtimeclasses" => ResourceDef {
            title_key,
            group: "node.k8s.io",
            version: "v1",
            api_version: "node.k8s.io/v1",
            kind: "RuntimeClass",
            plural: "runtimeclasses",
            namespaced: false,
            columns: &["col-handler"],
            cells: runtimeclass_cells,
        },
        "nav-leases" => ResourceDef {
            title_key,
            group: "coordination.k8s.io",
            version: "v1",
            api_version: "coordination.k8s.io/v1",
            kind: "Lease",
            plural: "leases",
            namespaced: true,
            columns: &["col-holder", "col-duration"],
            cells: lease_cells,
        },
        "nav-services" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "Service",
            plural: "services",
            namespaced: true,
            columns: &["col-type", "col-cluster-ip", "col-external-ip", "col-ports"],
            cells: service_cells,
        },
        "nav-endpoints" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "Endpoints",
            plural: "endpoints",
            namespaced: true,
            columns: &["col-addresses", "col-not-ready"],
            cells: endpoints_cells,
        },
        "nav-endpointslices" => ResourceDef {
            title_key,
            group: "discovery.k8s.io",
            version: "v1",
            api_version: "discovery.k8s.io/v1",
            kind: "EndpointSlice",
            plural: "endpointslices",
            namespaced: true,
            columns: &["col-address-type", "col-endpoints"],
            cells: endpointslice_cells,
        },
        "nav-ingresses" => ResourceDef {
            title_key,
            group: "networking.k8s.io",
            version: "v1",
            api_version: "networking.k8s.io/v1",
            kind: "Ingress",
            plural: "ingresses",
            namespaced: true,
            columns: &["col-hosts", "col-address"],
            cells: ingress_cells,
        },
        "nav-ingressclasses" => ResourceDef {
            title_key,
            group: "networking.k8s.io",
            version: "v1",
            api_version: "networking.k8s.io/v1",
            kind: "IngressClass",
            plural: "ingressclasses",
            namespaced: false,
            columns: &["col-controller"],
            cells: ingressclass_cells,
        },
        "nav-networkpolicies" => ResourceDef {
            title_key,
            group: "networking.k8s.io",
            version: "v1",
            api_version: "networking.k8s.io/v1",
            kind: "NetworkPolicy",
            plural: "networkpolicies",
            namespaced: true,
            columns: &["col-policy-types"],
            cells: networkpolicy_cells,
        },
        "nav-persistentvolumes" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "PersistentVolume",
            plural: "persistentvolumes",
            namespaced: false,
            columns: &[
                "col-capacity",
                "col-access-modes",
                "col-reclaim-policy",
                "col-status",
                "col-claim",
                "col-storage-class",
            ],
            cells: pv_cells,
        },
        "nav-persistentvolumeclaims" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "PersistentVolumeClaim",
            plural: "persistentvolumeclaims",
            namespaced: true,
            columns: &[
                "col-status",
                "col-volume",
                "col-capacity",
                "col-access-modes",
                "col-storage-class",
            ],
            cells: pvc_cells,
        },
        "nav-storageclasses" => ResourceDef {
            title_key,
            group: "storage.k8s.io",
            version: "v1",
            api_version: "storage.k8s.io/v1",
            kind: "StorageClass",
            plural: "storageclasses",
            namespaced: false,
            columns: &["col-provisioner", "col-reclaim-policy", "col-binding-mode"],
            cells: storageclass_cells,
        },
        "nav-volumeattachments" => ResourceDef {
            title_key,
            group: "storage.k8s.io",
            version: "v1",
            api_version: "storage.k8s.io/v1",
            kind: "VolumeAttachment",
            plural: "volumeattachments",
            namespaced: false,
            columns: &["col-attacher", "col-node", "col-attached"],
            cells: volumeattachment_cells,
        },
        "nav-events" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "Event",
            plural: "events",
            namespaced: true,
            columns: &[
                "col-type",
                "col-reason",
                "col-object",
                "col-count",
                "col-last-seen",
            ],
            cells: event_cells,
        },
        "nav-serviceaccounts" => ResourceDef {
            title_key,
            group: "",
            version: "v1",
            api_version: "v1",
            kind: "ServiceAccount",
            plural: "serviceaccounts",
            namespaced: true,
            columns: &["col-secrets"],
            cells: serviceaccount_cells,
        },
        "nav-roles" => ResourceDef {
            title_key,
            group: "rbac.authorization.k8s.io",
            version: "v1",
            api_version: "rbac.authorization.k8s.io/v1",
            kind: "Role",
            plural: "roles",
            namespaced: true,
            columns: &["col-rules"],
            cells: rules_cells,
        },
        "nav-rolebindings" => ResourceDef {
            title_key,
            group: "rbac.authorization.k8s.io",
            version: "v1",
            api_version: "rbac.authorization.k8s.io/v1",
            kind: "RoleBinding",
            plural: "rolebindings",
            namespaced: true,
            columns: &["col-role"],
            cells: rolebinding_cells,
        },
        "nav-clusterroles" => ResourceDef {
            title_key,
            group: "rbac.authorization.k8s.io",
            version: "v1",
            api_version: "rbac.authorization.k8s.io/v1",
            kind: "ClusterRole",
            plural: "clusterroles",
            namespaced: false,
            columns: &["col-rules"],
            cells: rules_cells,
        },
        "nav-clusterrolebindings" => ResourceDef {
            title_key,
            group: "rbac.authorization.k8s.io",
            version: "v1",
            api_version: "rbac.authorization.k8s.io/v1",
            kind: "ClusterRoleBinding",
            plural: "clusterrolebindings",
            namespaced: false,
            columns: &["col-role"],
            cells: rolebinding_cells,
        },
        "nav-mutatingwebhooks" => ResourceDef {
            title_key,
            group: "admissionregistration.k8s.io",
            version: "v1",
            api_version: "admissionregistration.k8s.io/v1",
            kind: "MutatingWebhookConfiguration",
            plural: "mutatingwebhookconfigurations",
            namespaced: false,
            columns: &["col-webhooks", "col-failure-policy"],
            cells: webhook_config_cells,
        },
        "nav-validatingwebhooks" => ResourceDef {
            title_key,
            group: "admissionregistration.k8s.io",
            version: "v1",
            api_version: "admissionregistration.k8s.io/v1",
            kind: "ValidatingWebhookConfiguration",
            plural: "validatingwebhookconfigurations",
            namespaced: false,
            columns: &["col-webhooks", "col-failure-policy"],
            cells: webhook_config_cells,
        },
        "nav-mutatingadmissionpolicies" => ResourceDef {
            title_key,
            group: "admissionregistration.k8s.io",
            version: "v1beta1",
            api_version: "admissionregistration.k8s.io/v1beta1",
            kind: "MutatingAdmissionPolicy",
            plural: "mutatingadmissionpolicies",
            namespaced: false,
            columns: &["col-reinvocation-policy", "col-failure-policy"],
            cells: mutating_admission_policy_cells,
        },
        "nav-mutatingadmissionpolicybindings" => ResourceDef {
            title_key,
            group: "admissionregistration.k8s.io",
            version: "v1beta1",
            api_version: "admissionregistration.k8s.io/v1beta1",
            kind: "MutatingAdmissionPolicyBinding",
            plural: "mutatingadmissionpolicybindings",
            namespaced: false,
            columns: &["col-policy-name"],
            cells: policy_binding_cells,
        },
        "nav-validatingadmissionpolicies" => ResourceDef {
            title_key,
            group: "admissionregistration.k8s.io",
            version: "v1",
            api_version: "admissionregistration.k8s.io/v1",
            kind: "ValidatingAdmissionPolicy",
            plural: "validatingadmissionpolicies",
            namespaced: false,
            columns: &["col-validations", "col-failure-policy"],
            cells: validating_admission_policy_cells,
        },
        "nav-validatingadmissionpolicybindings" => ResourceDef {
            title_key,
            group: "admissionregistration.k8s.io",
            version: "v1",
            api_version: "admissionregistration.k8s.io/v1",
            kind: "ValidatingAdmissionPolicyBinding",
            plural: "validatingadmissionpolicybindings",
            namespaced: false,
            columns: &["col-policy-name", "col-validation-actions"],
            cells: validating_binding_cells,
        },
        "nav-crd-definitions" => ResourceDef {
            title_key,
            group: "apiextensions.k8s.io",
            version: "v1",
            api_version: "apiextensions.k8s.io/v1",
            kind: "CustomResourceDefinition",
            plural: "customresourcedefinitions",
            namespaced: false,
            columns: &["col-group", "col-scope", "col-versions"],
            cells: crd_cells,
        },
        _ => return None,
    };
    Some(def)
}

const RESOURCE_KEYS: &[&str] = &[
    "nav-pods",
    "nav-nodes",
    "nav-namespaces",
    "nav-deployments",
    "nav-daemonsets",
    "nav-statefulsets",
    "nav-replicasets",
    "nav-replicationcontrollers",
    "nav-jobs",
    "nav-cronjobs",
    "nav-configmaps",
    "nav-secrets",
    "nav-resourcequotas",
    "nav-limitranges",
    "nav-hpa",
    "nav-pdb",
    "nav-priorityclasses",
    "nav-runtimeclasses",
    "nav-leases",
    "nav-services",
    "nav-endpoints",
    "nav-endpointslices",
    "nav-ingresses",
    "nav-ingressclasses",
    "nav-networkpolicies",
    "nav-persistentvolumes",
    "nav-persistentvolumeclaims",
    "nav-storageclasses",
    "nav-volumeattachments",
    "nav-events",
    "nav-serviceaccounts",
    "nav-roles",
    "nav-rolebindings",
    "nav-clusterroles",
    "nav-clusterrolebindings",
    "nav-mutatingwebhooks",
    "nav-validatingwebhooks",
    "nav-mutatingadmissionpolicies",
    "nav-mutatingadmissionpolicybindings",
    "nav-validatingadmissionpolicies",
    "nav-validatingadmissionpolicybindings",
    "nav-crd-definitions",
];

/// Every built-in resource definition Kubecraft can list.
pub fn all_resource_definitions() -> Vec<ResourceDef> {
    RESOURCE_KEYS
        .iter()
        .filter_map(|key| resource_def(key))
        .collect()
}

/// Looks up a resource definition by its Kubernetes plural (`pods`, `services`, ...).
pub fn resource_def_by_plural(plural: &str) -> Option<ResourceDef> {
    all_resource_definitions()
        .into_iter()
        .find(|definition| definition.plural.eq_ignore_ascii_case(plural))
}

/// Fetches raw JSON snapshots of the requested resource kinds for extensions.
///
/// Missing/failed kinds are omitted; the caller enforces manifest capabilities before
/// exposing a snapshot through the extension host imports.
pub async fn fetch_host_resources(
    kubeconfig: Option<&Path>,
    context: &str,
    kinds: &[String],
) -> Result<BTreeMap<String, String>, CoreError> {
    let client = match kubeconfig {
        Some(path) => crate::session::connect_from(path, context).await?,
        None => crate::session::connect(context).await?,
    };
    let mut resources = BTreeMap::new();
    for kind in kinds {
        let Some(definition) = resource_def_by_plural(kind) else {
            continue;
        };
        if let Ok(list) = list_resources(client.clone(), definition, &ListScope::Cluster).await {
            let items: Vec<&Value> = list.rows.iter().map(|row| &row.raw).collect();
            if let Ok(json) = serde_json::to_string(&items) {
                resources.insert(kind.clone(), json);
            }
        }
    }
    Ok(resources)
}

/// Connects to the default kubeconfig and lists the given resource kind.
pub async fn fetch_resources(
    context: &str,
    title_key: &'static str,
) -> Result<ResourceList, CoreError> {
    let def = resource_def(title_key).ok_or_else(|| unsupported(title_key))?;
    let client = crate::session::connect(context).await?;
    list_resources(client, def, &ListScope::Cluster).await
}

/// Connects to `context` and lists the given resource kind in the requested scope, falling
/// back to one namespace when listing all of them is forbidden. `kubeconfig` is `None` for
/// the default one.
pub async fn fetch_scoped_resources(
    kubeconfig: Option<&Path>,
    context: &str,
    title_key: &'static str,
    request: &ScopeRequest,
) -> Result<Scoped<ResourceList>, ScopedError> {
    let def = resource_def(title_key).ok_or_else(|| ScopedError {
        error: unsupported(title_key),
        scope: ListScope::Cluster,
        fell_back: false,
    })?;
    let client =
        crate::session::connect_scoped(kubeconfig, context, request, def.namespaced).await?;
    with_fallback(request, def.namespaced, |scope| {
        let client = client.clone();
        async move { list_resources(client, def, &scope).await }
    })
    .await
}

/// Connects to an explicit kubeconfig path and lists the given resource kind.
pub async fn fetch_resources_from(
    path: &Path,
    context: &str,
    title_key: &'static str,
) -> Result<ResourceList, CoreError> {
    let def = resource_def(title_key).ok_or_else(|| unsupported(title_key))?;
    let client = crate::session::connect_from(path, context).await?;
    list_resources(client, def, &ListScope::Cluster).await
}

fn unsupported(title_key: &str) -> CoreError {
    CoreError::Invalid(format!("resource page `{title_key}` is not supported"))
}

/// Lists a resource kind in `scope` from an already-built client. A cluster-scoped kind
/// ignores `scope`.
pub async fn list_resources(
    client: Client,
    def: ResourceDef,
    scope: &ListScope,
) -> Result<ResourceList, CoreError> {
    let api = namespaced_api(client, &def.api_resource(), def.namespaced, scope);
    let list = api
        .list(&ListParams::default())
        .await
        .map_err(CoreError::from_kube)?;
    let mut rows: Vec<ResourceRow> = list
        .items
        .into_iter()
        .map(|object| resource_row(&def, object))
        .collect();
    rows.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    Ok(ResourceList {
        columns: def.column_labels(),
        namespaced: def.namespaced,
        has_age: true,
        rows,
    })
}

/// Raw JSON snapshot of one paginated resource listing, for the MCP server.
#[derive(Clone, Debug)]
pub struct RawResourcePage {
    pub items: Vec<Value>,
    pub continue_token: Option<String>,
}

/// Filters applied to a raw resource listing.
#[derive(Clone, Debug, Default)]
pub struct RawListQuery {
    pub label_selector: Option<String>,
    pub field_selector: Option<String>,
    pub limit: Option<u32>,
    pub continue_token: Option<String>,
}

impl RawListQuery {
    fn to_list_params(&self) -> ListParams {
        let mut params = ListParams::default();
        if let Some(selector) = self
            .label_selector
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            params = params.labels(selector);
        }
        if let Some(selector) = self
            .field_selector
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            params = params.fields(selector);
        }
        if let Some(limit) = self.limit {
            params = params.limit(limit);
        }
        if let Some(token) = self
            .continue_token
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            params = params.continue_token(token);
        }
        params
    }
}

/// Lists a resource kind as raw JSON objects with optional namespace, selectors and paging.
pub async fn list_raw_resources(
    client: Client,
    def: ResourceDef,
    namespace: Option<&str>,
    query: &RawListQuery,
) -> Result<RawResourcePage, CoreError> {
    let api = raw_api(client, def, namespace)?;
    let list = api
        .list(&query.to_list_params())
        .await
        .map_err(CoreError::from_kube)?;
    let mut items = Vec::with_capacity(list.items.len());
    for object in list.items {
        items
            .push(serde_json::to_value(object).map_err(|error| {
                CoreError::Invalid(format!("invalid resource object: {error}"))
            })?);
    }
    Ok(RawResourcePage {
        items,
        continue_token: list.metadata.continue_.filter(|token| !token.is_empty()),
    })
}

/// Fetches one resource as a raw JSON object.
pub async fn get_raw_resource(
    client: Client,
    def: ResourceDef,
    namespace: Option<&str>,
    name: &str,
) -> Result<Value, CoreError> {
    if def.namespaced && namespace.is_none() {
        return Err(CoreError::Invalid(format!(
            "a namespace is required to get a {}",
            def.plural
        )));
    }
    let api = raw_api(client, def, namespace)?;
    let object = api.get(name).await.map_err(CoreError::from_kube)?;
    serde_json::to_value(object)
        .map_err(|error| CoreError::Invalid(format!("invalid resource object: {error}")))
}

/// Fetches one resource as raw JSON, returning `None` when it does not exist.
pub async fn get_raw_resource_opt(
    client: Client,
    def: ResourceDef,
    namespace: Option<&str>,
    name: &str,
) -> Result<Option<Value>, CoreError> {
    if def.namespaced && namespace.is_none() {
        return Err(CoreError::Invalid(format!(
            "a namespace is required to get a {}",
            def.plural
        )));
    }
    let api = raw_api(client, def, namespace)?;
    match api.get_opt(name).await.map_err(CoreError::from_kube)? {
        Some(object) => serde_json::to_value(object)
            .map(Some)
            .map_err(|error| CoreError::Invalid(format!("invalid resource object: {error}"))),
        None => Ok(None),
    }
}

fn raw_api(
    client: Client,
    def: ResourceDef,
    namespace: Option<&str>,
) -> Result<Api<DynamicObject>, CoreError> {
    if !def.namespaced && namespace.is_some() {
        return Err(CoreError::Invalid(format!(
            "{} is cluster-scoped and does not take a namespace",
            def.plural
        )));
    }
    let api_resource = ApiResource {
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
    let api: Api<DynamicObject> = Api::dynamic(client, &api_resource, &scope);
    Ok(match (def.namespaced, namespace) {
        (true, Some(namespace)) => api.constrain(namespace),
        _ => api,
    })
}

/// Converts a dynamic Kubernetes object into a table row for `def`.
pub fn row_from_object(def: &ResourceDef, object: DynamicObject) -> ResourceRow {
    resource_row(def, object)
}

fn resource_row(def: &ResourceDef, object: DynamicObject) -> ResourceRow {
    let raw = serde_json::to_value(&object).unwrap_or(Value::Null);
    let name = object.metadata.name.clone().unwrap_or_default();
    let namespace = if def.namespaced {
        object.metadata.namespace.clone()
    } else {
        None
    };
    let age = object
        .metadata
        .creation_timestamp
        .as_ref()
        .map_or_else(String::new, |time| {
            format_age_secs(Timestamp::now().duration_since(time.0).as_secs())
        });
    let cells = (def.cells)(&raw);
    ResourceRow {
        name,
        namespace,
        age,
        cells,
        raw,
    }
}

// ------------------------------------------------------------------ extractors

pub(crate) fn get<'a>(value: &'a Value, path: &[&str]) -> Option<&'a Value> {
    path.iter()
        .try_fold(value, |current, key| current.get(*key))
}

pub(crate) fn text_at(value: &Value, path: &[&str]) -> Option<String> {
    get(value, path).and_then(Value::as_str).map(str::to_owned)
}

pub(crate) fn u64_at(value: &Value, path: &[&str]) -> Option<u64> {
    get(value, path).and_then(Value::as_u64)
}

pub(crate) fn bool_at(value: &Value, path: &[&str]) -> Option<bool> {
    get(value, path).and_then(Value::as_bool)
}

fn list_len(value: &Value, path: &[&str]) -> usize {
    get(value, path)
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

fn object_len(value: &Value, path: &[&str]) -> usize {
    get(value, path)
        .and_then(Value::as_object)
        .map_or(0, serde_json::Map::len)
}

pub(crate) fn string_list(value: &Value, path: &[&str]) -> Vec<String> {
    get(value, path)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn join_or_dash(items: &[String]) -> String {
    if items.is_empty() {
        "—".to_owned()
    } else {
        items.join(", ")
    }
}

pub(crate) fn age_at(value: &Value, path: &[&str]) -> String {
    let Some(text) = text_at(value, path) else {
        return String::new();
    };
    match text.parse::<Timestamp>() {
        Ok(time) => format_age_secs(Timestamp::now().duration_since(time).as_secs()),
        Err(_) => String::new(),
    }
}

pub(crate) fn plain(text: impl Into<String>) -> ResourceCell {
    ResourceCell {
        text: text.into(),
        tone: Tone::Normal,
    }
}

pub(crate) fn toned(text: impl Into<String>, tone: Tone) -> ResourceCell {
    ResourceCell {
        text: text.into(),
        tone,
    }
}

pub(crate) fn phase_tone(phase: &str) -> Tone {
    match phase {
        "Running" | "Active" | "Bound" | "Ready" | "Succeeded" | "Complete" | "Available"
        | "True" => Tone::Success,
        "Pending" | "ContainerCreating" | "Terminating" | "NotReady" | "Unknown" => Tone::Warning,
        "Failed" | "Error" | "Lost" | "False" => Tone::Error,
        _ => Tone::Normal,
    }
}

fn ready_cell(ready: u64, desired: u64) -> ResourceCell {
    let tone = if desired == 0 || ready >= desired {
        Tone::Success
    } else if ready == 0 {
        Tone::Error
    } else {
        Tone::Warning
    };
    toned(format!("{ready}/{desired}"), tone)
}

fn no_cells(_: &Value) -> Vec<ResourceCell> {
    Vec::new()
}

fn nodes_cells(raw: &Value) -> Vec<ResourceCell> {
    let ready = get(raw, &["status", "conditions"])
        .and_then(Value::as_array)
        .and_then(|conditions| {
            conditions
                .iter()
                .find(|condition| condition.get("type").and_then(Value::as_str) == Some("Ready"))
        })
        .and_then(|condition| condition.get("status"))
        .and_then(Value::as_str)
        == Some("True");
    let roles: Vec<String> = get(raw, &["metadata", "labels"])
        .and_then(Value::as_object)
        .map(|labels| {
            labels
                .keys()
                .filter_map(|key| key.strip_prefix("node-role.kubernetes.io/"))
                .filter(|role| !role.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    vec![
        if ready {
            toned("Ready", Tone::Success)
        } else {
            toned("NotReady", Tone::Error)
        },
        if bool_at(raw, &["spec", "unschedulable"]) == Some(true) {
            toned("Disabled", Tone::Warning)
        } else {
            plain("Enabled".to_owned())
        },
        plain(join_or_dash(&roles)),
        plain(
            text_at(raw, &["status", "nodeInfo", "kubeletVersion"])
                .unwrap_or_else(|| "—".to_owned()),
        ),
    ]
}

fn namespace_cells(raw: &Value) -> Vec<ResourceCell> {
    let phase = text_at(raw, &["status", "phase"]).unwrap_or_else(|| "Unknown".to_owned());
    vec![toned(phase.clone(), phase_tone(&phase))]
}

fn deployment_cells(raw: &Value) -> Vec<ResourceCell> {
    let desired = u64_at(raw, &["spec", "replicas"]).unwrap_or(1);
    let ready = u64_at(raw, &["status", "readyReplicas"]).unwrap_or(0);
    let updated = u64_at(raw, &["status", "updatedReplicas"]).unwrap_or(0);
    let available = u64_at(raw, &["status", "availableReplicas"]).unwrap_or(0);
    vec![
        ready_cell(ready, desired),
        plain(updated.to_string()),
        plain(available.to_string()),
    ]
}

fn daemonset_cells(raw: &Value) -> Vec<ResourceCell> {
    let desired = u64_at(raw, &["status", "desiredNumberScheduled"]).unwrap_or(0);
    let current = u64_at(raw, &["status", "currentNumberScheduled"]).unwrap_or(0);
    let ready = u64_at(raw, &["status", "numberReady"]).unwrap_or(0);
    let updated = u64_at(raw, &["status", "updatedNumberScheduled"]).unwrap_or(0);
    let available = u64_at(raw, &["status", "numberAvailable"]).unwrap_or(0);
    vec![
        plain(desired.to_string()),
        plain(current.to_string()),
        ready_cell(ready, desired),
        plain(updated.to_string()),
        plain(available.to_string()),
    ]
}

fn statefulset_cells(raw: &Value) -> Vec<ResourceCell> {
    let desired = u64_at(raw, &["spec", "replicas"]).unwrap_or(1);
    let ready = u64_at(raw, &["status", "readyReplicas"]).unwrap_or(0);
    vec![ready_cell(ready, desired)]
}

fn replicaset_cells(raw: &Value) -> Vec<ResourceCell> {
    let desired = u64_at(raw, &["spec", "replicas"]).unwrap_or(1);
    let current = u64_at(raw, &["status", "replicas"]).unwrap_or(0);
    let ready = u64_at(raw, &["status", "readyReplicas"]).unwrap_or(0);
    vec![
        plain(desired.to_string()),
        plain(current.to_string()),
        ready_cell(ready, desired),
    ]
}

fn replicationcontroller_cells(raw: &Value) -> Vec<ResourceCell> {
    replicaset_cells(raw)
}

fn job_cells(raw: &Value) -> Vec<ResourceCell> {
    let completions = u64_at(raw, &["spec", "completions"]).unwrap_or(1);
    let succeeded = u64_at(raw, &["status", "succeeded"]).unwrap_or(0);
    let active = u64_at(raw, &["status", "active"]).unwrap_or(0);
    let failed = u64_at(raw, &["status", "failed"]).unwrap_or(0);
    vec![
        toned(
            format!("{succeeded}/{completions}"),
            ready_cell(succeeded, completions).tone,
        ),
        plain(succeeded.to_string()),
        plain(active.to_string()),
        if failed > 0 {
            toned(failed.to_string(), Tone::Error)
        } else {
            plain("0")
        },
    ]
}

fn cronjob_cells(raw: &Value) -> Vec<ResourceCell> {
    let schedule = text_at(raw, &["spec", "schedule"]).unwrap_or_else(|| "—".to_owned());
    let suspend = bool_at(raw, &["spec", "suspend"]).unwrap_or(false);
    let active = list_len(raw, &["status", "active"]);
    let last = age_at(raw, &["status", "lastScheduleTime"]);
    vec![
        plain(schedule),
        if suspend {
            toned("True", Tone::Warning)
        } else {
            plain("False")
        },
        plain(active.to_string()),
        plain(if last.is_empty() {
            "—".to_owned()
        } else {
            last
        }),
    ]
}

fn configmap_cells(raw: &Value) -> Vec<ResourceCell> {
    let count = object_len(raw, &["data"]) + object_len(raw, &["binaryData"]);
    vec![plain(count.to_string())]
}

fn secret_cells(raw: &Value) -> Vec<ResourceCell> {
    let kind = text_at(raw, &["type"]).unwrap_or_else(|| "Opaque".to_owned());
    let count = object_len(raw, &["data"]);
    vec![plain(kind), plain(count.to_string())]
}

fn hpa_cells(raw: &Value) -> Vec<ResourceCell> {
    let kind = text_at(raw, &["spec", "scaleTargetRef", "kind"]).unwrap_or_else(|| "—".to_owned());
    let name = text_at(raw, &["spec", "scaleTargetRef", "name"]).unwrap_or_else(|| "—".to_owned());
    let min = u64_at(raw, &["spec", "minReplicas"]).unwrap_or(1);
    let max = u64_at(raw, &["spec", "maxReplicas"]).unwrap_or(0);
    let current = u64_at(raw, &["status", "currentReplicas"]).unwrap_or(0);
    vec![
        plain(format!("{kind}/{name}")),
        plain(min.to_string()),
        plain(max.to_string()),
        plain(current.to_string()),
    ]
}

fn int_or_percent(value: &Value, path: &[&str]) -> String {
    match get(value, path) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => "—".to_owned(),
    }
}

fn pdb_cells(raw: &Value) -> Vec<ResourceCell> {
    let min = int_or_percent(raw, &["spec", "minAvailable"]);
    let max = int_or_percent(raw, &["spec", "maxUnavailable"]);
    let allowed = u64_at(raw, &["status", "disruptionsAllowed"]).unwrap_or(0);
    vec![
        plain(min),
        plain(max),
        toned(
            allowed.to_string(),
            if allowed == 0 {
                Tone::Warning
            } else {
                Tone::Normal
            },
        ),
    ]
}

fn priorityclass_cells(raw: &Value) -> Vec<ResourceCell> {
    let value = get(raw, &["value"])
        .and_then(Value::as_i64)
        .map_or_else(|| "—".to_owned(), |value| value.to_string());
    let global = bool_at(raw, &["globalDefault"]).unwrap_or(false);
    vec![plain(value), plain(if global { "True" } else { "False" })]
}

fn runtimeclass_cells(raw: &Value) -> Vec<ResourceCell> {
    vec![plain(
        text_at(raw, &["handler"]).unwrap_or_else(|| "—".to_owned()),
    )]
}

fn lease_cells(raw: &Value) -> Vec<ResourceCell> {
    let holder = text_at(raw, &["spec", "holderIdentity"]).unwrap_or_else(|| "—".to_owned());
    let duration = u64_at(raw, &["spec", "leaseDurationSeconds"])
        .map_or_else(|| "—".to_owned(), |seconds| format!("{seconds}s"));
    vec![plain(holder), plain(duration)]
}

fn service_cells(raw: &Value) -> Vec<ResourceCell> {
    let kind = text_at(raw, &["spec", "type"]).unwrap_or_else(|| "ClusterIP".to_owned());
    let cluster_ip = text_at(raw, &["spec", "clusterIP"]).unwrap_or_else(|| "—".to_owned());
    let mut external = string_list(raw, &["spec", "externalIPs"]);
    if let Some(ingress) =
        get(raw, &["status", "loadBalancer", "ingress"]).and_then(Value::as_array)
    {
        for entry in ingress {
            if let Some(ip) = entry.get("ip").and_then(Value::as_str) {
                external.push(ip.to_owned());
            } else if let Some(host) = entry.get("hostname").and_then(Value::as_str) {
                external.push(host.to_owned());
            }
        }
    }
    let ports: Vec<String> = get(raw, &["spec", "ports"])
        .and_then(Value::as_array)
        .map(|ports| {
            ports
                .iter()
                .map(|port| {
                    let number = port.get("port").and_then(Value::as_u64).unwrap_or(0);
                    let protocol = port
                        .get("protocol")
                        .and_then(Value::as_str)
                        .unwrap_or("TCP");
                    let node_port = port.get("nodePort").and_then(Value::as_u64);
                    match node_port {
                        Some(node_port) => format!("{number}:{node_port}/{protocol}"),
                        None => format!("{number}/{protocol}"),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    vec![
        plain(kind),
        plain(cluster_ip),
        plain(join_or_dash(&external)),
        plain(join_or_dash(&ports)),
    ]
}

fn endpoints_cells(raw: &Value) -> Vec<ResourceCell> {
    let mut addresses = 0_u64;
    let mut not_ready = 0_u64;
    if let Some(subsets) = get(raw, &["subsets"]).and_then(Value::as_array) {
        for subset in subsets {
            addresses += subset
                .get("addresses")
                .and_then(Value::as_array)
                .map_or(0, |items| items.len() as u64);
            not_ready += subset
                .get("notReadyAddresses")
                .and_then(Value::as_array)
                .map_or(0, |items| items.len() as u64);
        }
    }
    vec![
        plain(addresses.to_string()),
        if not_ready > 0 {
            toned(not_ready.to_string(), Tone::Warning)
        } else {
            plain(not_ready.to_string())
        },
    ]
}

fn endpointslice_cells(raw: &Value) -> Vec<ResourceCell> {
    let address_type = text_at(raw, &["addressType"]).unwrap_or_else(|| "—".to_owned());
    let endpoints = list_len(raw, &["endpoints"]);
    vec![plain(address_type), plain(endpoints.to_string())]
}

fn ingress_cells(raw: &Value) -> Vec<ResourceCell> {
    let mut hosts: Vec<String> = Vec::new();
    if let Some(rules) = get(raw, &["spec", "rules"]).and_then(Value::as_array) {
        for rule in rules {
            if let Some(host) = rule.get("host").and_then(Value::as_str) {
                hosts.push(host.to_owned());
            }
        }
    }
    let mut addresses: Vec<String> = Vec::new();
    if let Some(ingress) =
        get(raw, &["status", "loadBalancer", "ingress"]).and_then(Value::as_array)
    {
        for entry in ingress {
            if let Some(ip) = entry.get("ip").and_then(Value::as_str) {
                addresses.push(ip.to_owned());
            } else if let Some(host) = entry.get("hostname").and_then(Value::as_str) {
                addresses.push(host.to_owned());
            }
        }
    }
    vec![plain(join_or_dash(&hosts)), plain(join_or_dash(&addresses))]
}

fn ingressclass_cells(raw: &Value) -> Vec<ResourceCell> {
    vec![plain(
        text_at(raw, &["spec", "controller"]).unwrap_or_else(|| "—".to_owned()),
    )]
}

fn networkpolicy_cells(raw: &Value) -> Vec<ResourceCell> {
    let types = string_list(raw, &["spec", "policyTypes"]);
    vec![plain(join_or_dash(&types))]
}

fn pv_cells(raw: &Value) -> Vec<ResourceCell> {
    let capacity = text_at(raw, &["spec", "capacity", "storage"]).unwrap_or_else(|| "—".to_owned());
    let modes = join_or_dash(&string_list(raw, &["spec", "accessModes"]));
    let reclaim =
        text_at(raw, &["spec", "persistentVolumeReclaimPolicy"]).unwrap_or_else(|| "—".to_owned());
    let phase = text_at(raw, &["status", "phase"]).unwrap_or_else(|| "Unknown".to_owned());
    let claim = match (
        text_at(raw, &["spec", "claimRef", "namespace"]),
        text_at(raw, &["spec", "claimRef", "name"]),
    ) {
        (Some(namespace), Some(name)) => format!("{namespace}/{name}"),
        (None, Some(name)) => name,
        _ => "—".to_owned(),
    };
    let class = text_at(raw, &["spec", "storageClassName"]).unwrap_or_else(|| "—".to_owned());
    vec![
        plain(capacity),
        plain(modes),
        plain(reclaim),
        toned(phase.clone(), phase_tone(&phase)),
        plain(claim),
        plain(class),
    ]
}

fn pvc_cells(raw: &Value) -> Vec<ResourceCell> {
    let phase = text_at(raw, &["status", "phase"]).unwrap_or_else(|| "Unknown".to_owned());
    let volume = text_at(raw, &["spec", "volumeName"]).unwrap_or_else(|| "—".to_owned());
    let capacity =
        text_at(raw, &["status", "capacity", "storage"]).unwrap_or_else(|| "—".to_owned());
    let modes = join_or_dash(&string_list(raw, &["spec", "accessModes"]));
    let class = text_at(raw, &["spec", "storageClassName"]).unwrap_or_else(|| "—".to_owned());
    vec![
        toned(phase.clone(), phase_tone(&phase)),
        plain(volume),
        plain(capacity),
        plain(modes),
        plain(class),
    ]
}

fn storageclass_cells(raw: &Value) -> Vec<ResourceCell> {
    let provisioner = text_at(raw, &["provisioner"]).unwrap_or_else(|| "—".to_owned());
    let reclaim = text_at(raw, &["reclaimPolicy"]).unwrap_or_else(|| "Delete".to_owned());
    let binding = text_at(raw, &["volumeBindingMode"]).unwrap_or_else(|| "Immediate".to_owned());
    vec![plain(provisioner), plain(reclaim), plain(binding)]
}

fn volumeattachment_cells(raw: &Value) -> Vec<ResourceCell> {
    let attacher = text_at(raw, &["spec", "attacher"]).unwrap_or_else(|| "—".to_owned());
    let node = text_at(raw, &["spec", "nodeName"]).unwrap_or_else(|| "—".to_owned());
    let attached = bool_at(raw, &["spec", "attached"]).unwrap_or(false);
    vec![
        plain(attacher),
        plain(node),
        toned(
            if attached { "True" } else { "False" },
            if attached { Tone::Success } else { Tone::Muted },
        ),
    ]
}

fn event_cells(raw: &Value) -> Vec<ResourceCell> {
    let kind = text_at(raw, &["type"]).unwrap_or_else(|| "Normal".to_owned());
    let reason = text_at(raw, &["reason"]).unwrap_or_else(|| "—".to_owned());
    let object = match (
        text_at(raw, &["involvedObject", "kind"]),
        text_at(raw, &["involvedObject", "name"]),
    ) {
        (Some(kind), Some(name)) => format!("{kind}/{name}"),
        (_, Some(name)) => name,
        _ => "—".to_owned(),
    };
    let count = u64_at(raw, &["count"]).unwrap_or(1);
    let last_seen = ["lastTimestamp", "eventTime", "series.lastObservedTime"]
        .iter()
        .map(|key| age_at(raw, &[key]))
        .find(|age| !age.is_empty())
        .unwrap_or_else(|| "—".to_owned());
    vec![
        toned(
            kind.clone(),
            if kind == "Warning" {
                Tone::Warning
            } else {
                Tone::Normal
            },
        ),
        plain(reason),
        plain(object),
        plain(count.to_string()),
        plain(last_seen),
    ]
}

fn webhook_config_cells(raw: &Value) -> Vec<ResourceCell> {
    let webhooks = get(raw, &["webhooks"]).and_then(Value::as_array);
    let count = webhooks.map_or(0, Vec::len);
    let mut policies: Vec<String> = webhooks
        .into_iter()
        .flatten()
        .map(|webhook| {
            webhook
                .get("failurePolicy")
                .and_then(Value::as_str)
                .unwrap_or("Fail")
                .to_owned()
        })
        .collect();
    policies.sort();
    policies.dedup();
    let tone = if policies.iter().any(|policy| policy == "Fail") {
        Tone::Warning
    } else {
        Tone::Normal
    };
    vec![
        plain(count.to_string()),
        toned(join_or_dash(&policies), tone),
    ]
}

fn validating_admission_policy_cells(raw: &Value) -> Vec<ResourceCell> {
    let validations = list_len(raw, &["spec", "validations"]);
    let failure = text_at(raw, &["spec", "failurePolicy"]).unwrap_or_else(|| "Fail".to_owned());
    vec![
        plain(validations.to_string()),
        toned(
            failure.clone(),
            if failure == "Fail" {
                Tone::Warning
            } else {
                Tone::Normal
            },
        ),
    ]
}

fn mutating_admission_policy_cells(raw: &Value) -> Vec<ResourceCell> {
    let reinvocation =
        text_at(raw, &["spec", "reinvocationPolicy"]).unwrap_or_else(|| "Never".to_owned());
    let failure = text_at(raw, &["spec", "failurePolicy"]).unwrap_or_else(|| "Fail".to_owned());
    vec![
        plain(reinvocation),
        toned(
            failure.clone(),
            if failure == "Fail" {
                Tone::Warning
            } else {
                Tone::Normal
            },
        ),
    ]
}

fn policy_binding_cells(raw: &Value) -> Vec<ResourceCell> {
    vec![plain(
        text_at(raw, &["spec", "policyName"]).unwrap_or_else(|| "—".to_owned()),
    )]
}

fn validating_binding_cells(raw: &Value) -> Vec<ResourceCell> {
    let policy = text_at(raw, &["spec", "policyName"]).unwrap_or_else(|| "—".to_owned());
    let actions = join_or_dash(&string_list(raw, &["spec", "validationActions"]));
    vec![plain(policy), plain(actions)]
}

fn serviceaccount_cells(raw: &Value) -> Vec<ResourceCell> {
    vec![plain(list_len(raw, &["secrets"]).to_string())]
}

fn rules_cells(raw: &Value) -> Vec<ResourceCell> {
    vec![plain(list_len(raw, &["rules"]).to_string())]
}

fn rolebinding_cells(raw: &Value) -> Vec<ResourceCell> {
    let kind = text_at(raw, &["roleRef", "kind"]).unwrap_or_else(|| "Role".to_owned());
    let name = text_at(raw, &["roleRef", "name"]).unwrap_or_else(|| "—".to_owned());
    vec![plain(format!("{kind}/{name}"))]
}

fn crd_cells(raw: &Value) -> Vec<ResourceCell> {
    let group = text_at(raw, &["spec", "group"]).unwrap_or_else(|| "—".to_owned());
    let scope = text_at(raw, &["spec", "scope"]).unwrap_or_else(|| "—".to_owned());
    let versions: Vec<String> = get(raw, &["spec", "versions"])
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|version| {
                    version
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    vec![plain(group), plain(scope), plain(join_or_dash(&versions))]
}

/// Renders a raw object as YAML for the details view.
pub fn yaml_for_raw(raw: &Value) -> String {
    serde_yaml::to_string(raw).unwrap_or_else(|_| raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_pages_map_to_definitions() {
        assert!(resource_supported("nav-deployments"));
        assert!(resource_supported("nav-services"));
        assert!(!resource_supported("nav-charts"));
        let def = resource_def("nav-secrets").expect("secrets def");
        assert_eq!(def.plural, "secrets");
        assert!(def.namespaced);
        assert!(!resource_def("nav-nodes").expect("nodes def").namespaced);
    }

    #[test]
    fn deployment_cells_report_ready_over_desired() {
        let raw = serde_json::json!({
            "spec": { "replicas": 4 },
            "status": { "readyReplicas": 3, "updatedReplicas": 4, "availableReplicas": 3 }
        });
        let cells = deployment_cells(&raw);
        assert_eq!(cells[0].text, "3/4");
        assert_eq!(cells[0].tone, Tone::Warning);
        assert_eq!(cells[1].text, "4");
    }

    #[test]
    fn service_external_ips_combine_spec_and_load_balancer() {
        let raw = serde_json::json!({
            "spec": {
                "type": "LoadBalancer",
                "clusterIP": "10.0.0.1",
                "externalIPs": ["203.0.113.5"],
                "ports": [{ "port": 443, "nodePort": 30443, "protocol": "TCP" }]
            },
            "status": { "loadBalancer": { "ingress": [{ "hostname": "lb.example.test" }] } }
        });
        let cells = service_cells(&raw);
        assert_eq!(cells[0].text, "LoadBalancer");
        assert_eq!(cells[2].text, "203.0.113.5, lb.example.test");
        assert_eq!(cells[3].text, "443:30443/TCP");
    }

    #[test]
    fn secret_cells_only_expose_type_and_key_count() {
        let raw = serde_json::json!({
            "type": "kubernetes.io/tls",
            "data": { "tls.crt": "c2VjcmV0", "tls.key": "c2VjcmV0" }
        });
        let cells = secret_cells(&raw);
        assert_eq!(cells[0].text, "kubernetes.io/tls");
        assert_eq!(cells[1].text, "2");
        assert!(cells.iter().all(|cell| !cell.text.contains("c2VjcmV0")));
    }

    #[test]
    fn node_ready_condition_and_roles() {
        let raw = serde_json::json!({
            "metadata": { "labels": { "node-role.kubernetes.io/control-plane": "" } },
            "status": {
                "conditions": [{ "type": "Ready", "status": "True" }],
                "nodeInfo": { "kubeletVersion": "v1.34.1" }
            }
        });
        let cells = nodes_cells(&raw);
        assert_eq!(cells[0].text, "Ready");
        assert_eq!(cells[0].tone, Tone::Success);
        assert_eq!(cells[1].text, "Enabled");
        assert_eq!(cells[2].text, "control-plane");
        assert_eq!(cells[3].text, "v1.34.1");
    }

    #[test]
    fn a_cordoned_node_shows_that_scheduling_is_disabled() {
        let cells = nodes_cells(&serde_json::json!({"spec": {"unschedulable": true}}));
        assert_eq!(cells[1].text, "Disabled");
        assert_eq!(cells[1].tone, Tone::Warning);
    }

    #[test]
    fn event_warning_toned_and_count_defaults_to_one() {
        let raw = serde_json::json!({
            "type": "Warning",
            "reason": "BackOff",
            "involvedObject": { "kind": "Pod", "name": "api-1" }
        });
        let cells = event_cells(&raw);
        assert_eq!(cells[0].tone, Tone::Warning);
        assert_eq!(cells[2].text, "Pod/api-1");
        assert_eq!(cells[3].text, "1");
    }

    #[test]
    fn webhook_config_counts_and_policies() {
        let raw = serde_json::json!({
            "webhooks": [
                { "failurePolicy": "Fail" },
                { "failurePolicy": "Ignore" }
            ]
        });
        let cells = webhook_config_cells(&raw);
        assert_eq!(cells[0].text, "2");
        assert_eq!(cells[1].text, "Fail, Ignore");
        assert_eq!(cells[1].tone, Tone::Warning);
    }

    #[test]
    fn admission_policy_cells_report_validations_and_defaults() {
        let raw = serde_json::json!({ "spec": { "validations": [{}, {}] } });
        let cells = validating_admission_policy_cells(&raw);
        assert_eq!(cells[0].text, "2");
        assert_eq!(cells[1].text, "Fail");
        let mutating = serde_json::json!({ "spec": { "failurePolicy": "Ignore" } });
        let cells = mutating_admission_policy_cells(&mutating);
        assert_eq!(cells[0].text, "Never");
        assert_eq!(cells[1].text, "Ignore");
    }
}
