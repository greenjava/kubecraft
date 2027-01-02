//! One-click actions on a single object: rollout restart, rollback, pause and resume of
//! workloads, suspend, resume and trigger of Cron Jobs, and cordon and uncordon of nodes.
//! Draining a node takes minutes and reports progress, so it lives in [`crate::drain`].
//!
//! [`ObjectAction::offered`] says what the details drawer shows for an object and [`run`]
//! performs it. A new action, for another kind too, is a variant of [`ObjectAction`] and an
//! arm in both.

use std::path::Path;
use std::time::Duration;

use jiff::Timestamp;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector;
use kube::Client;
use kube::api::{Api, DynamicObject, ListParams, Patch, PatchParams, PostParams};
use kube::core::Selector;
use serde_json::{Map, Value, json};

use crate::actions::dynamic_api;
use crate::details::ResourceLink;
use crate::error::CoreError;
use crate::resources::{ResourceDef, ResourceRow, age_at, resource_def, row_from_object};

const TIMEOUT: Duration = Duration::from_secs(30);
/// A rollout writes the status of its Deployment all the time, so a rollback may have to
/// read it again.
const CONFLICT_ATTEMPTS: usize = 5;

const RESTARTED_AT: &str = "kubectl.kubernetes.io/restartedAt";
const REVISION: &str = "deployment.kubernetes.io/revision";
const CHANGE_CAUSE: &str = "kubernetes.io/change-cause";
const TEMPLATE_HASH: &str = "pod-template-hash";
const INSTANTIATE: &str = "cronjob.kubernetes.io/instantiate";

/// Annotations that describe the Deployment rather than one of its revisions; like
/// `kubectl rollout undo`, a rollback keeps those of the Deployment.
const DEPLOYMENT_ANNOTATIONS: [&str; 6] = [
    "kubectl.kubernetes.io/last-applied-configuration",
    REVISION,
    "deployment.kubernetes.io/revision-history",
    "deployment.kubernetes.io/desired-replicas",
    "deployment.kubernetes.io/max-replicas",
    "deprecated.deployment.rollback.to",
];

/// Something a user can do to one object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectAction {
    /// Replaces the pods of a workload, following its update strategy.
    Restart,
    /// Goes back to the pod template of `revision`, or of the previous one.
    Rollback {
        revision: Option<i64>,
    },
    PauseRollout,
    ResumeRollout,
    SuspendCronJob,
    ResumeCronJob,
    /// Creates a Job from the template of a Cron Job now.
    TriggerCronJob,
    /// Keeps new pods away from a node; those it runs stay.
    Cordon,
    Uncordon,
}

impl ObjectAction {
    /// The actions that apply to an object of the page `title_key` in its current state.
    pub fn offered(title_key: &str, raw: &Value) -> Vec<Self> {
        match title_key {
            "nav-deployments" => vec![
                Self::Restart,
                Self::Rollback { revision: None },
                if flag(raw, "/spec/paused") {
                    Self::ResumeRollout
                } else {
                    Self::PauseRollout
                },
            ],
            "nav-statefulsets" | "nav-daemonsets" => vec![Self::Restart],
            "nav-cronjobs" => vec![
                Self::TriggerCronJob,
                if flag(raw, "/spec/suspend") {
                    Self::ResumeCronJob
                } else {
                    Self::SuspendCronJob
                },
            ],
            "nav-nodes" => vec![if flag(raw, "/spec/unschedulable") {
                Self::Uncordon
            } else {
                Self::Cordon
            }],
            _ => Vec::new(),
        }
    }

    /// Whether a paused rollout prevents this action, as it does for kubectl.
    pub fn blocked_by_pause(self, raw: &Value) -> bool {
        matches!(self, Self::Restart | Self::Rollback { .. }) && flag(raw, "/spec/paused")
    }
}

/// The object an action applies to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectRef {
    /// The sidebar page that lists the kind.
    pub title_key: &'static str,
    pub namespace: Option<String>,
    pub name: String,
    /// When known, an object recreated under the same name is left alone.
    pub uid: Option<String>,
}

/// What an action changed.
#[derive(Clone, Debug, Default)]
pub struct ActionOutcome {
    /// The object as stored by the action.
    pub row: Option<ResourceRow>,
    /// The object that the action created.
    pub created: Option<ResourceLink>,
}

/// One revision of a Deployment, kept by a ReplicaSet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolloutRevision {
    pub number: i64,
    /// Age of its ReplicaSet, as `kubectl get` shows it.
    pub age: String,
    pub images: Vec<String>,
    pub change_cause: Option<String>,
    /// Whether the Deployment uses this pod template now.
    pub current: bool,
}

/// The revision to propose: the latest that is not in use.
pub fn previous_revision(revisions: &[RolloutRevision]) -> Option<i64> {
    revisions
        .iter()
        .filter(|revision| !revision.current)
        .map(|revision| revision.number)
        .max()
}

/// Performs `action` on `object`.
pub async fn run(
    kubeconfig: Option<&Path>,
    context: &str,
    object: &ObjectRef,
    action: ObjectAction,
) -> Result<ActionOutcome, CoreError> {
    with_deadline(
        "the action did not finish within 30s; it may still have been applied",
        async {
            let client = connect(kubeconfig, context).await?;
            run_with(client, object, action).await
        },
    )
    .await
}

/// Lists the revisions a Deployment can go back to, the latest first.
pub async fn fetch_revisions(
    kubeconfig: Option<&Path>,
    context: &str,
    object: &ObjectRef,
) -> Result<Vec<RolloutRevision>, CoreError> {
    with_deadline("reading the revisions took more than 30s", async {
        let client = connect(kubeconfig, context).await?;
        let target = Target::new(client, object)?;
        let deployment = target.get().await?;
        let sets = target.replica_sets(&deployment).await?;
        Ok(revisions(&deployment, &sets))
    })
    .await
}

pub(crate) async fn with_deadline<T>(
    message: &str,
    work: impl Future<Output = Result<T, CoreError>>,
) -> Result<T, CoreError> {
    tokio::time::timeout(TIMEOUT, work)
        .await
        .unwrap_or_else(|_| Err(CoreError::Timeout(message.to_owned())))
}

async fn connect(kubeconfig: Option<&Path>, context: &str) -> Result<Client, CoreError> {
    match kubeconfig {
        Some(path) => crate::session::connect_from(path, context).await,
        None => crate::session::connect(context).await,
    }
}

async fn run_with(
    client: Client,
    object: &ObjectRef,
    action: ObjectAction,
) -> Result<ActionOutcome, CoreError> {
    let allowed: &[&str] = match action {
        ObjectAction::Restart => &["nav-deployments", "nav-statefulsets", "nav-daemonsets"],
        ObjectAction::Rollback { .. }
        | ObjectAction::PauseRollout
        | ObjectAction::ResumeRollout => &["nav-deployments"],
        ObjectAction::SuspendCronJob
        | ObjectAction::ResumeCronJob
        | ObjectAction::TriggerCronJob => &["nav-cronjobs"],
        ObjectAction::Cordon | ObjectAction::Uncordon => &["nav-nodes"],
    };
    if !allowed.contains(&object.title_key) {
        return Err(CoreError::Invalid(format!(
            "this action does not apply to `{}`",
            object.title_key
        )));
    }
    let target = Target::new(client, object)?;
    match action {
        ObjectAction::Restart => {
            let current = target.get().await?;
            refuse_paused(&current, "restarting")?;
            target.patch(restart_patch(Timestamp::now())).await
        }
        ObjectAction::Rollback { revision } => target.roll_back(revision).await,
        ObjectAction::PauseRollout => target.patch(json!({"spec": {"paused": true}})).await,
        ObjectAction::ResumeRollout => target.patch(json!({"spec": {"paused": false}})).await,
        ObjectAction::SuspendCronJob => target.patch(json!({"spec": {"suspend": true}})).await,
        ObjectAction::ResumeCronJob => target.patch(json!({"spec": {"suspend": false}})).await,
        ObjectAction::TriggerCronJob => target.trigger().await,
        ObjectAction::Cordon => target.patch(json!({"spec": {"unschedulable": true}})).await,
        // The API server omits the field of a schedulable node, and so does kubectl.
        ObjectAction::Uncordon => target.patch(json!({"spec": {"unschedulable": null}})).await,
    }
}

/// Cordons `node` with the client of a drain.
pub(crate) async fn cordon(client: Client, node: &ObjectRef) -> Result<ActionOutcome, CoreError> {
    run_with(client, node, ObjectAction::Cordon).await
}

/// An [`ObjectRef`] with the API that serves it.
struct Target<'a> {
    client: Client,
    def: ResourceDef,
    api: Api<DynamicObject>,
    object: &'a ObjectRef,
}

impl<'a> Target<'a> {
    fn new(client: Client, object: &'a ObjectRef) -> Result<Self, CoreError> {
        let def = known_def(object.title_key)?;
        Ok(Self {
            api: dynamic_api(client.clone(), def, object.namespace.as_deref())?,
            client,
            def,
            object,
        })
    }

    fn error(&self, error: kube::Error, verb: &str, def: &ResourceDef) -> CoreError {
        let message = request_error_message(
            &error,
            verb,
            &resource_name(def),
            self.object.namespace.as_deref(),
        );
        CoreError::from_kube_with(&error, message)
    }

    /// Reads the object, refusing one that replaced the object the user chose.
    async fn get(&self) -> Result<Value, CoreError> {
        let current = self
            .api
            .get(&self.object.name)
            .await
            .map_err(|error| self.error(error, "get", &self.def))?;
        if self.object.uid.is_some() && current.metadata.uid != self.object.uid {
            return Err(CoreError::Invalid(format!(
                "{} `{}` was deleted and created again; nothing was changed",
                self.def.kind, self.object.name
            )));
        }
        to_value(&current)
    }

    async fn send_patch(&self, mut patch: Value) -> Result<DynamicObject, kube::Error> {
        if let (Some(uid), Some(patch)) = (&self.object.uid, patch.as_object_mut()) {
            // The API server answers with a conflict when the UID differs.
            let metadata = patch.entry("metadata").or_insert_with(|| json!({}));
            if let Some(metadata) = metadata.as_object_mut() {
                metadata.insert("uid".to_owned(), uid.as_str().into());
            }
        }
        self.api
            .patch(
                &self.object.name,
                &PatchParams::default(),
                &Patch::Merge(patch),
            )
            .await
    }

    async fn patch(&self, patch: Value) -> Result<ActionOutcome, CoreError> {
        let stored = self
            .send_patch(patch)
            .await
            .map_err(|error| self.error(error, "patch", &self.def))?;
        Ok(self.changed(stored))
    }

    fn changed(&self, stored: DynamicObject) -> ActionOutcome {
        ActionOutcome {
            row: Some(row_from_object(&self.def, stored)),
            created: None,
        }
    }

    async fn replica_sets(&self, deployment: &Value) -> Result<Vec<Value>, CoreError> {
        let def = known_def("nav-replicasets")?;
        let selector: LabelSelector = deployment
            .pointer("/spec/selector")
            .cloned()
            .and_then(|selector| serde_json::from_value(selector).ok())
            .ok_or_else(|| CoreError::Invalid("the Deployment has no valid selector".to_owned()))?;
        let selector = Selector::try_from(selector)
            .map_err(|error| CoreError::Invalid(format!("invalid selector: {error}")))?;
        let api = dynamic_api(self.client.clone(), def, self.object.namespace.as_deref())?;
        let sets = api
            .list(&ListParams::default().labels_from(&selector))
            .await
            .map_err(|error| self.error(error, "list", &def))?;
        sets.items.iter().map(to_value).collect()
    }

    async fn roll_back(&self, revision: Option<i64>) -> Result<ActionOutcome, CoreError> {
        let mut attempt = 1;
        loop {
            let deployment = self.get().await?;
            refuse_paused(&deployment, "rolling back")?;
            let sets = self.replica_sets(&deployment).await?;
            let patch = rollback_patch(&deployment, &sets, revision)?;
            match self.send_patch(patch).await {
                Ok(stored) => return Ok(self.changed(stored)),
                Err(kube::Error::Api(status))
                    if status.is_conflict() && attempt < CONFLICT_ATTEMPTS =>
                {
                    attempt += 1;
                }
                Err(error) => return Err(self.error(error, "patch", &self.def)),
            }
        }
    }

    async fn trigger(&self) -> Result<ActionOutcome, CoreError> {
        let def = known_def("nav-jobs")?;
        let job = job_from_cron_job(&self.get().await?)?;
        let job: DynamicObject = serde_json::from_value(job)
            .map_err(|error| CoreError::Invalid(format!("invalid Job template: {error}")))?;
        let created = dynamic_api(self.client.clone(), def, self.object.namespace.as_deref())?
            .create(&PostParams::default(), &job)
            .await
            .map_err(|error| self.error(error, "create", &def))?;
        Ok(ActionOutcome {
            row: None,
            created: created.metadata.name.map(|name| ResourceLink {
                title_key: def.title_key,
                namespace: created.metadata.namespace,
                name,
            }),
        })
    }
}

fn known_def(title_key: &'static str) -> Result<ResourceDef, CoreError> {
    resource_def(title_key)
        .ok_or_else(|| CoreError::Invalid(format!("resource `{title_key}` is not supported")))
}

fn to_value(object: &DynamicObject) -> Result<Value, CoreError> {
    serde_json::to_value(object)
        .map_err(|error| CoreError::Invalid(format!("invalid resource object: {error}")))
}

/// The name RBAC rules and kubectl use, such as `jobs.batch`.
fn resource_name(def: &ResourceDef) -> String {
    if def.group.is_empty() {
        def.plural.to_owned()
    } else {
        format!("{}.{}", def.plural, def.group)
    }
}

/// Names the permission that a refused request needs; other errors keep their text.
pub(crate) fn request_error_message(
    error: &kube::Error,
    verb: &str,
    resource: &str,
    namespace: Option<&str>,
) -> String {
    let kube::Error::Api(status) = error else {
        return error.to_string();
    };
    if !status.is_forbidden() {
        return error.to_string();
    }
    let scope = match namespace {
        Some(namespace) => format!("in namespace \"{namespace}\""),
        None => "in the whole cluster".to_owned(),
    };
    let hint =
        format!("Forbidden: the verb \"{verb}\" on \"{resource}\" {scope} is required (RBAC).");
    match status.message.trim() {
        "" => hint,
        detail => format!("{hint} Server: {detail}"),
    }
}

fn flag(raw: &Value, pointer: &str) -> bool {
    raw.pointer(pointer).and_then(Value::as_bool) == Some(true)
}

fn refuse_paused(raw: &Value, doing: &str) -> Result<(), CoreError> {
    if flag(raw, "/spec/paused") {
        return Err(CoreError::Invalid(format!(
            "the rollout is paused; resume it before {doing}"
        )));
    }
    Ok(())
}

fn restart_patch(now: Timestamp) -> Value {
    let now = now.strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
    json!({"spec": {"template": {"metadata": {"annotations": {RESTARTED_AT: now}}}}})
}

fn annotation<'a>(raw: &'a Value, key: &str) -> Option<&'a str> {
    raw.get("metadata")?.get("annotations")?.get(key)?.as_str()
}

fn owned_by(raw: &Value, owner: &Value) -> bool {
    let Some(uid) = owner.pointer("/metadata/uid").and_then(Value::as_str) else {
        return false;
    };
    raw.pointer("/metadata/ownerReferences")
        .and_then(Value::as_array)
        .is_some_and(|owners| {
            owners.iter().any(|owner| {
                owner.get("controller").and_then(Value::as_bool) == Some(true)
                    && owner.get("uid").and_then(Value::as_str) == Some(uid)
            })
        })
}

/// The pod template of a Deployment or ReplicaSet without the label that the Deployment
/// controller adds to those of its ReplicaSets.
fn template(raw: &Value) -> Option<Value> {
    let mut template = raw.pointer("/spec/template")?.clone();
    if let Some(labels) = template
        .pointer_mut("/metadata/labels")
        .and_then(Value::as_object_mut)
    {
        labels.remove(TEMPLATE_HASH);
    }
    Some(template)
}

/// The ReplicaSets of `deployment` with their revision, the latest first.
fn owned_revisions<'a>(deployment: &Value, sets: &'a [Value]) -> Vec<(i64, &'a Value)> {
    let mut owned: Vec<(i64, &Value)> = sets
        .iter()
        .filter(|set| owned_by(set, deployment))
        .filter_map(|set| Some((annotation(set, REVISION)?.parse().ok()?, set)))
        .collect();
    owned.sort_by_key(|(number, _)| std::cmp::Reverse(*number));
    owned
}

fn revisions(deployment: &Value, sets: &[Value]) -> Vec<RolloutRevision> {
    let current = template(deployment);
    owned_revisions(deployment, sets)
        .into_iter()
        .map(|(number, set)| {
            let images = set
                .pointer("/spec/template/spec/containers")
                .and_then(Value::as_array)
                .map(|containers| {
                    containers
                        .iter()
                        .filter_map(|container| container.get("image")?.as_str())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            RolloutRevision {
                number,
                age: age_at(set, &["metadata", "creationTimestamp"]),
                images,
                change_cause: annotation(set, CHANGE_CAUSE).map(str::to_owned),
                current: template(set) == current,
            }
        })
        .collect()
}

/// The merge patch that gives `deployment` the template and annotations of a revision, as
/// `kubectl rollout undo` does. It only applies to the version that was read.
fn rollback_patch(
    deployment: &Value,
    sets: &[Value],
    revision: Option<i64>,
) -> Result<Value, CoreError> {
    let owned = owned_revisions(deployment, sets);
    let (number, set) = match revision {
        Some(wanted) => owned
            .iter()
            .find(|(number, _)| *number == wanted)
            .ok_or_else(|| CoreError::Invalid(format!("revision {wanted} no longer exists")))?,
        None => owned
            .get(1)
            .ok_or_else(|| CoreError::Invalid("there is no previous revision".to_owned()))?,
    };
    let (Some(from), Some(to)) = (template(deployment), template(set)) else {
        return Err(CoreError::Invalid(format!(
            "revision {number} has no pod template"
        )));
    };
    if from == to {
        return Err(CoreError::Invalid(format!(
            "the Deployment already uses the pod template of revision {number}"
        )));
    }
    // Compared with the stored template, so that a hash label left in it is removed.
    let template = merge_diff(&deployment["spec"]["template"], &to);
    let mut metadata = Map::new();
    if let Some(version) = deployment.pointer("/metadata/resourceVersion") {
        metadata.insert("resourceVersion".to_owned(), version.clone());
    }
    let annotations = |raw: &Value| {
        raw.pointer("/metadata/annotations")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let from = annotations(deployment);
    let of_deployment = |key: &String| DEPLOYMENT_ANNOTATIONS.contains(&key.as_str());
    let mut to = from.clone();
    to.retain(|key, _| of_deployment(key));
    to.extend(
        annotations(set)
            .into_iter()
            .filter(|(key, _)| !of_deployment(key)),
    );
    if let Some(diff) = merge_diff(&Value::Object(from), &Value::Object(to)) {
        metadata.insert("annotations".to_owned(), diff);
    }
    Ok(json!({"metadata": metadata, "spec": {"template": template}}))
}

/// The JSON merge patch (RFC 7386) that turns `from` into `to`, or `None` when they match.
fn merge_diff(from: &Value, to: &Value) -> Option<Value> {
    if from == to {
        return None;
    }
    let (Value::Object(from), Value::Object(to)) = (from, to) else {
        return Some(to.clone());
    };
    let mut patch = Map::new();
    for key in from.keys().filter(|key| !to.contains_key(*key)) {
        patch.insert(key.clone(), Value::Null);
    }
    for (key, value) in to {
        let change = match from.get(key) {
            Some(old) => merge_diff(old, value),
            None => Some(value.clone()),
        };
        if let Some(change) = change {
            patch.insert(key.clone(), change);
        }
    }
    Some(Value::Object(patch))
}

/// The Job that `kubectl create job --from=cronjob/<name>` creates, with a name chosen by
/// the API server.
fn job_from_cron_job(cron_job: &Value) -> Result<Value, CoreError> {
    let text = |pointer: &str| cron_job.pointer(pointer).and_then(Value::as_str);
    let (Some(name), Some(uid)) = (text("/metadata/name"), text("/metadata/uid")) else {
        return Err(CoreError::Invalid(
            "the Cron Job has no name or UID".to_owned(),
        ));
    };
    let spec = cron_job
        .pointer("/spec/jobTemplate/spec")
        .ok_or_else(|| CoreError::Invalid("the Cron Job has no Job template".to_owned()))?;
    let mut annotations = Map::new();
    annotations.insert(INSTANTIATE.to_owned(), "manual".into());
    if let Some(own) = cron_job
        .pointer("/spec/jobTemplate/metadata/annotations")
        .and_then(Value::as_object)
    {
        annotations.extend(own.clone());
    }
    // The API server keeps 58 characters of the prefix before its random suffix.
    let prefix: String = name.chars().take(50).collect();
    let mut metadata = json!({
        "generateName": format!("{}-manual-", prefix.trim_end_matches(['-', '.'])),
        "annotations": annotations,
        "ownerReferences": [{
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "name": name,
            "uid": uid,
            "controller": true
        }]
    });
    for (key, pointer) in [
        ("namespace", "/metadata/namespace"),
        ("labels", "/spec/jobTemplate/metadata/labels"),
    ] {
        if let Some(value) = cron_job.pointer(pointer) {
            metadata[key] = value.clone();
        }
    }
    Ok(json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": metadata,
        "spec": spec
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Applies a merge patch the way the API server does.
    fn merge(target: &mut Value, patch: &Value) {
        let Value::Object(patch) = patch else {
            *target = patch.clone();
            return;
        };
        if !target.is_object() {
            *target = json!({});
        }
        let target = target.as_object_mut().expect("object");
        for (key, value) in patch {
            if value.is_null() {
                target.remove(key);
            } else {
                merge(target.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
    }

    fn deployment() -> Value {
        json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "web",
                "namespace": "shop",
                "uid": "deploy-uid",
                "resourceVersion": "42",
                "annotations": {
                    REVISION: "3",
                    CHANGE_CAUSE: "third",
                    "only-now": "x"
                }
            },
            "spec": {
                "selector": {"matchLabels": {"app": "web"}},
                "template": {
                    "metadata": {"labels": {"app": "web", "extra": "yes"}},
                    "spec": {
                        "containers": [{"name": "web", "image": "web:3"}],
                        "nodeSelector": {"disk": "ssd"}
                    }
                }
            }
        })
    }

    fn replica_set(revision: &str, image: &str, owner: &str) -> Value {
        json!({
            "metadata": {
                "name": format!("web-{revision}"),
                "annotations": {
                    REVISION: revision,
                    "deployment.kubernetes.io/desired-replicas": "9",
                    CHANGE_CAUSE: format!("change {revision}")
                },
                "ownerReferences": [{"uid": owner, "controller": true}]
            },
            "spec": {
                "template": {
                    "metadata": {"labels": {"app": "web", TEMPLATE_HASH: "abc"}},
                    "spec": {"containers": [{"name": "web", "image": image}]}
                }
            }
        })
    }

    fn current_set() -> Value {
        let mut set = replica_set("3", "web:3", "deploy-uid");
        set["spec"]["template"] = deployment()["spec"]["template"].clone();
        set["spec"]["template"]["metadata"]["labels"][TEMPLATE_HASH] = "def".into();
        set
    }

    fn sets() -> Vec<Value> {
        vec![
            replica_set("1", "web:1", "deploy-uid"),
            current_set(),
            replica_set("2", "web:2", "deploy-uid"),
            replica_set("7", "other:7", "other-uid"),
            replica_set("not a number", "web:0", "deploy-uid"),
        ]
    }

    #[test]
    fn actions_follow_the_kind_and_state() {
        use ObjectAction::*;
        let idle = json!({"spec": {}});
        let paused = json!({"spec": {"paused": true, "suspend": true}});
        let cordoned = json!({"spec": {"unschedulable": true}});
        let rollback = Rollback { revision: None };
        for (key, raw, expected) in [
            (
                "nav-deployments",
                &idle,
                vec![Restart, rollback, PauseRollout],
            ),
            (
                "nav-deployments",
                &paused,
                vec![Restart, rollback, ResumeRollout],
            ),
            ("nav-statefulsets", &idle, vec![Restart]),
            ("nav-daemonsets", &idle, vec![Restart]),
            ("nav-cronjobs", &idle, vec![TriggerCronJob, SuspendCronJob]),
            ("nav-cronjobs", &paused, vec![TriggerCronJob, ResumeCronJob]),
            ("nav-nodes", &idle, vec![Cordon]),
            ("nav-nodes", &cordoned, vec![Uncordon]),
            ("nav-replicasets", &idle, vec![]),
        ] {
            assert_eq!(ObjectAction::offered(key, raw), expected, "{key}");
        }
        assert!(Restart.blocked_by_pause(&paused) && rollback.blocked_by_pause(&paused));
        assert!(!ResumeRollout.blocked_by_pause(&paused) && !Restart.blocked_by_pause(&idle));
    }

    #[test]
    fn a_restart_only_sets_the_kubectl_annotation() {
        let now: Timestamp = "2026-09-01T10:20:30.987Z".parse().expect("time");
        assert_eq!(
            restart_patch(now),
            json!({"spec": {"template": {"metadata": {"annotations": {
                "kubectl.kubernetes.io/restartedAt": "2026-09-01T10:20:30Z"
            }}}}})
        );
    }

    #[test]
    fn revisions_come_from_the_owned_replica_sets() {
        let found = revisions(&deployment(), &sets());
        let numbers: Vec<_> = found.iter().map(|found| found.number).collect();
        assert_eq!(numbers, [3, 2, 1]);
        assert_eq!(found[1].images, ["web:2"]);
        assert_eq!(found[1].change_cause.as_deref(), Some("change 2"));
        assert!(found[0].current && !found[1].current && !found[2].current);
        assert_eq!(previous_revision(&found), Some(2));
        assert_eq!(previous_revision(&found[..1]), None);
    }

    #[test]
    fn a_rollback_restores_the_template_without_the_hash_label() {
        let mut rolled_back = deployment();
        let patch = rollback_patch(&rolled_back, &sets(), Some(1)).expect("patch");
        assert_eq!(patch["metadata"]["resourceVersion"], "42");
        merge(&mut rolled_back, &patch);
        assert_eq!(
            rolled_back["spec"]["template"],
            json!({
                "metadata": {"labels": {"app": "web"}},
                "spec": {"containers": [{"name": "web", "image": "web:1"}]}
            })
        );
        assert_eq!(
            rolled_back["metadata"]["annotations"],
            json!({REVISION: "3", CHANGE_CAUSE: "change 1"})
        );
        assert_eq!(
            rolled_back["spec"]["selector"],
            deployment()["spec"]["selector"]
        );
    }

    #[test]
    fn a_rollback_removes_a_hash_label_left_in_the_deployment() {
        let mut stale = deployment();
        stale["spec"]["template"]["metadata"]["labels"][TEMPLATE_HASH] = "def".into();
        let error = rollback_patch(&stale, &sets(), Some(3)).expect_err("refused");
        assert!(error.to_string().contains("already uses"), "{error}");
        let patch = rollback_patch(&stale, &sets(), Some(1)).expect("patch");
        merge(&mut stale, &patch);
        assert_eq!(
            stale["spec"]["template"]["metadata"]["labels"],
            json!({"app": "web"})
        );
    }

    #[test]
    fn a_rollback_picks_the_previous_revision_or_explains_why_not() {
        let patch = rollback_patch(&deployment(), &sets(), None).expect("patch");
        let containers = &patch["spec"]["template"]["spec"]["containers"];
        assert_eq!(containers[0]["image"], "web:2");
        for (sets, revision, expected) in [
            (sets(), Some(3), "already uses"),
            (sets(), Some(7), "no longer exists"),
            (vec![current_set()], None, "no previous revision"),
        ] {
            let error = rollback_patch(&deployment(), &sets, revision).expect_err("refused");
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    fn cron_job(name: &str) -> Value {
        json!({
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {"name": name, "namespace": "shop", "uid": "cron-uid"},
            "spec": {
                "suspend": true,
                "jobTemplate": {
                    "metadata": {"labels": {"app": "report"}, "annotations": {"note": "kept"}},
                    "spec": {"backoffLimit": 2, "template": {"spec": {"containers": []}}}
                }
            }
        })
    }

    #[test]
    fn a_triggered_job_has_the_kubectl_metadata() {
        assert_eq!(
            job_from_cron_job(&cron_job("report")).expect("job"),
            json!({
                "apiVersion": "batch/v1",
                "kind": "Job",
                "metadata": {
                    "generateName": "report-manual-",
                    "namespace": "shop",
                    "labels": {"app": "report"},
                    "annotations": {
                        "cronjob.kubernetes.io/instantiate": "manual",
                        "note": "kept"
                    },
                    "ownerReferences": [{
                        "apiVersion": "batch/v1",
                        "kind": "CronJob",
                        "name": "report",
                        "uid": "cron-uid",
                        "controller": true
                    }]
                },
                "spec": {"backoffLimit": 2, "template": {"spec": {"containers": []}}}
            })
        );
        let long = job_from_cron_job(&cron_job(&format!("{}-tail", "a".repeat(49)))).expect("job");
        let prefix = long["metadata"]["generateName"].as_str().expect("prefix");
        assert_eq!(prefix, format!("{}-manual-", "a".repeat(49)));
        assert!(job_from_cron_job(&json!({"metadata": {"name": "x"}})).is_err());
    }

    type Requests = Arc<Mutex<Vec<(String, String, Value)>>>;

    /// A client whose server answers each request with the next of `answers`, and the
    /// requests it got.
    fn server(answers: Vec<(u16, Value)>) -> (Client, Requests) {
        let requests = Requests::default();
        let seen = Arc::clone(&requests);
        let answers = Arc::new(Mutex::new(answers.into_iter()));
        let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let seen = Arc::clone(&seen);
            let answers = Arc::clone(&answers);
            async move {
                let (parts, body) = request.into_parts();
                let body = body.collect_bytes().await.expect("body");
                seen.lock().expect("requests").push((
                    parts.method.to_string(),
                    parts.uri.to_string(),
                    serde_json::from_slice(&body).unwrap_or_default(),
                ));
                let (code, answer) = answers.lock().expect("answers").next().expect("answer");
                let answer = kube::client::Body::from(answer.to_string().into_bytes());
                http::Response::builder().status(code).body(answer)
            }
        });
        (Client::new(service, "default"), requests)
    }

    fn object(title_key: &'static str, name: &str, uid: &str) -> ObjectRef {
        ObjectRef {
            title_key,
            namespace: Some("shop".to_owned()),
            name: name.to_owned(),
            uid: Some(uid.to_owned()),
        }
    }

    fn failure(code: u16, reason: &str) -> (u16, Value) {
        let status = json!({
            "kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
            "message": "the server says no", "reason": reason, "code": code
        });
        (code, status)
    }

    #[tokio::test]
    async fn simple_actions_patch_the_chosen_object() {
        for (action, key, uid, patch) in [
            (
                ObjectAction::PauseRollout,
                "nav-deployments",
                "deploy-uid",
                json!({"metadata": {"uid": "deploy-uid"}, "spec": {"paused": true}}),
            ),
            (
                ObjectAction::ResumeRollout,
                "nav-deployments",
                "deploy-uid",
                json!({"metadata": {"uid": "deploy-uid"}, "spec": {"paused": false}}),
            ),
            (
                ObjectAction::SuspendCronJob,
                "nav-cronjobs",
                "cron-uid",
                json!({"metadata": {"uid": "cron-uid"}, "spec": {"suspend": true}}),
            ),
            (
                ObjectAction::ResumeCronJob,
                "nav-cronjobs",
                "cron-uid",
                json!({"metadata": {"uid": "cron-uid"}, "spec": {"suspend": false}}),
            ),
            (
                ObjectAction::Cordon,
                "nav-nodes",
                "node-uid",
                json!({"metadata": {"uid": "node-uid"}, "spec": {"unschedulable": true}}),
            ),
            (
                ObjectAction::Uncordon,
                "nav-nodes",
                "node-uid",
                json!({"metadata": {"uid": "node-uid"}, "spec": {"unschedulable": null}}),
            ),
        ] {
            let (client, requests) = server(vec![(200, deployment())]);
            let outcome = run_with(client, &object(key, "web", uid), action)
                .await
                .expect("done");
            assert_eq!(outcome.row.expect("row").name, "web");
            let requests = requests.lock().expect("requests");
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].0, "PATCH");
            assert_eq!(requests[0].2, patch);
        }
    }

    #[tokio::test]
    async fn a_rollback_reads_again_after_a_conflict() {
        let list = json!({"metadata": {}, "items": sets()});
        let (client, requests) = server(vec![
            (200, deployment()),
            (200, list.clone()),
            failure(409, "Conflict"),
            (200, deployment()),
            (200, list),
            (200, deployment()),
        ]);
        let target = object("nav-deployments", "web", "deploy-uid");
        let action = ObjectAction::Rollback { revision: Some(2) };
        run_with(client, &target, action).await.expect("done");
        let requests = requests.lock().expect("requests");
        let methods: Vec<_> = requests.iter().map(|request| request.0.as_str()).collect();
        assert_eq!(methods, ["GET", "GET", "PATCH", "GET", "GET", "PATCH"]);
        assert!(requests[1].1.contains("/namespaces/shop/replicasets?"));
        assert!(requests[1].1.contains("labelSelector=app%3Dweb"));
    }

    #[tokio::test]
    async fn triggering_creates_the_job_and_links_it() {
        let job = json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": {"name": "report-manual-x1y2z", "namespace": "shop"}
        });
        let (client, requests) = server(vec![(200, cron_job("report")), (201, job)]);
        let target = object("nav-cronjobs", "report", "cron-uid");
        let outcome = run_with(client, &target, ObjectAction::TriggerCronJob)
            .await
            .expect("done");
        assert_eq!(
            outcome.created,
            Some(ResourceLink {
                title_key: "nav-jobs",
                namespace: Some("shop".to_owned()),
                name: "report-manual-x1y2z".to_owned(),
            })
        );
        let requests = requests.lock().expect("requests");
        assert_eq!(requests[1].0, "POST");
        assert!(
            requests[1]
                .1
                .contains("/apis/batch/v1/namespaces/shop/jobs")
        );
    }

    #[tokio::test]
    async fn refused_requests_name_the_missing_permission() {
        let target = object("nav-cronjobs", "report", "cron-uid");
        let (client, _) = server(vec![(200, cron_job("report")), failure(403, "Forbidden")]);
        let error = run_with(client, &target, ObjectAction::TriggerCronJob)
            .await
            .expect_err("forbidden");
        assert!(matches!(error, CoreError::Forbidden(_)));
        let error = error.to_string();
        for part in [
            "\"create\"",
            "\"jobs.batch\"",
            "namespace \"shop\"",
            "the server says no",
        ] {
            assert!(error.contains(part), "{part} is missing from {error}");
        }
    }

    #[tokio::test]
    async fn paused_recreated_and_unsupported_objects_are_left_alone() {
        let mut paused = deployment();
        paused["spec"]["paused"] = true.into();
        let rollback = ObjectAction::Rollback { revision: None };
        for (answers, key, uid, action, expected) in [
            (
                vec![(200, paused.clone())],
                "nav-deployments",
                "deploy-uid",
                ObjectAction::Restart,
                "paused",
            ),
            (
                vec![(200, paused)],
                "nav-deployments",
                "deploy-uid",
                rollback,
                "paused",
            ),
            (
                vec![(200, deployment())],
                "nav-deployments",
                "old-uid",
                ObjectAction::Restart,
                "created again",
            ),
            (
                vec![],
                "nav-pods",
                "uid",
                ObjectAction::Restart,
                "does not apply",
            ),
        ] {
            let (client, requests) = server(answers);
            let error = run_with(client, &object(key, "web", uid), action)
                .await
                .expect_err("refused");
            assert!(error.to_string().contains(expected), "{error}");
            let requests = requests.lock().expect("requests");
            assert!(requests.iter().all(|request| request.0 == "GET"));
        }
    }
}
