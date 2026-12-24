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
    pub cpu_millicores: f64,
    pub memory_bytes: f64,
}

/// Fetches current pod usage from the default kubeconfig.
pub async fn fetch_pod_metrics(context: &str) -> Result<Vec<MetricSample>, CoreError> {
    let client = crate::session::connect(context).await?;
    pod_metrics_with(client).await
}

/// Fetches current pod usage from an explicit kubeconfig path.
pub async fn fetch_pod_metrics_from(
    path: &Path,
    context: &str,
) -> Result<Vec<MetricSample>, CoreError> {
    let client = crate::session::connect_from(path, context).await?;
    pod_metrics_with(client).await
}

async fn pod_metrics_with(client: kube::Client) -> Result<Vec<MetricSample>, CoreError> {
    let resource = ApiResource {
        group: "metrics.k8s.io".to_owned(),
        version: "v1beta1".to_owned(),
        api_version: "metrics.k8s.io/v1beta1".to_owned(),
        kind: "PodMetrics".to_owned(),
        plural: "pods".to_owned(),
    };
    let api: Api<DynamicObject> = Api::dynamic(client, &resource, &Scope::Namespaced);
    let list = api
        .list(&ListParams::default())
        .await
        .map_err(|error| CoreError::Api(error.to_string()))?;
    let mut samples: Vec<MetricSample> = list.items.into_iter().filter_map(sample_from).collect();
    samples.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    Ok(samples)
}

fn sample_from(object: DynamicObject) -> Option<MetricSample> {
    let name = object.metadata.name?;
    let usage = object.data.get("usage")?;
    let cpu = usage
        .get("cpu")
        .and_then(|value| value.as_str())
        .and_then(parse_cpu_millicores)?;
    let memory = usage
        .get("memory")
        .and_then(|value| value.as_str())
        .and_then(parse_memory_bytes)?;
    Some(MetricSample {
        name,
        namespace: object.metadata.namespace,
        cpu_millicores: cpu,
        memory_bytes: memory,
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
}
