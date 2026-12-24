//! Live Kubernetes watch streams that push refreshed resource snapshots.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::StreamExt;
use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, ApiResource, DynamicObject, ListParams, WatchEvent, WatchParams};
use kube::discovery::Scope;

use crate::error::CoreError;
use crate::pods::PodRow;
use crate::resources::{ResourceList, ResourceRow, resource_def, row_from_object};

/// Watches pods across all namespaces and calls `on_update` with a fresh snapshot.
pub async fn watch_pods(
    kubeconfig: Option<PathBuf>,
    context: String,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut on_update: impl FnMut(Vec<PodRow>) + Send,
) {
    let client = match connect(&kubeconfig, &context).await {
        Ok(client) => client,
        Err(_) => return,
    };
    let api: Api<Pod> = Api::all(client);
    loop {
        if *stop.borrow() {
            return;
        }
        let list = match api.list(&ListParams::default()).await {
            Ok(list) => list,
            Err(_) => {
                if wait_or_stop(&mut stop, Duration::from_secs(2)).await {
                    return;
                }
                continue;
            }
        };
        let resource_version = list.metadata.resource_version.clone().unwrap_or_default();
        let mut rows: BTreeMap<(String, String), PodRow> = BTreeMap::new();
        for pod in list.items {
            let row = PodRow::from_pod(pod);
            rows.insert((row.namespace.clone(), row.name.clone()), row);
        }
        on_update(rows.values().cloned().collect());
        let mut stream = match api.watch(&WatchParams::default(), &resource_version).await {
            Ok(stream) => stream.boxed(),
            Err(_) => {
                if wait_or_stop(&mut stop, Duration::from_secs(1)).await {
                    return;
                }
                continue;
            }
        };
        loop {
            tokio::select! {
                _ = stop.changed() => {
                    if *stop.borrow() {
                        return;
                    }
                }
                event = stream.next() => {
                    match event {
                        Some(Ok(WatchEvent::Added(pod))) | Some(Ok(WatchEvent::Modified(pod))) => {
                            let row = PodRow::from_pod(pod);
                            rows.insert((row.namespace.clone(), row.name.clone()), row);
                            on_update(rows.values().cloned().collect());
                        }
                        Some(Ok(WatchEvent::Deleted(pod))) => {
                            let row = PodRow::from_pod(pod);
                            rows.remove(&(row.namespace.clone(), row.name.clone()));
                            on_update(rows.values().cloned().collect());
                        }
                        Some(Ok(WatchEvent::Bookmark(_))) => {}
                        Some(Ok(WatchEvent::Error(_))) | Some(Err(_)) | None => break,
                    }
                }
            }
        }
        if wait_or_stop(&mut stop, Duration::from_secs(1)).await {
            return;
        }
    }
}

/// Watches a built-in resource kind and calls `on_update` with a fresh list.
pub async fn watch_resource(
    title_key: &'static str,
    kubeconfig: Option<PathBuf>,
    context: String,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut on_update: impl FnMut(ResourceList) + Send,
) {
    let Some(def) = resource_def(title_key) else {
        return;
    };
    let client = match connect(&kubeconfig, &context).await {
        Ok(client) => client,
        Err(_) => return,
    };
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
    loop {
        if *stop.borrow() {
            return;
        }
        let list = match api.list(&ListParams::default()).await {
            Ok(list) => list,
            Err(_) => {
                if wait_or_stop(&mut stop, Duration::from_secs(2)).await {
                    return;
                }
                continue;
            }
        };
        let resource_version = list.metadata.resource_version.clone().unwrap_or_default();
        let mut rows: BTreeMap<(Option<String>, String), ResourceRow> = BTreeMap::new();
        for object in list.items {
            let row = row_from_object(&def, object);
            rows.insert((row.namespace.clone(), row.name.clone()), row);
        }
        let snapshot = |rows: &BTreeMap<(Option<String>, String), ResourceRow>| ResourceList {
            columns: def.columns.to_vec(),
            namespaced: def.namespaced,
            has_age: true,
            rows: rows.values().cloned().collect(),
        };
        on_update(snapshot(&rows));
        let mut stream = match api.watch(&WatchParams::default(), &resource_version).await {
            Ok(stream) => stream.boxed(),
            Err(_) => {
                if wait_or_stop(&mut stop, Duration::from_secs(1)).await {
                    return;
                }
                continue;
            }
        };
        loop {
            tokio::select! {
                _ = stop.changed() => {
                    if *stop.borrow() {
                        return;
                    }
                }
                event = stream.next() => {
                    match event {
                        Some(Ok(WatchEvent::Added(object))) | Some(Ok(WatchEvent::Modified(object))) => {
                            let row = row_from_object(&def, object);
                            rows.insert((row.namespace.clone(), row.name.clone()), row);
                            on_update(snapshot(&rows));
                        }
                        Some(Ok(WatchEvent::Deleted(object))) => {
                            let row = row_from_object(&def, object);
                            rows.remove(&(row.namespace.clone(), row.name.clone()));
                            on_update(snapshot(&rows));
                        }
                        Some(Ok(WatchEvent::Bookmark(_))) => {}
                        Some(Ok(WatchEvent::Error(_))) | Some(Err(_)) | None => break,
                    }
                }
            }
        }
        if wait_or_stop(&mut stop, Duration::from_secs(1)).await {
            return;
        }
    }
}

async fn connect(kubeconfig: &Option<PathBuf>, context: &str) -> Result<Client, CoreError> {
    match kubeconfig {
        Some(path) => crate::session::connect_from(path, context).await,
        None => crate::session::connect(context).await,
    }
}

async fn wait_or_stop(stop: &mut tokio::sync::watch::Receiver<bool>, duration: Duration) -> bool {
    if *stop.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => *stop.borrow(),
        result = stop.changed() => result.is_err() || *stop.borrow(),
    }
}
