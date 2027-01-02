//! Replacing a resource from edited YAML: local validation, server-side dry run and
//! conflict detection.
//!
//! Every write carries the UID and resourceVersion of the object the edit started from, so
//! the API server refuses to overwrite a change made by someone else in the meantime.

use std::borrow::Cow;
use std::path::Path;
use std::time::Duration;

use k8s_openapi::ByteString;
use kube::Client;
use kube::api::{DynamicObject, PostParams, TypeMeta};
use kube::core::Status;
use serde_json::Value;

use crate::custom::{ResourceKind, client};
use crate::error::CoreError;
use crate::manifest::{self, Limits};

/// Largest edited text. The API server accepts requests of about 3 MiB.
const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;
const LIMITS: Limits = Limits {
    depth: 100,
    nodes: 500_000,
    string_bytes: 2 * MAX_TEXT_BYTES,
    strict_keys: true,
};

const DRY_RUN_TIMEOUT: Duration = Duration::from_secs(30);
const SAVE_TIMEOUT: Duration = Duration::from_secs(60);

/// The resource being edited, of a kind in the version it is read in.
#[derive(Clone, Debug, PartialEq)]
pub struct EditTarget {
    pub kind: ResourceKind,
    pub namespace: Option<String>,
    pub name: String,
}

impl EditTarget {
    /// Whether both name the same object, even when its kind is read in another version.
    pub fn same_object(&self, other: &Self) -> bool {
        self.kind.page() == other.kind.page()
            && self.namespace == other.namespace
            && self.name == other.name
    }
}

/// What the API server thinks of a write it was asked not to store.
#[derive(Clone, Debug, PartialEq)]
pub enum DryRunOutcome {
    Accepted,
    /// Validation or admission refuses the object.
    Rejected(String),
    /// The server could not tell: dry run is denied or unsupported, or the request failed.
    Unavailable(String),
    /// The object changed since the edit started; holds the current one.
    Conflict(Box<Value>),
    /// The object no longer exists.
    Missing,
}

/// Result of storing an edited object.
#[derive(Clone, Debug, PartialEq)]
pub enum ReplaceOutcome {
    /// Holds the stored object.
    Saved(Box<Value>),
    /// The object changed since the edit started; holds the current one.
    Conflict(Box<Value>),
    /// The object no longer exists.
    Missing,
    Failed(String),
}

/// Version of an object, as set by the API server.
pub fn resource_version(object: &Value) -> Option<&str> {
    object.pointer("/metadata/resourceVersion")?.as_str()
}

/// What tells an object from another one created later under the same name.
pub fn uid(object: &Value) -> Option<&str> {
    object.pointer("/metadata/uid")?.as_str()
}

/// The version of the API an object was read in.
pub fn api_version(object: &Value) -> &str {
    object
        .get("apiVersion")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// Whether `candidate` is a later version than `current`. Versions that are not numbers
/// cannot be ordered, so any other version counts as later.
pub fn is_newer(candidate: &Value, current: &Value) -> bool {
    match (resource_version(candidate), resource_version(current)) {
        (Some(candidate), Some(current)) => {
            match (candidate.parse::<u128>(), current.parse::<u128>()) {
                (Ok(candidate), Ok(current)) => candidate > current,
                _ => candidate != current,
            }
        }
        (candidate, current) => candidate != current,
    }
}

/// The object to edit, with the kind and API version that list responses leave out.
pub fn editable_object(kind: &ResourceKind, raw: &Value) -> Value {
    let mut object = raw.clone();
    if let (Ok(types), Some(fields)) = (kind.type_meta(), object.as_object_mut()) {
        // An object that names its version keeps it: the kind may be read in another one since.
        fields
            .entry("apiVersion")
            .or_insert_with(|| types.api_version.into());
        fields.entry("kind").or_insert_with(|| types.kind.into());
    }
    object
}

/// Parses one YAML document holding a Kubernetes object. Duplicate and merge keys are refused,
/// and so is a text that is or expands to more than an object can be.
pub fn parse_manifest(yaml: &str) -> Result<Value, CoreError> {
    if yaml.len() > MAX_TEXT_BYTES {
        return Err(CoreError::Invalid(format!(
            "the text is larger than {} MiB",
            MAX_TEXT_BYTES / 1024 / 1024
        )));
    }
    let value = manifest::parse(yaml, &LIMITS)
        .map_err(|error| CoreError::Invalid(format!("invalid YAML: {error}")))?;
    if value.is_object() {
        Ok(value)
    } else {
        Err(CoreError::Invalid(
            "the manifest must be a YAML mapping".to_owned(),
        ))
    }
}

/// Builds the object to send from the edited YAML, refusing one that is no longer the edited
/// resource. Its UID and resourceVersion always come from `base`.
pub fn prepare_replacement(
    target: &EditTarget,
    base: &Value,
    yaml: &str,
) -> Result<Value, CoreError> {
    let TypeMeta { api_version, kind } = target.kind.type_meta()?;
    let mut value = parse_manifest(yaml)?;
    let namespace = target
        .namespace
        .as_deref()
        .filter(|_| target.kind.namespaced());
    for (field, path, expected) in [
        ("apiVersion", "/apiVersion", Some(api_version.as_str())),
        ("kind", "/kind", Some(kind.as_str())),
        ("metadata.name", "/metadata/name", Some(&*target.name)),
        ("metadata.namespace", "/metadata/namespace", namespace),
    ] {
        let found = value.pointer(path).filter(|found| !found.is_null());
        if found != expected.map(Value::from).as_ref() {
            let quoted = |value: Option<String>| {
                value.map_or_else(|| "empty".to_owned(), |value| format!("`{value}`"))
            };
            let found = found.map(|found| match found {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            });
            return Err(CoreError::Invalid(format!(
                "`{field}` must stay {}, found {}",
                quoted(expected.map(str::to_owned)),
                quoted(found)
            )));
        }
    }
    if resource_version(base).is_none() || uid(base).is_none() {
        return Err(CoreError::Invalid(
            "the version of the edited object is unknown; reload it first".to_owned(),
        ));
    }
    if let Some(metadata) = value.get_mut("metadata").and_then(Value::as_object_mut) {
        for field in ["uid", "resourceVersion"] {
            if let Some(kept) = base.pointer(&format!("/metadata/{field}")) {
                metadata.insert(field.to_owned(), kept.clone());
            }
        }
    }
    serde_json::from_value::<DynamicObject>(value.clone())
        .map_err(|error| CoreError::Invalid(format!("invalid resource object: {error}")))?;
    Ok(value)
}

/// Applies the changes made from `base` to `edited` on top of `live`.
///
/// Lists are taken whole. Where both sides changed the same field, the edit wins and the path
/// of the field is returned so that the user can be told. In a Secret, `stringData` is taken as
/// the `data` it is stored as.
pub fn reapply_edits(base: &Value, edited: &Value, live: &Value) -> (Value, Vec<String>) {
    let mut overlaps = Vec::new();
    let [base, edited, live] = [base, edited, live].map(as_stored);
    let merged = merge(Some(&base), Some(&edited), Some(&live), "", &mut overlaps);
    (merged.unwrap_or(Value::Null), overlaps)
}

/// Moves the `stringData` of a Secret into `data`, as the API server does. Entries that are not
/// texts stay, for the server to refuse.
fn as_stored(object: &Value) -> Cow<'_, Value> {
    let is_secret = api_version(object) == "v1" && object["kind"] == "Secret";
    let texts = object.get("stringData").and_then(Value::as_object);
    let (true, Some(texts)) = (is_secret, texts) else {
        return Cow::Borrowed(object);
    };
    let mut data = match object.get("data") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(data)) => data.clone(),
        Some(_) => return Cow::Borrowed(object),
    };
    let mut left = serde_json::Map::new();
    for (key, value) in texts {
        let encoded = value
            .as_str()
            .and_then(|text| serde_json::to_value(ByteString(text.into())).ok());
        match encoded {
            Some(encoded) => data.insert(key.clone(), encoded),
            None => left.insert(key.clone(), value.clone()),
        };
    }
    let mut stored = object.clone();
    if let Some(fields) = stored.as_object_mut() {
        if left.is_empty() {
            fields.remove("stringData");
        } else {
            fields.insert("stringData".to_owned(), left.into());
        }
        if !data.is_empty() {
            fields.insert("data".to_owned(), data.into());
        }
    }
    Cow::Owned(stored)
}

fn merge(
    base: Option<&Value>,
    edited: Option<&Value>,
    live: Option<&Value>,
    path: &str,
    overlaps: &mut Vec<String>,
) -> Option<Value> {
    if edited == base || edited == live {
        return live.cloned();
    }
    if live == base {
        return edited.cloned();
    }
    if let (Some(Value::Object(edited)), Some(Value::Object(live))) = (edited, live) {
        let empty = serde_json::Map::new();
        let base = base.and_then(Value::as_object).unwrap_or(&empty);
        let mut merged = serde_json::Map::new();
        for key in live
            .keys()
            .chain(edited.keys().filter(|key| !live.contains_key(*key)))
        {
            let path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            if let Some(value) = merge(
                base.get(key),
                edited.get(key),
                live.get(key),
                &path,
                overlaps,
            ) {
                merged.insert(key.clone(), value);
            }
        }
        return Some(Value::Object(merged));
    }
    overlaps.push(path.to_owned());
    edited.cloned()
}

/// Asks the API server to validate a replacement without storing it.
pub async fn dry_run_replace(
    kubeconfig: Option<&Path>,
    context: &str,
    target: &EditTarget,
    object: &Value,
) -> DryRunOutcome {
    let check = async {
        match client(kubeconfig, context).await {
            Ok(client) => dry_run_replace_with(client, target, object).await,
            Err(error) => DryRunOutcome::Unavailable(error.to_string()),
        }
    };
    tokio::time::timeout(DRY_RUN_TIMEOUT, check)
        .await
        .unwrap_or_else(|_| {
            DryRunOutcome::Unavailable(format!(
                "no answer within {} seconds",
                DRY_RUN_TIMEOUT.as_secs()
            ))
        })
}

async fn dry_run_replace_with(
    client: Client,
    target: &EditTarget,
    object: &Value,
) -> DryRunOutcome {
    match replace(client, target, object, true).await {
        Ok(_) => DryRunOutcome::Accepted,
        Err(ReplaceError::Conflict(live)) => DryRunOutcome::Conflict(live),
        Err(ReplaceError::Missing) => DryRunOutcome::Missing,
        Err(ReplaceError::Local(error)) => DryRunOutcome::Rejected(error.to_string()),
        Err(ReplaceError::Api(error)) => classify_dry_run_error(error),
    }
}

/// Stores a replacement built by [`prepare_replacement`].
pub async fn replace_edited(
    kubeconfig: Option<&Path>,
    context: &str,
    target: &EditTarget,
    object: &Value,
) -> ReplaceOutcome {
    let save = async {
        match client(kubeconfig, context).await {
            Ok(client) => replace_edited_with(client, target, object).await,
            Err(error) => ReplaceOutcome::Failed(error.to_string()),
        }
    };
    // Trying again after a write that did go through is safe: it ends in a conflict.
    tokio::time::timeout(SAVE_TIMEOUT, save)
        .await
        .unwrap_or_else(|_| {
            ReplaceOutcome::Failed(format!(
                "no answer within {} seconds; the change may have been saved",
                SAVE_TIMEOUT.as_secs()
            ))
        })
}

async fn replace_edited_with(
    client: Client,
    target: &EditTarget,
    object: &Value,
) -> ReplaceOutcome {
    match replace(client, target, object, false).await {
        Ok(stored) => ReplaceOutcome::Saved(Box::new(stored)),
        Err(ReplaceError::Conflict(live)) => ReplaceOutcome::Conflict(live),
        Err(ReplaceError::Missing) => ReplaceOutcome::Missing,
        Err(ReplaceError::Local(error)) => ReplaceOutcome::Failed(error.to_string()),
        Err(ReplaceError::Api(error)) => ReplaceOutcome::Failed(describe(&error)),
    }
}

enum ReplaceError {
    Conflict(Box<Value>),
    Missing,
    Local(CoreError),
    Api(kube::Error),
}

async fn replace(
    client: Client,
    target: &EditTarget,
    object: &Value,
    dry_run: bool,
) -> Result<Value, ReplaceError> {
    let typed: DynamicObject = serde_json::from_value(object.clone()).map_err(|error| {
        ReplaceError::Local(CoreError::Invalid(format!(
            "invalid resource object: {error}"
        )))
    })?;
    // Without them the API server would overwrite whatever it holds.
    if typed.metadata.resource_version.is_none() || typed.metadata.uid.is_none() {
        return Err(ReplaceError::Local(CoreError::Invalid(
            "the replacement has no UID or resourceVersion".to_owned(),
        )));
    }
    let namespace = target
        .namespace
        .as_deref()
        .filter(|_| target.kind.namespaced());
    let api = target
        .kind
        .object_api(client, namespace)
        .map_err(ReplaceError::Local)?;
    let params = PostParams {
        dry_run,
        ..PostParams::default()
    };
    let error = match api.replace(&target.name, &params, &typed).await {
        Ok(stored) => {
            return serde_json::to_value(&stored).map_err(|error| {
                ReplaceError::Local(CoreError::Invalid(format!(
                    "invalid resource object: {error}"
                )))
            });
        }
        Err(error) => error,
    };
    let code = match &error {
        kube::Error::Api(status) => status.code,
        _ => return Err(ReplaceError::Api(error)),
    };
    if !matches!(code, 404 | 409) {
        return Err(ReplaceError::Api(error));
    }
    // Both codes have other causes, such as an admission webhook; look at the object itself.
    let live = match api.get_opt(&target.name).await {
        Ok(None) => return Err(ReplaceError::Missing),
        Ok(Some(live)) => serde_json::to_value(&live).ok(),
        Err(_) => None,
    };
    match live {
        Some(live) if resource_version(&live) != resource_version(object) => {
            Err(ReplaceError::Conflict(Box::new(live)))
        }
        _ => Err(ReplaceError::Api(error)),
    }
}

/// The server's own explanation; `kube` appends a debug dump of the whole status to it.
pub(crate) fn describe(error: &kube::Error) -> String {
    let message = match error {
        kube::Error::Api(status) if !status.message.is_empty() => status.message.clone(),
        _ => error.to_string(),
    };
    CoreError::from_kube_with(error, message).to_string()
}

/// RBAC and admission both answer 403; only RBAC names the user and the verb.
pub(crate) fn is_rbac_denial(status: &Status) -> bool {
    let message = status.message.as_str();
    status.code == 403 && message.contains("User \"") && message.contains(" cannot ")
}

/// Whether an admission webhook cannot take part in a dry run.
pub(crate) fn lacks_dry_run(status: &Status) -> bool {
    status.message.contains("does not support dry run")
}

/// Whether an admission webhook answered that it refuses the object, with any HTTP code. A
/// webhook that could not be asked is reported in other words.
pub(crate) fn denied_by_webhook(status: &Status) -> bool {
    status
        .message
        .strip_prefix("admission webhook \"")
        .and_then(|rest| rest.split_once('"'))
        .is_some_and(|(_, rest)| rest.starts_with(" denied the request"))
}

/// Tells an object the server refuses from a check it could not do.
fn classify_dry_run_error(error: kube::Error) -> DryRunOutcome {
    let refused = match &error {
        kube::Error::Api(status) => {
            // A 409 that is left here is a race or a busy quota, which another try may pass.
            denied_by_webhook(status)
                || matches!(status.code, 400 | 403 | 413 | 422)
                    && !is_rbac_denial(status)
                    && !lacks_dry_run(status)
        }
        _ => false,
    };
    let message = describe(&error);
    if refused {
        DryRunOutcome::Rejected(message)
    } else {
        DryRunOutcome::Unavailable(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn target() -> EditTarget {
        EditTarget {
            kind: "nav-configmaps".into(),
            namespace: Some("app".to_owned()),
            name: "cfg".to_owned(),
        }
    }

    fn object(version: &str, value: &str) -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {
                "name": "cfg", "namespace": "app", "uid": "uid-1", "resourceVersion": version
            },
            "data": {"key": value}
        })
    }

    fn failure(code: u16, reason: &str, message: &str) -> (u16, Value) {
        (
            code,
            json!({
                "kind": "Status", "apiVersion": "v1", "status": "Failure",
                "reason": reason, "message": message, "code": code
            }),
        )
    }

    #[test]
    fn api_errors_show_only_the_server_message() {
        let (_, status) = failure(422, "Invalid", "data is invalid");
        let status = serde_json::from_value(status).expect("valid status");
        let message = describe(&kube::Error::Api(Box::new(status)));
        assert!(message.ends_with("data is invalid"), "{message}");
        assert!(!message.contains("Status {"), "{message}");
    }

    #[test]
    fn edited_text_cannot_expand_without_limit() {
        let mut bomb = "a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n".to_owned();
        for level in 1..8 {
            let last = format!("*a{}", level - 1);
            let list = vec![last; 10].join(", ");
            bomb.push_str(&format!("a{level}: &a{level} [{list}]\n"));
        }
        let deep = format!("a: {}{}\n", "[".repeat(110), "]".repeat(110));
        for text in [
            bomb,
            deep,
            "x".repeat(MAX_TEXT_BYTES + 1),
            "a: 1\na: 2\n".to_owned(),
            "a: &a {b: 1}\nc: {<<: *a}\n".to_owned(),
            "a: 1\n---\nb: 1\n".to_owned(),
        ] {
            assert!(parse_manifest(&text).is_err(), "{}", &text[..20]);
        }
        let large = format!("data: {{a: {}}}\n", "x".repeat(3 * 1024 * 1024));
        assert!(parse_manifest(&large).is_ok());
    }

    #[test]
    fn an_explicit_webhook_denial_refuses_whatever_its_code() {
        let classify = |code, message: &str| {
            let status = serde_json::from_value(failure(code, "", message).1).expect("status");
            classify_dry_run_error(kube::Error::Api(Box::new(status)))
        };
        for (code, message) in [
            (500, "admission webhook \"a.test\" denied the request: no"),
            (
                403,
                "admission webhook \"a.test\" denied the request: User \"x\" cannot do this",
            ),
            (
                404,
                "admission webhook \"a.test\" denied the request without explanation",
            ),
        ] {
            let outcome = classify(code, message);
            assert!(matches!(outcome, DryRunOutcome::Rejected(_)), "{outcome:?}");
        }
        for (code, message) in [
            (
                500,
                "Internal error occurred: failed calling webhook \"a.test\": no endpoints",
            ),
            (400, "admission webhook \"a.test\" does not support dry run"),
        ] {
            let outcome = classify(code, message);
            assert!(
                matches!(outcome, DryRunOutcome::Unavailable(_)),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn string_data_of_a_secret_is_compared_as_data() {
        let secret = |value: &str| {
            json!({
                "apiVersion": "v1", "kind": "Secret",
                "metadata": {"name": "s"}, "data": {"key": value, "other": "eA=="}
            })
        };
        let mut edited = secret("b2xk");
        edited["stringData"] = json!({"key": "mine"});
        // Someone else changed the same value.
        let (merged, overlaps) = reapply_edits(&secret("b2xk"), &edited, &secret("dGhlaXJz"));
        assert_eq!(overlaps, ["data.key"]);
        assert_eq!(merged, secret("bWluZQ=="));
        // The edit was stored, but its answer was lost.
        let live = secret("bWluZQ==");
        assert_eq!(
            reapply_edits(&secret("b2xk"), &edited, &live),
            (live, vec![])
        );

        // Only core Secrets have this rule, and what is not a text is left to the server.
        edited["stringData"] = json!({"key": 1});
        assert_eq!(*as_stored(&edited), edited);
        edited["stringData"] = json!({"key": "mine"});
        edited["apiVersion"] = "example.test/v1".into();
        assert_eq!(*as_stored(&edited), edited);
    }

    #[test]
    fn a_field_only_removed_by_others_stays_removed() {
        let (base, live) = (
            json!({"a": 1, "b": 1, "c": {"d": 1}}),
            json!({"b": 1, "c": {}}),
        );
        let edited = json!({"a": 1, "b": 2, "c": {"d": 1}});
        assert_eq!(
            reapply_edits(&base, &edited, &live),
            (json!({"b": 2, "c": {}}), vec![])
        );
    }

    #[test]
    fn metadata_cannot_move_a_cluster_scoped_object() {
        let target = EditTarget {
            kind: "nav-namespaces".into(),
            namespace: None,
            name: "shop".to_owned(),
        };
        let base = json!({"metadata": {"name": "shop", "uid": "u", "resourceVersion": "1"}});
        let text = "apiVersion: v1\nkind: Namespace\nmetadata:\n  name: shop\n";
        assert!(prepare_replacement(&target, &base, text).is_ok());
        let moved = format!("{text}  namespace: other\n");
        let error = prepare_replacement(&target, &base, &moved).expect_err("moved");
        assert!(error.to_string().contains("metadata.namespace"), "{error}");
    }

    /// Answers one request per response, in order, and returns the request lines and bodies.
    async fn server(
        responses: Vec<(u16, Value)>,
    ) -> (Client, tokio::task::JoinHandle<Vec<(String, String)>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let uri = format!("http://{}", listener.local_addr().expect("address"));
        let config = kube::Config::new(uri.parse().expect("uri"));
        let client = Client::try_from(config).expect("client");
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (code, body) in responses {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut request = Vec::new();
                let (head, body_start, length) = loop {
                    let mut chunk = [0; 4096];
                    let read = socket.read(&mut chunk).await.expect("read");
                    assert!(read > 0, "request ended early");
                    request.extend_from_slice(&chunk[..read]);
                    if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&request[..end]).into_owned();
                        let length = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .map_or(0, |(_, value)| value.trim().parse().expect("length"));
                        break (head, end + 4, length);
                    }
                };
                while request.len() < body_start + length {
                    let mut chunk = [0; 4096];
                    let read = socket.read(&mut chunk).await.expect("read");
                    assert!(read > 0, "body ended early");
                    request.extend_from_slice(&chunk[..read]);
                }
                seen.push((
                    head.lines().next().unwrap_or_default().to_owned(),
                    String::from_utf8_lossy(&request[body_start..]).into_owned(),
                ));
                let body = body.to_string();
                let answer = format!(
                    "HTTP/1.1 {code} Answer\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(answer.as_bytes()).await.expect("write");
                let _ = socket.shutdown().await;
            }
            seen
        });
        (client, task)
    }

    #[test]
    fn replacements_keep_the_identity_and_version_of_the_base() {
        let base = object("7", "old");
        let yaml = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: cfg\n  namespace: app\n  resourceVersion: '99'\ndata:\n  key: new\n";
        let prepared = prepare_replacement(&target(), &base, yaml).expect("prepared");
        assert_eq!(prepared, object("7", "new"));
        for field in ["uid", "resourceVersion"] {
            let mut unknown = base.clone();
            unknown["metadata"]
                .as_object_mut()
                .expect("metadata")
                .remove(field);
            assert!(prepare_replacement(&target(), &unknown, yaml).is_err());
        }
    }

    #[test]
    fn invalid_manifests_are_refused_before_any_request() {
        let base = object("7", "old");
        let yaml = crate::yaml_for_raw(&base);
        assert!(prepare_replacement(&target(), &base, &yaml).is_ok());
        for (from, to) in [
            ("name: cfg", "name: other"),
            ("namespace: app", "namespace: other"),
            ("kind: ConfigMap", "kind: Secret"),
            ("kind: ConfigMap\n", ""),
            ("  namespace: app\n", ""),
            ("apiVersion: v1", "apiVersion: v2"),
            ("  key: old", "  key: old\n  key: again"),
            ("  key: old", "  key: [old"),
            ("name: cfg", "name: cfg\n  labels: text"),
        ] {
            let edited = yaml.replace(from, to);
            assert_ne!(edited, yaml, "{from} not found");
            let result = prepare_replacement(&target(), &base, &edited);
            assert!(
                matches!(result, Err(CoreError::Invalid(_))),
                "{to}: {result:?}"
            );
        }
        for text in ["", "- a\n", "a: 1\n---\nb: 2\n"] {
            assert!(parse_manifest(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn listed_objects_get_their_kind_back() {
        let edited = editable_object(
            &"nav-configmaps".into(),
            &json!({"metadata": {"name": "cfg"}}),
        );
        assert_eq!(edited["kind"], "ConfigMap");
        assert_eq!(edited["apiVersion"], "v1");
    }

    #[test]
    fn versions_are_ordered_as_numbers() {
        assert!(is_newer(&object("10", ""), &object("9", "")));
        assert!(!is_newer(&object("9", ""), &object("10", "")));
        assert!(!is_newer(&object("9", ""), &object("9", "")));
        assert!(is_newer(&object("b", ""), &object("a", "")));
        assert!(is_newer(&object("1", ""), &Value::Null));
    }

    #[test]
    fn edits_are_reapplied_on_the_live_object() {
        let base =
            json!({"spec": {"replicas": 1, "image": "a", "gone": 1}, "status": {"ready": 0}});
        let edited =
            json!({"spec": {"replicas": 1, "image": "b", "extra": true}, "status": {"ready": 0}});
        let live =
            json!({"spec": {"replicas": 3, "image": "a", "gone": 1}, "status": {"ready": 2}});
        let (merged, overlaps) = reapply_edits(&base, &edited, &live);
        assert_eq!(
            merged,
            json!({"spec": {"replicas": 3, "image": "b", "extra": true}, "status": {"ready": 2}})
        );
        assert!(overlaps.is_empty());
    }

    #[test]
    fn overlapping_edits_win_and_are_reported() {
        let base = json!({"spec": {"image": "a", "args": [1], "gone": 1}});
        let edited = json!({"spec": {"image": "b", "args": [1, 2]}});
        let live = json!({"spec": {"image": "c", "args": [3], "gone": 2}});
        let (merged, mut overlaps) = reapply_edits(&base, &edited, &live);
        overlaps.sort();
        assert_eq!(merged, json!({"spec": {"image": "b", "args": [1, 2]}}));
        assert_eq!(overlaps, ["spec.args", "spec.gone", "spec.image"]);
    }

    #[tokio::test]
    async fn dry_runs_ask_the_server_not_to_store_the_object() {
        let (client, seen) = server(vec![(200, object("7", "new"))]).await;
        let outcome = dry_run_replace_with(client, &target(), &object("7", "new")).await;
        assert_eq!(outcome, DryRunOutcome::Accepted);
        let seen = seen.await.expect("server");
        assert!(
            seen[0]
                .0
                .starts_with("PUT /api/v1/namespaces/app/configmaps/cfg?"),
            "{}",
            seen[0].0
        );
        assert!(seen[0].0.contains("dryRun=All"), "{}", seen[0].0);
    }

    #[tokio::test]
    async fn saves_send_the_reviewed_version_and_return_the_stored_object() {
        let (client, seen) = server(vec![(200, object("8", "new"))]).await;
        let outcome = replace_edited_with(client, &target(), &object("7", "new")).await;
        assert_eq!(outcome, ReplaceOutcome::Saved(Box::new(object("8", "new"))));
        let seen = seen.await.expect("server");
        assert!(!seen[0].0.contains("dryRun"), "{}", seen[0].0);
        let sent: Value = serde_json::from_str(&seen[0].1).expect("body");
        assert_eq!(resource_version(&sent), Some("7"));
        assert_eq!(sent["metadata"]["uid"], "uid-1");
    }

    #[tokio::test]
    async fn stale_versions_return_the_live_object() {
        let conflict = || failure(409, "Conflict", "the object has been modified");
        let (client, _seen) = server(vec![conflict(), (200, object("9", "theirs"))]).await;
        assert_eq!(
            replace_edited_with(client, &target(), &object("7", "mine")).await,
            ReplaceOutcome::Conflict(Box::new(object("9", "theirs")))
        );
        let (client, _seen) = server(vec![conflict(), (200, object("9", "theirs"))]).await;
        assert_eq!(
            dry_run_replace_with(client, &target(), &object("7", "mine")).await,
            DryRunOutcome::Conflict(Box::new(object("9", "theirs")))
        );
    }

    #[tokio::test]
    async fn a_conflict_without_a_new_version_is_an_error() {
        let (client, _seen) = server(vec![
            failure(409, "Conflict", "quota is being updated"),
            (200, object("7", "old")),
        ])
        .await;
        let outcome = replace_edited_with(client, &target(), &object("7", "mine")).await;
        assert!(
            matches!(&outcome, ReplaceOutcome::Failed(message) if message.contains("quota")),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn deleted_objects_are_reported_missing() {
        let missing = || failure(404, "NotFound", "configmaps \"cfg\" not found");
        let (client, _seen) = server(vec![missing(), missing()]).await;
        assert_eq!(
            replace_edited_with(client, &target(), &object("7", "mine")).await,
            ReplaceOutcome::Missing
        );
    }

    #[tokio::test]
    async fn an_object_without_a_version_or_uid_is_never_sent() {
        for field in ["resourceVersion", "uid"] {
            let (client, seen) = server(Vec::new()).await;
            let mut incomplete = object("7", "mine");
            incomplete["metadata"]
                .as_object_mut()
                .expect("metadata")
                .remove(field);
            assert!(matches!(
                replace_edited_with(client, &target(), &incomplete).await,
                ReplaceOutcome::Failed(_)
            ));
            assert!(seen.await.expect("server").is_empty());
        }
    }

    fn widget(version: &str, namespaced: bool) -> ResourceKind {
        let definition = json!({
            "metadata": {"name": "widgets.a.test"},
            "spec": {
                "group": "a.test",
                "scope": if namespaced { "Namespaced" } else { "Cluster" },
                "names": {"kind": "Widget", "plural": "widgets"},
                "versions": [{"name": version, "served": true, "storage": true}]
            }
        });
        let kind = crate::custom::CustomKind::from_definition(&definition).expect("served");
        ResourceKind::Custom(std::sync::Arc::new(kind))
    }

    fn widget_target(version: &str) -> EditTarget {
        EditTarget {
            kind: widget(version, true),
            namespace: Some("shop".to_owned()),
            name: "web".to_owned(),
        }
    }

    #[test]
    fn custom_objects_have_to_stay_the_same_in_the_version_that_is_read() {
        let base = json!({
            "apiVersion": "a.test/v1", "kind": "Widget",
            "metadata": {
                "name": "web", "namespace": "shop", "uid": "uid-1", "resourceVersion": "7"
            },
            "spec": {"a": 1}
        });
        let yaml = crate::yaml_for_raw(&base);
        let prepare = |target: &EditTarget, yaml: &str| prepare_replacement(target, &base, yaml);
        assert_eq!(prepare(&widget_target("v1"), &yaml), Ok(base.clone()));
        for (from, to) in [
            ("a.test/v1", "a.test/v2"),
            ("kind: Widget", "kind: Gadget"),
            ("name: web", "name: other"),
            ("namespace: shop", "namespace: other"),
            ("  namespace: shop\n", ""),
        ] {
            let edited = yaml.replacen(from, to, 1);
            assert_ne!(edited, yaml, "{from} not found");
            assert!(prepare(&widget_target("v1"), &edited).is_err(), "{to}");
        }

        // The kind is read in another version since: the text has to follow it.
        let error = prepare(&widget_target("v2"), &yaml).expect_err("old version");
        assert_eq!(
            error.to_string(),
            "`apiVersion` must stay `a.test/v2`, found `a.test/v1`"
        );
        let adapted = yaml.replacen("a.test/v1", "a.test/v2", 1);
        assert!(prepare(&widget_target("v2"), &adapted).is_ok());
        assert!(widget_target("v1").same_object(&widget_target("v2")));

        // An object of the whole cluster does not get a namespace.
        let cluster_wide = EditTarget {
            kind: widget("v1", false),
            namespace: None,
            name: "web".to_owned(),
        };
        assert!(prepare(&cluster_wide, &yaml).is_err());
        assert!(prepare(&cluster_wide, &yaml.replace("  namespace: shop\n", "")).is_ok());
    }

    #[tokio::test]
    async fn custom_objects_are_checked_and_saved_like_built_in_ones() {
        let object = |version: &str| {
            json!({
                "apiVersion": "a.test/v1", "kind": "Widget",
                "metadata": {
                    "name": "web", "namespace": "shop", "uid": "uid-1",
                    "resourceVersion": version
                }
            })
        };
        let target = widget_target("v1");
        let (client, seen) = server(vec![
            failure(409, "Conflict", "the object has been modified"),
            (200, object("9")),
        ])
        .await;
        assert_eq!(
            dry_run_replace_with(client, &target, &object("7")).await,
            DryRunOutcome::Conflict(Box::new(object("9")))
        );
        let seen = seen.await.expect("server");
        let path = "/apis/a.test/v1/namespaces/shop/widgets/web";
        assert!(seen[0].0.starts_with(&format!("PUT {path}?")));
        assert!(seen[0].0.contains("dryRun=All"), "{}", seen[0].0);
        assert!(seen[1].0.starts_with(&format!("GET {path} ")));

        let (client, seen) = server(vec![(200, object("8"))]).await;
        assert_eq!(
            replace_edited_with(client, &target, &object("7")).await,
            ReplaceOutcome::Saved(Box::new(object("8")))
        );
        assert!(!seen.await.expect("server")[0].0.contains("dryRun"));
    }

    #[tokio::test]
    async fn a_conflict_that_cannot_be_looked_at_is_not_a_refusal() {
        let (client, _seen) = server(vec![
            failure(409, "Conflict", "the object has been modified"),
            failure(403, "Forbidden", "cannot get"),
        ])
        .await;
        assert!(matches!(
            dry_run_replace_with(client, &target(), &object("7", "mine")).await,
            DryRunOutcome::Unavailable(message) if message.contains("has been modified")
        ));
    }

    #[test]
    fn refusals_are_told_from_checks_that_could_not_run() {
        let classify = |code, reason, message| {
            let (_, status) = failure(code, reason, message);
            let status: kube::core::Status = serde_json::from_value(status).expect("status");
            classify_dry_run_error(kube::Error::Api(Box::new(status)))
        };
        for (code, reason, message) in [
            (422, "Invalid", "spec.replicas: Invalid value: -1"),
            (
                403,
                "Forbidden",
                "pods \"x\" is forbidden: violates PodSecurity \"restricted:latest\"",
            ),
            (
                400,
                "BadRequest",
                "admission webhook \"policy.example.test\" denied the request: no",
            ),
        ] {
            assert!(
                matches!(classify(code, reason, message), DryRunOutcome::Rejected(_)),
                "{message}"
            );
        }
        for (code, reason, message) in [
            (
                403,
                "Forbidden",
                "configmaps \"cfg\" is forbidden: User \"dev\" cannot update resource \"configmaps\"",
            ),
            (
                400,
                "BadRequest",
                "admission webhook \"policy.example.test\" does not support dry run",
            ),
            (500, "InternalError", "failed calling webhook"),
            (405, "MethodNotAllowed", "not supported"),
        ] {
            assert!(
                matches!(
                    classify(code, reason, message),
                    DryRunOutcome::Unavailable(_)
                ),
                "{message}"
            );
        }
        assert!(matches!(
            classify_dry_run_error(kube::Error::TlsRequired),
            DryRunOutcome::Unavailable(_)
        ));
    }
}
