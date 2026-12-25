//! Metrics-server pod usage samples and Kubernetes quantity parsing.

use std::path::Path;

use kube::api::{Api, ApiResource, DynamicObject, ListParams};
use kube::discovery::Scope;

use crate::error::CoreError;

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
    let list = api
        .list(&list_params)
        .await
        .map_err(|error| CoreError::Api(error.to_string()))?;
    let mut samples: Vec<MetricSample> = list.items.into_iter().filter_map(sample_from).collect();
    samples.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    Ok(PodMetricsPage {
        samples,
        continue_token: list.metadata.continue_.filter(|token| !token.is_empty()),
    })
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

/// Parses a Kubernetes CPU quantity (`250m`, `1000000n`, `2`, ...) into millicores.
pub fn parse_cpu_millicores(text: &str) -> Option<f64> {
    let text = text.trim();
    let (number, multiplier) = if let Some(value) = text.strip_suffix('n') {
        (value, 1.0 / 1_000_000.0)
    } else if let Some(value) = text.strip_suffix('u') {
        (value, 1.0 / 1_000.0)
    } else if let Some(value) = text.strip_suffix('m') {
        (value, 1.0)
    } else {
        (text, 1_000.0)
    };
    number.parse::<f64>().ok().map(|value| value * multiplier)
}

/// Parses a Kubernetes memory quantity (`128Mi`, `1Gi`, `1000000`, ...) into bytes.
pub fn parse_memory_bytes(text: &str) -> Option<f64> {
    let text = text.trim();
    let suffixes: [(&str, f64); 10] = [
        ("Ki", 1024.0),
        ("Mi", 1024.0 * 1024.0),
        ("Gi", 1024.0 * 1024.0 * 1024.0),
        ("Ti", 1024.0 * 1024.0 * 1024.0 * 1024.0),
        ("Pi", 1024.0_f64.powi(5)),
        ("k", 1_000.0),
        ("K", 1_000.0),
        ("M", 1_000_000.0),
        ("G", 1_000_000_000.0),
        ("T", 1_000_000_000_000.0),
    ];
    for (suffix, multiplier) in suffixes {
        if let Some(value) = text.strip_suffix(suffix) {
            return value.parse::<f64>().ok().map(|value| value * multiplier);
        }
    }
    text.parse::<f64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_quantities_convert_to_millicores() {
        assert_eq!(parse_cpu_millicores("250m"), Some(250.0));
        assert_eq!(parse_cpu_millicores("2"), Some(2000.0));
        assert_eq!(parse_cpu_millicores("1000000n"), Some(1.0));
        assert_eq!(parse_cpu_millicores("bad"), None);
    }

    #[test]
    fn memory_quantities_convert_to_bytes() {
        assert_eq!(parse_memory_bytes("1Ki"), Some(1024.0));
        assert_eq!(parse_memory_bytes("128Mi"), Some(128.0 * 1024.0 * 1024.0));
        assert_eq!(parse_memory_bytes("2G"), Some(2_000_000_000.0));
        assert_eq!(parse_memory_bytes("512"), Some(512.0));
        assert_eq!(parse_memory_bytes("nope"), None);
    }

    #[test]
    fn standard_pod_metrics_sum_container_usage() {
        let object: DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "metrics.k8s.io/v1beta1",
            "kind": "PodMetrics",
            "metadata": { "name": "web", "namespace": "app" },
            "timestamp": "2026-12-25T00:00:00Z",
            "window": "30s",
            "containers": [
                {
                    "name": "app",
                    "usage": { "cpu": "250m", "memory": "64Mi" }
                },
                {
                    "name": "sidecar",
                    "usage": { "cpu": "1", "memory": "128Mi" }
                },
                {
                    "name": "broken",
                    "usage": { "cpu": "bad", "memory": "64Mi" }
                }
            ]
        }))
        .expect("fixture parses");
        let sample = sample_from(object).expect("sample");
        assert_eq!(sample.name, "web");
        assert_eq!(sample.namespace.as_deref(), Some("app"));
        assert_eq!(sample.cpu_millicores, Some(1250.0));
        assert_eq!(sample.memory_bytes, Some(256.0 * 1024.0 * 1024.0));
        assert_eq!(sample.dropped_containers, 1);
    }

    #[test]
    fn pod_metrics_with_all_containers_unparseable_is_flagged_partial() {
        let object: DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "metrics.k8s.io/v1beta1",
            "kind": "PodMetrics",
            "metadata": { "name": "broken", "namespace": "app" },
            "containers": [
                { "name": "a", "usage": { "cpu": "bad", "memory": "also-bad" } },
                { "name": "b" }
            ]
        }))
        .expect("fixture parses");
        let sample = sample_from(object).expect("partial sample");
        assert_eq!(sample.cpu_millicores, None);
        assert_eq!(sample.memory_bytes, None);
        assert_eq!(sample.dropped_containers, 2);
    }

    #[test]
    fn pod_metrics_accumulates_each_dimension_independently() {
        let object: DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "metrics.k8s.io/v1beta1",
            "kind": "PodMetrics",
            "metadata": { "name": "partial", "namespace": "app" },
            "containers": [
                { "name": "a", "usage": { "cpu": "250m", "memory": "bad" } },
                { "name": "b", "usage": { "cpu": "bad", "memory": "64Mi" } }
            ]
        }))
        .expect("fixture parses");
        let sample = sample_from(object).expect("partial sample");
        assert_eq!(sample.cpu_millicores, Some(250.0));
        assert_eq!(sample.memory_bytes, Some(64.0 * 1024.0 * 1024.0));
        assert_eq!(sample.dropped_containers, 2);
        assert!(sample.is_partial());
    }

    #[test]
    fn pod_metrics_without_usage_is_kept_as_unavailable() {
        let object: DynamicObject = serde_json::from_value(serde_json::json!({
            "apiVersion": "metrics.k8s.io/v1beta1",
            "kind": "PodMetrics",
            "metadata": { "name": "empty", "namespace": "app" }
        }))
        .expect("fixture parses");
        let sample = sample_from(object).expect("unavailable sample");
        assert_eq!(sample.cpu_millicores, None);
        assert_eq!(sample.memory_bytes, None);
        assert_eq!(sample.dropped_containers, 0);
        assert!(sample.is_unavailable());
        assert!(!sample.is_partial());
    }
}
