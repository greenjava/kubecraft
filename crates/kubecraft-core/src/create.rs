//! Creating resources from YAML: parsing, kind and namespace resolution, server-side dry run
//! and creation.
//!
//! Objects are only ever created with `POST`, which the API server refuses for a name that is
//! already taken, so nothing here can overwrite an existing object.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use futures_util::{StreamExt, stream};
use kube::Client;
use kube::core::{GroupVersion, Status};
use kube::discovery::{ApiGroup, Scope, pinned_group, verbs};
use serde_json::Value;

use crate::actions::strip_create_fields;
use crate::edit::{denied_by_webhook, describe, is_rbac_denial, lacks_dry_run};
use crate::error::CoreError;
use crate::manifest::{Limits, parse_documents};
use crate::session::connect_without_retry;

/// Largest text accepted.
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// Most objects created from one text.
pub const MAX_OBJECTS: usize = 100;
const LIMITS: Limits = Limits {
    depth: 100,
    nodes: 200_000,
    string_bytes: 4 * MAX_TEXT_BYTES,
    strict_keys: true,
};

const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const CREATE_TIMEOUT: Duration = Duration::from_secs(60);
const PARALLEL_CHECKS: usize = 8;
/// How long the API server gets to serve a definition or fill a namespace it just stored.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);
const SETTLE_INTERVAL: Duration = Duration::from_millis(500);

/// A starting point offered in the editor: kind and YAML.
pub const TEMPLATES: &[(&str, &str)] = &[
    ("Deployment", include_str!("templates/deployment.yaml")),
    ("Service", include_str!("templates/service.yaml")),
    ("ConfigMap", include_str!("templates/configmap.yaml")),
    ("Secret", include_str!("templates/secret.yaml")),
    ("Ingress", include_str!("templates/ingress.yaml")),
    ("Job", include_str!("templates/job.yaml")),
    ("CronJob", include_str!("templates/cronjob.yaml")),
    ("Namespace", include_str!("templates/namespace.yaml")),
];

/// Something from the same text that has to be created first.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Need {
    Namespace(String),
    /// Name of a CustomResourceDefinition.
    Definition(String),
}

/// Why an object cannot be created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// An object with this name exists; it is left as it is.
    Exists,
    /// The same object comes earlier in the text.
    Duplicate,
    /// The API server does not serve this kind.
    UnknownKind,
    /// The API server could not tell whether it serves this kind.
    Discovery(String),
    /// Objects of this kind cannot be created.
    NotCreatable,
    MissingNamespace(String),
    /// RBAC denies the creation.
    Forbidden(String),
    /// Validation, admission or a quota refuses the object.
    Refused(String),
    /// The API server gave no verdict; trying again may work.
    Unavailable(String),
}

/// What is known about an object before creating it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Check {
    Accepted,
    /// It cannot be checked before something else from the same text exists.
    Waits(Need),
    Failed(Failure),
}

impl Check {
    /// Whether the text has to be corrected before anything is created.
    pub fn blocks(&self) -> bool {
        match self {
            Self::Accepted | Self::Waits(_) => false,
            Self::Failed(failure) => !matches!(failure, Failure::Exists | Failure::Unavailable(_)),
        }
    }
}

/// What happened to an object during the creation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing was sent, because of an earlier failure when it holds one.
    NotTried(Option<Need>),
    /// Holds the name given by the server.
    Created(String),
    Failed(Failure),
    /// The answer was lost, so the object may exist.
    Unknown(String),
}

/// Where objects of a kind are created.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Resource {
    plural: String,
    namespaced: bool,
    creatable: bool,
}

/// One object to create. It has no `Debug`: it may hold Secret values.
pub struct Item {
    /// The object as it is sent.
    pub object: Value,
    pub kind: String,
    /// Name, or the prefix of a generated name.
    pub name: String,
    pub generated_name: bool,
    /// `None` for a cluster-scoped object.
    pub namespace: Option<String>,
    pub check: Check,
    api: GroupVersion,
    resource: Option<Resource>,
    needs: Vec<Need>,
}

impl Item {
    /// Resource name as RBAC rules and `kubectl auth can-i` take it.
    pub fn permission(&self) -> String {
        let plural = self
            .resource
            .as_ref()
            .map_or_else(|| self.kind.to_lowercase(), |found| found.plural.clone());
        if self.api.group.is_empty() {
            plural
        } else {
            format!("{plural}.{}", self.api.group)
        }
    }

    /// The outcome known before anything is sent.
    pub fn initial_outcome(&self) -> Outcome {
        match &self.check {
            Check::Failed(failure) if self.check.blocks() || *failure == Failure::Exists => {
                Outcome::Failed(failure.clone())
            }
            _ => Outcome::NotTried(None),
        }
    }

    /// Whether sending the object again is useful and cannot create it twice. What its check
    /// refused is never sent.
    pub fn can_try(&self, outcome: &Outcome) -> bool {
        if self.check.blocks() {
            return false;
        }
        match outcome {
            Outcome::NotTried(_) => true,
            Outcome::Created(_) | Outcome::Failed(Failure::Exists) => false,
            Outcome::Failed(_) => true,
            Outcome::Unknown(_) => !self.generated_name,
        }
    }

    fn provides(&self) -> Option<Need> {
        match (self.api.group.as_str(), self.kind.as_str()) {
            ("", "Namespace") => Some(Need::Namespace(self.name.clone())),
            ("apiextensions.k8s.io", "CustomResourceDefinition") => {
                Some(Need::Definition(self.name.clone()))
            }
            _ => None,
        }
    }

    fn url(&self, resource: &Resource) -> String {
        let api = if self.api.group.is_empty() {
            format!("/api/{}", self.api.version)
        } else {
            format!("/apis/{}/{}", self.api.group, self.api.version)
        };
        match &self.namespace {
            Some(namespace) => format!("{api}/namespaces/{namespace}/{}", resource.plural),
            None => format!("{api}/{}", resource.plural),
        }
    }
}

/// Checked objects, in creation order, with the connection they were checked on. Creating
/// them goes through the same connection, so a kubeconfig changed since cannot redirect it.
pub struct Plan {
    client: Client,
    pub items: Vec<Item>,
}

impl Plan {
    /// Whether nothing blocks the creation and there is something to create.
    pub fn can_create(&self) -> bool {
        !self.items.iter().any(|item| item.check.blocks())
            && self
                .items
                .iter()
                .any(|item| item.can_try(&item.initial_outcome()))
    }
}

fn invalid(message: impl Into<String>) -> CoreError {
    CoreError::Invalid(message.into())
}

/// A DNS label, or a DNS subdomain when `dots` are allowed. Everything that ends up in a
/// request path goes through this.
fn is_dns_name(text: &str, dots: bool) -> bool {
    let max = if dots { 253 } else { 63 };
    text.len() <= max
        && text.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        })
        && (dots || !text.contains('.'))
}

/// Whether `name` can be the name of a namespace.
pub fn is_namespace_name(name: &str) -> bool {
    is_dns_name(name, false)
}

/// Splits a text into objects and checks what can be checked without a cluster. The items of
/// a `List` count as objects of their own.
pub fn parse_objects(text: &str) -> Result<Vec<Item>, CoreError> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(invalid(format!(
            "the text is larger than {} KiB; split it",
            MAX_TEXT_BYTES / 1024
        )));
    }
    let documents = parse_documents(text, &LIMITS, MAX_OBJECTS)
        .map_err(|error| invalid(format!("invalid YAML: {error}")))?;
    let mut items = Vec::new();
    for (number, document) in documents {
        add_objects(document, &format!("document {number}"), &mut items)?;
    }
    if items.is_empty() {
        return Err(invalid("the text holds no object"));
    }
    // A stable order: what others depend on first, the rest as written.
    items.sort_by_key(|item: &Item| match item.provides() {
        Some(Need::Namespace(_)) => 0,
        Some(Need::Definition(_)) => 1,
        None => 2,
    });
    Ok(items)
}

fn add_objects(mut value: Value, place: &str, items: &mut Vec<Item>) -> Result<(), CoreError> {
    let is_list = value.get("kind").and_then(Value::as_str) == Some("List")
        && value.get("apiVersion").and_then(Value::as_str) == Some("v1");
    if is_list {
        let Some(Value::Array(listed)) = value.get_mut("items").map(Value::take) else {
            return Err(invalid(format!("{place}: the List has no `items`")));
        };
        for (index, object) in listed.into_iter().enumerate() {
            add_objects(object, &format!("{place}, item {}", index + 1), items)?;
        }
        return Ok(());
    }
    if items.len() == MAX_OBJECTS {
        return Err(invalid(format!(
            "more than {MAX_OBJECTS} objects; split the text"
        )));
    }
    items.push(parse_object(value).map_err(|message| invalid(format!("{place}: {message}")))?);
    Ok(())
}

fn parse_object(mut object: Value) -> Result<Item, String> {
    if !object.is_object() {
        return Err("a Kubernetes object must be a YAML mapping".to_owned());
    }
    let text = |path: &str| -> Result<Option<String>, String> {
        match object.pointer(path) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) if text.is_empty() => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(format!(
                "`{}` must be a text",
                path.trim_start_matches('/').replace('/', ".")
            )),
        }
    };
    let api_version = text("/apiVersion")?.ok_or("`apiVersion` is missing")?;
    let kind = text("/kind")?.ok_or("`kind` is missing")?;
    let (group, version) = api_version.split_once('/').unwrap_or(("", &api_version));
    if !(is_dns_name(version, false) && (is_dns_name(group, true) || !api_version.contains('/'))) {
        return Err(format!("`{api_version}` is not a valid apiVersion"));
    }
    let api = GroupVersion::gv(group, version);
    let (name, generated_name) = match (text("/metadata/name")?, text("/metadata/generateName")?) {
        (Some(name), _) => (name, false),
        (None, Some(prefix)) => (prefix, true),
        (None, None) => return Err(format!("the {kind} has no `metadata.name`")),
    };
    let namespace = text("/metadata/namespace")?;
    if let Some(namespace) = &namespace
        && !is_namespace_name(namespace)
    {
        return Err(format!("`{namespace}` is not a valid namespace"));
    }
    strip_create_fields(&mut object);
    Ok(Item {
        object,
        kind,
        name,
        generated_name,
        namespace,
        check: Check::Accepted,
        api,
        resource: None,
        needs: Vec::new(),
    })
}

/// What discovery says about one API version.
enum Served {
    Kinds(BTreeMap<String, Resource>),
    /// The API version is not served.
    Nothing,
    Failed(String),
}

fn served_kinds(group: &ApiGroup, version: &str) -> BTreeMap<String, Resource> {
    let mut kinds: BTreeMap<String, Resource> = BTreeMap::new();
    for (resource, capabilities) in group.versioned_resources(version) {
        let found = Resource {
            plural: resource.plural,
            namespaced: capabilities.scope == Scope::Namespaced,
            creatable: capabilities
                .operations
                .iter()
                .any(|verb| verb == verbs::CREATE),
        };
        // Two resources can share a kind; the one that can be created is meant.
        if kinds
            .get(&resource.kind)
            .is_none_or(|known| !known.creatable)
        {
            kinds.insert(resource.kind, found);
        }
    }
    kinds
}

async fn discover(client: &Client, api: &GroupVersion) -> Served {
    match tokio::time::timeout(CHECK_TIMEOUT, pinned_group(client, api)).await {
        Ok(Ok(group)) => Served::Kinds(served_kinds(&group, &api.version)),
        Ok(Err(kube::Error::Api(status))) if status.code == 404 => Served::Nothing,
        Ok(Err(error)) => Served::Failed(describe(&error)),
        Err(_) => Served::Failed(no_answer(CHECK_TIMEOUT)),
    }
}

fn no_answer(after: Duration) -> String {
    format!("no answer within {} seconds", after.as_secs())
}

/// The kinds a CustomResourceDefinition of the same text adds to `api`.
fn defined_kind(definition: &Value, api: &GroupVersion) -> Option<(String, Resource)> {
    let spec = definition.get("spec")?;
    let text = |path: &str| spec.pointer(path).and_then(Value::as_str);
    let serves = |version: &Value| {
        version.get("name").and_then(Value::as_str) == Some(api.version.as_str())
            && version.get("served").and_then(Value::as_bool) == Some(true)
    };
    let plural = text("/names/plural").filter(|plural| is_dns_name(plural, false))?;
    (text("/group") == Some(api.group.as_str())
        && spec.get("versions")?.as_array()?.iter().any(serves))
    .then_some(())?;
    Some((
        text("/names/kind")?.to_owned(),
        Resource {
            plural: plural.to_owned(),
            namespaced: text("/scope") == Some("Namespaced"),
            creatable: true,
        },
    ))
}

/// Finds the resource and namespace of each item, and what it needs from the other ones.
fn resolve(
    items: &mut [Item],
    served: &BTreeMap<(String, String), Served>,
    default_namespace: &str,
) {
    let definitions: Vec<(String, Value)> = items
        .iter()
        .filter(|item| matches!(item.provides(), Some(Need::Definition(_))))
        .map(|item| (item.name.clone(), item.object.clone()))
        .collect();
    let namespaces: BTreeSet<String> = items
        .iter()
        .filter(|item| matches!(item.provides(), Some(Need::Namespace(_))))
        .map(|item| item.name.clone())
        .collect();
    let mut seen = BTreeSet::new();
    for item in items {
        let api = (item.api.group.clone(), item.api.version.clone());
        let known = served.get(&api);
        let mut resource = match known {
            Some(Served::Kinds(kinds)) => kinds.get(&item.kind).cloned(),
            _ => None,
        };
        if resource.is_none() && !matches!(known, Some(Served::Failed(_))) {
            for (name, definition) in &definitions {
                if let Some((kind, found)) = defined_kind(definition, &item.api)
                    && kind == item.kind
                {
                    item.needs.push(Need::Definition(name.clone()));
                    resource = Some(found);
                    break;
                }
            }
        }
        let Some(resource) = resource else {
            item.check = Check::Failed(match known {
                Some(Served::Failed(message)) => Failure::Discovery(message.clone()),
                _ => Failure::UnknownKind,
            });
            continue;
        };
        if let Some(metadata) = item
            .object
            .get_mut("metadata")
            .and_then(Value::as_object_mut)
        {
            if resource.namespaced {
                let namespace = item
                    .namespace
                    .get_or_insert_with(|| default_namespace.to_owned());
                metadata.insert("namespace".to_owned(), namespace.as_str().into());
                if namespaces.contains(namespace.as_str()) {
                    item.needs.push(Need::Namespace(namespace.clone()));
                }
            } else {
                item.namespace = None;
                metadata.remove("namespace");
            }
        }
        if !resource.creatable {
            item.check = Check::Failed(Failure::NotCreatable);
        } else if !item.generated_name
            && !seen.insert((
                item.api.group.clone(),
                item.kind.clone(),
                item.namespace.clone(),
                item.name.clone(),
            ))
        {
            item.check = Check::Failed(Failure::Duplicate);
        }
        item.resource = Some(resource);
    }
}

/// Connects, then resolves and dry-runs the objects without storing anything.
pub async fn prepare(
    kubeconfig: Option<&Path>,
    context: &str,
    items: Vec<Item>,
    default_namespace: &str,
) -> Result<Plan, CoreError> {
    let client = tokio::time::timeout(CHECK_TIMEOUT, connect_without_retry(kubeconfig, context))
        .await
        .map_err(|_| CoreError::Timeout(no_answer(CHECK_TIMEOUT)))??;
    prepare_with(client, items, default_namespace).await
}

async fn prepare_with(
    client: Client,
    mut items: Vec<Item>,
    default_namespace: &str,
) -> Result<Plan, CoreError> {
    if !is_namespace_name(default_namespace) {
        return Err(invalid(format!(
            "`{default_namespace}` is not a valid namespace"
        )));
    }
    let apis: BTreeSet<(String, String)> = items
        .iter()
        .map(|item| (item.api.group.clone(), item.api.version.clone()))
        .collect();
    let served = stream::iter(apis)
        .map(|api| {
            let client = client.clone();
            async move {
                let served = discover(&client, &GroupVersion::gv(&api.0, &api.1)).await;
                (api, served)
            }
        })
        .buffer_unordered(PARALLEL_CHECKS)
        .collect()
        .await;
    resolve(&mut items, &served, default_namespace);
    let items = stream::iter(items)
        .map(|mut item| {
            let client = client.clone();
            async move {
                if item.check == Check::Accepted {
                    item.check = check(&client, &item).await;
                }
                item
            }
        })
        .buffered(PARALLEL_CHECKS)
        .collect()
        .await;
    Ok(Plan { client, items })
}

async fn check(client: &Client, item: &Item) -> Check {
    if let Some(need) = item
        .needs
        .iter()
        .find(|need| matches!(need, Need::Definition(_)))
    {
        return Check::Waits(need.clone());
    }
    let failure = match tokio::time::timeout(CHECK_TIMEOUT, send(client, item, true)).await {
        Ok(Ok(_)) => return Check::Accepted,
        Ok(Err(error)) => classify(&error, item),
        Err(_) => Failure::Unavailable(no_answer(CHECK_TIMEOUT)),
    };
    match failure {
        Failure::MissingNamespace(namespace)
            if item.needs.contains(&Need::Namespace(namespace.clone())) =>
        {
            Check::Waits(Need::Namespace(namespace))
        }
        failure => Check::Failed(failure),
    }
}

/// Sends one object. Unknown fields are refused instead of being dropped by the server.
async fn send(client: &Client, item: &Item, dry_run: bool) -> Result<Value, kube::Error> {
    let url = item
        .resource
        .as_ref()
        .map(|resource| item.url(resource))
        .unwrap_or_default();
    let dry_run = if dry_run { "&dryRun=All" } else { "" };
    let body = serde_json::to_vec(&item.object).map_err(kube::Error::SerdeError)?;
    let request = http::Request::post(format!("{url}?fieldValidation=Strict{dry_run}"))
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(body)
        .map_err(kube::Error::HttpError)?;
    client.request(request).await
}

fn missing_namespace(status: &Status, item: &Item) -> bool {
    status
        .details
        .as_ref()
        .is_some_and(|details| details.kind == "namespaces")
        || item.namespace.as_ref().is_some_and(|namespace| {
            status
                .message
                .contains(&format!("namespaces \"{namespace}\" not found"))
        })
}

fn classify(error: &kube::Error, item: &Item) -> Failure {
    let message = describe(error);
    let kube::Error::Api(status) = error else {
        return Failure::Unavailable(message);
    };
    match (status.code, &item.namespace) {
        _ if denied_by_webhook(status) => Failure::Refused(message),
        _ if lacks_dry_run(status) => Failure::Unavailable(message),
        (403, _) if is_rbac_denial(status) => Failure::Forbidden(message),
        (404, Some(namespace)) if missing_namespace(status, item) => {
            Failure::MissingNamespace(namespace.clone())
        }
        // An object it refers to is missing, such as the role of a RoleBinding.
        (404, _) if status.message.contains("\" not found") => Failure::Refused(message),
        (404, _) => Failure::UnknownKind,
        (409, _) if status.reason == "AlreadyExists" && !item.generated_name => Failure::Exists,
        (400 | 403 | 405 | 413 | 422, _) => Failure::Refused(message),
        _ => Failure::Unavailable(message),
    }
}

/// Whether the API server is still catching up with something created just before. The object
/// was refused, so sending it again cannot create it twice.
fn is_settling(failure: &Failure, item: &Item) -> bool {
    item.needs.iter().any(|need| match need {
        Need::Definition(_) => *failure == Failure::UnknownKind,
        Need::Namespace(_) => matches!(
            failure,
            Failure::Refused(message) if message.contains("error looking up service account")
        ),
    })
}

/// Creates the items that can still be tried, one after the other, and reports each result.
///
/// `outcomes` holds one entry per item: the initial ones, or those of an earlier run to try
/// only what is left. An object whose namespace or definition could not be created is not
/// sent, and nothing more is sent once the connection fails.
pub async fn create(
    plan: &Plan,
    mut outcomes: Vec<Outcome>,
    mut report: impl FnMut(usize, &Outcome),
) -> Vec<Outcome> {
    let mut available: BTreeSet<Need> = BTreeSet::new();
    let mut unusable: BTreeSet<Need> = BTreeSet::new();
    let mut connected = true;
    for (index, item) in plan.items.iter().enumerate() {
        let Some(outcome) = outcomes.get_mut(index) else {
            break;
        };
        if item.can_try(outcome) {
            let missing = item
                .needs
                .iter()
                .find(|need| !available.contains(*need) || unusable.contains(*need));
            *outcome = if !connected {
                Outcome::NotTried(None)
            } else if let Some(need) = missing {
                Outcome::NotTried(Some(need.clone()))
            } else {
                let (outcome, lost) = create_one(&plan.client, item, SETTLE_TIMEOUT).await;
                connected = !lost;
                outcome
            };
            report(index, outcome);
        }
        match outcome {
            Outcome::Created(_) | Outcome::Failed(Failure::Exists) => {
                available.extend(item.provides());
            }
            // The definition never became usable; its other objects need not wait as long.
            Outcome::Failed(Failure::UnknownKind) => unusable.extend(
                item.needs
                    .iter()
                    .filter(|need| matches!(need, Need::Definition(_)))
                    .cloned(),
            ),
            _ => {}
        }
    }
    outcomes
}

/// Returns the outcome and whether the connection was lost.
async fn create_one(client: &Client, item: &Item, settle: Duration) -> (Outcome, bool) {
    let deadline = tokio::time::Instant::now() + settle;
    loop {
        let error = match tokio::time::timeout(CREATE_TIMEOUT, send(client, item, false)).await {
            Ok(Ok(stored)) => {
                let name = stored.pointer("/metadata/name").and_then(Value::as_str);
                return (
                    Outcome::Created(name.unwrap_or(&item.name).to_owned()),
                    false,
                );
            }
            Ok(Err(error)) => error,
            Err(_) => return (Outcome::Unknown(no_answer(CREATE_TIMEOUT)), true),
        };
        match &error {
            // The server can fail after it stored the object.
            kube::Error::Api(status) if status.code >= 500 && !denied_by_webhook(status) => {
                return (Outcome::Unknown(describe(&error)), false);
            }
            kube::Error::Api(_) => {}
            _ => return (Outcome::Unknown(describe(&error)), true),
        }
        let failure = classify(&error, item);
        if !is_settling(&failure, item) || tokio::time::Instant::now() >= deadline {
            return (Outcome::Failed(failure), false);
        }
        tokio::time::sleep(SETTLE_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const CONFIG: &str = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: cfg\n";
    const NAMESPACE: &str = "apiVersion: v1\nkind: Namespace\nmetadata:\n  name: shop\n";
    const WIDGET: &str =
        "apiVersion: example.test/v1\nkind: Widget\nmetadata:\n  name: w\n  namespace: app\n";
    const WIDGETS: &str = "apiVersion: apiextensions.k8s.io/v1
kind: CustomResourceDefinition
metadata:
  name: widgets.example.test
spec:
  group: example.test
  scope: Namespaced
  names: {plural: widgets, kind: Widget}
  versions:
  - {name: v1, served: true, storage: true}
";

    fn status(code: u16, reason: &str, message: &str) -> (u16, Value) {
        (
            code,
            json!({
                "kind": "Status", "apiVersion": "v1", "status": "Failure",
                "reason": reason, "message": message, "code": code
            }),
        )
    }

    fn not_served() -> (u16, Value) {
        status(
            404,
            "NotFound",
            "the server could not find the requested resource",
        )
    }

    fn exists() -> (u16, Value) {
        status(409, "AlreadyExists", "configmaps \"cfg\" already exists")
    }

    fn resources(api: &str, kinds: &[(&str, &str, bool, &str)]) -> (u16, Value) {
        let resources: Vec<_> = kinds
            .iter()
            .map(|(name, kind, namespaced, verb)| {
                json!({
                    "name": name, "singularName": "", "kind": kind,
                    "namespaced": namespaced, "verbs": [verb]
                })
            })
            .collect();
        (
            200,
            json!({"kind": "APIResourceList", "groupVersion": api, "resources": resources}),
        )
    }

    /// Answers of discovery for the kinds the tests use.
    fn discovery(path: &str) -> (u16, Value) {
        match path {
            "/api/v1" => resources(
                "v1",
                &[
                    ("configmaps", "ConfigMap", true, "create"),
                    ("pods", "Pod", true, "create"),
                    ("namespaces", "Namespace", false, "create"),
                    ("namespaces/finalize", "Namespace", false, "update"),
                    ("componentstatuses", "ComponentStatus", false, "list"),
                ],
            ),
            "/apis/apiextensions.k8s.io/v1" => resources(
                "apiextensions.k8s.io/v1",
                &[(
                    "customresourcedefinitions",
                    "CustomResourceDefinition",
                    false,
                    "create",
                )],
            ),
            _ => not_served(),
        }
    }

    type Seen = Arc<Mutex<Vec<(String, Value)>>>;

    /// Serves `answer(path and query, body)` and records the objects that were posted.
    async fn server(
        answer: impl Fn(&str, &Value) -> (u16, Value) + Send + Sync + 'static,
    ) -> (Client, Seen) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let uri = format!("http://{}", listener.local_addr().expect("address"));
        // The client is the one the app uses, which must not repeat requests on its own.
        let kubeconfig = tempfile::NamedTempFile::new().expect("kubeconfig");
        let text = json!({
            "apiVersion": "v1", "kind": "Config",
            "clusters": [{"name": "test", "cluster": {"server": uri}}],
            "users": [{"name": "test", "user": {}}],
            "contexts": [{"name": "test", "context": {"cluster": "test", "user": "test"}}],
        });
        std::fs::write(kubeconfig.path(), text.to_string()).expect("write");
        let client = connect_without_retry(Some(kubeconfig.path()), "test")
            .await
            .expect("client");
        let seen = Seen::default();
        let recorded = seen.clone();
        let answer = Arc::new(answer);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let recorded = recorded.clone();
                let answer = answer.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let (path, body) = loop {
                        let mut chunk = [0; 4096];
                        let read = socket.read(&mut chunk).await.expect("read");
                        if read == 0 {
                            return;
                        }
                        request.extend_from_slice(&chunk[..read]);
                        let text = String::from_utf8_lossy(&request);
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .map_or(0, |(_, value)| value.trim().parse().expect("length"));
                        if body.len() >= length {
                            let path = head.split(' ').nth(1).expect("path").to_owned();
                            break (path, body.to_owned());
                        }
                    };
                    let (code, reply) = if body.is_empty() {
                        discovery(&path)
                    } else {
                        let body: Value = serde_json::from_str(&body).expect("body");
                        let reply = answer(&path, &body);
                        recorded.lock().expect("lock").push((path, body));
                        reply
                    };
                    let reply = reply.to_string();
                    let head = format!(
                        "HTTP/1.1 {code} Answer\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        reply.len()
                    );
                    socket
                        .write_all(format!("{head}{reply}").as_bytes())
                        .await
                        .expect("write");
                    let _ = socket.shutdown().await;
                });
            }
        });
        (client, seen)
    }

    fn join(documents: &[&str]) -> String {
        documents.join("---\n")
    }

    async fn plan(client: Client, text: &str) -> Plan {
        prepare_with(client, parse_objects(text).expect("objects"), "app")
            .await
            .expect("plan")
    }

    fn checks(plan: &Plan) -> Vec<Check> {
        plan.items.iter().map(|item| item.check.clone()).collect()
    }

    async fn run(plan: &Plan, outcomes: Vec<Outcome>) -> Vec<Outcome> {
        let mut reported = outcomes.clone();
        let result = create(plan, outcomes, |index, outcome| {
            reported[index] = outcome.clone();
        })
        .await;
        assert_eq!(result, reported);
        result
    }

    fn initial(plan: &Plan) -> Vec<Outcome> {
        plan.items.iter().map(Item::initial_outcome).collect()
    }

    fn created(name: &str) -> Outcome {
        Outcome::Created(name.to_owned())
    }

    #[test]
    fn objects_are_split_and_what_others_need_comes_first() {
        let list = "apiVersion: v1\nkind: List\nitems:\n- {apiVersion: v1, kind: Pod, metadata: {name: a}}\n- {apiVersion: batch/v1, kind: Job, metadata: {generateName: b-}}\n";
        let text = join(&["# nothing\n", WIDGET, list, WIDGETS, NAMESPACE]);
        let items = parse_objects(&text).expect("objects");
        let names: Vec<_> = items.iter().map(|item| item.name.as_str()).collect();
        assert_eq!(names, ["shop", "widgets.example.test", "w", "a", "b-"]);
        assert!(items[4].generated_name);
    }

    #[test]
    fn server_owned_fields_are_dropped() {
        let text = format!("{CONFIG}  uid: u\n  resourceVersion: '4'\nstatus: {{}}\n");
        let items = parse_objects(&text).expect("objects");
        assert_eq!(
            items[0].object,
            json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "cfg"}})
        );
    }

    #[test]
    fn invalid_texts_are_refused_with_their_position() {
        for (text, expected) in [
            ("# empty\n".to_owned(), "no object"),
            (join(&[CONFIG, "- a\n"]), "document 2"),
            (join(&[CONFIG, "kind: Pod\n"]), "`apiVersion` is missing"),
            ("apiVersion: v1\nmetadata: {name: a}\n".to_owned(), "`kind`"),
            ("apiVersion: v1\nkind: Pod\n".to_owned(), "metadata.name"),
            (format!("{CONFIG}  name: again\n"), "set twice"),
            (
                format!("{CONFIG}  namespace: ../x\n"),
                "not a valid namespace",
            ),
            (CONFIG.replace("v1", "../v1"), "not a valid apiVersion"),
            (CONFIG.replace("v1", "a/b/c"), "not a valid apiVersion"),
            (CONFIG.replace("v1", "/v1"), "not a valid apiVersion"),
            (CONFIG.replace("cfg", "[1]"), "must be a text"),
            (vec![CONFIG; MAX_OBJECTS + 1].join("---\n"), "more than 100"),
            (
                format!("{CONFIG}data: {{a: {}}}\n", "x".repeat(MAX_TEXT_BYTES)),
                "larger than",
            ),
        ] {
            let Err(error) = parse_objects(&text) else {
                panic!("accepted, expected {expected}");
            };
            assert!(error.to_string().contains(expected), "{error}");
        }
        let item = "{apiVersion: v1, kind: Pod, metadata: {name: a}}";
        let list = format!(
            "apiVersion: v1\nkind: List\nitems: [{}]\n",
            vec![item; MAX_OBJECTS + 1].join(", ")
        );
        assert!(parse_objects(&list).is_err());
    }

    #[test]
    fn templates_are_valid_and_leave_the_namespace_open() {
        for (kind, text) in TEMPLATES {
            let items = parse_objects(text).expect(kind);
            assert_eq!(items.len(), 1, "{kind}");
            assert_eq!(items[0].kind, *kind);
            assert_eq!(items[0].namespace, None, "{kind}");
        }
    }

    #[tokio::test]
    async fn namespaces_come_from_the_manifest_then_from_the_selection() {
        let (client, seen) = server(|_, body| (201, body.clone())).await;
        let text = join(&[
            &format!("{NAMESPACE}  namespace: ignored\n"),
            CONFIG,
            &format!("{CONFIG}  namespace: other\n"),
        ]);
        let plan = plan(client, &text).await;
        assert!(checks(&plan).iter().all(|check| *check == Check::Accepted));
        assert!(plan.can_create());
        let namespaces: Vec<_> = plan
            .items
            .iter()
            .map(|item| item.namespace.as_deref())
            .collect();
        assert_eq!(namespaces, [None, Some("app"), Some("other")]);
        let mut seen = seen.lock().expect("lock").clone();
        seen.sort_by(|a, b| a.0.cmp(&b.0));
        let paths: Vec<_> = seen.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "/api/v1/namespaces/app/configmaps?fieldValidation=Strict&dryRun=All",
                "/api/v1/namespaces/other/configmaps?fieldValidation=Strict&dryRun=All",
                "/api/v1/namespaces?fieldValidation=Strict&dryRun=All",
            ]
        );
        assert_eq!(seen[0].1["metadata"]["namespace"], "app");
        assert!(seen[2].1["metadata"].get("namespace").is_none());
    }

    #[tokio::test]
    async fn kinds_are_resolved_before_anything_is_sent() {
        let (client, seen) = server(|_, body| (201, body.clone())).await;
        let status = CONFIG.replace("ConfigMap", "ComponentStatus");
        let unknown = CONFIG.replace("ConfigMap", "Nope");
        let plan = plan(client, &join(&[WIDGET, &status, &unknown, CONFIG, CONFIG])).await;
        assert_eq!(
            checks(&plan),
            [
                Check::Failed(Failure::UnknownKind),
                Check::Failed(Failure::NotCreatable),
                Check::Failed(Failure::UnknownKind),
                Check::Accepted,
                Check::Failed(Failure::Duplicate),
            ]
        );
        assert!(!plan.can_create());
        assert_eq!(seen.lock().expect("lock").len(), 1);
    }

    #[tokio::test]
    async fn objects_of_a_new_namespace_or_definition_wait_for_it() {
        let (client, _) = server(|path, body| {
            if path.contains("/namespaces/shop/") {
                status(404, "NotFound", "namespaces \"shop\" not found")
            } else {
                (201, body.clone())
            }
        })
        .await;
        let in_shop = format!("{CONFIG}  namespace: shop\n");
        let plan = plan(
            client.clone(),
            &join(&[WIDGET, &in_shop, WIDGETS, NAMESPACE]),
        )
        .await;
        assert_eq!(
            checks(&plan),
            [
                Check::Accepted,
                Check::Accepted,
                Check::Waits(Need::Definition("widgets.example.test".to_owned())),
                Check::Waits(Need::Namespace("shop".to_owned())),
            ]
        );
        assert!(plan.can_create());
        assert_eq!(plan.items[2].permission(), "widgets.example.test");

        let alone = self::plan(client, &in_shop).await;
        assert_eq!(
            checks(&alone),
            [Check::Failed(Failure::MissingNamespace("shop".to_owned()))]
        );
        assert!(!alone.can_create());
    }

    #[tokio::test]
    async fn existing_objects_are_reported_and_never_sent_again() {
        let (client, seen) = server(|_, body| {
            if body["metadata"]["name"] == "cfg" {
                exists()
            } else {
                (201, body.clone())
            }
        })
        .await;
        let other = CONFIG.replace("cfg", "new");
        let plan = plan(client, &join(&[CONFIG, &other])).await;
        assert_eq!(
            checks(&plan),
            [Check::Failed(Failure::Exists), Check::Accepted]
        );
        seen.lock().expect("lock").clear();
        let outcomes = run(&plan, initial(&plan)).await;
        assert_eq!(outcomes, [Outcome::Failed(Failure::Exists), created("new")]);
        let seen = seen.lock().expect("lock");
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].0,
            "/api/v1/namespaces/app/configmaps?fieldValidation=Strict"
        );
    }

    #[tokio::test]
    async fn a_name_taken_since_the_check_is_reported() {
        let (client, _) = server(|path, body| {
            if path.contains("dryRun") {
                (201, body.clone())
            } else {
                exists()
            }
        })
        .await;
        let plan = plan(client, CONFIG).await;
        let outcomes = run(&plan, initial(&plan)).await;
        assert_eq!(outcomes, [Outcome::Failed(Failure::Exists)]);
        assert!(!plan.items[0].can_try(&outcomes[0]));
    }

    #[tokio::test]
    async fn only_the_rest_is_retried_after_a_partial_failure() {
        let quota = Arc::new(Mutex::new(true));
        let full = quota.clone();
        let (client, seen) = server(move |path, body| {
            let refused = !path.contains("dryRun") && *full.lock().expect("lock");
            if refused && body["metadata"]["name"] == "two" {
                status(
                    403,
                    "Forbidden",
                    "configmaps \"two\" is forbidden: exceeded quota",
                )
            } else {
                (201, body.clone())
            }
        })
        .await;
        let named = |name: &str| CONFIG.replace("cfg", name);
        let plan = plan(
            client,
            &join(&[&named("one"), &named("two"), &named("three")]),
        )
        .await;
        let outcomes = run(&plan, initial(&plan)).await;
        assert_eq!(outcomes[0], created("one"));
        assert!(
            matches!(&outcomes[1], Outcome::Failed(Failure::Refused(message)) if message.contains("quota")),
            "{:?}",
            outcomes[1]
        );
        assert_eq!(outcomes[2], created("three"));

        *quota.lock().expect("lock") = false;
        seen.lock().expect("lock").clear();
        let outcomes = run(&plan, outcomes).await;
        assert_eq!(outcomes, [created("one"), created("two"), created("three")]);
        let seen = seen.lock().expect("lock");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1["metadata"]["name"], "two");
    }

    #[tokio::test]
    async fn a_refused_object_is_never_sent() {
        let (client, seen) = server(|_, body| (201, body.clone())).await;
        let unknown = CONFIG.replace("ConfigMap", "Nope");
        let plan = plan(client, &join(&[CONFIG, CONFIG, &unknown])).await;
        seen.lock().expect("lock").clear();
        // The dialog does not get this far; the objects must be safe without it.
        let refused = [Failure::Duplicate, Failure::UnknownKind].map(Outcome::Failed);
        for outcomes in [initial(&plan), vec![Outcome::NotTried(None); 3]] {
            let outcomes = run(&plan, outcomes).await;
            assert_eq!(outcomes[0], created("cfg"));
        }
        assert_eq!(initial(&plan)[1..], refused);
        let seen = seen.lock().expect("lock");
        assert_eq!(seen.len(), 2, "one per run");
        assert!(seen.iter().all(|(path, _)| path.contains("/configmaps?")));
    }

    #[tokio::test]
    async fn a_retry_uses_the_namespace_of_the_first_run() {
        let namespace_refused = Arc::new(Mutex::new(true));
        let config_refused = Arc::new(Mutex::new(true));
        let (no_namespace, no_config) = (namespace_refused.clone(), config_refused.clone());
        let (client, seen) = server(move |path, body| {
            let refused = if body["kind"] == "Namespace" {
                &no_namespace
            } else {
                &no_config
            };
            if !path.contains("dryRun") && *refused.lock().expect("lock") {
                status(403, "Forbidden", "exceeded quota")
            } else {
                (201, body.clone())
            }
        })
        .await;
        let in_shop = format!("{CONFIG}  namespace: shop\n");
        let plan = plan(client, &join(&[NAMESPACE, &in_shop])).await;
        let need = Need::Namespace("shop".to_owned());
        let outcomes = run(&plan, initial(&plan)).await;
        assert_eq!(outcomes[1], Outcome::NotTried(Some(need)));

        *namespace_refused.lock().expect("lock") = false;
        let outcomes = run(&plan, outcomes).await;
        assert_eq!(outcomes[0], created("shop"));
        assert!(matches!(outcomes[1], Outcome::Failed(Failure::Refused(_))));

        *config_refused.lock().expect("lock") = false;
        seen.lock().expect("lock").clear();
        let outcomes = run(&plan, outcomes).await;
        assert_eq!(outcomes, [created("shop"), created("cfg")]);
        assert_eq!(seen.lock().expect("lock").len(), 1, "only what was left");
    }

    #[tokio::test]
    async fn a_webhook_denial_is_final_whatever_its_code() {
        let (client, _) = server(|path, body| {
            if path.contains("dryRun") {
                (201, body.clone())
            } else {
                let message = "admission webhook \"a.test\" denied the request: no";
                status(500, "InternalError", message)
            }
        })
        .await;
        let plan = plan(client, CONFIG).await;
        let outcomes = run(&plan, initial(&plan)).await;
        assert!(
            matches!(outcomes[0], Outcome::Failed(Failure::Refused(_))),
            "nothing was stored: {outcomes:?}"
        );
    }

    #[tokio::test]
    async fn nothing_is_sent_to_a_namespace_that_was_not_created() {
        let (client, _) = server(|path, body| {
            if path.contains("/namespaces/shop/") {
                status(404, "NotFound", "namespaces \"shop\" not found")
            } else if body["kind"] == "Namespace" && !path.contains("dryRun") {
                status(403, "Forbidden", "admission refuses it")
            } else {
                (201, body.clone())
            }
        })
        .await;
        let in_shop = format!("{CONFIG}  namespace: shop\n");
        let plan = plan(client, &join(&[NAMESPACE, &in_shop, CONFIG])).await;
        let outcomes = run(&plan, initial(&plan)).await;
        assert!(matches!(outcomes[0], Outcome::Failed(Failure::Refused(_))));
        assert_eq!(
            outcomes[1],
            Outcome::NotTried(Some(Need::Namespace("shop".to_owned())))
        );
        assert_eq!(outcomes[2], created("cfg"));
    }

    #[tokio::test]
    async fn custom_resources_wait_until_their_definition_is_served() {
        let attempts = Arc::new(Mutex::new(0));
        let counted = attempts.clone();
        let (client, _) = server(move |path, body| {
            if path.starts_with("/apis/example.test/v1/namespaces/app/widgets?") {
                let mut attempts = counted.lock().expect("lock");
                *attempts += 1;
                if *attempts < 3 {
                    return not_served();
                }
            }
            (201, body.clone())
        })
        .await;
        let plan = plan(client, &join(&[WIDGETS, WIDGET])).await;
        let outcomes = run(&plan, initial(&plan)).await;
        assert_eq!(outcomes, [created("widgets.example.test"), created("w")]);
        assert_eq!(*attempts.lock().expect("lock"), 3);
    }

    #[tokio::test]
    async fn a_lost_answer_is_not_reported_as_a_failure() {
        let (client, seen) = server(|path, body| {
            if path.contains("dryRun") {
                (201, body.clone())
            } else {
                status(504, "Timeout", "request did not complete")
            }
        })
        .await;
        let generated = CONFIG.replace("name: cfg", "generateName: cfg-");
        let plan = plan(client, &join(&[CONFIG, &generated])).await;
        let outcomes = run(&plan, initial(&plan)).await;
        assert!(
            outcomes
                .iter()
                .all(|outcome| matches!(outcome, Outcome::Unknown(_)))
        );
        let sent = seen.lock().expect("lock");
        let sent = sent.iter().filter(|(path, _)| !path.contains("dryRun"));
        assert_eq!(sent.count(), 2, "a creation is never repeated on its own");
        // A second attempt with a generated name could create a second object.
        assert!(plan.items[0].can_try(&outcomes[0]));
        assert!(!plan.items[1].can_try(&outcomes[1]));
    }

    #[tokio::test]
    async fn nothing_more_is_sent_once_the_connection_fails() {
        let (client, _) = server(|_, body| (201, body.clone())).await;
        let mut plan = plan(client, &join(&[CONFIG, &CONFIG.replace("cfg", "b")])).await;
        let closed = kube::Config::new("http://127.0.0.1:1".parse().expect("uri"));
        plan.client = Client::try_from(closed).expect("client");
        let outcomes = run(&plan, initial(&plan)).await;
        assert!(matches!(outcomes[0], Outcome::Unknown(_)));
        assert_eq!(outcomes[1], Outcome::NotTried(None));
    }

    #[test]
    fn refusals_are_told_apart() {
        let mut item = parse_objects(CONFIG).expect("objects").remove(0);
        item.namespace = Some("app".to_owned());
        let classify = |code, reason: &str, message: &str| {
            let status: Status =
                serde_json::from_value(status(code, reason, message).1).expect("status");
            classify(&kube::Error::Api(Box::new(status)), &item)
        };
        assert!(matches!(
            classify(
                403,
                "Forbidden",
                "configmaps is forbidden: User \"dev\" cannot create resource \"configmaps\""
            ),
            Failure::Forbidden(_)
        ));
        assert!(matches!(
            classify(422, "Invalid", "data is invalid"),
            Failure::Refused(_)
        ));
        assert!(matches!(
            classify(404, "NotFound", "roles.rbac \"reader\" not found"),
            Failure::Refused(_)
        ));
        assert_eq!(
            classify(404, "NotFound", "404 page not found"),
            Failure::UnknownKind
        );
        assert_eq!(
            classify(409, "AlreadyExists", "configmaps \"cfg\" already exists"),
            Failure::Exists
        );
        for (code, reason, message) in [
            (400, "BadRequest", "webhook does not support dry run"),
            (409, "Conflict", "quota is being updated"),
            (500, "InternalError", "failed calling webhook"),
            (429, "TooManyRequests", "slow down"),
        ] {
            let failure = classify(code, reason, message);
            assert!(matches!(failure, Failure::Unavailable(_)), "{failure:?}");
            assert!(!Check::Failed(failure).blocks());
        }
    }
}
