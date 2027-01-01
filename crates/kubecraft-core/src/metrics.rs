//! Metrics-server usage samples, resource requests and node capacity.
//!
//! The metrics-server API only exposes instantaneous CPU and memory usage. The same
//! snapshot also lists pods and nodes to provide requests, limits, allocatable capacity and
//! pod slots, so the UI can draw resource graphs like Freelens even when only part of the
//! data is available.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::time::Duration;

use k8s_openapi::api::core::v1::{Node, Pod, ResourceRequirements};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use kube::api::{Api, ApiResource, DynamicObject, ListParams};
use kube::discovery::Scope;

use crate::error::CoreError;
use crate::scope::{ListScope, namespaced_api};

/// Resource usage of one pod reported by metrics-server.
#[derive(Clone, Debug, PartialEq)]
pub struct MetricSample {
    pub name: String,
    pub namespace: Option<String>,
    /// Null when no container usage could be parsed for this pod.
    pub cpu_millicores: Option<f64>,
    /// Null when no container usage could be parsed for this pod.
    pub memory_bytes: Option<f64>,
    /// Containers with any missing or unparseable usage quantity (a container with one
    /// valid dimension still contributes that dimension).
    pub dropped_containers: usize,
}

impl MetricSample {
    /// Whether some container usage was missing or unparseable for this pod.
    pub fn is_partial(&self) -> bool {
        self.dropped_containers > 0
    }

    /// Whether one or both pod usage dimensions are unavailable.
    pub fn is_unavailable(&self) -> bool {
        self.cpu_millicores.is_none() || self.memory_bytes.is_none()
    }
}

/// Resource usage of one node reported by metrics-server.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeMetricSample {
    pub name: String,
    pub cpu_millicores: f64,
    pub memory_bytes: f64,
}

/// Resource requests and limits declared by one pod.
///
/// A missing limit means the pod is unbounded for that resource: it stays `None` instead of
/// becoming a finite zero limit. Each resource is tracked independently.
#[derive(Clone, Debug, PartialEq)]
pub struct PodResources {
    pub name: String,
    pub namespace: String,
    pub node: Option<String>,
    pub phase: String,
    pub cpu_request_millicores: f64,
    pub cpu_limit_millicores: Option<f64>,
    pub memory_request_bytes: f64,
    pub memory_limit_bytes: Option<f64>,
}

impl PodResources {
    /// Terminal pods keep their spec node name but no longer occupy node pod slots or
    /// consume requests/limits for the resource graphs.
    pub fn is_active(&self) -> bool {
        self.phase != "Succeeded" && self.phase != "Failed"
    }
}

/// Capacity and allocatable resources of one node. Missing or unparseable quantities stay
/// `None` so graphs and cluster denominators do not present them as measured zeroes.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeResources {
    pub name: String,
    pub cpu_capacity_millicores: Option<f64>,
    pub cpu_allocatable_millicores: Option<f64>,
    pub memory_capacity_bytes: Option<f64>,
    pub memory_allocatable_bytes: Option<f64>,
    pub pods_capacity: Option<u64>,
    pub pods_allocatable: Option<u64>,
}

/// One metrics snapshot, including partial results and per-section errors.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MetricsSnapshot {
    /// The namespaces `pod_usage` and `pod_resources` cover. Nodes are always cluster-wide.
    pub pod_scope: ListScope,
    pub pod_usage: Vec<MetricSample>,
    pub node_usage: Vec<NodeMetricSample>,
    pub pod_resources: Vec<PodResources>,
    pub node_resources: Vec<NodeResources>,
    /// Section error messages without a localized section label; the UI adds labels.
    pub pod_usage_error: Option<String>,
    pub node_usage_error: Option<String>,
    pub pod_resources_error: Option<String>,
    pub node_resources_error: Option<String>,
    /// Per-section timeouts in seconds; formatted by the UI through localization.
    pub pod_usage_timeout_secs: Option<u64>,
    pub node_usage_timeout_secs: Option<u64>,
    pub pod_resources_timeout_secs: Option<u64>,
    pub node_resources_timeout_secs: Option<u64>,
    /// Successful PodMetrics entries whose samples were incomplete and ignored.
    pub pod_usage_skipped: usize,
    /// Successful NodeMetrics entries whose samples were incomplete and ignored.
    pub node_usage_skipped: usize,
}

impl MetricsSnapshot {
    /// Whether at least one usage sample is available.
    pub fn has_usage(&self) -> bool {
        !self.pod_usage.is_empty() || !self.node_usage.is_empty()
    }

    pub fn pod_metrics_available(&self) -> bool {
        self.pod_usage_error.is_none() && self.pod_usage_timeout_secs.is_none()
    }

    pub fn node_metrics_available(&self) -> bool {
        self.node_usage_error.is_none() && self.node_usage_timeout_secs.is_none()
    }

    pub fn pod_resources_available(&self) -> bool {
        self.pod_resources_error.is_none() && self.pod_resources_timeout_secs.is_none()
    }

    /// Whether the pods of the whole cluster are known, so they can be summed per node.
    pub fn covers_all_pods(&self) -> bool {
        self.pod_resources_available() && self.pod_scope == ListScope::Cluster
    }

    pub fn node_resources_available(&self) -> bool {
        self.node_resources_error.is_none() && self.node_resources_timeout_secs.is_none()
    }

    /// Combined error message for unavailable metrics-server sections.
    pub fn metrics_error(&self) -> Option<String> {
        combine_errors([
            self.pod_usage_error.as_deref(),
            self.node_usage_error.as_deref(),
        ])
    }

    /// Combined error message for unavailable pod/node list sections.
    pub fn resources_error(&self) -> Option<String> {
        combine_errors([
            self.pod_resources_error.as_deref(),
            self.node_resources_error.as_deref(),
        ])
    }
}

/// Fetches current pod usage from the default kubeconfig.
pub async fn fetch_pod_metrics(context: &str) -> Result<Vec<MetricSample>, CoreError> {
    let client = crate::session::connect(context).await?;
    fetch_pod_metrics_with_client(client, None, None).await
}

/// Fetches current pod usage from an explicit kubeconfig path.
pub async fn fetch_pod_metrics_from(
    path: &Path,
    context: &str,
) -> Result<Vec<MetricSample>, CoreError> {
    let client = crate::session::connect_from(path, context).await?;
    fetch_pod_metrics_with_client(client, None, None).await
}

/// One metrics-server listing page.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PodMetricsPage {
    pub samples: Vec<MetricSample>,
    pub continue_token: Option<String>,
}

/// Fetches pod usage using an already-built client, optionally for one namespace and page size.
pub async fn fetch_pod_metrics_with_client(
    client: kube::Client,
    namespace: Option<&str>,
    limit: Option<u32>,
) -> Result<Vec<MetricSample>, CoreError> {
    Ok(
        fetch_pod_metrics_page_with_client(client, namespace, limit, None)
            .await?
            .samples,
    )
}

/// Fetches one pod metrics page, preserving the Kubernetes continue token.
pub async fn fetch_pod_metrics_page_with_client(
    client: kube::Client,
    namespace: Option<&str>,
    limit: Option<u32>,
    continue_token: Option<&str>,
) -> Result<PodMetricsPage, CoreError> {
    let resource = ApiResource {
        group: "metrics.k8s.io".to_owned(),
        version: "v1beta1".to_owned(),
        api_version: "metrics.k8s.io/v1beta1".to_owned(),
        kind: "PodMetrics".to_owned(),
        plural: "pods".to_owned(),
    };
    let api: Api<DynamicObject> = Api::dynamic(client, &resource, &Scope::Namespaced);
    let api = match namespace {
        Some(namespace) => api.constrain(namespace),
        None => api,
    };
    let mut list_params = ListParams::default();
    if let Some(limit) = limit {
        list_params = list_params.limit(limit);
    }
    if let Some(token) = continue_token.filter(|token| !token.is_empty()) {
        list_params = list_params.continue_token(token);
    }
    let list = api.list(&list_params).await.map_err(CoreError::from_kube)?;
    let mut samples: Vec<MetricSample> = list.items.into_iter().filter_map(sample_from).collect();
    samples.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    Ok(PodMetricsPage {
        samples,
        continue_token: list.metadata.continue_.filter(|token| !token.is_empty()),
    })
}

/// Fetches usage, requests, limits and capacity from the default kubeconfig. `scope` limits
/// the pods; nodes are always read cluster-wide.
pub async fn fetch_metrics_snapshot(
    context: &str,
    scope: &ListScope,
) -> Result<MetricsSnapshot, CoreError> {
    let client = crate::session::connect(context).await?;
    metrics_snapshot_with(client, scope).await
}

/// Fetches usage, requests, limits and capacity from an explicit kubeconfig path.
pub async fn fetch_metrics_snapshot_from(
    path: &Path,
    context: &str,
    scope: &ListScope,
) -> Result<MetricsSnapshot, CoreError> {
    let client = crate::session::connect_from(path, context).await?;
    metrics_snapshot_with(client, scope).await
}

/// Deadline for one snapshot section, shorter than the UI's 15-second outer request timeout
/// so a stalled section does not discard the other completed sections.
const SECTION_TIMEOUT: Duration = Duration::from_secs(10);

enum SectionFailure {
    Core(CoreError),
    TimedOut(u64),
}

async fn with_section_timeout<T>(
    future: impl Future<Output = Result<T, CoreError>>,
) -> Result<T, SectionFailure> {
    match tokio::time::timeout(SECTION_TIMEOUT, future).await {
        Ok(result) => result.map_err(SectionFailure::Core),
        Err(_) => Err(SectionFailure::TimedOut(SECTION_TIMEOUT.as_secs())),
    }
}

async fn metrics_snapshot_with(
    client: kube::Client,
    scope: &ListScope,
) -> Result<MetricsSnapshot, CoreError> {
    let (pod_usage, node_usage, pods, nodes) = tokio::join!(
        with_section_timeout(pod_metrics_with(client.clone(), scope)),
        with_section_timeout(node_metrics_with(client.clone())),
        with_section_timeout(pod_resources_with(client.clone(), scope)),
        with_section_timeout(node_resources_with(client)),
    );

    let (pod_usage, pod_usage_skipped, pod_usage_error, pod_usage_timeout_secs) = match pod_usage {
        Ok(collection) => (collection.samples, collection.skipped, None, None),
        Err(SectionFailure::Core(error)) => (Vec::new(), 0, Some(error.to_string()), None),
        Err(SectionFailure::TimedOut(seconds)) => (Vec::new(), 0, None, Some(seconds)),
    };
    let (node_usage, node_usage_skipped, node_usage_error, node_usage_timeout_secs) =
        match node_usage {
            Ok(collection) => (collection.samples, collection.skipped, None, None),
            Err(SectionFailure::Core(error)) => (Vec::new(), 0, Some(error.to_string()), None),
            Err(SectionFailure::TimedOut(seconds)) => (Vec::new(), 0, None, Some(seconds)),
        };
    let (pod_resources, pod_resources_error, pod_resources_timeout_secs) = section(pods);
    let (node_resources, node_resources_error, node_resources_timeout_secs) = section(nodes);

    Ok(MetricsSnapshot {
        pod_scope: scope.clone(),
        pod_usage,
        node_usage,
        pod_resources,
        node_resources,
        pod_usage_error,
        node_usage_error,
        pod_resources_error,
        node_resources_error,
        pod_usage_timeout_secs,
        node_usage_timeout_secs,
        pod_resources_timeout_secs,
        node_resources_timeout_secs,
        pod_usage_skipped,
        node_usage_skipped,
    })
}

fn section<T>(result: Result<Vec<T>, SectionFailure>) -> (Vec<T>, Option<String>, Option<u64>) {
    match result {
        Ok(values) => (values, None, None),
        Err(SectionFailure::Core(error)) => (Vec::new(), Some(error.to_string()), None),
        Err(SectionFailure::TimedOut(seconds)) => (Vec::new(), None, Some(seconds)),
    }
}

fn combine_errors(errors: [Option<&str>; 2]) -> Option<String> {
    let messages: Vec<&str> = errors.into_iter().flatten().collect();
    if messages.is_empty() {
        None
    } else {
        Some(messages.join(" · "))
    }
}

struct MetricsCollection<T> {
    samples: Vec<T>,
    skipped: usize,
}

fn collect_samples<T>(
    objects: Vec<DynamicObject>,
    parse: impl Fn(DynamicObject) -> Option<T>,
) -> MetricsCollection<T> {
    let mut samples = Vec::new();
    let mut skipped = 0;
    for object in objects {
        match parse(object) {
            Some(sample) => samples.push(sample),
            None => skipped += 1,
        }
    }
    MetricsCollection { samples, skipped }
}

async fn pod_metrics_with(
    client: kube::Client,
    scope: &ListScope,
) -> Result<MetricsCollection<MetricSample>, CoreError> {
    let objects = list_metrics_resource(client, "PodMetrics", "pods", true, scope).await?;
    let mut collection = collect_samples(objects, sample_from);
    collection
        .samples
        .sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    Ok(collection)
}

async fn node_metrics_with(
    client: kube::Client,
) -> Result<MetricsCollection<NodeMetricSample>, CoreError> {
    let objects =
        list_metrics_resource(client, "NodeMetrics", "nodes", false, &ListScope::Cluster).await?;
    let mut collection = collect_samples(objects, node_sample_from);
    collection.samples.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(collection)
}

const LIST_PAGE_LIMIT: u32 = 500;
const MAX_LIST_PAGES: usize = 100;
const MAX_LIST_ITEMS: usize = 50_000;

fn next_continue_token(
    token: Option<String>,
    seen: &mut HashSet<String>,
) -> Result<Option<String>, CoreError> {
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Ok(None);
    };
    if !seen.insert(token.clone()) {
        return Err(CoreError::Invalid(
            "repeated list continue token".to_owned(),
        ));
    }
    Ok(Some(token))
}

async fn list_metrics_resource(
    client: kube::Client,
    kind: &str,
    plural: &str,
    namespaced: bool,
    scope: &ListScope,
) -> Result<Vec<DynamicObject>, CoreError> {
    let resource = ApiResource {
        group: "metrics.k8s.io".to_owned(),
        version: "v1beta1".to_owned(),
        api_version: "metrics.k8s.io/v1beta1".to_owned(),
        kind: kind.to_owned(),
        plural: plural.to_owned(),
    };
    let api = namespaced_api(client, &resource, namespaced, scope);
    let mut items = Vec::new();
    let mut continue_token = None;
    let mut seen_tokens = HashSet::new();
    let mut pages = 0;
    loop {
        pages += 1;
        if pages > MAX_LIST_PAGES {
            return Err(CoreError::Invalid(
                "list pagination exceeded page limit".to_owned(),
            ));
        }
        let params = ListParams {
            limit: Some(LIST_PAGE_LIMIT),
            continue_token: continue_token.take(),
            ..ListParams::default()
        };
        let list = api.list(&params).await.map_err(CoreError::from_kube)?;
        if items.len() + list.items.len() > MAX_LIST_ITEMS {
            return Err(CoreError::Invalid("list exceeded item limit".to_owned()));
        }
        items.extend(list.items);
        continue_token = next_continue_token(list.metadata.continue_, &mut seen_tokens)?;
        if continue_token.is_none() {
            break;
        }
    }
    Ok(items)
}

fn sample_from(object: DynamicObject) -> Option<MetricSample> {
    let name = object.metadata.name?;
    let mut cpu = 0.0;
    let mut memory = 0.0;
    let mut contributed_cpu = 0;
    let mut contributed_memory = 0;
    let mut dropped_containers = 0;
    if let Some(containers) = object
        .data
        .get("containers")
        .and_then(|value| value.as_array())
    {
        for container in containers {
            let Some(usage) = container.get("usage") else {
                dropped_containers += 1;
                continue;
            };
            let container_cpu = usage
                .get("cpu")
                .and_then(|value| value.as_str())
                .and_then(parse_cpu_millicores);
            let container_memory = usage
                .get("memory")
                .and_then(|value| value.as_str())
                .and_then(parse_memory_bytes);
            match (container_cpu, container_memory) {
                (Some(container_cpu), Some(container_memory)) => {
                    cpu += container_cpu;
                    memory += container_memory;
                    contributed_cpu += 1;
                    contributed_memory += 1;
                }
                (Some(container_cpu), None) => {
                    cpu += container_cpu;
                    contributed_cpu += 1;
                    dropped_containers += 1;
                }
                (None, Some(container_memory)) => {
                    memory += container_memory;
                    contributed_memory += 1;
                    dropped_containers += 1;
                }
                (None, None) => dropped_containers += 1,
            }
        }
        if contributed_cpu > 0 || contributed_memory > 0 || dropped_containers > 0 {
            return Some(MetricSample {
                name,
                namespace: object.metadata.namespace,
                cpu_millicores: (contributed_cpu > 0).then_some(cpu),
                memory_bytes: (contributed_memory > 0).then_some(memory),
                dropped_containers,
            });
        }
    }
    // Fallback for fixtures or custom metrics endpoints that expose top-level usage.
    if let Some(usage) = object.data.get("usage")
        && let (Some(cpu), Some(memory)) = (
            usage
                .get("cpu")
                .and_then(|value| value.as_str())
                .and_then(parse_cpu_millicores),
            usage
                .get("memory")
                .and_then(|value| value.as_str())
                .and_then(parse_memory_bytes),
        )
    {
        return Some(MetricSample {
            name,
            namespace: object.metadata.namespace,
            cpu_millicores: Some(cpu),
            memory_bytes: Some(memory),
            dropped_containers: 0,
        });
    }
    // Keep the pod visible as unavailable/partial instead of dropping it silently.
    Some(MetricSample {
        name,
        namespace: object.metadata.namespace,
        cpu_millicores: None,
        memory_bytes: None,
        dropped_containers,
    })
}

fn node_sample_from(object: DynamicObject) -> Option<NodeMetricSample> {
    let (cpu, memory) = usage_from(&object)?;
    let name = object.metadata.name?;
    Some(NodeMetricSample {
        name,
        cpu_millicores: cpu,
        memory_bytes: memory,
    })
}

fn usage_from(object: &DynamicObject) -> Option<(f64, f64)> {
    let usage = object.data.get("usage")?;
    let cpu = usage
        .get("cpu")
        .and_then(|value| value.as_str())
        .and_then(parse_cpu_millicores)?;
    let memory = usage
        .get("memory")
        .and_then(|value| value.as_str())
        .and_then(parse_memory_bytes)?;
    Some((cpu, memory))
}

async fn pod_resources_with(
    client: kube::Client,
    scope: &ListScope,
) -> Result<Vec<PodResources>, CoreError> {
    let api: Api<Pod> = match scope.namespace() {
        Some(namespace) => Api::namespaced(client, namespace),
        None => Api::all(client),
    };
    let mut items = Vec::new();
    let mut continue_token = None;
    let mut seen_tokens = HashSet::new();
    let mut pages = 0;
    loop {
        pages += 1;
        if pages > MAX_LIST_PAGES {
            return Err(CoreError::Invalid(
                "list pagination exceeded page limit".to_owned(),
            ));
        }
        let params = ListParams {
            limit: Some(LIST_PAGE_LIMIT),
            continue_token: continue_token.take(),
            ..ListParams::default()
        };
        let list = api.list(&params).await.map_err(CoreError::from_kube)?;
        if items.len() + list.items.len() > MAX_LIST_ITEMS {
            return Err(CoreError::Invalid("list exceeded item limit".to_owned()));
        }
        items.extend(list.items);
        continue_token = next_continue_token(list.metadata.continue_, &mut seen_tokens)?;
        if continue_token.is_none() {
            break;
        }
    }
    let mut resources: Vec<PodResources> = items.iter().map(pod_resources_from).collect();
    resources.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    Ok(resources)
}

async fn node_resources_with(client: kube::Client) -> Result<Vec<NodeResources>, CoreError> {
    let api: Api<Node> = Api::all(client);
    let mut items = Vec::new();
    let mut continue_token = None;
    let mut seen_tokens = HashSet::new();
    let mut pages = 0;
    loop {
        pages += 1;
        if pages > MAX_LIST_PAGES {
            return Err(CoreError::Invalid(
                "list pagination exceeded page limit".to_owned(),
            ));
        }
        let params = ListParams {
            limit: Some(LIST_PAGE_LIMIT),
            continue_token: continue_token.take(),
            ..ListParams::default()
        };
        let list = api.list(&params).await.map_err(CoreError::from_kube)?;
        if items.len() + list.items.len() > MAX_LIST_ITEMS {
            return Err(CoreError::Invalid("list exceeded item limit".to_owned()));
        }
        items.extend(list.items);
        continue_token = next_continue_token(list.metadata.continue_, &mut seen_tokens)?;
        if continue_token.is_none() {
            break;
        }
    }
    let mut resources: Vec<NodeResources> = items.iter().map(node_resources_from).collect();
    resources.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(resources)
}

#[derive(Clone, Copy)]
enum LimitValue {
    /// No container contributed a limit yet.
    Unset,
    /// Every contributing container declared a bounded positive limit.
    Bounded(f64),
    /// At least one contributing container has no (or a zero) limit.
    Unbounded,
}

impl LimitValue {
    fn add(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unset, value) | (value, Self::Unset) => value,
            (Self::Bounded(current), Self::Bounded(value)) => Self::Bounded(current + value),
            _ => Self::Unbounded,
        }
    }

    fn max(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unset, value) | (value, Self::Unset) => value,
            (Self::Bounded(current), Self::Bounded(value)) => Self::Bounded(current.max(value)),
            _ => Self::Unbounded,
        }
    }

    fn as_mut_bounded(&mut self) -> Option<&mut f64> {
        match self {
            Self::Bounded(value) => Some(value),
            _ => None,
        }
    }

    fn into_option(self) -> Option<f64> {
        match self {
            Self::Bounded(value) => Some(value),
            Self::Unset | Self::Unbounded => None,
        }
    }
}

#[derive(Clone, Copy)]
struct ResourceValues {
    cpu_request: f64,
    /// Unset means no contributor yet; `Unbounded` poisons the pod limit.
    cpu_limit: LimitValue,
    memory_request: f64,
    /// Unset means no contributor yet; `Unbounded` poisons the pod limit.
    memory_limit: LimitValue,
}

impl ResourceValues {
    /// Neutral value for summing containers before any requirements were added.
    fn neutral() -> Self {
        Self {
            cpu_request: 0.0,
            cpu_limit: LimitValue::Unset,
            memory_request: 0.0,
            memory_limit: LimitValue::Unset,
        }
    }

    fn add(&mut self, other: Self) {
        self.cpu_request += other.cpu_request;
        self.cpu_limit = self.cpu_limit.add(other.cpu_limit);
        self.memory_request += other.memory_request;
        self.memory_limit = self.memory_limit.add(other.memory_limit);
    }

    fn max_into(&mut self, other: Self) {
        self.cpu_request = self.cpu_request.max(other.cpu_request);
        self.cpu_limit = self.cpu_limit.max(other.cpu_limit);
        self.memory_request = self.memory_request.max(other.memory_request);
        self.memory_limit = self.memory_limit.max(other.memory_limit);
    }
}

fn pod_resources_from(pod: &Pod) -> PodResources {
    let name = pod.metadata.name.clone().unwrap_or_default();
    let namespace = pod.metadata.namespace.clone().unwrap_or_default();
    let spec = pod.spec.as_ref();
    let node = spec.and_then(|spec| spec.node_name.clone());
    let phase = pod
        .status
        .as_ref()
        .and_then(|status| status.phase.as_deref())
        .unwrap_or("Unknown")
        .to_owned();
    let mut effective = ResourceValues::neutral();
    if let Some(spec) = spec {
        let mut app = ResourceValues::neutral();
        for container in &spec.containers {
            app.add(requirements_values(container.resources.as_ref()));
        }
        // Regular init containers run before app containers. Sidecar init containers
        // (`restartPolicy: Always`) run alongside app containers and later init steps, so
        // each regular init peak includes the sidecars started before it.
        let mut sidecars = ResourceValues::neutral();
        let mut init_peak: Option<ResourceValues> = None;
        for container in spec.init_containers.iter().flatten() {
            let values = requirements_values(container.resources.as_ref());
            if container.restart_policy.as_deref() == Some("Always") {
                sidecars.add(values);
            } else {
                let mut peak = sidecars;
                peak.add(values);
                match &mut init_peak {
                    Some(current) => current.max_into(peak),
                    None => init_peak = Some(peak),
                }
            }
        }
        effective = app;
        effective.add(sidecars);
        if let Some(init_peak) = init_peak {
            effective.max_into(init_peak);
        }

        // Pod-level resources override container aggregation for each declared value. As
        // with containers, a pod-level limit without a request implies request == limit.
        if let Some(pod_resources) = spec.resources.as_ref() {
            let cpu_limit = map_limit(pod_resources.limits.as_ref(), "cpu", parse_cpu_millicores);
            let cpu_request =
                map_value(pod_resources.requests.as_ref(), "cpu", parse_cpu_millicores)
                    .or(cpu_limit);
            if let Some(value) = cpu_request {
                effective.cpu_request = value;
            }
            if let Some(value) = cpu_limit {
                effective.cpu_limit = LimitValue::Bounded(value);
            }
            let memory_limit =
                map_limit(pod_resources.limits.as_ref(), "memory", parse_memory_bytes);
            let memory_request = map_value(
                pod_resources.requests.as_ref(),
                "memory",
                parse_memory_bytes,
            )
            .or(memory_limit);
            if let Some(value) = memory_request {
                effective.memory_request = value;
            }
            if let Some(value) = memory_limit {
                effective.memory_limit = LimitValue::Bounded(value);
            }
        }

        // RuntimeClass overhead is added to requests and to bounded limits.
        let overhead = spec.overhead.as_ref();
        let overhead_cpu = map_value(overhead, "cpu", parse_cpu_millicores).unwrap_or(0.0);
        let overhead_memory = map_value(overhead, "memory", parse_memory_bytes).unwrap_or(0.0);
        if overhead_cpu > 0.0 {
            effective.cpu_request += overhead_cpu;
            if let Some(limit) = effective.cpu_limit.as_mut_bounded() {
                *limit += overhead_cpu;
            }
        }
        if overhead_memory > 0.0 {
            effective.memory_request += overhead_memory;
            if let Some(limit) = effective.memory_limit.as_mut_bounded() {
                *limit += overhead_memory;
            }
        }
    }
    PodResources {
        name,
        namespace,
        node,
        phase,
        cpu_request_millicores: effective.cpu_request,
        cpu_limit_millicores: effective.cpu_limit.into_option(),
        memory_request_bytes: effective.memory_request,
        memory_limit_bytes: effective.memory_limit.into_option(),
    }
}

fn requirements_values(resources: Option<&ResourceRequirements>) -> ResourceValues {
    let Some(resources) = resources else {
        return ResourceValues {
            cpu_request: 0.0,
            cpu_limit: LimitValue::Unbounded,
            memory_request: 0.0,
            memory_limit: LimitValue::Unbounded,
        };
    };
    let cpu_limit = map_limit(resources.limits.as_ref(), "cpu", parse_cpu_millicores);
    let memory_limit = map_limit(resources.limits.as_ref(), "memory", parse_memory_bytes);
    ResourceValues {
        cpu_request: map_value(resources.requests.as_ref(), "cpu", parse_cpu_millicores)
            .or(cpu_limit)
            .unwrap_or(0.0),
        cpu_limit: cpu_limit.map_or(LimitValue::Unbounded, LimitValue::Bounded),
        memory_request: map_value(resources.requests.as_ref(), "memory", parse_memory_bytes)
            .or(memory_limit)
            .unwrap_or(0.0),
        memory_limit: memory_limit.map_or(LimitValue::Unbounded, LimitValue::Bounded),
    }
}

/// Reads a CPU or memory limit, treating a zero limit as unspecified like the kubelet does.
fn map_limit(
    values: Option<&BTreeMap<String, Quantity>>,
    name: &str,
    parse: fn(&str) -> Option<f64>,
) -> Option<f64> {
    map_value(values, name, parse).filter(|limit| *limit > 0.0)
}

fn map_value(
    values: Option<&BTreeMap<String, Quantity>>,
    name: &str,
    parse: fn(&str) -> Option<f64>,
) -> Option<f64> {
    values
        .and_then(|values| values.get(name))
        .and_then(|quantity| parse(&quantity.0))
}

fn node_resources_from(node: &Node) -> NodeResources {
    let name = node.metadata.name.clone().unwrap_or_default();
    let status = node.status.as_ref();
    let capacity = status.and_then(|status| status.capacity.as_ref());
    let allocatable = status.and_then(|status| status.allocatable.as_ref());
    let count = |values: Option<&BTreeMap<String, Quantity>>, name: &str| -> Option<u64> {
        map_value(values, name, parse_count).map(|value| value.round().max(0.0) as u64)
    };
    NodeResources {
        name,
        cpu_capacity_millicores: map_value(capacity, "cpu", parse_cpu_millicores),
        cpu_allocatable_millicores: map_value(allocatable, "cpu", parse_cpu_millicores),
        memory_capacity_bytes: map_value(capacity, "memory", parse_memory_bytes),
        memory_allocatable_bytes: map_value(allocatable, "memory", parse_memory_bytes),
        pods_capacity: count(capacity, "pods"),
        pods_allocatable: count(allocatable, "pods"),
    }
}

fn parse_finite(text: &str) -> Option<f64> {
    text.trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

/// Suffix multipliers as `(numerator, denominator)` so common scaling ratios cancel cleanly.
const QUANTITY_SUFFIXES: [(&str, f64, f64); 16] = [
    ("Ki", 1024.0, 1.0),
    ("Mi", 1024.0 * 1024.0, 1.0),
    ("Gi", 1024.0 * 1024.0 * 1024.0, 1.0),
    ("Ti", 1024.0 * 1024.0 * 1024.0 * 1024.0, 1.0),
    ("Pi", 1_125_899_906_842_624.0, 1.0),
    ("Ei", 1_152_921_504_606_846_976.0, 1.0),
    ("n", 1.0, 1_000_000_000.0),
    ("u", 1.0, 1_000_000.0),
    ("m", 1.0, 1_000.0),
    ("k", 1_000.0, 1.0),
    ("K", 1_000.0, 1.0),
    ("M", 1_000_000.0, 1.0),
    ("G", 1_000_000_000.0, 1.0),
    ("T", 1_000_000_000_000.0, 1.0),
    ("P", 1_000_000_000_000_000.0, 1.0),
    ("E", 1_000_000_000_000_000_000.0, 1.0),
];

fn parse_quantity(text: &str, plain_multiplier: f64) -> Option<f64> {
    let text = text.trim();
    for (suffix, numerator, denominator) in QUANTITY_SUFFIXES {
        if let Some(number) = text.strip_suffix(suffix) {
            return parse_finite(number)
                .map(|value| value * numerator * plain_multiplier / denominator)
                .filter(|value| value.is_finite());
        }
    }
    parse_finite(text)
        .map(|value| value * plain_multiplier)
        .filter(|value| value.is_finite())
}

fn parse_count(text: &str) -> Option<f64> {
    parse_quantity(text, 1.0)
}

/// Parses a Kubernetes CPU quantity (`250m`, `1000000n`, `2`, ...) into millicores.
pub fn parse_cpu_millicores(text: &str) -> Option<f64> {
    parse_quantity(text, 1_000.0)
}

/// Parses a Kubernetes memory quantity (`128Mi`, `1Gi`, `134217728500m`, ...) into bytes.
pub fn parse_memory_bytes(text: &str) -> Option<f64> {
    parse_quantity(text, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_quantities_convert_to_millicores() {
        assert_eq!(parse_cpu_millicores("250m"), Some(250.0));
        assert_eq!(parse_cpu_millicores("2"), Some(2000.0));
        assert_eq!(parse_cpu_millicores("1000000n"), Some(1.0));
        assert_eq!(parse_cpu_millicores("1k"), Some(1_000_000.0));
        assert_eq!(parse_cpu_millicores("bad"), None);
        for non_finite in ["NaN", "inf", "-inf", "infm"] {
            assert_eq!(parse_cpu_millicores(non_finite), None);
        }
    }

    #[test]
    fn memory_quantities_convert_to_bytes() {
        assert_eq!(parse_memory_bytes("1Ki"), Some(1024.0));
        assert_eq!(parse_memory_bytes("128Mi"), Some(128.0 * 1024.0 * 1024.0));
        assert_eq!(parse_memory_bytes("2G"), Some(2_000_000_000.0));
        assert_eq!(parse_memory_bytes("512"), Some(512.0));
        assert_eq!(parse_memory_bytes("1P"), Some(1.0e15));
        assert_eq!(parse_memory_bytes("1E"), Some(1.0e18));
        assert_eq!(parse_memory_bytes("1E3"), Some(1000.0));
        assert_eq!(parse_memory_bytes("1e3"), Some(1000.0));
        let milli = parse_memory_bytes("134217728500m").expect("milli bytes");
        assert!((milli - 128.0 * 1024.0 * 1024.0).abs() < 1.0);
        assert_eq!(parse_memory_bytes("1Ei"), Some(1024.0_f64.powi(6)));
        assert_eq!(parse_count("1k"), Some(1000.0));
        assert_eq!(parse_memory_bytes("nope"), None);
        for non_finite in ["NaN", "inf", "-inf", "infMi"] {
            assert_eq!(parse_memory_bytes(non_finite), None);
        }
        assert_eq!(parse_count("NaN"), None);
        assert_eq!(parse_count("inf"), None);
    }

    #[test]
    fn node_metrics_parse_cpu_and_memory() {
        let object: DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "metrics.k8s.io/v1beta1",
            "kind": "NodeMetrics",
            "metadata": { "name": "node-a" },
            "usage": { "cpu": "500m", "memory": "2Gi" }
        }))
        .expect("valid node metrics");
        let sample = node_sample_from(object).expect("sample");
        assert_eq!(sample.name, "node-a");
        assert_eq!(sample.cpu_millicores, 500.0);
        assert_eq!(sample.memory_bytes, 2.0 * 1024.0 * 1024.0 * 1024.0);
    }

    #[test]
    fn pod_resources_sum_containers_and_respect_init_max() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "api-1", "namespace": "shop" },
            "spec": {
                "nodeName": "node-a",
                "initContainers": [{
                    "name": "init",
                    "resources": {
                        "requests": { "cpu": "400m", "memory": "256Mi" },
                        "limits": { "cpu": "1", "memory": "1Gi" }
                    }
                }],
                "containers": [
                    {
                        "name": "api",
                        "resources": {
                            "requests": { "cpu": "200m", "memory": "128Mi" },
                            "limits": { "cpu": "500m", "memory": "256Mi" }
                        }
                    },
                    {
                        "name": "proxy",
                        "resources": {
                            "requests": { "cpu": "100m", "memory": "64Mi" },
                            "limits": { "cpu": "200m", "memory": "128Mi" }
                        }
                    }
                ]
            }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&pod);
        assert_eq!(resources.node.as_deref(), Some("node-a"));
        assert_eq!(resources.cpu_request_millicores, 400.0);
        assert_eq!(resources.cpu_limit_millicores, Some(1000.0));
        assert_eq!(resources.memory_request_bytes, 256.0 * 1024.0 * 1024.0);
        assert_eq!(resources.memory_limit_bytes, Some(1024.0 * 1024.0 * 1024.0));
    }

    #[test]
    fn pod_resources_sum_sidecar_init_containers() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "api-sidecar", "namespace": "shop" },
            "spec": {
                "initContainers": [
                    {
                        "name": "init-before",
                        "resources": {
                            "requests": { "cpu": "500m", "memory": "512Mi" }
                        }
                    },
                    {
                        "name": "sidecar",
                        "restartPolicy": "Always",
                        "resources": {
                            "requests": { "cpu": "600m", "memory": "256Mi" }
                        }
                    },
                    {
                        "name": "init-after",
                        "resources": {
                            "requests": { "cpu": "700m", "memory": "64Mi" }
                        }
                    }
                ],
                "containers": [{
                    "name": "api",
                    "resources": {
                        "requests": { "cpu": "200m", "memory": "128Mi" }
                    }
                }]
            }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&pod);
        // Steady state: app + sidecar = 800m/384Mi. The regular init after the sidecar
        // peaks at 700m + 600m = 1300m / 320Mi; the earlier init is 500m/512Mi.
        assert_eq!(resources.cpu_request_millicores, 1300.0);
        assert_eq!(resources.memory_request_bytes, 512.0 * 1024.0 * 1024.0);
        assert_eq!(resources.cpu_limit_millicores, None);
        assert_eq!(resources.memory_limit_bytes, None);
    }

    #[test]
    fn pod_level_resources_override_containers_and_add_overhead() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "pod-resources", "namespace": "shop" },
            "spec": {
                "resources": {
                    "requests": { "cpu": "1", "memory": "1Gi" },
                    "limits": { "cpu": "2" }
                },
                "overhead": { "cpu": "50m", "memory": "32Mi" },
                "containers": [{
                    "name": "api",
                    "resources": {
                        "requests": { "cpu": "200m", "memory": "128Mi" },
                        "limits": { "cpu": "500m", "memory": "256Mi" }
                    }
                }]
            }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&pod);
        assert_eq!(resources.cpu_request_millicores, 1050.0);
        assert_eq!(resources.cpu_limit_millicores, Some(2050.0));
        assert_eq!(
            resources.memory_request_bytes,
            1024.0 * 1024.0 * 1024.0 + 32.0 * 1024.0 * 1024.0
        );
        assert_eq!(
            resources.memory_limit_bytes,
            Some(256.0 * 1024.0 * 1024.0 + 32.0 * 1024.0 * 1024.0)
        );
    }

    #[test]
    fn limits_only_containers_default_requests_to_limits() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "limits-only", "namespace": "shop" },
            "spec": {
                "containers": [
                    {
                        "name": "api",
                        "resources": {
                            "limits": { "cpu": "500m", "memory": "256Mi" }
                        }
                    },
                    {
                        "name": "proxy",
                        "resources": {
                            "limits": { "cpu": "250m", "memory": "64Mi" }
                        }
                    }
                ]
            }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&pod);
        assert_eq!(resources.cpu_request_millicores, 750.0);
        assert_eq!(resources.cpu_limit_millicores, Some(750.0));
        assert_eq!(resources.memory_request_bytes, 320.0 * 1024.0 * 1024.0);
        assert_eq!(resources.memory_limit_bytes, Some(320.0 * 1024.0 * 1024.0));
    }

    #[test]
    fn pod_level_limit_without_request_defaults_the_request() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "pod-limits-only", "namespace": "shop" },
            "spec": {
                "resources": {
                    "limits": { "cpu": "1", "memory": "512Mi" }
                },
                "containers": [{
                    "name": "api",
                    "resources": {
                        "requests": { "cpu": "200m", "memory": "128Mi" }
                    }
                }]
            }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&pod);
        assert_eq!(resources.cpu_request_millicores, 1000.0);
        assert_eq!(resources.cpu_limit_millicores, Some(1000.0));
        assert_eq!(resources.memory_request_bytes, 512.0 * 1024.0 * 1024.0);
        assert_eq!(resources.memory_limit_bytes, Some(512.0 * 1024.0 * 1024.0));
    }

    #[test]
    fn zero_limits_are_treated_as_unspecified() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "zero-limit", "namespace": "shop" },
            "spec": {
                "containers": [
                    {
                        "name": "api",
                        "resources": {
                            "limits": { "cpu": "0" }
                        }
                    },
                    {
                        "name": "proxy",
                        "resources": {
                            "limits": { "cpu": "500m" }
                        }
                    }
                ]
            }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&pod);
        assert_eq!(resources.cpu_limit_millicores, None);
        assert_eq!(resources.cpu_request_millicores, 500.0);

        let pod_override: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "zero-pod-limit", "namespace": "shop" },
            "spec": {
                "resources": { "limits": { "cpu": "0" } },
                "containers": [{
                    "name": "api",
                    "resources": { "requests": { "cpu": "200m" } }
                }]
            }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&pod_override);
        assert_eq!(resources.cpu_limit_millicores, None);
        assert_eq!(resources.cpu_request_millicores, 200.0);
    }

    #[test]
    fn pod_with_empty_containers_has_unbounded_limits() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "empty-containers", "namespace": "shop" },
            "spec": { "containers": [] }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&pod);
        assert_eq!(resources.cpu_request_millicores, 0.0);
        assert_eq!(resources.cpu_limit_millicores, None);
        assert_eq!(resources.memory_request_bytes, 0.0);
        assert_eq!(resources.memory_limit_bytes, None);
    }

    #[test]
    fn pod_without_resources_reports_zero_requests() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "bare", "namespace": "default" },
            "spec": { "containers": [{ "name": "main" }] }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&pod);
        assert_eq!(resources.cpu_request_millicores, 0.0);
        assert_eq!(resources.cpu_limit_millicores, None);
        assert_eq!(resources.memory_request_bytes, 0.0);
        assert_eq!(resources.memory_limit_bytes, None);
        assert_eq!(resources.node, None);
        assert_eq!(resources.phase, "Unknown");
        assert!(resources.is_active());

        let spec_less: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "partial", "namespace": "default" }
        }))
        .expect("valid partial pod fixture");
        let resources = pod_resources_from(&spec_less);
        assert_eq!(resources.cpu_request_millicores, 0.0);
        assert_eq!(resources.cpu_limit_millicores, None);
        assert_eq!(resources.memory_request_bytes, 0.0);
        assert_eq!(resources.memory_limit_bytes, None);
    }

    #[test]
    fn pod_limits_stay_unbounded_when_any_container_is_missing_one() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "partial-limits", "namespace": "shop" },
            "spec": {
                "containers": [
                    {
                        "name": "api",
                        "resources": {
                            "limits": { "cpu": "500m", "memory": "256Mi" }
                        }
                    },
                    { "name": "sidecar" }
                ]
            }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&pod);
        assert_eq!(resources.cpu_limit_millicores, None);
        assert_eq!(resources.memory_limit_bytes, None);

        let cpu_only: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "cpu-bounded", "namespace": "shop" },
            "spec": {
                "containers": [
                    {
                        "name": "api",
                        "resources": {
                            "limits": { "cpu": "500m", "memory": "256Mi" }
                        }
                    },
                    {
                        "name": "worker",
                        "resources": {
                            "limits": { "cpu": "250m" }
                        }
                    }
                ]
            }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&cpu_only);
        assert_eq!(resources.cpu_limit_millicores, Some(750.0));
        assert_eq!(resources.memory_limit_bytes, None);
    }

    #[test]
    fn unbounded_init_container_makes_the_pod_limit_unbounded() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "init-unbounded", "namespace": "shop" },
            "spec": {
                "initContainers": [{ "name": "init" }],
                "containers": [{
                    "name": "api",
                    "resources": {
                        "limits": { "cpu": "500m", "memory": "256Mi" }
                    }
                }]
            }
        }))
        .expect("valid pod fixture");
        let resources = pod_resources_from(&pod);
        assert_eq!(resources.cpu_limit_millicores, None);
        assert_eq!(resources.memory_limit_bytes, None);
    }

    #[test]
    fn terminal_pods_are_not_active() {
        for phase in ["Succeeded", "Failed"] {
            let pod: Pod = serde_json::from_value(serde_json::json!({
                "metadata": { "name": "job-0", "namespace": "batch" },
                "spec": { "nodeName": "node-a", "containers": [{ "name": "job" }] },
                "status": { "phase": phase }
            }))
            .expect("valid pod fixture");
            let resources = pod_resources_from(&pod);
            assert_eq!(resources.phase, phase);
            assert!(!resources.is_active());
        }
        let running: Pod = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "api-1", "namespace": "shop" },
            "spec": { "nodeName": "node-a", "containers": [{ "name": "api" }] },
            "status": { "phase": "Running" }
        }))
        .expect("valid pod fixture");
        assert!(pod_resources_from(&running).is_active());
    }

    #[test]
    fn node_resources_parse_capacity_and_allocatable() {
        let node: Node = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "node-b" },
            "status": {
                "capacity": { "cpu": "4", "memory": "8Gi", "pods": "110" },
                "allocatable": { "cpu": "3800m", "memory": "7Gi", "pods": "100" }
            }
        }))
        .expect("valid node fixture");
        let resources = node_resources_from(&node);
        assert_eq!(resources.name, "node-b");
        assert_eq!(resources.cpu_capacity_millicores, Some(4000.0));
        assert_eq!(resources.cpu_allocatable_millicores, Some(3800.0));
        assert_eq!(
            resources.memory_capacity_bytes,
            Some(8.0 * 1024.0 * 1024.0 * 1024.0)
        );
        assert_eq!(
            resources.memory_allocatable_bytes,
            Some(7.0 * 1024.0 * 1024.0 * 1024.0)
        );
        assert_eq!(resources.pods_capacity, Some(110));
        assert_eq!(resources.pods_allocatable, Some(100));
    }

    #[test]
    fn node_resources_preserve_missing_quantities() {
        let node: Node = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "node-partial" },
            "status": {
                "capacity": { "cpu": "4" },
                "allocatable": { "memory": "7Gi" }
            }
        }))
        .expect("valid node fixture");
        let resources = node_resources_from(&node);
        assert_eq!(resources.cpu_capacity_millicores, Some(4000.0));
        assert_eq!(resources.cpu_allocatable_millicores, None);
        assert_eq!(resources.memory_capacity_bytes, None);
        assert_eq!(
            resources.memory_allocatable_bytes,
            Some(7.0 * 1024.0 * 1024.0 * 1024.0)
        );
        assert_eq!(resources.pods_capacity, None);
        assert_eq!(resources.pods_allocatable, None);
    }

    #[test]
    fn pod_metrics_sum_container_usage() {
        let object: DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "metrics.k8s.io/v1beta1",
            "kind": "PodMetrics",
            "metadata": { "name": "api-1", "namespace": "shop" },
            "containers": [
                { "name": "api", "usage": { "cpu": "150m", "memory": "128Mi" } },
                { "name": "proxy", "usage": { "cpu": "50m", "memory": "64Mi" } }
            ]
        }))
        .expect("valid pod metrics");
        let sample = sample_from(object).expect("sample");
        assert_eq!(sample.namespace.as_deref(), Some("shop"));
        assert_eq!(sample.cpu_millicores, Some(200.0));
        assert_eq!(sample.memory_bytes, Some(192.0 * 1024.0 * 1024.0));
        assert_eq!(sample.dropped_containers, 0);
    }

    #[test]
    fn pod_metrics_keep_partial_and_unavailable_samples() {
        let cpu_only = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "cpu-only", "namespace": "shop" },
            "containers": [{ "name": "api", "usage": { "cpu": "150m" } }]
        }))
        .expect("valid fixture");
        let sample = sample_from(cpu_only).expect("partial sample");
        assert_eq!(sample.cpu_millicores, Some(150.0));
        assert_eq!(sample.memory_bytes, None);
        assert_eq!(sample.dropped_containers, 1);
        assert!(sample.is_partial());
        assert!(sample.is_unavailable());

        let missing_usage = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "missing-usage", "namespace": "shop" },
            "containers": [
                { "name": "api", "usage": { "cpu": "150m", "memory": "128Mi" } },
                { "name": "proxy" }
            ]
        }))
        .expect("valid fixture");
        let sample = sample_from(missing_usage).expect("partial sample");
        assert_eq!(sample.cpu_millicores, Some(150.0));
        assert_eq!(sample.memory_bytes, Some(128.0 * 1024.0 * 1024.0));
        assert_eq!(sample.dropped_containers, 1);

        let empty = serde_json::from_value(serde_json::json!({
            "metadata": { "name": "empty-containers", "namespace": "shop" },
            "containers": []
        }))
        .expect("valid fixture");
        let sample = sample_from(empty).expect("unavailable sample");
        assert_eq!(sample.cpu_millicores, None);
        assert_eq!(sample.memory_bytes, None);
        assert_eq!(sample.dropped_containers, 0);
    }

    #[test]
    fn node_metrics_collection_counts_incomplete_samples() {
        let objects = vec![
            serde_json::from_value(serde_json::json!({
                "apiVersion": "metrics.k8s.io/v1beta1",
                "kind": "NodeMetrics",
                "metadata": { "name": "node-a" },
                "usage": { "cpu": "500m", "memory": "2Gi" }
            }))
            .expect("valid node metrics"),
            serde_json::from_value(serde_json::json!({
                "apiVersion": "metrics.k8s.io/v1beta1",
                "kind": "NodeMetrics",
                "metadata": { "name": "node-b" },
                "usage": { "cpu": "500m" }
            }))
            .expect("valid incomplete node metrics"),
        ];
        let collection = collect_samples(objects, node_sample_from);
        assert_eq!(collection.samples.len(), 1);
        assert_eq!(collection.skipped, 1);
        assert_eq!(collection.samples[0].name, "node-a");
    }

    #[test]
    fn pagination_rejects_repeated_continue_tokens() {
        let mut seen = HashSet::new();
        assert_eq!(next_continue_token(None, &mut seen), Ok(None));
        assert_eq!(
            next_continue_token(Some(String::new()), &mut seen),
            Ok(None)
        );
        assert_eq!(
            next_continue_token(Some("page-2".to_owned()), &mut seen),
            Ok(Some("page-2".to_owned()))
        );
        assert!(next_continue_token(Some("page-2".to_owned()), &mut seen).is_err());
    }

    #[test]
    fn partial_snapshot_reports_usage_availability() {
        let snapshot = MetricsSnapshot {
            pod_usage: vec![MetricSample {
                name: "api-1".to_owned(),
                namespace: Some("shop".to_owned()),
                cpu_millicores: Some(100.0),
                memory_bytes: Some(1024.0),
                dropped_containers: 0,
            }],
            ..MetricsSnapshot::default()
        };
        assert!(snapshot.has_usage());
        assert!(snapshot.pod_metrics_available());
        assert!(!MetricsSnapshot::default().has_usage());
        let partial = MetricsSnapshot {
            pod_usage_error: Some("forbidden".to_owned()),
            ..MetricsSnapshot::default()
        };
        assert!(!partial.pod_metrics_available());
        assert!(partial.node_metrics_available());
        assert_eq!(partial.metrics_error().as_deref(), Some("forbidden"));

        let skipped = MetricsSnapshot {
            pod_usage_skipped: 3,
            node_usage_skipped: 1,
            ..MetricsSnapshot::default()
        };
        assert!(skipped.pod_metrics_available());
        assert!(skipped.node_metrics_available());
        assert_eq!(skipped.metrics_error(), None);
        assert_eq!(skipped.pod_usage_skipped, 3);
        assert_eq!(skipped.node_usage_skipped, 1);

        let timed_out = MetricsSnapshot {
            pod_usage_timeout_secs: Some(10),
            node_resources_timeout_secs: Some(10),
            ..MetricsSnapshot::default()
        };
        assert!(!timed_out.pod_metrics_available());
        assert!(!timed_out.node_resources_available());
        assert_eq!(timed_out.metrics_error(), None);
        assert_eq!(
            section::<u8>(Err(SectionFailure::TimedOut(10))),
            (Vec::new(), None, Some(10))
        );
        assert_eq!(
            section::<u8>(Err(SectionFailure::Core(CoreError::Unreachable(
                "down".to_owned()
            )))),
            (
                Vec::new(),
                Some("Kubernetes API unreachable: down".to_owned()),
                None
            )
        );
    }
}
