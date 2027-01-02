//! Headless Kubernetes back end for Kubecraft.
//!
//! This crate has no user-interface dependency so kubeconfig handling, sessions and
//! resource queries can be tested, scripted and reused without a window.

pub mod actions;
pub mod bulk;
pub mod config;
pub mod containers;
pub mod create;
pub mod custom;
pub mod details;
pub mod diff;
pub mod drain;
pub mod edit;
pub mod error;
pub mod exec;
pub mod favorites;
pub mod helm;
pub mod logs;
pub mod manifest;
pub mod mcp;
pub mod mcp_runtime;
pub mod metrics;
pub mod namespaces;
pub mod object_actions;
pub mod pods;
pub mod portforward;
pub mod preferences;
pub mod printer;
pub mod prometheus;
pub mod resources;
pub mod scope;
pub mod search;
pub mod session;
pub mod sort;
pub mod store;
pub mod terminal;
pub mod update;
pub mod watch;

pub use config::{
    ContextInfo, Inventory, inventory_from_yaml, load_inventory, load_inventory_from,
};
pub use custom::{CustomKind, ResourceKind};
pub use details::{
    ContainerState, DetailEvent, DetailField, DetailLabel, DetailSection, DetailSnapshot,
    DetailTable, DetailValue, RelatedSection, ResourceLink, describe, fetch_details,
};
pub use error::CoreError;
pub use exec::exec_once;
pub use kube::Client;
pub use metrics::{
    MetricSample, MetricsSnapshot, NodeMetricSample, NodeResources, PodResources,
    fetch_metrics_snapshot, fetch_metrics_snapshot_from, fetch_pod_metrics, fetch_pod_metrics_from,
};
pub use pods::{PodPort, PodRow, list_pods};
pub use resources::{
    RawListQuery, RawResourcePage, ResourceCell, ResourceDef, ResourceList, ResourceRow, Tone,
    all_resource_definitions, fetch_host_resources, fetch_resources, fetch_resources_from,
    fetch_scoped_resources, get_raw_resource, list_raw_resources, list_resources, resource_def,
    resource_def_by_plural, resource_supported, row_from_object, yaml_for_raw,
};
pub use scope::{ListScope, ScopeRequest, Scoped, ScopedError};
pub use session::fetch_pods;
pub use store::KubeconfigStore;
