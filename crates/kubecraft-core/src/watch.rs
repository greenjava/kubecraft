//! Live Kubernetes watch streams that push refreshed resource snapshots.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::path::PathBuf;
use std::time::Duration;

use futures_util::StreamExt;
use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, ListParams, WatchEvent, WatchParams};
use serde::de::DeserializeOwned;
use tokio::time::Instant;

use crate::error::CoreError;
use crate::pods::PodRow;
use crate::resources::{ResourceList, resource_def, row_from_object};
use crate::scope::{ListScope, namespaced_api};

/// Failures in a row before a watch reports an error that may pass by itself.
const REPORT_AFTER: u32 = 3;
const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// Shortest time between two snapshots. Each one copies every row, so a burst of events, such
/// as the deletion of many objects, must not send one per event.
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(200);

/// What a watch tells its owner.
#[derive(Clone, Debug, PartialEq)]
pub enum WatchUpdate<T> {
    /// Everything in the watched scope.
    Snapshot(T),
    /// Live updates stopped and are being retried. A refused request is reported at once,
    /// any other error once it persists.
    Failed(CoreError),
    /// Live updates work again after a [`WatchUpdate::Failed`].
    Recovered,
}

/// Watches pods in `scope` and calls `on_update` with fresh snapshots and failures.
pub async fn watch_pods(
    kubeconfig: Option<PathBuf>,
    context: String,
    scope: ListScope,
    stop: tokio::sync::watch::Receiver<bool>,
    on_update: impl FnMut(WatchUpdate<Vec<PodRow>>) + Send,
) {
    watch_objects(
        || async {
            let client = connect(&kubeconfig, &context).await?;
            Ok(match scope.namespace() {
                Some(namespace) => Api::<Pod>::namespaced(client, namespace),
                None => Api::all(client),
            })
        },
        PodRow::from_pod,
        |row| (row.namespace.clone(), row.name.clone()),
        |rows| rows,
        None,
        stop,
        on_update,
    )
    .await;
}

/// Watches a built-in resource kind in `scope` and calls `on_update` with fresh lists and
/// failures. A cluster-scoped kind ignores `scope`.
pub async fn watch_resource(
    title_key: &'static str,
    kubeconfig: Option<PathBuf>,
    context: String,
    scope: ListScope,
    stop: tokio::sync::watch::Receiver<bool>,
    on_update: impl FnMut(WatchUpdate<ResourceList>) + Send,
) {
    let Some(def) = resource_def(title_key) else {
        return;
    };
    let resource = def.api_resource();
    watch_objects(
        || async {
            let client = connect(&kubeconfig, &context).await?;
            Ok(namespaced_api(client, &resource, def.namespaced, &scope))
        },
        |object| row_from_object(&def, object),
        |row| (row.namespace.clone(), row.name.clone()),
        |rows| ResourceList {
            columns: def.column_labels(),
            namespaced: def.namespaced,
            has_age: true,
            rows,
        },
        None,
        stop,
        on_update,
    )
    .await;
}

/// Lists and watches the objects of one API handle until `stop` is set or its sender is
/// dropped. This is the engine of the other watches and works for any kind.
///
/// `connect` builds the handle and is retried like any other failure. `to_row` converts an
/// object, `key` identifies its row in the sorted snapshot and `snapshot` wraps all rows.
/// `page` is the most objects to request at once; `None` asks for all of them.
pub async fn watch_objects<K, R, Key, T, F>(
    connect: impl Fn() -> F,
    to_row: impl Fn(K) -> R,
    key: impl Fn(&R) -> Key,
    snapshot: impl Fn(Vec<R>) -> T,
    page: Option<u32>,
    mut stop: tokio::sync::watch::Receiver<bool>,
    mut on_update: impl FnMut(WatchUpdate<T>),
) where
    K: Clone + DeserializeOwned + Debug,
    R: Clone,
    Key: Ord,
    F: Future<Output = Result<Api<K>, CoreError>>,
{
    let run = async {
        let mut source = Source { api: None, page };
        let mut health = Health::default();
        loop {
            let result = watch_once(
                &connect,
                &mut source,
                &to_row,
                &key,
                &snapshot,
                &mut health,
                &mut on_update,
            )
            .await;
            let delay = match result {
                // The server closes a watch now and then; listing again catches up.
                Ok(()) => Duration::from_secs(1),
                Err(error) => {
                    let (report, delay) = health.failed(&error);
                    if report {
                        on_update(WatchUpdate::Failed(error));
                    }
                    delay
                }
            };
            tokio::time::sleep(delay).await;
        }
    };
    tokio::select! {
        // Checked first, so nothing is sent once the owner asked to stop.
        biased;
        _ = stop.wait_for(|stopped| *stopped) => {}
        () = run => {}
    }
}

/// Where the objects of a watch come from.
struct Source<K> {
    /// Kept between attempts once it is connected.
    api: Option<Api<K>>,
    page: Option<u32>,
}

/// Lists all objects, `page` at a time if given, converted one by one, with the resource version to
/// watch from.
pub(crate) async fn list_pages<K, R>(
    api: &Api<K>,
    page: Option<u32>,
    mut each: impl FnMut(K) -> R,
) -> Result<(Vec<R>, String), CoreError>
where
    K: Clone + DeserializeOwned + Debug,
{
    let mut rows = Vec::new();
    let mut params = ListParams {
        limit: page,
        ..ListParams::default()
    };
    loop {
        let list = match api.list(&params).await {
            Ok(list) => list,
            // The list changed too much since its first page: read it again, in one piece.
            Err(kube::Error::Api(status)) if status.code == 410 && params.limit.is_some() => {
                rows.clear();
                params = ListParams::default();
                continue;
            }
            Err(error) => return Err(CoreError::from_kube(error)),
        };
        rows.extend(list.items.into_iter().map(&mut each));
        match list.metadata.continue_ {
            Some(token) if !token.is_empty() => params = params.continue_token(&token),
            _ => return Ok((rows, list.metadata.resource_version.unwrap_or_default())),
        }
    }
}

/// One list and the watch that follows it. Returns when the stream ends.
async fn watch_once<K, R, Key, T, F>(
    connect: &impl Fn() -> F,
    source: &mut Source<K>,
    to_row: &impl Fn(K) -> R,
    key: &impl Fn(&R) -> Key,
    snapshot: &impl Fn(Vec<R>) -> T,
    health: &mut Health,
    on_update: &mut impl FnMut(WatchUpdate<T>),
) -> Result<(), CoreError>
where
    K: Clone + DeserializeOwned + Debug,
    R: Clone,
    Key: Ord,
    F: Future<Output = Result<Api<K>, CoreError>>,
{
    let page = source.page;
    let api = match &mut source.api {
        Some(api) => api,
        none => none.insert(connect().await?),
    };
    let (listed, resource_version) = list_pages(api, page, to_row).await?;
    let mut rows: BTreeMap<Key, R> = listed.into_iter().map(|row| (key(&row), row)).collect();
    let all =
        |rows: &BTreeMap<Key, R>| WatchUpdate::Snapshot(snapshot(rows.values().cloned().collect()));
    on_update(all(&rows));
    let mut stream = api
        .watch(&WatchParams::default(), &resource_version)
        .await
        .map_err(CoreError::from_kube)?
        .boxed();
    if health.recovered() {
        on_update(WatchUpdate::Recovered);
    }
    let mut sent = Instant::now();
    let mut changed = false;
    let result = loop {
        let due = sent + SNAPSHOT_INTERVAL;
        if changed && Instant::now() >= due {
            on_update(all(&rows));
            sent = Instant::now();
            changed = false;
        }
        let event = if changed {
            match tokio::time::timeout_at(due, stream.next()).await {
                Ok(event) => event,
                Err(_) => continue,
            }
        } else {
            stream.next().await
        };
        match event {
            None => break Ok(()),
            Some(Err(error)) => break Err(CoreError::from_kube(error)),
            Some(Ok(WatchEvent::Added(object) | WatchEvent::Modified(object))) => {
                let row = to_row(object);
                rows.insert(key(&row), row);
                changed = true;
            }
            Some(Ok(WatchEvent::Deleted(object))) => {
                changed |= rows.remove(&key(&to_row(object))).is_some();
            }
            Some(Ok(WatchEvent::Bookmark(_))) => {}
            // Usually an expired resource version: list again.
            Some(Ok(WatchEvent::Error(_))) => break Ok(()),
        }
    };
    if changed {
        on_update(all(&rows));
    }
    result
}

/// Consecutive failures of a watch, and whether its owner knows about them.
#[derive(Default)]
struct Health {
    failures: u32,
    reported: bool,
}

impl Health {
    /// Counts a failure. Returns whether to report it and how long to wait before retrying.
    fn failed(&mut self, error: &CoreError) -> (bool, Duration) {
        self.failures = self.failures.saturating_add(1);
        let report = error.is_forbidden() || self.failures >= REPORT_AFTER;
        self.reported |= report;
        let delay = if error.is_forbidden() {
            // Rights rarely change; do not hammer a server that refuses.
            RETRY_MAX
        } else {
            RETRY_MIN
                .saturating_mul(1 << (self.failures - 1).min(4))
                .min(RETRY_MAX)
        };
        (report, delay)
    }

    /// Forgets the failures. Returns whether the owner has to be told.
    fn recovered(&mut self) -> bool {
        self.failures = 0;
        std::mem::take(&mut self.reported)
    }
}

pub(crate) async fn connect(
    kubeconfig: &Option<PathBuf>,
    context: &str,
) -> Result<Client, CoreError> {
    match kubeconfig {
        Some(path) => crate::session::connect_from(path, context).await,
        None => crate::session::connect(context).await,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{mpsc, watch};

    const LIST: &str = r#"{"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"5"},
        "items":[{"metadata":{"name":"api-1","namespace":"shop"}}]}"#;
    const DENIED: &str = r#"{"apiVersion":"v1","kind":"Status","status":"Failure",
        "message":"pods is forbidden","reason":"Forbidden","code":403}"#;

    /// An API server that answers each request with the status and body `answer` picks for its
    /// path. Returns a kubeconfig for it and the requested paths.
    pub(crate) async fn api_server(
        answer: impl Fn(&str) -> (u16, String) + Send + 'static,
    ) -> (tempfile::TempDir, PathBuf, mpsc::UnboundedReceiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let (paths, requested) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await {
                        Ok(count) if count > 0 => request.extend_from_slice(&buffer[..count]),
                        _ => break,
                    }
                }
                let request = String::from_utf8_lossy(&request);
                let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
                let (status, body) = answer(&path);
                let _ = paths.send(path);
                let response = format!(
                    "HTTP/1.1 {status} Answer\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config");
        let config = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Config",
            "current-context": "test",
            "contexts": [{ "name": "test", "context": { "cluster": "test", "user": "test" } }],
            "clusters": [{ "name": "test", "cluster": { "server": format!("http://{address}") } }],
            "users": [{ "name": "test", "user": {} }]
        });
        std::fs::write(&path, config.to_string()).expect("write kubeconfig");
        (dir, path, requested)
    }

    /// Starts a pod watch and returns its updates.
    fn start(
        kubeconfig: PathBuf,
        scope: ListScope,
    ) -> (
        watch::Sender<bool>,
        mpsc::UnboundedReceiver<WatchUpdate<Vec<PodRow>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let (stop, stopped) = watch::channel(false);
        let (updates, received) = mpsc::unbounded_channel();
        let task = tokio::spawn(watch_pods(
            Some(kubeconfig),
            "test".to_owned(),
            scope,
            stopped,
            move |update| {
                let _ = updates.send(update);
            },
        ));
        (stop, received, task)
    }

    async fn next<T>(receiver: &mut mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(20), receiver.recv())
            .await
            .expect("in time")
            .expect("open channel")
    }

    #[tokio::test]
    async fn a_scoped_watch_only_asks_for_its_namespace_and_stops() {
        let (_dir, kubeconfig, mut requested) = api_server(|path| {
            if path.contains("watch=true") {
                let event = r#"{"type":"ADDED","object":{"apiVersion":"v1","kind":"Pod","metadata":{"name":"api-2","namespace":"shop"}}}"#;
                (200, format!("{event}\n"))
            } else {
                (200, LIST.to_owned())
            }
        })
        .await;
        let (stop, mut updates, task) = start(kubeconfig, ListScope::Namespace("shop".to_owned()));
        for expected in [1, 2] {
            let WatchUpdate::Snapshot(rows) = next(&mut updates).await else {
                panic!("expected a snapshot");
            };
            assert_eq!(rows.len(), expected);
        }
        for _ in 0..2 {
            let path = next(&mut requested).await;
            assert!(path.starts_with("/api/v1/namespaces/shop/pods?"), "{path}");
        }
        stop.send(true).expect("running");
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("stops promptly")
            .expect("no panic");
    }

    #[tokio::test]
    async fn a_burst_of_events_is_sent_as_one_snapshot() {
        let (_dir, kubeconfig, _requested) = api_server(|path| {
            if path.contains("watch=true") {
                let event = |index: usize| {
                    let object = format!(
                        r#"{{"apiVersion":"v1","kind":"Pod","metadata":{{"name":"web-{index}","namespace":"shop"}}}}"#
                    );
                    format!("{{\"type\":\"ADDED\",\"object\":{object}}}\n")
                };
                (200, (0..500).map(event).collect())
            } else {
                (200, LIST.to_owned())
            }
        })
        .await;
        let (stop, mut updates, _task) = start(kubeconfig, ListScope::Cluster);
        let mut snapshots = 0;
        loop {
            let WatchUpdate::Snapshot(rows) = next(&mut updates).await else {
                panic!("expected a snapshot");
            };
            snapshots += 1;
            // The last state always arrives.
            if rows.len() == 501 {
                break;
            }
        }
        assert!(snapshots < 20, "{snapshots} snapshots for 500 events");
        stop.send(true).expect("running");
    }

    #[tokio::test]
    async fn refused_lists_and_watches_are_reported_at_once() {
        let (_dir, kubeconfig, _requested) = api_server(|_| (403, DENIED.to_owned())).await;
        let (stop, mut updates, task) = start(kubeconfig, ListScope::Cluster);
        assert!(matches!(
            next(&mut updates).await,
            WatchUpdate::Failed(CoreError::Forbidden(_))
        ));
        // Dropping the sender stops the watch too, even while it waits to retry.
        drop(stop);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("stops promptly")
            .expect("no panic");

        let (_dir, kubeconfig, _requested) = api_server(|path| {
            if path.contains("watch=true") {
                (403, DENIED.to_owned())
            } else {
                (200, LIST.to_owned())
            }
        })
        .await;
        let (_stop, mut updates, _task) = start(kubeconfig, ListScope::Cluster);
        assert!(matches!(next(&mut updates).await, WatchUpdate::Snapshot(_)));
        assert!(matches!(
            next(&mut updates).await,
            WatchUpdate::Failed(CoreError::Forbidden(_))
        ));
    }

    #[test]
    fn passing_errors_are_reported_once_they_persist() {
        let down = CoreError::Unreachable("down".to_owned());
        let mut health = Health::default();
        assert_eq!(health.failed(&down), (false, Duration::from_secs(2)));
        assert_eq!(health.failed(&down), (false, Duration::from_secs(4)));
        assert!(!health.reported);
        assert_eq!(health.failed(&down), (true, Duration::from_secs(8)));
        for _ in 0..40 {
            assert!(health.failed(&down).1 <= RETRY_MAX);
        }
        assert!(health.recovered());
        assert!(!health.recovered());

        assert!(!health.failed(&down).0);
        assert!(!health.recovered(), "nothing was reported");
        let refused = CoreError::Forbidden("no".to_owned());
        assert_eq!(health.failed(&refused), (true, RETRY_MAX));
    }

    /// Lists with a fallback against the same server as the watch tests.
    #[tokio::test]
    async fn a_refused_cluster_list_falls_back_to_the_context_namespace() {
        let (_dir, kubeconfig, mut requested) = api_server(|path| {
            if path.contains("/namespaces/shop/") {
                (200, LIST.to_owned())
            } else {
                (403, DENIED.to_owned())
            }
        })
        .await;
        let request = crate::scope::ScopeRequest::new(None, Some("shop"));
        let pods = crate::fetch_pods(Some(&kubeconfig), "test", &request)
            .await
            .expect("fallback");
        assert!(pods.fell_back);
        assert_eq!(pods.scope, ListScope::Namespace("shop".to_owned()));
        assert_eq!(pods.value.len(), 1);
        assert!(next(&mut requested).await.starts_with("/api/v1/pods"));
        assert!(
            next(&mut requested)
                .await
                .starts_with("/api/v1/namespaces/shop/pods")
        );

        // Nodes have no namespace to fall back to.
        let nodes =
            crate::fetch_scoped_resources(Some(&kubeconfig), "test", "nav-nodes", &request).await;
        assert!(nodes.expect_err("refused").error.is_forbidden());
        assert!(next(&mut requested).await.starts_with("/api/v1/nodes"));
        assert!(requested.try_recv().is_err());
    }
}
