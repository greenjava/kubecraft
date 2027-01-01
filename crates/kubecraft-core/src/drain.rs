//! Draining a node as `kubectl drain` does: cordon it, evict its pods through the Eviction
//! API, which respects PodDisruptionBudgets, and wait until they are gone.
//!
//! [`plan`] reads what a drain would do and [`drain`] does it. Kubernetes has no drain of its
//! own: it only goes on while the future of [`drain`] is polled, and ends when its `stop` is
//! sent or dropped. It never uncordons the node, however it ends.

use std::path::Path;
use std::time::Duration;

use futures_util::{StreamExt, stream};
use k8s_openapi::api::core::v1::{Node, Pod};
use kube::Client;
use kube::api::{Api, DeleteParams, EvictParams, ListParams, Preconditions};
use kube::core::Status;
use tokio::sync::oneshot;
use tokio::time::Instant;

use crate::error::CoreError;
use crate::object_actions::{ObjectRef, cordon, request_error_message, with_deadline};
use crate::resources::ResourceRow;
use crate::session::connect_without_retry;

/// How often the pods that are still there are listed.
const POLL: Duration = Duration::from_secs(2);
/// Wait before asking again for a refused eviction, as kubectl does. The server may ask for
/// longer, up to [`RETRY_MAX`].
const RETRY: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// A single request may not hold up a drain for longer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PARALLEL_EVICTIONS: usize = 10;

const MIRROR: &str = "kubernetes.io/config.mirror";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrainOptions {
    /// Seconds a pod gets to end; `None` keeps what each pod asks for.
    pub grace_period: Option<u32>,
    /// The whole drain ends after this time, whatever is left.
    pub timeout: Duration,
    /// Also evict pods that no controller creates again.
    pub evict_unmanaged: bool,
    /// Also evict pods whose `emptyDir` data is lost.
    pub delete_empty_dir: bool,
}

impl Default for DrainOptions {
    fn default() -> Self {
        Self {
            grace_period: None,
            timeout: Duration::from_secs(10 * 60),
            evict_unmanaged: false,
            delete_empty_dir: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PodId {
    pub namespace: String,
    pub name: String,
    /// Tells a pod from another that took its name.
    pub uid: String,
}

/// A pod to evict, and what its eviction destroys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvictedPod {
    pub id: PodId,
    /// No controller creates it again.
    pub unmanaged: bool,
    /// It has `emptyDir` volumes.
    pub empty_dir: bool,
}

/// Why a drain leaves a pod alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// The kubelet runs it from a file; the API only shows a copy.
    Mirror,
    /// Its controller ignores the cordon and would create it again at once.
    DaemonSet,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrainPlan {
    pub evict: Vec<EvictedPod>,
    pub skip: Vec<(PodId, SkipReason)>,
}

impl DrainPlan {
    /// The pods that need a choice `options` does not make.
    pub fn blockers<'a>(
        &'a self,
        options: &'a DrainOptions,
    ) -> impl Iterator<Item = &'a EvictedPod> {
        self.evict.iter().filter(|pod| {
            (pod.unmanaged && !options.evict_unmanaged)
                || (pod.empty_dir && !options.delete_empty_dir)
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PodProgress {
    /// The eviction is being requested.
    Requesting,
    /// Refused for now, such as by a PodDisruptionBudget; it will be requested again.
    Refused(String),
    /// Evicted, and ending.
    Terminating,
    Gone,
    Failed(String),
}

#[derive(Clone, Debug)]
pub enum DrainEvent {
    /// The node as stored with the cordon.
    Cordoned(Box<ResourceRow>),
    /// What is on the cordoned node; replaces an earlier plan.
    Planned(DrainPlan),
    Pod(PodId, PodProgress),
    /// The node or its pods could not be read this time; the drain goes on.
    Unchecked(String),
}

/// How a drain that ran ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainEnd {
    /// Every pod to evict is gone.
    Drained,
    /// Pods that appeared since the preview need a choice; none was evicted.
    Blocked,
    /// The evictions of some pods failed; the others are gone.
    Incomplete,
    TimedOut,
    Stopped,
    /// The node is not cordoned, or no longer: pods can come back to it.
    Uncordoned,
    /// The node was deleted; another one may have its name.
    NodeGone,
}

/// Lists what a drain of `node` would evict, skip and need a choice for. Changes nothing.
pub async fn plan(
    kubeconfig: Option<&Path>,
    context: &str,
    node: &ObjectRef,
) -> Result<DrainPlan, CoreError> {
    with_deadline("listing the pods of the node took more than 30s", async {
        let client = connect_without_retry(kubeconfig, context).await?;
        list_plan(&client, &node.name).await
    })
    .await
}

/// Drains `node`, telling `report` about each step. Sending or dropping the other side of
/// `stop` ends it at once; a request already sent may still take effect.
pub async fn drain(
    kubeconfig: Option<&Path>,
    context: &str,
    node: &ObjectRef,
    options: &DrainOptions,
    stop: oneshot::Receiver<()>,
    report: impl Fn(DrainEvent),
) -> Result<DrainEnd, CoreError> {
    bounded(options.timeout, stop, async {
        let client = connect_without_retry(kubeconfig, context).await?;
        drain_with(client, node, options, &report).await
    })
    .await
}

async fn bounded(
    timeout: Duration,
    stop: oneshot::Receiver<()>,
    work: impl Future<Output = Result<DrainEnd, CoreError>>,
) -> Result<DrainEnd, CoreError> {
    tokio::select! {
        biased;
        _ = stop => Ok(DrainEnd::Stopped),
        result = tokio::time::timeout(timeout, work) => result.unwrap_or(Ok(DrainEnd::TimedOut)),
    }
}

/// A pod that is not gone yet.
struct Remaining {
    id: PodId,
    /// When to request its eviction; `None` once it is accepted.
    due: Option<Instant>,
}

async fn drain_with(
    client: Client,
    node: &ObjectRef,
    options: &DrainOptions,
    report: &impl Fn(DrainEvent),
) -> Result<DrainEnd, CoreError> {
    let cordoned = request(cordon(client.clone(), node), |error| error).await?;
    let mut uid = node.uid.clone();
    if let Some(row) = cordoned.row {
        // An admission webhook may accept the request and undo the change.
        if row.raw.pointer("/spec/unschedulable") != Some(&true.into()) {
            return Ok(DrainEnd::Uncordoned);
        }
        let stored = row.raw.pointer("/metadata/uid");
        uid = stored.and_then(|uid| uid.as_str()).map(str::to_owned);
        report(DrainEvent::Cordoned(Box::new(row)));
    }
    // Pods may have come since the preview; from here on the scheduler sends no more.
    let plan = request(list_plan(&client, &node.name), |error| error).await?;
    let blocked = plan.blockers(options).next().is_some();
    report(DrainEvent::Planned(plan.clone()));
    if blocked {
        return Ok(DrainEnd::Blocked);
    }
    let start = Instant::now();
    let mut remaining: Vec<Remaining> = plan
        .evict
        .into_iter()
        .map(|pod| Remaining {
            id: pod.id,
            due: Some(start),
        })
        .collect();
    let mut failed = false;
    while !remaining.is_empty() {
        let now = Instant::now();
        let due: Vec<PodId> = remaining
            .iter()
            .filter(|pod| pod.due.is_some_and(|due| due <= now))
            .map(|pod| pod.id.clone())
            .collect();
        for batch in due.chunks(PARALLEL_EVICTIONS) {
            if let Some(end) = lost_node(&client, &node.name, uid.as_deref(), report).await? {
                return Ok(end);
            }
            let mut answers = stream::iter(batch.to_vec())
                .map(|id| {
                    let client = client.clone();
                    let grace_period = options.grace_period;
                    async move {
                        report(DrainEvent::Pod(id.clone(), PodProgress::Requesting));
                        let answer = evict(client, &id, grace_period).await;
                        (id, answer)
                    }
                })
                .buffer_unordered(PARALLEL_EVICTIONS);
            while let Some((id, answer)) = answers.next().await {
                let progress = match answer {
                    Answer::Accepted => {
                        set_due(&mut remaining, &id, None);
                        PodProgress::Terminating
                    }
                    Answer::Later(delay, message) => {
                        set_due(&mut remaining, &id, Some(Instant::now() + delay));
                        PodProgress::Refused(message)
                    }
                    Answer::Gone => {
                        remaining.retain(|pod| pod.id != id);
                        PodProgress::Gone
                    }
                    Answer::Failed(message) => {
                        failed = true;
                        remaining.retain(|pod| pod.id != id);
                        PodProgress::Failed(message)
                    }
                };
                report(DrainEvent::Pod(id, progress));
            }
        }
        if remaining.is_empty() {
            break;
        }
        match present_uids(&client, &node.name).await {
            Ok(present) => remaining.retain(|pod| {
                let there = present.contains(&pod.id.uid);
                if !there {
                    report(DrainEvent::Pod(pod.id.clone(), PodProgress::Gone));
                }
                there
            }),
            Err(Check::Retry(message)) => report(DrainEvent::Unchecked(message)),
            Err(Check::Failed(error)) => return Err(error),
        }
        if !remaining.is_empty() {
            tokio::time::sleep(POLL).await;
        }
    }
    if let Some(end) = lost_node(&client, &node.name, uid.as_deref(), report).await? {
        return Ok(end);
    }
    Ok(if failed {
        DrainEnd::Incomplete
    } else {
        DrainEnd::Drained
    })
}

/// Tells how the drain has to end when `node` is no longer the cordoned node with `uid`.
///
/// Asked before each batch of evictions and at the end: an uncordon sent earlier may be stored
/// after the cordon, and the cordon of a node that is cordoned already changes nothing that
/// would make the API server refuse it.
async fn lost_node(
    client: &Client,
    node: &str,
    uid: Option<&str>,
    report: &impl Fn(DrainEvent),
) -> Result<Option<DrainEnd>, CoreError> {
    let api = Api::<Node>::all(client.clone());
    loop {
        let message = match tokio::time::timeout(REQUEST_TIMEOUT, api.get(node)).await {
            Ok(Ok(found)) if found.metadata.uid.as_deref() != uid => {
                return Ok(Some(DrainEnd::NodeGone));
            }
            Ok(Ok(found)) => {
                let cordoned = found.spec.and_then(|spec| spec.unschedulable) == Some(true);
                return Ok((!cordoned).then_some(DrainEnd::Uncordoned));
            }
            Ok(Err(kube::Error::Api(status))) if status.code == 404 => {
                return Ok(Some(DrainEnd::NodeGone));
            }
            Ok(Err(error)) => {
                let message = request_error_message(&error, "get", "nodes", None);
                let failure = CoreError::from_kube_with(&error, message);
                if !is_transient(&error) {
                    return Err(failure);
                }
                failure.to_string()
            }
            Err(_) => no_answer().to_string(),
        };
        report(DrainEvent::Unchecked(message));
        tokio::time::sleep(POLL).await;
    }
}

fn set_due(remaining: &mut [Remaining], id: &PodId, due: Option<Instant>) {
    if let Some(pod) = remaining.iter_mut().find(|pod| pod.id == *id) {
        pod.due = due;
    }
}

/// Runs one request with [`REQUEST_TIMEOUT`].
async fn request<T, E>(
    work: impl Future<Output = Result<T, E>>,
    error: impl FnOnce(E) -> CoreError,
) -> Result<T, CoreError> {
    match tokio::time::timeout(REQUEST_TIMEOUT, work).await {
        Ok(result) => result.map_err(error),
        Err(_) => Err(no_answer()),
    }
}

fn no_answer() -> CoreError {
    CoreError::Timeout("the API server did not answer within 30s".to_owned())
}

// ----------------------------------------------------------------------- pods

fn on_node(node: &str) -> ListParams {
    ListParams::default().fields(&format!("spec.nodeName={node}"))
}

fn list_error(error: &kube::Error) -> CoreError {
    CoreError::from_kube_with(error, request_error_message(error, "list", "pods", None))
}

async fn list_plan(client: &Client, node: &str) -> Result<DrainPlan, CoreError> {
    let pods = Api::<Pod>::all(client.clone())
        .list(&on_node(node))
        .await
        .map_err(|error| list_error(&error))?;
    Ok(classify(&pods.items))
}

enum Check {
    Retry(String),
    Failed(CoreError),
}

async fn present_uids(client: &Client, node: &str) -> Result<Vec<String>, Check> {
    let api = Api::<Pod>::all(client.clone());
    match tokio::time::timeout(REQUEST_TIMEOUT, api.list_metadata(&on_node(node))).await {
        Ok(Ok(pods)) => Ok(pods
            .items
            .into_iter()
            .filter_map(|pod| pod.metadata.uid)
            .collect()),
        Ok(Err(error)) if is_transient(&error) => Err(Check::Retry(list_error(&error).to_string())),
        Ok(Err(error)) => Err(Check::Failed(list_error(&error))),
        Err(_) => Err(Check::Retry(no_answer().to_string())),
    }
}

/// Sorts the pods of a node with the rules of `kubectl drain`.
fn classify(pods: &[Pod]) -> DrainPlan {
    let mut plan = DrainPlan::default();
    for pod in pods {
        let text = |value: &Option<String>| value.clone().unwrap_or_default();
        let id = PodId {
            namespace: text(&pod.metadata.namespace),
            name: text(&pod.metadata.name),
            uid: text(&pod.metadata.uid),
        };
        let controller = pod
            .metadata
            .owner_references
            .iter()
            .flatten()
            .find(|owner| owner.controller == Some(true));
        // Nothing is lost with a pod that ended.
        let finished = pod
            .status
            .as_ref()
            .and_then(|status| status.phase.as_deref())
            .is_some_and(|phase| matches!(phase, "Succeeded" | "Failed"));
        let mirror = pod
            .metadata
            .annotations
            .as_ref()
            .is_some_and(|annotations| annotations.contains_key(MIRROR));
        if mirror {
            plan.skip.push((id, SkipReason::Mirror));
        } else if !finished && controller.is_some_and(|owner| owner.kind == "DaemonSet") {
            plan.skip.push((id, SkipReason::DaemonSet));
        } else {
            let empty_dir = pod
                .spec
                .iter()
                .flat_map(|spec| spec.volumes.iter().flatten())
                .any(|volume| volume.empty_dir.is_some());
            plan.evict.push(EvictedPod {
                id,
                unmanaged: !finished && controller.is_none(),
                empty_dir: !finished && empty_dir,
            });
        }
    }
    let key = |id: &PodId| (id.namespace.clone(), id.name.clone());
    plan.evict.sort_by_key(|pod| key(&pod.id));
    plan.skip.sort_by_key(|(id, _)| key(id));
    plan
}

// ------------------------------------------------------------------ evictions

/// What an eviction request led to.
#[derive(Debug, PartialEq, Eq)]
enum Answer {
    Accepted,
    /// To request again after this time.
    Later(Duration, String),
    Gone,
    Failed(String),
}

async fn evict(client: Client, id: &PodId, grace_period: Option<u32>) -> Answer {
    let params = EvictParams {
        delete_options: Some(DeleteParams {
            grace_period_seconds: grace_period,
            // A Stateful Set gives a new pod the same name.
            preconditions: Some(Preconditions {
                uid: Some(id.uid.clone()),
                resource_version: None,
            }),
            ..DeleteParams::default()
        }),
        ..EvictParams::default()
    };
    let api = Api::<Pod>::namespaced(client, &id.namespace);
    match tokio::time::timeout(REQUEST_TIMEOUT, api.evict(&id.name, &params)).await {
        Ok(Ok(_)) => Answer::Accepted,
        Ok(Err(error)) => refused(&error, &id.namespace),
        Err(_) => Answer::Later(RETRY, no_answer().to_string()),
    }
}

fn refused(error: &kube::Error, namespace: &str) -> Answer {
    if let kube::Error::Api(status) = error {
        if status.code == 404 {
            return Answer::Gone;
        }
        // The pod changed meanwhile, or another one has its name: the next list tells. In a
        // namespace that is being deleted, the pod ends without the eviction.
        if status.code == 409 || has_cause(status, "NamespaceTerminating") {
            return Answer::Later(RETRY, explain(status));
        }
        if is_transient(error) {
            let wait = status
                .details
                .as_ref()
                .map_or(0, |details| details.retry_after_seconds);
            let wait = Duration::from_secs(wait.into()).clamp(RETRY, RETRY_MAX);
            return Answer::Later(wait, explain(status));
        }
    } else if is_transient(error) {
        return Answer::Later(RETRY, error.to_string());
    }
    let message = request_error_message(error, "create", "pods/eviction", Some(namespace));
    Answer::Failed(CoreError::from_kube_with(error, message).to_string())
}

fn has_cause(status: &Status, reason: &str) -> bool {
    status
        .details
        .iter()
        .flat_map(|details| &details.causes)
        .any(|cause| cause.reason == reason)
}

/// The message of the server with its causes, which name the PodDisruptionBudget.
fn explain(status: &Status) -> String {
    let causes = status
        .details
        .iter()
        .flat_map(|details| &details.causes)
        .map(|cause| cause.message.as_str());
    let mut parts: Vec<&str> = Vec::new();
    for part in std::iter::once(status.message.as_str()).chain(causes) {
        if !part.is_empty() && !parts.contains(&part) {
            parts.push(part);
        }
    }
    if parts.is_empty() {
        return format!("HTTP {} {}", status.code, status.reason);
    }
    parts.join(" ")
}

/// Whether the same request may succeed later without anyone changing a permission.
fn is_transient(error: &kube::Error) -> bool {
    match error {
        kube::Error::Api(status) => matches!(status.code, 429 | 502 | 503 | 504),
        error => matches!(
            CoreError::from_kube_with(error, String::new()),
            CoreError::Unreachable(_)
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, MutexGuard};

    use serde_json::{Value, json};

    use super::*;

    fn pod(name: &str) -> Value {
        json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {
                "name": name, "namespace": "shop", "uid": format!("{name}-uid"),
                "ownerReferences": [{
                    "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "web",
                    "uid": "set-uid", "controller": true
                }]
            },
            "spec": {"containers": []},
            "status": {"phase": "Running"}
        })
    }

    fn with(mut pod: Value, pointer: &str, key: &str, value: Value) -> Value {
        pod.pointer_mut(pointer).expect("object")[key] = value;
        pod
    }

    fn unmanaged(name: &str) -> Value {
        with(pod(name), "/metadata", "ownerReferences", json!([]))
    }

    fn with_empty_dir(name: &str) -> Value {
        let volumes = json!([{"name": "config", "configMap": {}}, {"name": "tmp", "emptyDir": {}}]);
        with(pod(name), "/spec", "volumes", volumes)
    }

    fn of_daemon_set(name: &str) -> Value {
        let mut pod = pod(name);
        pod["metadata"]["ownerReferences"][0]["kind"] = "DaemonSet".into();
        pod
    }

    fn mirror(name: &str) -> Value {
        let annotations = json!({MIRROR: "hash"});
        with(unmanaged(name), "/metadata", "annotations", annotations)
    }

    fn classified(pods: &[Value]) -> DrainPlan {
        let pods: Vec<Pod> = pods
            .iter()
            .map(|pod| serde_json::from_value(pod.clone()).expect("pod"))
            .collect();
        classify(&pods)
    }

    #[test]
    fn pods_are_sorted_as_kubectl_drain_does() {
        let plan = classified(&[
            pod("web"),
            of_daemon_set("agent"),
            mirror("etcd"),
            unmanaged("alone"),
            with_empty_dir("cache"),
        ]);
        let skipped: Vec<_> = plan
            .skip
            .iter()
            .map(|(id, reason)| (id.name.as_str(), *reason))
            .collect();
        assert_eq!(
            skipped,
            [
                ("agent", SkipReason::DaemonSet),
                ("etcd", SkipReason::Mirror)
            ]
        );
        let evicted: Vec<_> = plan
            .evict
            .iter()
            .map(|pod| (pod.id.name.as_str(), pod.unmanaged, pod.empty_dir))
            .collect();
        assert_eq!(
            evicted,
            [
                ("alone", true, false),
                ("cache", false, true),
                ("web", false, false)
            ]
        );
    }

    #[test]
    fn a_finished_pod_never_needs_a_choice() {
        for phase in ["Succeeded", "Failed"] {
            let finished = |pod| with(pod, "/status", "phase", phase.into());
            let plan = classified(&[
                finished(with_empty_dir("cache")),
                finished(unmanaged("alone")),
                finished(of_daemon_set("agent")),
            ]);
            assert_eq!(plan.evict.len(), 3, "{phase}");
            assert_eq!(plan.blockers(&DrainOptions::default()).count(), 0);
        }
    }

    #[test]
    fn an_owner_that_is_no_controller_does_not_manage_the_pod() {
        let mut owned = pod("web");
        owned["metadata"]["ownerReferences"][0]["controller"] = false.into();
        assert!(classified(&[owned]).evict[0].unmanaged);
    }

    #[test]
    fn blockers_are_off_by_default_and_each_needs_its_own_choice() {
        let both = with(
            with_empty_dir("both"),
            "/metadata",
            "ownerReferences",
            json!([]),
        );
        let plan = classified(&[
            unmanaged("alone"),
            with_empty_dir("cache"),
            both,
            pod("web"),
        ]);
        for (evict_unmanaged, delete_empty_dir, expected) in [
            (false, false, vec!["alone", "both", "cache"]),
            (true, false, vec!["both", "cache"]),
            (false, true, vec!["alone", "both"]),
            (true, true, vec![]),
        ] {
            let options = DrainOptions {
                evict_unmanaged,
                delete_empty_dir,
                ..DrainOptions::default()
            };
            let blockers: Vec<_> = plan
                .blockers(&options)
                .map(|pod| pod.id.name.as_str())
                .collect();
            assert_eq!(blockers, expected);
        }
        let options = DrainOptions::default();
        assert!(!options.evict_unmanaged && !options.delete_empty_dir);
        assert_eq!(options.grace_period, None);
    }

    // -------------------------------------------------------------- fake cluster

    const LIST: &str = "GET /api/v1/pods?";
    const READ_NODE: &str = "GET /api/v1/nodes/worker-1";

    #[derive(Default)]
    struct State {
        pods: Vec<Value>,
        /// Methods and paths of the requests, in order.
        requests: Vec<String>,
        evictions: Vec<Value>,
        /// Answers to give before the usual ones, for requests whose line contains the text.
        answers: Vec<(&'static str, u16, Value)>,
        /// Evicted pods stay.
        stuck: bool,
        /// What the node is instead of the cordoned `worker-1`, once the count of evictions is
        /// reached.
        node: Option<(usize, Value)>,
    }

    fn stored_node(uid: &str, unschedulable: bool) -> Value {
        json!({
            "apiVersion": "v1", "kind": "Node",
            "metadata": {"name": "worker-1", "uid": uid},
            "spec": {"unschedulable": unschedulable}
        })
    }

    #[derive(Clone, Default)]
    struct Cluster(Arc<Mutex<State>>);

    impl Cluster {
        fn new(pods: Vec<Value>) -> Self {
            let cluster = Self::default();
            cluster.state().pods = pods;
            cluster
        }

        fn state(&self) -> MutexGuard<'_, State> {
            self.0.lock().expect("state")
        }

        fn answer(&self, line: &'static str, code: u16, answer: Value) {
            self.state().answers.push((line, code, answer));
        }

        fn count(&self, part: &str) -> usize {
            let state = self.state();
            state.requests.iter().filter(|r| r.contains(part)).count()
        }

        fn client(&self) -> Client {
            let cluster = self.clone();
            let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
                let cluster = cluster.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let body = body.collect_bytes().await.expect("body");
                    let body = serde_json::from_slice(&body).unwrap_or_default();
                    let line = format!("{} {}", parts.method, parts.uri);
                    let (code, answer) = cluster.handle(line, body);
                    let answer = kube::client::Body::from(answer.to_string().into_bytes());
                    http::Response::builder().status(code).body(answer)
                }
            });
            Client::new(service, "default")
        }

        fn handle(&self, line: String, body: Value) -> (u16, Value) {
            let mut state = self.state();
            state.requests.push(line.clone());
            if let Some(index) = state
                .answers
                .iter()
                .position(|(part, _, _)| line.contains(part))
            {
                let (_, code, answer) = state.answers.remove(index);
                return (code, answer);
            }
            if line.starts_with("PATCH") {
                return (200, stored_node("node-uid", true));
            }
            if line.starts_with("GET /api/v1/nodes/worker-1") {
                let evicted = state.evictions.len();
                let changed = state.node.clone().filter(|(after, _)| evicted >= *after);
                let node = changed.map_or_else(|| stored_node("node-uid", true), |(_, node)| node);
                return (200, node);
            }
            if line.starts_with("GET") {
                assert!(line.contains("fieldSelector=spec.nodeName%3Dworker-1"));
                return (200, json!({"metadata": {}, "items": state.pods}));
            }
            assert!(line.contains("/eviction"), "{line}");
            let name = body["metadata"]["name"].clone();
            state.evictions.push(body);
            if !state.stuck {
                state.pods.retain(|pod| pod["metadata"]["name"] != name);
            }
            (
                201,
                json!({"kind": "Status", "metadata": {}, "status": "Success"}),
            )
        }

        async fn drain(&self, options: DrainOptions) -> Drained {
            let (_keep, stop) = oneshot::channel();
            self.drain_until(options, stop).await
        }

        async fn drain_until(&self, options: DrainOptions, stop: oneshot::Receiver<()>) -> Drained {
            let events = Mutex::new(Vec::new());
            let report = |event| events.lock().expect("events").push(event);
            let node = node();
            let work = drain_with(self.client(), &node, &options, &report);
            let end = bounded(options.timeout, stop, work).await;
            Drained {
                end,
                events: events.into_inner().expect("events"),
            }
        }
    }

    struct Drained {
        end: Result<DrainEnd, CoreError>,
        events: Vec<DrainEvent>,
    }

    impl Drained {
        fn of(&self, name: &str) -> Vec<PodProgress> {
            self.events
                .iter()
                .filter_map(|event| match event {
                    DrainEvent::Pod(id, progress) if id.name == name => Some(progress.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    fn node() -> ObjectRef {
        ObjectRef {
            title_key: "nav-nodes",
            namespace: None,
            name: "worker-1".to_owned(),
            uid: Some("node-uid".to_owned()),
        }
    }

    fn failure(code: u16, reason: &str, details: Value) -> Value {
        json!({
            "kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
            "message": "the server says no", "reason": reason, "code": code, "details": details
        })
    }

    fn budget() -> Value {
        let details = json!({"causes": [{
            "reason": "DisruptionBudget", "message": "The disruption budget web needs 2 pods"
        }]});
        failure(429, "TooManyRequests", details)
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_cordons_then_evicts_and_waits() {
        let cluster = Cluster::new(vec![pod("web-1"), of_daemon_set("agent"), pod("web-2")]);
        let drained = cluster
            .drain(DrainOptions {
                grace_period: Some(7),
                ..DrainOptions::default()
            })
            .await;
        assert_eq!(drained.end, Ok(DrainEnd::Drained));
        assert!(matches!(drained.events[0], DrainEvent::Cordoned(_)));
        assert!(matches!(drained.events[1], DrainEvent::Planned(_)));
        assert_eq!(
            drained.of("web-1"),
            [
                PodProgress::Requesting,
                PodProgress::Terminating,
                PodProgress::Gone
            ]
        );
        assert!(drained.of("agent").is_empty());
        let state = cluster.state();
        assert!(state.requests[0].starts_with("PATCH /api/v1/nodes/worker-1"));
        assert!(state.requests[1].starts_with("GET /api/v1/pods?"));
        assert!(state.requests[2].starts_with("GET /api/v1/nodes/worker-1"));
        assert!(state.requests[3].contains("/api/v1/namespaces/shop/pods/web-1/eviction"));
        assert_eq!(state.evictions.len(), 2);
        let options = &state.evictions[0]["deleteOptions"];
        assert_eq!(options["gracePeriodSeconds"], 7);
        assert_eq!(options["preconditions"]["uid"], "web-1-uid");
    }

    #[tokio::test(start_paused = true)]
    async fn the_own_grace_period_of_the_pods_is_kept_by_default() {
        let cluster = Cluster::new(vec![pod("web")]);
        cluster.drain(DrainOptions::default()).await;
        let options = &cluster.state().evictions[0]["deleteOptions"];
        assert!(options.get("gracePeriodSeconds").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn an_eviction_refused_by_a_budget_is_requested_again() {
        let cluster = Cluster::new(vec![pod("web")]);
        cluster.answer("/eviction", 429, budget());
        let slow = failure(429, "TooManyRequests", json!({"retryAfterSeconds": 20}));
        cluster.answer("/eviction", 429, slow);
        let start = Instant::now();
        let drained = cluster.drain(DrainOptions::default()).await;
        assert_eq!(drained.end, Ok(DrainEnd::Drained));
        assert_eq!(cluster.count("/eviction"), 3);
        // 5 s by default, then the 20 s the server asked for.
        assert!(start.elapsed() >= Duration::from_secs(25));
        assert!(start.elapsed() < Duration::from_secs(40));
        let progress = drained.of("web");
        let PodProgress::Refused(message) = &progress[1] else {
            panic!("expected a refusal: {progress:?}");
        };
        assert!(message.contains("The disruption budget web needs 2 pods"));
        assert_eq!(progress.last(), Some(&PodProgress::Gone));
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_pod_does_not_hold_up_the_others() {
        let cluster = Cluster::new(vec![pod("a"), pod("b")]);
        for _ in 0..200 {
            cluster.answer("/pods/a/eviction", 429, budget());
        }
        let drained = cluster
            .drain(DrainOptions {
                timeout: Duration::from_secs(60),
                ..DrainOptions::default()
            })
            .await;
        assert_eq!(drained.end, Ok(DrainEnd::TimedOut));
        assert_eq!(drained.of("b").last(), Some(&PodProgress::Gone));
        assert!(!drained.of("a").contains(&PodProgress::Terminating));
        let asked = cluster.count("/pods/a/eviction");
        assert!((8..=13).contains(&asked), "{asked} requests in 60 s");
    }

    #[tokio::test(start_paused = true)]
    async fn the_deadline_also_ends_the_wait_for_a_pod_that_stays() {
        let cluster = Cluster::new(vec![pod("web")]);
        cluster.state().stuck = true;
        let start = Instant::now();
        let drained = cluster
            .drain(DrainOptions {
                timeout: Duration::from_secs(90),
                ..DrainOptions::default()
            })
            .await;
        assert_eq!(drained.end, Ok(DrainEnd::TimedOut));
        assert_eq!(start.elapsed().as_secs(), 90);
        assert_eq!(cluster.count("/eviction"), 1);
        assert_eq!(drained.of("web").last(), Some(&PodProgress::Terminating));
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_ends_the_requests() {
        for drop_it in [false, true] {
            let cluster = Cluster::new(vec![pod("web")]);
            cluster.state().stuck = true;
            let (sender, stop) = oneshot::channel();
            let halt = async {
                tokio::time::sleep(Duration::from_secs(11)).await;
                if drop_it {
                    drop(sender);
                } else {
                    sender.send(()).expect("drain is running");
                }
            };
            let (drained, ()) =
                tokio::join!(cluster.drain_until(DrainOptions::default(), stop), halt);
            assert_eq!(drained.end, Ok(DrainEnd::Stopped));
            let sent = cluster.state().requests.len();
            tokio::time::sleep(Duration::from_secs(600)).await;
            assert_eq!(cluster.state().requests.len(), sent);
            // Nothing undoes the cordon.
            assert_eq!(cluster.count("PATCH"), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_stopped_before_it_starts_changes_nothing() {
        let cluster = Cluster::new(vec![pod("web")]);
        let (sender, stop) = oneshot::channel();
        drop(sender);
        let drained = cluster.drain_until(DrainOptions::default(), stop).await;
        assert_eq!(drained.end, Ok(DrainEnd::Stopped));
        assert!(cluster.state().requests.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocker_found_after_the_cordon_prevents_every_eviction() {
        let cluster = Cluster::new(vec![pod("web"), unmanaged("alone")]);
        let drained = cluster.drain(DrainOptions::default()).await;
        assert_eq!(drained.end, Ok(DrainEnd::Blocked));
        assert!(matches!(drained.events[0], DrainEvent::Cordoned(_)));
        assert_eq!(cluster.count("/eviction"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn refused_permissions_name_the_verb_and_resource() {
        let forbidden = || failure(403, "Forbidden", json!({}));
        for (line, parts) in [
            ("PATCH", ["\"patch\"", "\"nodes\"", "whole cluster"]),
            (LIST, ["\"list\"", "\"pods\"", "whole cluster"]),
            (READ_NODE, ["\"get\"", "\"nodes\"", "whole cluster"]),
        ] {
            let cluster = Cluster::new(vec![pod("web")]);
            cluster.answer(line, 403, forbidden());
            let error = cluster.drain(DrainOptions::default()).await.end;
            let error = error.expect_err("forbidden").to_string();
            for part in parts {
                assert!(error.contains(part), "{part} is missing from {error}");
            }
            assert_eq!(cluster.count("/eviction"), 0);
        }

        let cluster = Cluster::new(vec![pod("a"), pod("b")]);
        cluster.answer("/pods/a/eviction", 403, forbidden());
        let drained = cluster.drain(DrainOptions::default()).await;
        assert_eq!(drained.end, Ok(DrainEnd::Incomplete));
        assert_eq!(drained.of("b").last(), Some(&PodProgress::Gone));
        let progress = drained.of("a");
        let Some(PodProgress::Failed(message)) = progress.last() else {
            panic!("expected a failure: {progress:?}");
        };
        for part in ["\"create\"", "\"pods/eviction\"", "namespace \"shop\""] {
            assert!(message.contains(part), "{part} is missing from {message}");
        }
        assert_eq!(cluster.count("/pods/a/eviction"), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pod_replaced_under_its_name_counts_as_gone() {
        let cluster = Cluster::new(vec![pod("db-0")]);
        cluster.answer("/eviction", 409, failure(409, "Conflict", json!({})));
        // The list of the plan still has the old pod; later ones have its replacement.
        let old = json!({"metadata": {}, "items": [pod("db-0")]});
        cluster.answer(LIST, 200, old);
        cluster.state().pods[0]["metadata"]["uid"] = "new-uid".into();
        let drained = cluster.drain(DrainOptions::default()).await;
        assert_eq!(drained.end, Ok(DrainEnd::Drained));
        assert_eq!(cluster.count("/eviction"), 1);
        assert!(cluster.state().evictions.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_list_that_fails_for_a_moment_does_not_end_the_drain() {
        let cluster = Cluster::new(vec![pod("web")]);
        let first = json!({"metadata": {}, "items": [pod("web")]});
        cluster.answer(LIST, 200, first);
        let unavailable = failure(503, "ServiceUnavailable", json!({}));
        cluster.answer(LIST, 503, unavailable);
        let drained = cluster.drain(DrainOptions::default()).await;
        assert_eq!(drained.end, Ok(DrainEnd::Drained));
        let unchecked = |event: &DrainEvent| matches!(event, DrainEvent::Unchecked(_));
        assert_eq!(drained.events.iter().filter(|e| unchecked(e)).count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cordon_that_is_not_stored_prevents_every_eviction() {
        for spec in [json!({"unschedulable": false}), json!({})] {
            let cluster = Cluster::new(vec![pod("web")]);
            let mut node = stored_node("node-uid", false);
            node["spec"] = spec;
            cluster.answer("PATCH", 200, node);
            let drained = cluster.drain(DrainOptions::default()).await;
            assert_eq!(drained.end, Ok(DrainEnd::Uncordoned));
            assert!(drained.events.is_empty());
            assert_eq!(cluster.state().requests.len(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_node_replaced_after_the_cordon_keeps_its_pods() {
        let replaced = Cluster::new(vec![pod("web")]);
        replaced.state().node = Some((0, stored_node("new-uid", true)));
        let deleted = Cluster::new(vec![pod("web")]);
        deleted.answer(READ_NODE, 404, failure(404, "NotFound", json!({})));
        for cluster in [replaced, deleted] {
            let drained = cluster.drain(DrainOptions::default()).await;
            assert_eq!(drained.end, Ok(DrainEnd::NodeGone));
            assert_eq!(cluster.count("/eviction"), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_replacement_is_found_without_a_uid_from_the_list() {
        let cluster = Cluster::new(vec![pod("web")]);
        cluster.state().node = Some((0, stored_node("new-uid", true)));
        let mut node = node();
        node.uid = None;
        let options = DrainOptions::default();
        let end = drain_with(cluster.client(), &node, &options, &|_| ()).await;
        assert_eq!(end, Ok(DrainEnd::NodeGone));
        assert_eq!(cluster.count("/eviction"), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_uncordon_during_the_drain_stops_the_evictions() {
        let pods = (0..25).map(|index| pod(&format!("web-{index:02}")));
        let cluster = Cluster::new(pods.collect());
        cluster.state().node = Some((1, stored_node("node-uid", false)));
        let drained = cluster.drain(DrainOptions::default()).await;
        assert_eq!(drained.end, Ok(DrainEnd::Uncordoned));
        assert_eq!(cluster.count("/eviction"), PARALLEL_EVICTIONS);

        // Also when it comes with the last eviction.
        let cluster = Cluster::new(vec![pod("web")]);
        cluster.state().node = Some((1, stored_node("node-uid", false)));
        let drained = cluster.drain(DrainOptions::default()).await;
        assert_eq!(drained.end, Ok(DrainEnd::Uncordoned));
        assert_eq!(drained.of("web").last(), Some(&PodProgress::Gone));
    }

    #[tokio::test(start_paused = true)]
    async fn no_pod_is_evicted_while_the_node_cannot_be_read() {
        let cluster = Cluster::new(vec![pod("web")]);
        let unavailable = failure(503, "ServiceUnavailable", json!({}));
        cluster.answer(READ_NODE, 503, unavailable);
        let drained = cluster.drain(DrainOptions::default()).await;
        assert_eq!(drained.end, Ok(DrainEnd::Drained));
        let state = cluster.state();
        assert!(state.requests[2].starts_with(READ_NODE));
        assert!(state.requests[3].starts_with(READ_NODE));
        assert!(state.requests[4].contains("/eviction"));
        let unchecked = |event: &DrainEvent| matches!(event, DrainEvent::Unchecked(_));
        assert_eq!(drained.events.iter().filter(|e| unchecked(e)).count(), 1);
    }

    #[test]
    fn eviction_answers_are_told_apart() {
        let error = |code: u16, details: Value| {
            let status = failure(code, "", details);
            kube::Error::Api(Box::new(serde_json::from_value(status).expect("status")))
        };
        let terminating = json!({"causes": [{"reason": "NamespaceTerminating"}]});
        assert_eq!(refused(&error(404, json!({})), "shop"), Answer::Gone);
        for (code, details) in [
            (429, json!({})),
            (503, json!({})),
            (409, json!({})),
            (403, terminating),
        ] {
            let answer = refused(&error(code, details), "shop");
            assert!(matches!(answer, Answer::Later(RETRY, _)), "{answer:?}");
        }
        let long = refused(&error(429, json!({"retryAfterSeconds": 9999})), "shop");
        assert!(matches!(long, Answer::Later(RETRY_MAX, _)));
        // 500 is what a pod covered by several budgets gets, and does not change.
        for code in [401, 403, 500] {
            let answer = refused(&error(code, json!({})), "shop");
            assert!(matches!(answer, Answer::Failed(_)), "{answer:?}");
        }
    }
}
