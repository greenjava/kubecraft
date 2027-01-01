//! One action on many objects of a kind, with a result for each.

use std::path::Path;
use std::time::Duration;

use futures_util::StreamExt;
use kube::Client;
use kube::api::{Api, DeleteParams, DynamicObject, Patch, PatchParams, Preconditions};
use tokio::sync::watch::Receiver;

use crate::actions::{scale_merge_patch, supports_scale};
use crate::custom::{ResourceKind, client};
use crate::error::CoreError;
use crate::resources::resource_def;
use crate::scope::{ListScope, namespaced_api};

/// Requests sent at the same time.
const CONCURRENCY: usize = 8;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// An action that can run on several objects.
///
/// To add one, such as a restart: a variant, its kinds in [`offered`](Self::offered), its
/// request in [`apply`], and its wording in `crates/kubecraft/src/bulk.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BulkAction {
    Delete,
    /// Sets the number of replicas.
    Scale(i32),
}

impl BulkAction {
    /// The actions for the objects of `kind`, with their default options.
    pub fn offered(kind: &ResourceKind) -> Vec<Self> {
        match kind {
            // Helm pages have no objects of their own.
            ResourceKind::BuiltIn(key) if resource_def(key).is_none() => Vec::new(),
            ResourceKind::BuiltIn(key) if supports_scale(key) => {
                vec![Self::Scale(1), Self::Delete]
            }
            _ => vec![Self::Delete],
        }
    }
}

/// One object of the cluster. Its `uid` tells it from a later one of the same name.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId {
    pub namespace: Option<String>,
    pub name: String,
    pub uid: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BulkOutcome {
    Done,
    /// There was nothing left to delete.
    AlreadyGone,
    /// Another object took the name since the list was read; it was left alone.
    Replaced,
    /// The run was stopped before this object.
    Skipped,
    Failed(CoreError),
}

/// Runs `action` on `objects`, a few at a time, and reports each by its position.
///
/// Once `stop` is set, or its sender dropped, no other request starts. Those already sent are
/// waited for, because they may have changed the cluster.
pub async fn run(
    kubeconfig: Option<&Path>,
    context: &str,
    kind: &ResourceKind,
    action: BulkAction,
    objects: &[ObjectId],
    stop: Receiver<bool>,
    mut on_result: impl FnMut(usize, BulkOutcome),
) {
    let client = match client(kubeconfig, context).await {
        Ok(client) => client,
        Err(error) => {
            for index in 0..objects.len() {
                on_result(index, BulkOutcome::Failed(error.clone()));
            }
            return;
        }
    };
    let client = &client;
    each(objects.len(), stop, on_result, |index| {
        apply(client.clone(), kind, action, &objects[index])
    })
    .await;
}

async fn each<F>(
    objects: usize,
    stop: Receiver<bool>,
    mut on_result: impl FnMut(usize, BulkOutcome),
    request: impl Fn(usize) -> F,
) where
    F: Future<Output = BulkOutcome>,
{
    let (stop, request) = (&stop, &request);
    let mut results = futures_util::stream::iter(0..objects)
        .map(|index| async move {
            // All of this runs in one task, so a stop reaches every object not yet begun.
            if *stop.borrow() || stop.has_changed().is_err() {
                return (index, BulkOutcome::Skipped);
            }
            let outcome = tokio::time::timeout(REQUEST_TIMEOUT, request(index))
                .await
                .unwrap_or_else(|_| {
                    BulkOutcome::Failed(CoreError::Timeout(format!(
                        "no answer after {}s; the request may still be carried out",
                        REQUEST_TIMEOUT.as_secs()
                    )))
                });
            (index, outcome)
        })
        .buffer_unordered(CONCURRENCY);
    while let Some((index, outcome)) = results.next().await {
        on_result(index, outcome);
    }
}

async fn apply(
    client: Client,
    kind: &ResourceKind,
    action: BulkAction,
    object: &ObjectId,
) -> BulkOutcome {
    // Without it the request could reach a later object of the same name.
    let Some(uid) = object.uid.as_deref() else {
        return BulkOutcome::Failed(CoreError::Invalid(format!(
            "`{}` has no unique identifier",
            object.name
        )));
    };
    let api = match object_api(client, kind, object) {
        Ok(api) => api,
        Err(error) => return BulkOutcome::Failed(error),
    };
    let result = match action {
        BulkAction::Delete => {
            let params = DeleteParams {
                preconditions: Some(Preconditions {
                    uid: Some(uid.to_owned()),
                    resource_version: None,
                }),
                ..DeleteParams::default()
            };
            api.delete(&object.name, &params).await.map(|_| ())
        }
        BulkAction::Scale(replicas) => {
            let patch = scale_merge_patch(replicas, Some(uid), None);
            api.patch(&object.name, &PatchParams::default(), &Patch::Merge(patch))
                .await
                .map(|_| ())
        }
    };
    match result {
        Ok(()) => BulkOutcome::Done,
        Err(kube::Error::Api(status)) if status.code == 404 && action == BulkAction::Delete => {
            BulkOutcome::AlreadyGone
        }
        // A delete is refused as a conflict, a patch because the identifier cannot change.
        Err(kube::Error::Api(status))
            if matches!(status.code, 409 | 422)
                && status.message.to_lowercase().contains("uid") =>
        {
            BulkOutcome::Replaced
        }
        Err(error) => BulkOutcome::Failed(CoreError::from_kube(error)),
    }
}

fn object_api(
    client: Client,
    kind: &ResourceKind,
    object: &ObjectId,
) -> Result<Api<DynamicObject>, CoreError> {
    let resource = match kind {
        ResourceKind::BuiltIn(key) => resource_def(key)
            .ok_or_else(|| CoreError::Invalid(format!("resource `{key}` is not supported")))?
            .api_resource(),
        ResourceKind::Custom(kind) => kind.api_resource(),
    };
    let scope = match &object.namespace {
        Some(namespace) => ListScope::Namespace(namespace.clone()),
        None if kind.namespaced() => {
            return Err(CoreError::Invalid(format!(
                "a namespace is required for {}",
                resource.plural
            )));
        }
        None => ListScope::Cluster,
    };
    Ok(namespaced_api(client, &resource, kind.namespaced(), &scope))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{mpsc, watch};

    use crate::custom::CustomKind;

    fn object(name: &str) -> ObjectId {
        ObjectId {
            namespace: Some("shop".to_owned()),
            name: name.to_owned(),
            uid: Some(format!("uid-{name}")),
        }
    }

    /// An API server that answers each request by the last part of its path, and the requests
    /// it got as `METHOD path body`.
    async fn server(
        answer: fn(&str) -> (u16, &'static str),
    ) -> (tempfile::TempDir, PathBuf, mpsc::UnboundedReceiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let (requests, received) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let requests = requests.clone();
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut buffer = [0u8; 2048];
                    let (head, body) = loop {
                        let count = socket.read(&mut buffer).await.unwrap_or(0);
                        if count == 0 {
                            return;
                        }
                        data.extend_from_slice(&buffer[..count]);
                        let text = String::from_utf8_lossy(&data).into_owned();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, value)| value.trim().parse().ok())
                            .unwrap_or(0);
                        if body.len() >= length {
                            break (head.to_owned(), body.to_owned());
                        }
                    };
                    let mut line = head.split(' ');
                    let method = line.next().unwrap_or_default();
                    let path = line.next().unwrap_or_default();
                    let path = path.split('?').next().unwrap_or_default();
                    let _ = requests.send(format!("{method} {path} {body}"));
                    let (code, message) = answer(path.rsplit('/').next().unwrap_or_default());
                    let body = if code == 200 {
                        r#"{"apiVersion":"v1","kind":"Pod","metadata":{"name":"x"}}"#.to_owned()
                    } else {
                        serde_json::json!({
                            "apiVersion": "v1", "kind": "Status", "status": "Failure",
                            "message": message, "code": code
                        })
                        .to_string()
                    };
                    let response = format!(
                        "HTTP/1.1 {code} Answer\r\ncontent-type: application/json\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config");
        let config = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Config",
            "contexts": [{ "name": "test", "context": { "cluster": "test", "user": "test" } }],
            "clusters": [{ "name": "test", "cluster": { "server": format!("http://{address}") } }],
            "users": [{ "name": "test", "user": {} }]
        });
        std::fs::write(&path, config.to_string()).expect("write kubeconfig");
        (dir, path, received)
    }

    async fn outcomes(
        kubeconfig: &Path,
        kind: &ResourceKind,
        action: BulkAction,
        objects: &[ObjectId],
    ) -> BTreeMap<usize, BulkOutcome> {
        let (_running, stop) = watch::channel(false);
        let mut results = BTreeMap::new();
        run(
            Some(kubeconfig),
            "test",
            kind,
            action,
            objects,
            stop,
            |index, outcome| {
                assert!(results.insert(index, outcome).is_none(), "one result each");
            },
        )
        .await;
        results
    }

    #[tokio::test]
    async fn a_partial_failure_is_reported_per_object() {
        let (_dir, kubeconfig, mut requests) = server(|name| match name {
            "denied" => (403, "pods \"denied\" is forbidden"),
            "gone" => (404, "pods \"gone\" not found"),
            "new" => (
                409,
                "Precondition failed: UID in precondition: a, UID in object meta: b",
            ),
            _ => (200, ""),
        })
        .await;
        let objects = ["ok", "denied", "gone", "new"].map(object);
        let results = outcomes(
            &kubeconfig,
            &ResourceKind::BuiltIn("nav-pods"),
            BulkAction::Delete,
            &objects,
        )
        .await;
        assert_eq!(results.len(), 4);
        assert_eq!(results[&0], BulkOutcome::Done);
        assert!(matches!(
            &results[&1],
            BulkOutcome::Failed(CoreError::Forbidden(message)) if message.contains("denied")
        ));
        assert_eq!(results[&2], BulkOutcome::AlreadyGone);
        assert_eq!(results[&3], BulkOutcome::Replaced);
        requests.close();
        let mut sent = Vec::new();
        while let Some(request) = requests.recv().await {
            sent.push(request);
        }
        let first = sent
            .iter()
            .find(|request| request.contains("/pods/ok "))
            .expect("a request for it");
        assert!(first.starts_with("DELETE /api/v1/namespaces/shop/pods/ok "));
        assert!(first.contains(r#""uid":"uid-ok""#), "{first}");
    }

    #[tokio::test]
    async fn scaling_sends_the_replicas_and_the_identity() {
        let (_dir, kubeconfig, mut requests) = server(|name| match name {
            "gone" => (404, "not found"),
            "new" => (
                422,
                "metadata.uid: Invalid value: \"a\": field is immutable",
            ),
            _ => (200, ""),
        })
        .await;
        let objects = ["api", "gone", "new"].map(object);
        let results = outcomes(
            &kubeconfig,
            &ResourceKind::BuiltIn("nav-deployments"),
            BulkAction::Scale(3),
            &objects,
        )
        .await;
        assert_eq!(results[&0], BulkOutcome::Done);
        // There is nothing to scale any more, which is not what was asked for.
        assert!(matches!(results[&1], BulkOutcome::Failed(_)));
        assert_eq!(results[&2], BulkOutcome::Replaced);
        requests.close();
        let mut found = false;
        while let Some(request) = requests.recv().await {
            if let Some(body) =
                request.strip_prefix("PATCH /apis/apps/v1/namespaces/shop/deployments/api ")
            {
                let body: serde_json::Value = serde_json::from_str(body).expect("JSON");
                assert_eq!(
                    body,
                    serde_json::json!({
                        "metadata": { "uid": "uid-api" }, "spec": { "replicas": 3 }
                    })
                );
                found = true;
            }
        }
        assert!(found);
    }

    #[tokio::test]
    async fn custom_kinds_use_their_own_path_and_need_a_namespace_and_an_identity() {
        let (_dir, kubeconfig, mut requests) = server(|_| (200, "")).await;
        let kind = ResourceKind::Custom(Arc::new(CustomKind {
            page: "crd/example.test/widgets",
            group: "example.test".to_owned(),
            version: "v1".to_owned(),
            kind: "Widget".to_owned(),
            plural: "widgets".to_owned(),
            namespaced: true,
            columns: Vec::new(),
        }));
        assert_eq!(BulkAction::offered(&kind), [BulkAction::Delete]);
        let mut lost = object("lost");
        lost.namespace = None;
        let mut unknown = object("unknown");
        unknown.uid = None;
        let results = outcomes(
            &kubeconfig,
            &kind,
            BulkAction::Delete,
            &[object("one"), lost, unknown],
        )
        .await;
        assert_eq!(results[&0], BulkOutcome::Done);
        for refused in [1, 2] {
            assert!(matches!(
                results[&refused],
                BulkOutcome::Failed(CoreError::Invalid(_))
            ));
        }
        requests.close();
        let request = requests.recv().await.expect("a request");
        assert!(
            request.starts_with("DELETE /apis/example.test/v1/namespaces/shop/widgets/one "),
            "{request}"
        );
        assert!(requests.recv().await.is_none(), "nothing else was sent");
    }

    #[tokio::test]
    async fn requests_are_limited_and_stopping_skips_the_rest() {
        const OBJECTS: usize = 40;
        let (running, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let (stop, stopped) = watch::channel(false);
        let (mut done, mut skipped) = (0, 0);
        each(
            OBJECTS,
            stopped,
            |_, outcome| {
                match outcome {
                    BulkOutcome::Done => done += 1,
                    BulkOutcome::Skipped => skipped += 1,
                    other => panic!("unexpected {other:?}"),
                }
                if done == 10 {
                    let _ = stop.send(true);
                }
            },
            |_| async {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                running.fetch_sub(1, Ordering::SeqCst);
                BulkOutcome::Done
            },
        )
        .await;
        assert_eq!(most.load(Ordering::SeqCst), CONCURRENCY);
        assert_eq!(done + skipped, OBJECTS);
        assert!(
            skipped > 0,
            "requests in flight finish, others do not start"
        );
    }

    #[test]
    fn actions_depend_on_the_kind() {
        let offered = |key| BulkAction::offered(&ResourceKind::BuiltIn(key));
        assert_eq!(offered("nav-pods"), [BulkAction::Delete]);
        assert_eq!(
            offered("nav-deployments"),
            [BulkAction::Scale(1), BulkAction::Delete]
        );
        assert!(offered("nav-releases").is_empty());
    }
}
