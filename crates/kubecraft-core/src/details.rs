//! What the details drawer shows about one Kubernetes object.
//!
//! [`describe`] turns a raw object into sections of labelled values without any I/O.
//! [`fetch_details`] adds what lives in other objects: recent events and related resources
//! such as the pods of a Deployment. Labels are localization keys; names, units and API
//! terms are kept as Kubernetes spells them.
//!
//! Secret values never reach these sections: environment variables and volumes only name the
//! Secret they come from.

use std::path::Path;
use std::time::Duration;

use jiff::Timestamp;
use kube::Client;
use serde_json::{Map, Value};

use crate::error::CoreError;
use crate::resources::{
    RawListQuery, RawResourcePage, ResourceCell, ResourceDef, Tone, age_at, bool_at, get,
    get_raw_resource, join_or_dash, list_raw_resources, phase_tone, plain, resource_def,
    string_list, text_at, toned, u64_at,
};

mod custom;

pub(crate) use custom::fetch_custom_details;

/// Longest ConfigMap entry or similar text shown in the drawer; the YAML tab has all of it.
const MAX_BLOCK_CHARS: usize = 4_000;
/// Most entries kept from one list of the object.
const MAX_ITEMS: usize = 200;
/// Most related objects and events requested from the API server.
const MAX_RELATED: u32 = 200;
const MAX_EVENTS: u32 = 500;
/// Most events kept, newest first.
const MAX_SHOWN_EVENTS: usize = 30;
const DETAILS_TIMEOUT: Duration = Duration::from_secs(15);

/// Holds a copy of the whole object, including the data of a Secret.
const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";

/// Id of a static pod, on the copy that the API server keeps.
const MIRROR_POD: &str = "kubernetes.io/config.mirror";

/// A label of the interface, or a name that comes from the object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetailLabel {
    /// A localization key.
    Key(&'static str),
    Name(String),
}

/// Another object, and the page that lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceLink {
    pub title_key: &'static str,
    pub namespace: Option<String>,
    pub name: String,
}

/// State of a container, in the words of the API; the UI words the rest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerState {
    /// `running`, `waiting` or `terminated`.
    pub state: String,
    pub reason: Option<String>,
    pub exit_code: Option<i64>,
    pub ready: bool,
    pub tone: Tone,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetailValue {
    Text(ResourceCell),
    State(ContainerState),
    /// An RFC 3339 time.
    Time(String),
    /// A localization key, for values that are words of the interface.
    Word(&'static str),
    /// A few short values side by side.
    Chips(Vec<ResourceCell>),
    /// A list that may be long, one entry per line.
    Items(Vec<String>),
    /// Text with its own line breaks.
    Block(String),
    Link {
        text: String,
        link: ResourceLink,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailField {
    pub label: DetailLabel,
    pub value: DetailValue,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DetailTable {
    /// Localization keys.
    pub columns: Vec<&'static str>,
    pub rows: Vec<Vec<DetailValue>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailSection {
    /// Title shared by consecutive sections, such as "Containers" above each container.
    pub group: Option<&'static str>,
    pub title: DetailLabel,
    /// State of what the section describes, such as a running container.
    pub tone: Tone,
    pub fields: Vec<DetailField>,
    pub table: Option<DetailTable>,
}

/// One kind of event, as aggregated by Kubernetes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailEvent {
    pub reason: String,
    pub message: String,
    pub warning: bool,
    pub count: u64,
    /// RFC 3339 time of the last occurrence.
    pub last_seen: Option<String>,
    pub source: String,
}

/// Objects related to the described one, or why they could not be listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelatedSection {
    /// Localization key.
    pub title: &'static str,
    pub table: Result<DetailTable, String>,
    /// Whether the API server had more objects than were requested.
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetailSnapshot {
    /// [`describe`] of the object this snapshot was built from.
    pub sections: Vec<DetailSection>,
    pub related: Vec<RelatedSection>,
    /// Newest first.
    pub events: Result<Vec<DetailEvent>, String>,
}

impl DetailSection {
    fn new(title: &'static str) -> Self {
        Self {
            group: None,
            title: DetailLabel::Key(title),
            tone: Tone::Normal,
            fields: Vec::new(),
            table: None,
        }
    }

    fn named(group: &'static str, name: String) -> Self {
        Self {
            group: Some(group),
            title: DetailLabel::Name(name),
            ..Self::new(group)
        }
    }

    fn with_table(title: &'static str, columns: &[&'static str]) -> Self {
        Self {
            table: Some(DetailTable {
                columns: columns.to_vec(),
                rows: Vec::new(),
            }),
            ..Self::new(title)
        }
    }

    fn is_empty(&self) -> bool {
        self.fields.is_empty()
            && self
                .table
                .as_ref()
                .is_none_or(|table| table.rows.is_empty())
    }

    fn row(&mut self, row: Vec<DetailValue>) {
        if let Some(table) = &mut self.table
            && table.rows.len() < MAX_ITEMS
        {
            table.rows.push(row);
        }
    }

    fn push(&mut self, label: &'static str, value: DetailValue) {
        self.fields.push(DetailField {
            label: DetailLabel::Key(label),
            value,
        });
    }

    fn push_named(&mut self, label: &str, value: DetailValue) {
        self.fields.push(DetailField {
            label: DetailLabel::Name(label.to_owned()),
            value,
        });
    }

    fn cell(&mut self, label: &'static str, cell: ResourceCell) {
        self.push(label, DetailValue::Text(cell));
    }

    /// Adds the string, number or boolean at `path`, if the object has one.
    fn scalar(&mut self, label: &'static str, raw: &Value, path: &[&str]) {
        if let Some(text) = get(raw, path).and_then(scalar_text) {
            self.cell(label, plain(text));
        }
    }

    fn flag(&mut self, label: &'static str, raw: &Value, path: &[&str]) {
        if let Some(value) = bool_at(raw, path) {
            self.push(label, yes_no(value));
        }
    }

    fn time(&mut self, label: &'static str, raw: &Value, path: &[&str]) {
        if let Some(time) = text_at(raw, path) {
            self.push(label, DetailValue::Time(time));
        }
    }

    fn chips(&mut self, label: &'static str, chips: Vec<String>) {
        if !chips.is_empty() {
            self.push(
                label,
                DetailValue::Chips(chips.into_iter().take(MAX_ITEMS).map(plain).collect()),
            );
        }
    }

    fn items(&mut self, label: &'static str, items: Vec<String>) {
        if !items.is_empty() {
            self.push(
                label,
                DetailValue::Items(items.into_iter().take(MAX_ITEMS).collect()),
            );
        }
    }

    fn link(
        &mut self,
        label: &'static str,
        title_key: &'static str,
        namespace: Option<&str>,
        name: Option<String>,
    ) {
        if let Some(name) = name.filter(|name| !name.is_empty()) {
            self.push(label, link(title_key, namespace, name));
        }
    }
}

// ---------------------------------------------------------------- small helpers

fn yes_no(value: bool) -> DetailValue {
    DetailValue::Word(if value { "yes" } else { "no" })
}

fn text(value: impl Into<String>) -> DetailValue {
    DetailValue::Text(plain(value))
}

fn text_or_dash(raw: &Value, path: &[&str]) -> DetailValue {
    text(
        get(raw, path)
            .and_then(scalar_text)
            .unwrap_or_else(|| "—".to_owned()),
    )
}

fn link(title_key: &'static str, namespace: Option<&str>, name: String) -> DetailValue {
    DetailValue::Link {
        text: name.clone(),
        link: ResourceLink {
            title_key,
            namespace: namespace.map(str::to_owned),
            name,
        },
    }
}

/// A link to an object of `kind`, or `Kind/name` when Kubecraft has no page for that kind.
fn kind_link(
    kind: &str,
    api_group: Option<&str>,
    namespace: Option<&str>,
    name: &str,
) -> DetailValue {
    let label = format!("{kind}/{name}");
    match definition_of(kind, api_group) {
        Some(definition) if !definition.namespaced || namespace.is_some() => DetailValue::Link {
            text: label,
            link: ResourceLink {
                title_key: definition.title_key,
                namespace: namespace
                    .filter(|_| definition.namespaced)
                    .map(str::to_owned),
                name: name.to_owned(),
            },
        },
        _ => text(label),
    }
}

/// The page of a kind. The group, when known, tells apart kinds that share a name.
fn definition_of(kind: &str, api_group: Option<&str>) -> Option<ResourceDef> {
    crate::resources::all_resource_definitions()
        .into_iter()
        .find(|definition| {
            definition.kind == kind && api_group.is_none_or(|group| definition.group == group)
        })
}

fn group_of(api_version: &str) -> &str {
    api_version.split_once('/').map_or("", |(group, _)| group)
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn array<'a>(raw: &'a Value, path: &[&str]) -> &'a [Value] {
    get(raw, path)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn object<'a>(raw: &'a Value, path: &[&str]) -> Option<&'a Map<String, Value>> {
    get(raw, path).and_then(Value::as_object)
}

/// `key=value` for every entry of a string map.
fn pairs(raw: &Value, path: &[&str]) -> Vec<String> {
    object(raw, path)
        .into_iter()
        .flatten()
        .map(|(key, value)| match scalar_text(value) {
            Some(value) => format!("{key}={value}"),
            None => key.clone(),
        })
        .collect()
}

/// `cpu: 200m` for every entry of a resource list.
fn quantities(raw: &Value, path: &[&str]) -> Vec<String> {
    object(raw, path)
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some(format!("{key}: {}", scalar_text(value)?)))
        .collect()
}

fn clipped(value: &str) -> String {
    match value.char_indices().nth(MAX_BLOCK_CHARS) {
        Some((end, _)) => format!("{}…", &value[..end]),
        None => value.to_owned(),
    }
}

/// A label selector the way `kubectl` prints it.
fn selector_terms(selector: Option<&Value>) -> Vec<String> {
    let Some(selector) = selector else {
        return Vec::new();
    };
    let mut terms = pairs(selector, &["matchLabels"]);
    for expression in array(selector, &["matchExpressions"]) {
        let key = text_at(expression, &["key"]).unwrap_or_default();
        let values = string_list(expression, &["values"]).join(",");
        match text_at(expression, &["operator"]).as_deref() {
            Some("In") => terms.push(format!("{key} in ({values})")),
            Some("NotIn") => terms.push(format!("{key} notin ({values})")),
            Some("Exists") => terms.push(key),
            Some("DoesNotExist") => terms.push(format!("!{key}")),
            _ => {}
        }
    }
    terms
}

fn condition_chips(raw: &Value) -> Vec<ResourceCell> {
    array(raw, &["status", "conditions"])
        .iter()
        .take(MAX_ITEMS)
        .filter_map(|condition| {
            let kind = text_at(condition, &["type"])?;
            let holds = text_at(condition, &["status"]).as_deref() == Some("True");
            // These report a problem when they hold; the others report one when they do not.
            let bad = kind.ends_with("Pressure")
                || kind.ends_with("Failure")
                || matches!(
                    kind.as_str(),
                    "Failed" | "FailureTarget" | "NetworkUnavailable" | "DisruptionTarget"
                );
            let tone = match (holds, bad) {
                (true, false) => Tone::Success,
                (true, true) => Tone::Error,
                (false, true) => Tone::Muted,
                (false, false) => Tone::Warning,
            };
            let reason = text_at(condition, &["reason"]).filter(|_| holds == bad);
            Some(toned(
                match reason {
                    Some(reason) => format!("{kind}: {reason}"),
                    None => kind,
                },
                tone,
            ))
        })
        // A healthy node lists every pressure it does not have; that is noise.
        .filter(|chip| chip.tone != Tone::Muted)
        .collect()
}

fn push_conditions(section: &mut DetailSection, raw: &Value) {
    let chips = condition_chips(raw);
    if !chips.is_empty() {
        section.push("detail-conditions", DetailValue::Chips(chips));
    }
}

// --------------------------------------------------------------------- describe

/// Describes `raw`, an object of the page `title_key`. Missing fields are left out.
pub fn describe(title_key: &str, raw: &Value) -> Vec<DetailSection> {
    let namespace = text_at(raw, &["metadata", "namespace"]);
    let namespace = namespace.as_deref();
    let mut sections = vec![metadata_section(raw, namespace)];
    match title_key {
        "nav-pods" => describe_pod(&mut sections, raw, namespace),
        "nav-nodes" => describe_node(&mut sections, raw),
        "nav-deployments"
        | "nav-statefulsets"
        | "nav-daemonsets"
        | "nav-replicasets"
        | "nav-replicationcontrollers" => describe_workload(&mut sections, raw, namespace),
        "nav-jobs" => describe_job(&mut sections, raw, namespace),
        "nav-cronjobs" => describe_cronjob(&mut sections, raw, namespace),
        "nav-services" => describe_service(&mut sections, raw),
        "nav-endpoints" => describe_endpoints(&mut sections, raw, namespace),
        "nav-endpointslices" => describe_endpoint_slice(&mut sections, raw, namespace),
        "nav-ingresses" => describe_ingress(&mut sections, raw, namespace),
        "nav-ingressclasses" => describe_ingress_class(&mut sections, raw),
        "nav-networkpolicies" => describe_network_policy(&mut sections, raw),
        "nav-configmaps" => describe_config_map(&mut sections, raw),
        "nav-secrets" => {
            let mut section = DetailSection::new("detail-configuration");
            section.flag("detail-immutable", raw, &["immutable"]);
            sections.push(section);
        }
        "nav-resourcequotas" => describe_quota(&mut sections, raw),
        "nav-limitranges" => describe_limit_range(&mut sections, raw),
        "nav-hpa" => describe_hpa(&mut sections, raw, namespace),
        "nav-pdb" => describe_pdb(&mut sections, raw),
        "nav-priorityclasses" => {
            let mut section = DetailSection::new("detail-configuration");
            section.scalar("detail-description", raw, &["description"]);
            section.scalar("detail-preemption-policy", raw, &["preemptionPolicy"]);
            sections.push(section);
        }
        "nav-runtimeclasses" => {
            let mut section = DetailSection::new("detail-configuration");
            section.chips(
                "detail-overhead",
                quantities(raw, &["overhead", "podFixed"]),
            );
            section.chips(
                "detail-node-selector",
                pairs(raw, &["scheduling", "nodeSelector"]),
            );
            sections.push(section);
        }
        "nav-leases" => {
            let mut section = DetailSection::new("detail-configuration");
            section.time("detail-acquired", raw, &["spec", "acquireTime"]);
            section.time("detail-renewed", raw, &["spec", "renewTime"]);
            section.scalar("detail-transitions", raw, &["spec", "leaseTransitions"]);
            sections.push(section);
        }
        "nav-persistentvolumes" => describe_volume(&mut sections, raw),
        "nav-persistentvolumeclaims" => describe_claim(&mut sections, raw),
        "nav-storageclasses" => {
            let mut section = DetailSection::new("detail-configuration");
            section.flag("detail-volume-expansion", raw, &["allowVolumeExpansion"]);
            section.chips("detail-mount-options", string_list(raw, &["mountOptions"]));
            section.items("detail-parameters", pairs(raw, &["parameters"]));
            sections.push(section);
        }
        "nav-volumeattachments" => {
            let mut section = DetailSection::new("detail-configuration");
            section.link(
                "detail-node",
                "nav-nodes",
                None,
                text_at(raw, &["spec", "nodeName"]),
            );
            section.link(
                "detail-persistent-volume",
                "nav-persistentvolumes",
                None,
                text_at(raw, &["spec", "source", "persistentVolumeName"]),
            );
            for path in ["attachError", "detachError"] {
                if let Some(message) = text_at(raw, &["status", path, "message"]) {
                    section.cell("detail-error", toned(message, Tone::Error));
                }
            }
            sections.push(section);
        }
        "nav-events" => describe_event(&mut sections, raw),
        "nav-serviceaccounts" => {
            let mut section = DetailSection::new("detail-configuration");
            section.flag(
                "detail-automount-token",
                raw,
                &["automountServiceAccountToken"],
            );
            section.chips(
                "detail-image-pull-secrets",
                names(raw, &["imagePullSecrets"]),
            );
            section.chips("detail-mountable-secrets", names(raw, &["secrets"]));
            sections.push(section);
        }
        "nav-roles" | "nav-clusterroles" => describe_role(&mut sections, raw),
        "nav-rolebindings" | "nav-clusterrolebindings" => {
            describe_binding(&mut sections, raw, namespace);
        }
        "nav-mutatingwebhooks" | "nav-validatingwebhooks" => {
            describe_webhooks(&mut sections, raw);
        }
        "nav-validatingadmissionpolicies" | "nav-mutatingadmissionpolicies" => {
            describe_admission_policy(&mut sections, raw);
        }
        "nav-crd-definitions" => describe_crd(&mut sections, raw),
        key if crate::custom::parse_page_key(key).is_some() => {
            custom::describe_custom(&mut sections, raw);
        }
        _ => {}
    }
    sections.retain(|section| !section.is_empty());
    sections
}

fn names(raw: &Value, path: &[&str]) -> Vec<String> {
    array(raw, path)
        .iter()
        .filter_map(|item| text_at(item, &["name"]))
        .collect()
}

fn metadata_section(raw: &Value, namespace: Option<&str>) -> DetailSection {
    let mut section = DetailSection::new("detail-properties");
    section.time("detail-created", raw, &["metadata", "creationTimestamp"]);
    section.time("detail-deleted", raw, &["metadata", "deletionTimestamp"]);
    section.scalar("col-name", raw, &["metadata", "name"]);
    section.link(
        "col-namespace",
        "nav-namespaces",
        None,
        namespace.map(str::to_owned),
    );
    section.chips("detail-labels", pairs(raw, &["metadata", "labels"]));
    section.items(
        "detail-annotations",
        object(raw, &["metadata", "annotations"])
            .into_iter()
            .flatten()
            .filter(|(key, _)| key.as_str() != LAST_APPLIED)
            .map(|(key, value)| clipped(&format!("{key}={}", value.as_str().unwrap_or_default())))
            .collect(),
    );
    for owner in array(raw, &["metadata", "ownerReferences"])
        .iter()
        .take(MAX_ITEMS)
    {
        let (Some(kind), Some(name)) = (text_at(owner, &["kind"]), text_at(owner, &["name"]))
        else {
            continue;
        };
        let api_version = text_at(owner, &["apiVersion"]).unwrap_or_default();
        section.push(
            "detail-controlled-by",
            kind_link(&kind, Some(group_of(&api_version)), namespace, &name),
        );
    }
    section.chips(
        "detail-finalizers",
        string_list(raw, &["metadata", "finalizers"]),
    );
    section
}

// ------------------------------------------------------------------------- pods

/// The state `kubectl get pods` prints, which says more than the phase.
fn pod_state(raw: &Value) -> ResourceCell {
    let phase = text_at(raw, &["status", "phase"]).unwrap_or_else(|| "Unknown".to_owned());
    if get(raw, &["metadata", "deletionTimestamp"]).is_some() {
        return toned("Terminating", Tone::Warning);
    }
    if let Some(reason) = text_at(raw, &["status", "reason"]) {
        return toned(reason, Tone::Error);
    }
    let statuses = array(raw, &["status", "initContainerStatuses"])
        .iter()
        .chain(array(raw, &["status", "containerStatuses"]));
    for status in statuses.clone() {
        if let Some(reason) = text_at(status, &["state", "waiting", "reason"])
            && !matches!(reason.as_str(), "ContainerCreating" | "PodInitializing")
        {
            return toned(reason, Tone::Error);
        }
    }
    // Sidecars of a pod that succeeded are killed, which is not a failure.
    if phase != "Succeeded" {
        for status in statuses {
            if let Some(code) = get(status, &["state", "terminated", "exitCode"])
                .and_then(Value::as_i64)
                .filter(|code| *code != 0)
            {
                let reason = text_at(status, &["state", "terminated", "reason"])
                    .unwrap_or_else(|| format!("ExitCode:{code}"));
                return toned(reason, Tone::Error);
            }
        }
    }
    let tone = phase_tone(&phase);
    toned(phase, tone)
}

fn pod_ready(raw: &Value) -> String {
    let statuses = array(raw, &["status", "containerStatuses"]);
    let total = array(raw, &["spec", "containers"])
        .len()
        .max(statuses.len());
    let ready = statuses
        .iter()
        .filter(|status| bool_at(status, &["ready"]) == Some(true))
        .count();
    format!("{ready}/{total}")
}

fn pod_restarts(raw: &Value) -> u64 {
    array(raw, &["status", "containerStatuses"])
        .iter()
        .filter_map(|status| u64_at(status, &["restartCount"]))
        .sum()
}

fn describe_pod(sections: &mut Vec<DetailSection>, raw: &Value, namespace: Option<&str>) {
    let mut section = DetailSection::new("detail-status");
    section.cell("col-status", pod_state(raw));
    if let Some(message) = text_at(raw, &["status", "message"]) {
        section.cell("detail-message", plain(message));
    }
    section.cell("col-ready", plain(pod_ready(raw)));
    section.cell("pod-restarts", plain(pod_restarts(raw).to_string()));
    section.link(
        "detail-node",
        "nav-nodes",
        None,
        text_at(raw, &["spec", "nodeName"]),
    );
    let mut ips: Vec<String> = array(raw, &["status", "podIPs"])
        .iter()
        .filter_map(|ip| text_at(ip, &["ip"]))
        .collect();
    if ips.is_empty() {
        ips.extend(text_at(raw, &["status", "podIP"]));
    }
    section.chips("detail-pod-ips", ips);
    section.scalar("detail-host-ip", raw, &["status", "hostIP"]);
    section.scalar("detail-qos-class", raw, &["status", "qosClass"]);
    push_conditions(&mut section, raw);
    sections.push(section);
    describe_pod_spec(sections, raw, &["spec"], namespace, Some(raw));
}

/// Scheduling, volumes and containers of a pod, or of the pod template of a workload.
/// `pod` carries the container statuses when there is a real pod.
fn describe_pod_spec(
    sections: &mut Vec<DetailSection>,
    raw: &Value,
    path: &[&str],
    namespace: Option<&str>,
    pod: Option<&Value>,
) {
    let Some(spec) = get(raw, path) else {
        return;
    };
    let mut section = DetailSection::new("detail-scheduling");
    section.link(
        "detail-service-account",
        "nav-serviceaccounts",
        namespace,
        text_at(spec, &["serviceAccountName"]),
    );
    section.link(
        "detail-priority-class",
        "nav-priorityclasses",
        None,
        text_at(spec, &["priorityClassName"]),
    );
    section.link(
        "detail-runtime-class",
        "nav-runtimeclasses",
        None,
        text_at(spec, &["runtimeClassName"]),
    );
    section.scalar("detail-restart-policy", spec, &["restartPolicy"]);
    if let Some(seconds) = u64_at(spec, &["terminationGracePeriodSeconds"]) {
        section.cell("detail-grace-period", plain(format!("{seconds}s")));
    }
    for (key, name) in [
        ("hostNetwork", "detail-host-network"),
        ("hostPID", "detail-host-pid"),
        ("hostIPC", "detail-host-ipc"),
    ] {
        if bool_at(spec, &[key]) == Some(true) {
            section.push(name, yes_no(true));
        }
    }
    section.chips("detail-node-selector", pairs(spec, &["nodeSelector"]));
    section.items(
        "detail-tolerations",
        array(spec, &["tolerations"])
            .iter()
            .map(toleration_text)
            .collect(),
    );
    section.chips(
        "detail-affinity",
        object(spec, &["affinity"])
            .into_iter()
            .flatten()
            .map(|(kind, _)| kind.clone())
            .collect(),
    );
    section.chips(
        "detail-image-pull-secrets",
        names(spec, &["imagePullSecrets"]),
    );
    sections.push(section);

    let mut section = DetailSection::new("detail-volumes");
    for volume in array(spec, &["volumes"]).iter().take(MAX_ITEMS) {
        let name = text_at(volume, &["name"]).unwrap_or_default();
        section.push_named(&name, volume_value(volume, namespace));
    }
    sections.push(section);

    for (group, key, status_key) in [
        (
            "detail-init-containers",
            "initContainers",
            "initContainerStatuses",
        ),
        ("detail-containers", "containers", "containerStatuses"),
        (
            "detail-ephemeral-containers",
            "ephemeralContainers",
            "ephemeralContainerStatuses",
        ),
    ] {
        for container in array(spec, &[key]).iter().take(MAX_ITEMS) {
            let name = text_at(container, &["name"]).unwrap_or_default();
            let status = pod.and_then(|pod| {
                array(pod, &["status", status_key])
                    .iter()
                    .find(|status| text_at(status, &["name"]).as_deref() == Some(name.as_str()))
            });
            sections.push(container_section(group, name, container, status));
        }
    }
}

fn toleration_text(toleration: &Value) -> String {
    let key = text_at(toleration, &["key"]).unwrap_or_else(|| "*".to_owned());
    let mut line = match text_at(toleration, &["value"]) {
        Some(value) => format!("{key}={value}"),
        None => key,
    };
    if let Some(effect) = text_at(toleration, &["effect"]) {
        line.push_str(&format!(":{effect}"));
    }
    if let Some(seconds) = get(toleration, &["tolerationSeconds"]).and_then(Value::as_i64) {
        line.push_str(&format!(" ({seconds}s)"));
    }
    line
}

fn volume_value(volume: &Value, namespace: Option<&str>) -> DetailValue {
    for (path, kind) in [
        (["configMap", "name"], "ConfigMap"),
        (["secret", "secretName"], "Secret"),
        (
            ["persistentVolumeClaim", "claimName"],
            "PersistentVolumeClaim",
        ),
    ] {
        if let Some(name) = text_at(volume, &path) {
            return kind_link(kind, Some(""), namespace, &name);
        }
    }
    if let Some(path) = text_at(volume, &["hostPath", "path"]) {
        return text(format!("hostPath: {path}"));
    }
    if let Some(nfs) = get(volume, &["nfs"]) {
        let server = text_at(nfs, &["server"]).unwrap_or_default();
        let path = text_at(nfs, &["path"]).unwrap_or_default();
        return text(format!("nfs: {server}:{path}"));
    }
    if get(volume, &["projected"]).is_some() {
        let sources: Vec<String> = array(volume, &["projected", "sources"])
            .iter()
            .filter_map(Value::as_object)
            .flatten()
            .map(|(kind, source)| match text_at(source, &["name"]) {
                Some(name) => format!("{kind}/{name}"),
                None => kind.clone(),
            })
            .collect();
        return text(format!("projected: {}", join_or_dash(&sources)));
    }
    if let Some(empty) = get(volume, &["emptyDir"]) {
        let options: Vec<String> = ["medium", "sizeLimit"]
            .iter()
            .filter_map(|key| text_at(empty, &[key]))
            .collect();
        return text(if options.is_empty() {
            "emptyDir".to_owned()
        } else {
            format!("emptyDir: {}", options.join(", "))
        });
    }
    if let Some(driver) = text_at(volume, &["csi", "driver"]) {
        return text(format!("csi: {driver}"));
    }
    // Every other source is an object under the name of its type.
    text(
        volume
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, _)| key.as_str())
            .find(|key| *key != "name")
            .unwrap_or("—"),
    )
}

fn container_state(state: &Value, ready: bool) -> Option<ContainerState> {
    let (kind, body) = state.as_object()?.iter().next()?;
    let reason = text_at(body, &["reason"]);
    let exit_code = get(body, &["exitCode"]).and_then(Value::as_i64);
    let ready = ready && kind == "running";
    let tone = match kind.as_str() {
        "running" if ready => Tone::Success,
        "running" => Tone::Warning,
        "terminated" if exit_code == Some(0) => Tone::Muted,
        "terminated" => Tone::Error,
        _ => match reason.as_deref() {
            None | Some("ContainerCreating" | "PodInitializing") => Tone::Warning,
            _ => Tone::Error,
        },
    };
    Some(ContainerState {
        state: kind.clone(),
        reason,
        exit_code,
        ready,
        tone,
    })
}

fn container_section(
    group: &'static str,
    name: String,
    container: &Value,
    status: Option<&Value>,
) -> DetailSection {
    let mut section = DetailSection::named(group, name);
    if let Some(status) = status {
        let ready = bool_at(status, &["ready"]) == Some(true);
        if let Some(state) = get(status, &["state"]).and_then(|state| container_state(state, ready))
        {
            section.tone = state.tone;
            section.push("col-status", DetailValue::State(state));
        }
        if let Some(message) = text_at(status, &["state", "waiting", "message"])
            .or_else(|| text_at(status, &["state", "terminated", "message"]))
        {
            section.cell("detail-message", plain(clipped(&message)));
        }
        section.time("detail-started", status, &["state", "running", "startedAt"]);
        if let Some(last) =
            get(status, &["lastState"]).and_then(|state| container_state(state, false))
        {
            section.push("detail-last-state", DetailValue::State(last));
            section.time(
                "detail-last-finished",
                status,
                &["lastState", "terminated", "finishedAt"],
            );
        }
        if let Some(restarts) = u64_at(status, &["restartCount"]) {
            section.cell("pod-restarts", plain(restarts.to_string()));
        }
    }
    section.scalar("detail-image", container, &["image"]);
    section.scalar("detail-image-pull-policy", container, &["imagePullPolicy"]);
    section.chips(
        "col-ports",
        array(container, &["ports"])
            .iter()
            .filter_map(|port| {
                let number = u64_at(port, &["containerPort"])?;
                let protocol = text_at(port, &["protocol"]).unwrap_or_else(|| "TCP".to_owned());
                Some(match text_at(port, &["name"]) {
                    Some(name) => format!("{name}: {number}/{protocol}"),
                    None => format!("{number}/{protocol}"),
                })
            })
            .collect(),
    );
    section.items("detail-environment", environment(container));
    section.items(
        "detail-mounts",
        array(container, &["volumeMounts"])
            .iter()
            .map(mount_text)
            .collect(),
    );
    for (label, key) in [
        ("detail-liveness", "livenessProbe"),
        ("detail-readiness", "readinessProbe"),
        ("detail-startup", "startupProbe"),
    ] {
        if let Some(probe) = get(container, &[key]) {
            section.chips(label, probe_terms(probe));
        }
    }
    for (label, key) in [("detail-command", "command"), ("detail-arguments", "args")] {
        let words = string_list(container, &[key]);
        if !words.is_empty() {
            section.push(label, DetailValue::Block(clipped(&words.join(" "))));
        }
    }
    section.chips(
        "detail-requests",
        quantities(container, &["resources", "requests"]),
    );
    section.chips(
        "detail-limits",
        quantities(container, &["resources", "limits"]),
    );
    section
}

/// Variables of a container. Values taken from other objects are named, never resolved.
fn environment(container: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    for source in array(container, &["envFrom"]) {
        let prefix = text_at(source, &["prefix"]).unwrap_or_default();
        for (key, kind) in [("configMapRef", "ConfigMap"), ("secretRef", "Secret")] {
            if let Some(name) = text_at(source, &[key, "name"]) {
                lines.push(format!("{prefix}* ← {kind} {name}"));
            }
        }
    }
    for variable in array(container, &["env"]) {
        let name = text_at(variable, &["name"]).unwrap_or_default();
        let from = |key: &str, field: &str| text_at(variable, &["valueFrom", key, field]);
        let line = if let Some(key) = from("secretKeyRef", "key") {
            let object = from("secretKeyRef", "name").unwrap_or_default();
            format!("{name} ← Secret {object}/{key}")
        } else if let Some(key) = from("configMapKeyRef", "key") {
            let object = from("configMapKeyRef", "name").unwrap_or_default();
            format!("{name} ← ConfigMap {object}/{key}")
        } else if let Some(path) = from("fieldRef", "fieldPath") {
            format!("{name} ← {path}")
        } else if let Some(resource) = from("resourceFieldRef", "resource") {
            format!("{name} ← {resource}")
        } else {
            let value = text_at(variable, &["value"]).unwrap_or_default();
            format!("{name}={}", clipped(&value))
        };
        lines.push(line);
    }
    lines
}

fn mount_text(mount: &Value) -> String {
    let path = text_at(mount, &["mountPath"]).unwrap_or_default();
    let name = text_at(mount, &["name"]).unwrap_or_default();
    let sub_path = text_at(mount, &["subPath"])
        .map(|sub_path| format!("/{sub_path}"))
        .unwrap_or_default();
    let mode = if bool_at(mount, &["readOnly"]) == Some(true) {
        "ro"
    } else {
        "rw"
    };
    format!("{path} ← {name}{sub_path} ({mode})")
}

fn probe_terms(probe: &Value) -> Vec<String> {
    let mut terms = Vec::new();
    if let Some(http) = get(probe, &["httpGet"]) {
        let scheme = text_at(http, &["scheme"])
            .unwrap_or_else(|| "HTTP".to_owned())
            .to_lowercase();
        let host = text_at(http, &["host"]).unwrap_or_default();
        let port = get(http, &["port"])
            .and_then(scalar_text)
            .unwrap_or_default();
        let path = text_at(http, &["path"]).unwrap_or_else(|| "/".to_owned());
        terms.push("http-get".to_owned());
        terms.push(format!("{scheme}://{host}:{port}{path}"));
    } else if let Some(port) = get(probe, &["tcpSocket", "port"]).and_then(scalar_text) {
        terms.push(format!("tcp-socket :{port}"));
    } else if let Some(port) = get(probe, &["grpc", "port"]).and_then(scalar_text) {
        terms.push(format!("grpc :{port}"));
    } else if get(probe, &["exec"]).is_some() {
        terms.push("exec".to_owned());
        terms.push(clipped(&string_list(probe, &["exec", "command"]).join(" ")));
    }
    let number = |key: &str, default: u64| u64_at(probe, &[key]).unwrap_or(default);
    terms.push(format!("delay={}s", number("initialDelaySeconds", 0)));
    terms.push(format!("timeout={}s", number("timeoutSeconds", 1)));
    terms.push(format!("period={}s", number("periodSeconds", 10)));
    terms.push(format!("#success={}", number("successThreshold", 1)));
    terms.push(format!("#failure={}", number("failureThreshold", 3)));
    terms
}

// -------------------------------------------------------------------- workloads

/// Selector of a workload, whose format differs for ReplicationControllers.
fn workload_selector(raw: &Value) -> Vec<String> {
    let selector = get(raw, &["spec", "selector"]);
    let is_label_selector = selector.is_some_and(|selector| {
        selector.get("matchLabels").is_some_and(Value::is_object)
            || selector
                .get("matchExpressions")
                .is_some_and(Value::is_array)
    });
    if is_label_selector {
        selector_terms(selector)
    } else {
        pairs(raw, &["spec", "selector"])
    }
}

fn describe_workload(sections: &mut Vec<DetailSection>, raw: &Value, namespace: Option<&str>) {
    let mut section = DetailSection::new("detail-configuration");
    section.scalar("col-replicas", raw, &["spec", "replicas"]);
    section.chips("detail-selector", workload_selector(raw));
    let strategy = ["strategy", "updateStrategy"]
        .iter()
        .find_map(|key| get(raw, &["spec", key]));
    if let Some(strategy) = strategy {
        let mut terms: Vec<String> = text_at(strategy, &["type"]).into_iter().collect();
        terms.extend(pairs(strategy, &["rollingUpdate"]));
        section.chips("detail-strategy", terms);
    }
    section.scalar(
        "detail-pod-management",
        raw,
        &["spec", "podManagementPolicy"],
    );
    section.link(
        "detail-service",
        "nav-services",
        namespace,
        text_at(raw, &["spec", "serviceName"]),
    );
    section.chips(
        "detail-claim-templates",
        array(raw, &["spec", "volumeClaimTemplates"])
            .iter()
            .filter_map(|claim| {
                let name = text_at(claim, &["metadata", "name"])?;
                let size = text_at(claim, &["spec", "resources", "requests", "storage"]);
                Some(match size {
                    Some(size) => format!("{name}: {size}"),
                    None => name,
                })
            })
            .collect(),
    );
    if bool_at(raw, &["spec", "paused"]) == Some(true) {
        section.push("detail-paused", yes_no(true));
    }
    push_conditions(&mut section, raw);
    sections.push(section);
    describe_pod_spec(
        sections,
        raw,
        &["spec", "template", "spec"],
        namespace,
        None,
    );
}

fn describe_job(sections: &mut Vec<DetailSection>, raw: &Value, namespace: Option<&str>) {
    let mut section = DetailSection::new("detail-configuration");
    section.chips("detail-selector", workload_selector(raw));
    section.scalar("detail-parallelism", raw, &["spec", "parallelism"]);
    section.scalar("detail-backoff-limit", raw, &["spec", "backoffLimit"]);
    section.time("detail-started", raw, &["status", "startTime"]);
    section.time("detail-finished", raw, &["status", "completionTime"]);
    push_conditions(&mut section, raw);
    sections.push(section);
    describe_pod_spec(
        sections,
        raw,
        &["spec", "template", "spec"],
        namespace,
        None,
    );
}

fn describe_cronjob(sections: &mut Vec<DetailSection>, raw: &Value, namespace: Option<&str>) {
    let mut section = DetailSection::new("detail-configuration");
    section.scalar("detail-timezone", raw, &["spec", "timeZone"]);
    section.scalar("detail-concurrency", raw, &["spec", "concurrencyPolicy"]);
    section.scalar(
        "detail-history-success",
        raw,
        &["spec", "successfulJobsHistoryLimit"],
    );
    section.scalar(
        "detail-history-failed",
        raw,
        &["spec", "failedJobsHistoryLimit"],
    );
    section.time(
        "detail-last-success",
        raw,
        &["status", "lastSuccessfulTime"],
    );
    sections.push(section);
    describe_pod_spec(
        sections,
        raw,
        &["spec", "jobTemplate", "spec", "template", "spec"],
        namespace,
        None,
    );
}

fn describe_node(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::new("detail-status");
    push_conditions(&mut section, raw);
    if bool_at(raw, &["spec", "unschedulable"]) == Some(true) {
        section.push("detail-unschedulable", yes_no(true));
    }
    section.chips(
        "detail-taints",
        array(raw, &["spec", "taints"])
            .iter()
            .map(toleration_text)
            .collect(),
    );
    section.chips(
        "col-addresses",
        array(raw, &["status", "addresses"])
            .iter()
            .filter_map(|address| {
                Some(format!(
                    "{}: {}",
                    text_at(address, &["type"])?,
                    text_at(address, &["address"])?
                ))
            })
            .collect(),
    );
    section.chips("graph-capacity", quantities(raw, &["status", "capacity"]));
    section.chips(
        "graph-allocatable",
        quantities(raw, &["status", "allocatable"]),
    );
    sections.push(section);

    let mut section = DetailSection::new("detail-system");
    for (label, key) in [
        ("detail-os-image", "osImage"),
        ("detail-os", "operatingSystem"),
        ("detail-architecture", "architecture"),
        ("detail-kernel", "kernelVersion"),
        ("detail-container-runtime", "containerRuntimeVersion"),
    ] {
        section.scalar(label, raw, &["status", "nodeInfo", key]);
    }
    section.chips("detail-pod-cidrs", string_list(raw, &["spec", "podCIDRs"]));
    sections.push(section);
}

// ---------------------------------------------------------------------- network

fn describe_service(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::new("detail-connection");
    section.chips("detail-selector", pairs(raw, &["spec", "selector"]));
    section.scalar("detail-external-name", raw, &["spec", "externalName"]);
    section.chips(
        "detail-cluster-ips",
        string_list(raw, &["spec", "clusterIPs"]),
    );
    section.chips(
        "detail-ip-families",
        string_list(raw, &["spec", "ipFamilies"]),
    );
    section.scalar("detail-ip-family-policy", raw, &["spec", "ipFamilyPolicy"]);
    section.scalar("detail-session-affinity", raw, &["spec", "sessionAffinity"]);
    section.scalar(
        "detail-internal-traffic",
        raw,
        &["spec", "internalTrafficPolicy"],
    );
    section.scalar(
        "detail-external-traffic",
        raw,
        &["spec", "externalTrafficPolicy"],
    );
    section.scalar(
        "detail-load-balancer-class",
        raw,
        &["spec", "loadBalancerClass"],
    );
    section.chips(
        "detail-source-ranges",
        string_list(raw, &["spec", "loadBalancerSourceRanges"]),
    );
    sections.push(section);
}

/// `http: 8080/TCP` for the ports of an Endpoints subset or an EndpointSlice.
fn endpoint_ports(raw: &Value) -> Vec<String> {
    array(raw, &["ports"])
        .iter()
        .filter_map(|port| {
            let number = u64_at(port, &["port"])?;
            let protocol = text_at(port, &["protocol"]).unwrap_or_else(|| "TCP".to_owned());
            Some(match text_at(port, &["name"]) {
                Some(name) => format!("{name}: {number}/{protocol}"),
                None => format!("{number}/{protocol}"),
            })
        })
        .collect()
}

fn target_value(target: Option<&Value>, namespace: Option<&str>) -> DetailValue {
    let kind = target.and_then(|target| text_at(target, &["kind"]));
    let name = target.and_then(|target| text_at(target, &["name"]));
    let own_namespace = target.and_then(|target| text_at(target, &["namespace"]));
    let namespace = own_namespace.as_deref().or(namespace);
    match (kind, name) {
        (Some(kind), Some(name)) => kind_link(&kind, Some(""), namespace, &name),
        _ => text("—"),
    }
}

const ADDRESS_COLUMNS: &[&str] = &["col-address", "detail-target", "col-ready"];

fn describe_endpoints(sections: &mut Vec<DetailSection>, raw: &Value, namespace: Option<&str>) {
    let mut section = DetailSection::with_table("col-addresses", ADDRESS_COLUMNS);
    let mut ports = Vec::new();
    for subset in array(raw, &["subsets"]) {
        ports.extend(endpoint_ports(subset));
        for (key, ready) in [("addresses", true), ("notReadyAddresses", false)] {
            for address in array(subset, &[key]) {
                section.row(vec![
                    text_or_dash(address, &["ip"]),
                    target_value(get(address, &["targetRef"]), namespace),
                    yes_no(ready),
                ]);
            }
        }
    }
    ports.sort();
    ports.dedup();
    section.chips("col-ports", ports);
    sections.push(section);
}

fn describe_endpoint_slice(
    sections: &mut Vec<DetailSection>,
    raw: &Value,
    namespace: Option<&str>,
) {
    let mut section = DetailSection::with_table("col-addresses", ADDRESS_COLUMNS);
    section.chips("col-ports", endpoint_ports(raw));
    for endpoint in array(raw, &["endpoints"]) {
        section.row(vec![
            text(join_or_dash(&string_list(endpoint, &["addresses"]))),
            target_value(get(endpoint, &["targetRef"]), namespace),
            // The API asks consumers to read a missing condition as ready.
            yes_no(bool_at(endpoint, &["conditions", "ready"]).unwrap_or(true)),
        ]);
    }
    sections.push(section);
}

fn ingress_backend(backend: Option<&Value>, namespace: Option<&str>) -> DetailValue {
    let Some(backend) = backend else {
        return text("—");
    };
    if let Some(name) = text_at(backend, &["service", "name"]) {
        let port = get(backend, &["service", "port", "number"])
            .or_else(|| get(backend, &["service", "port", "name"]))
            .and_then(scalar_text);
        return DetailValue::Link {
            text: match port {
                Some(port) => format!("{name}:{port}"),
                None => name.clone(),
            },
            link: ResourceLink {
                title_key: "nav-services",
                namespace: namespace.map(str::to_owned),
                name,
            },
        };
    }
    let kind = text_at(backend, &["resource", "kind"]).unwrap_or_default();
    let name = text_at(backend, &["resource", "name"]).unwrap_or_default();
    text(format!("{kind}/{name}"))
}

fn describe_ingress(sections: &mut Vec<DetailSection>, raw: &Value, namespace: Option<&str>) {
    let mut section = DetailSection::new("detail-configuration");
    section.link(
        "detail-ingress-class",
        "nav-ingressclasses",
        None,
        text_at(raw, &["spec", "ingressClassName"]),
    );
    if let Some(backend) = get(raw, &["spec", "defaultBackend"]) {
        section.push(
            "detail-default-backend",
            ingress_backend(Some(backend), namespace),
        );
    }
    section.items(
        "detail-tls",
        array(raw, &["spec", "tls"])
            .iter()
            .map(|tls| {
                let hosts = join_or_dash(&string_list(tls, &["hosts"]));
                match text_at(tls, &["secretName"]) {
                    Some(secret) => format!("{hosts} ← Secret {secret}"),
                    None => hosts,
                }
            })
            .collect(),
    );
    sections.push(section);

    let mut section = DetailSection::with_table(
        "col-rules",
        &["detail-host", "detail-path", "detail-backend"],
    );
    for rule in array(raw, &["spec", "rules"]) {
        let host = text_at(rule, &["host"]).unwrap_or_else(|| "*".to_owned());
        for path in array(rule, &["http", "paths"]) {
            section.row(vec![
                text(host.clone()),
                text(text_at(path, &["path"]).unwrap_or_else(|| "/".to_owned())),
                ingress_backend(get(path, &["backend"]), namespace),
            ]);
        }
    }
    sections.push(section);
}

fn describe_ingress_class(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::new("detail-configuration");
    let kind = text_at(raw, &["spec", "parameters", "kind"]);
    let name = text_at(raw, &["spec", "parameters", "name"]);
    if let (Some(kind), Some(name)) = (kind, name) {
        section.cell("detail-parameters", plain(format!("{kind}/{name}")));
    }
    sections.push(section);
}

/// Peers of a network policy rule; no peer means everyone.
fn policy_peers(rule: &Value, key: &str) -> String {
    let peers: Vec<String> = array(rule, &[key])
        .iter()
        .map(|peer| {
            if let Some(cidr) = text_at(peer, &["ipBlock", "cidr"]) {
                let except = string_list(peer, &["ipBlock", "except"]);
                return if except.is_empty() {
                    cidr
                } else {
                    format!("{cidr} (except {})", except.join(", "))
                };
            }
            let mut parts = Vec::new();
            for (selector, name) in [("namespaceSelector", "namespace"), ("podSelector", "pod")] {
                if let Some(selector) = get(peer, &[selector]) {
                    let terms = selector_terms(Some(selector));
                    let terms = if terms.is_empty() {
                        "*".to_owned()
                    } else {
                        terms.join(", ")
                    };
                    parts.push(format!("{name}: {terms}"));
                }
            }
            parts.join("; ")
        })
        .collect();
    if peers.is_empty() {
        "*".to_owned()
    } else {
        peers.join("\n")
    }
}

fn describe_network_policy(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::new("detail-configuration");
    let mut terms = selector_terms(get(raw, &["spec", "podSelector"]));
    if terms.is_empty() {
        terms.push("*".to_owned());
    }
    section.chips("detail-pod-selector", terms);
    sections.push(section);
    for (title, key, peers) in [
        ("detail-ingress", "ingress", "from"),
        ("detail-egress", "egress", "to"),
    ] {
        let mut section = DetailSection::with_table(title, &["detail-peers", "col-ports"]);
        for rule in array(raw, &["spec", key]) {
            let ports: Vec<String> = array(rule, &["ports"])
                .iter()
                .map(|port| {
                    let protocol = text_at(port, &["protocol"]).unwrap_or_else(|| "TCP".to_owned());
                    let first = get(port, &["port"])
                        .and_then(scalar_text)
                        .unwrap_or_else(|| "*".to_owned());
                    match u64_at(port, &["endPort"]) {
                        Some(last) => format!("{first}-{last}/{protocol}"),
                        None => format!("{first}/{protocol}"),
                    }
                })
                .collect();
            section.row(vec![
                text(policy_peers(rule, peers)),
                text(if ports.is_empty() {
                    "*".to_owned()
                } else {
                    ports.join(", ")
                }),
            ]);
        }
        sections.push(section);
    }
}

// ----------------------------------------------------------------- configuration

fn describe_config_map(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::new("col-data");
    section.flag("detail-immutable", raw, &["immutable"]);
    for (key, value) in object(raw, &["data"]).into_iter().flatten().take(MAX_ITEMS) {
        section.push_named(
            key,
            DetailValue::Block(clipped(value.as_str().unwrap_or_default())),
        );
    }
    section.chips(
        "detail-binary-data",
        object(raw, &["binaryData"])
            .into_iter()
            .flatten()
            .map(|(key, _)| key.clone())
            .collect(),
    );
    sections.push(section);
}

fn describe_quota(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::with_table(
        "detail-quota",
        &["detail-resource", "detail-used", "detail-hard"],
    );
    section.chips("detail-scopes", string_list(raw, &["spec", "scopes"]));
    for (resource, hard) in object(raw, &["spec", "hard"]).into_iter().flatten() {
        section.row(vec![
            text(resource.clone()),
            text_or_dash(raw, &["status", "used", resource]),
            text(scalar_text(hard).unwrap_or_default()),
        ]);
    }
    sections.push(section);
}

fn describe_limit_range(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::with_table(
        "graph-limits",
        &[
            "col-type",
            "detail-resource",
            "col-min",
            "col-max",
            "detail-default-request",
            "detail-default-limit",
        ],
    );
    const COLUMNS: [&str; 4] = ["min", "max", "defaultRequest", "default"];
    for limit in array(raw, &["spec", "limits"]) {
        let mut resources: Vec<&String> = COLUMNS
            .iter()
            .filter_map(|column| object(limit, &[column]))
            .flat_map(Map::keys)
            .collect();
        resources.sort();
        resources.dedup();
        for resource in resources {
            let mut row = vec![text_or_dash(limit, &["type"]), text(resource.clone())];
            row.extend(COLUMNS.map(|column| text_or_dash(limit, &[column, resource])));
            section.row(row);
        }
    }
    sections.push(section);
}

fn describe_hpa(sections: &mut Vec<DetailSection>, raw: &Value, namespace: Option<&str>) {
    let mut section = DetailSection::new("detail-configuration");
    let kind = text_at(raw, &["spec", "scaleTargetRef", "kind"]);
    let name = text_at(raw, &["spec", "scaleTargetRef", "name"]);
    if let (Some(kind), Some(name)) = (kind, name) {
        let api_version =
            text_at(raw, &["spec", "scaleTargetRef", "apiVersion"]).unwrap_or_default();
        section.push(
            "detail-target",
            kind_link(&kind, Some(group_of(&api_version)), namespace, &name),
        );
    }
    section.scalar(
        "detail-desired-replicas",
        raw,
        &["status", "desiredReplicas"],
    );
    section.time("detail-last-scale", raw, &["status", "lastScaleTime"]);
    push_conditions(&mut section, raw);
    sections.push(section);

    let mut section = DetailSection::with_table(
        "detail-metrics",
        &["detail-metric", "col-current", "detail-target"],
    );
    let current = array(raw, &["status", "currentMetrics"]);
    for metric in array(raw, &["spec", "metrics"]) {
        let (name, target) = hpa_metric(metric, "target");
        let measured = current
            .iter()
            .find(|other| hpa_identity(other) == hpa_identity(metric))
            .map_or_else(|| "—".to_owned(), |other| hpa_metric(other, "current").1);
        section.row(vec![text(name), text(measured), text(target)]);
    }
    sections.push(section);
}

/// Type of an autoscaling metric and the object that holds its fields.
fn hpa_body(metric: &Value) -> (String, &Value) {
    let kind = text_at(metric, &["type"]).unwrap_or_default();
    let mut key = kind.clone();
    if let Some(first) = key.get_mut(..1) {
        first.make_ascii_lowercase();
    }
    (kind, metric.get(&key).unwrap_or(&Value::Null))
}

/// What tells two metrics of an autoscaler apart; several may share a name.
fn hpa_identity(metric: &Value) -> (String, [Option<&Value>; 5]) {
    let (kind, body) = hpa_body(metric);
    let fields = [
        &["name"][..],
        &["container"],
        &["metric", "name"],
        &["metric", "selector"],
        &["describedObject"],
    ];
    (
        kind,
        fields.map(|path| get(body, path).filter(|value| !value.is_null())),
    )
}

/// Name of an autoscaling metric and its value under `side` (`target` or `current`).
fn hpa_metric(metric: &Value, side: &str) -> (String, String) {
    let (kind, body) = hpa_body(metric);
    let name = text_at(body, &["name"])
        .or_else(|| text_at(body, &["metric", "name"]))
        .unwrap_or(kind);
    let name = match text_at(body, &["container"]) {
        Some(container) => format!("{container}/{name}"),
        None => name,
    };
    let value = match u64_at(body, &[side, "averageUtilization"]) {
        Some(percent) => format!("{percent}%"),
        None => ["averageValue", "value"]
            .iter()
            .find_map(|field| get(body, &[side, field]).and_then(scalar_text))
            .unwrap_or_else(|| "—".to_owned()),
    };
    (name, value)
}

fn describe_pdb(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::new("detail-configuration");
    section.chips(
        "detail-selector",
        selector_terms(get(raw, &["spec", "selector"])),
    );
    section.scalar("detail-healthy-current", raw, &["status", "currentHealthy"]);
    section.scalar("detail-healthy-desired", raw, &["status", "desiredHealthy"]);
    section.scalar("detail-expected-pods", raw, &["status", "expectedPods"]);
    push_conditions(&mut section, raw);
    sections.push(section);
}

// ---------------------------------------------------------------------- storage

fn describe_volume(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::new("detail-configuration");
    let claim_namespace = text_at(raw, &["spec", "claimRef", "namespace"]);
    section.link(
        "col-claim",
        "nav-persistentvolumeclaims",
        claim_namespace.as_deref(),
        text_at(raw, &["spec", "claimRef", "name"]),
    );
    section.link(
        "col-storage-class",
        "nav-storageclasses",
        None,
        text_at(raw, &["spec", "storageClassName"]),
    );
    section.scalar("detail-volume-mode", raw, &["spec", "volumeMode"]);
    section.chips(
        "detail-mount-options",
        string_list(raw, &["spec", "mountOptions"]),
    );
    section.scalar("detail-csi-driver", raw, &["spec", "csi", "driver"]);
    section.scalar(
        "detail-volume-handle",
        raw,
        &["spec", "csi", "volumeHandle"],
    );
    section.scalar("detail-path", raw, &["spec", "hostPath", "path"]);
    section.scalar("detail-path", raw, &["spec", "local", "path"]);
    if let Some(server) = text_at(raw, &["spec", "nfs", "server"]) {
        let path = text_at(raw, &["spec", "nfs", "path"]).unwrap_or_default();
        section.cell("detail-path", plain(format!("nfs: {server}:{path}")));
    }
    section.scalar("detail-message", raw, &["status", "message"]);
    sections.push(section);
}

fn describe_claim(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::new("detail-configuration");
    section.link(
        "col-volume",
        "nav-persistentvolumes",
        None,
        text_at(raw, &["spec", "volumeName"]),
    );
    section.link(
        "col-storage-class",
        "nav-storageclasses",
        None,
        text_at(raw, &["spec", "storageClassName"]),
    );
    section.scalar("detail-volume-mode", raw, &["spec", "volumeMode"]);
    section.chips(
        "detail-requests",
        quantities(raw, &["spec", "resources", "requests"]),
    );
    section.chips(
        "detail-selector",
        selector_terms(get(raw, &["spec", "selector"])),
    );
    push_conditions(&mut section, raw);
    sections.push(section);
}

// ------------------------------------------------------- access, admission, others

fn describe_event(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::new("detail-event");
    if let Some(message) = text_at(raw, &["message"]).or_else(|| text_at(raw, &["note"])) {
        section.push("detail-message", DetailValue::Block(clipped(&message)));
    }
    let kind = text_at(raw, &["involvedObject", "kind"]);
    let name = text_at(raw, &["involvedObject", "name"]);
    if let (Some(kind), Some(name)) = (kind, name) {
        let api_version = text_at(raw, &["involvedObject", "apiVersion"]);
        let namespace = text_at(raw, &["involvedObject", "namespace"]);
        section.push(
            "col-object",
            kind_link(
                &kind,
                api_version.as_deref().map(group_of),
                namespace.as_deref(),
                &name,
            ),
        );
    }
    let source = event_source(raw);
    if !source.is_empty() {
        section.cell("detail-source", plain(source));
    }
    section.time("detail-first-seen", raw, &["firstTimestamp"]);
    if let Some(time) = event_time(raw) {
        section.push("col-last-seen", DetailValue::Time(time));
    }
    sections.push(section);
}

fn describe_role(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::with_table(
        "col-rules",
        &["detail-resources", "detail-verbs", "detail-api-groups"],
    );
    for rule in array(raw, &["rules"]) {
        let mut resources = string_list(rule, &["resources"]);
        resources.extend(string_list(rule, &["nonResourceURLs"]));
        let names = string_list(rule, &["resourceNames"]);
        let mut resources = join_or_dash(&resources);
        if !names.is_empty() {
            resources.push_str(&format!(" [{}]", names.join(", ")));
        }
        let groups: Vec<String> = string_list(rule, &["apiGroups"])
            .into_iter()
            .map(|group| {
                if group.is_empty() {
                    "core".to_owned()
                } else {
                    group
                }
            })
            .collect();
        section.row(vec![
            text(resources),
            text(join_or_dash(&string_list(rule, &["verbs"]))),
            text(join_or_dash(&groups)),
        ]);
    }
    section.items(
        "detail-aggregation",
        array(raw, &["aggregationRule", "clusterRoleSelectors"])
            .iter()
            .map(|selector| selector_terms(Some(selector)).join(", "))
            .collect(),
    );
    sections.push(section);
}

fn describe_binding(sections: &mut Vec<DetailSection>, raw: &Value, namespace: Option<&str>) {
    let mut section = DetailSection::with_table(
        "detail-subjects",
        &["detail-kind", "col-name", "col-namespace"],
    );
    let kind = text_at(raw, &["roleRef", "kind"]);
    let name = text_at(raw, &["roleRef", "name"]);
    if let (Some(kind), Some(name)) = (kind, name) {
        section.push("col-role", kind_link(&kind, None, namespace, &name));
    }
    for subject in array(raw, &["subjects"]) {
        let kind = text_at(subject, &["kind"]).unwrap_or_default();
        let name = text_at(subject, &["name"]).unwrap_or_default();
        let subject_namespace = text_at(subject, &["namespace"]);
        let name = match (kind.as_str(), &subject_namespace) {
            ("ServiceAccount", Some(namespace)) => {
                link("nav-serviceaccounts", Some(namespace), name)
            }
            _ => text(name),
        };
        section.row(vec![
            text(kind),
            name,
            text(subject_namespace.unwrap_or_else(|| "—".to_owned())),
        ]);
    }
    sections.push(section);
}

fn describe_webhooks(sections: &mut Vec<DetailSection>, raw: &Value) {
    for webhook in array(raw, &["webhooks"]).iter().take(MAX_ITEMS) {
        let name = text_at(webhook, &["name"]).unwrap_or_default();
        let mut section = DetailSection::named("col-webhooks", name);
        if let Some(name) = text_at(webhook, &["clientConfig", "service", "name"]) {
            let namespace = text_at(webhook, &["clientConfig", "service", "namespace"]);
            section.link(
                "detail-service",
                "nav-services",
                namespace.as_deref(),
                Some(name),
            );
            section.scalar("detail-path", webhook, &["clientConfig", "service", "path"]);
        }
        section.scalar("col-url", webhook, &["clientConfig", "url"]);
        section.scalar("col-failure-policy", webhook, &["failurePolicy"]);
        section.scalar("detail-match-policy", webhook, &["matchPolicy"]);
        section.scalar("detail-side-effects", webhook, &["sideEffects"]);
        if let Some(seconds) = u64_at(webhook, &["timeoutSeconds"]) {
            section.cell("detail-timeout", plain(format!("{seconds}s")));
        }
        for (label, key) in [
            ("detail-namespace-selector", "namespaceSelector"),
            ("detail-object-selector", "objectSelector"),
        ] {
            section.chips(label, selector_terms(get(webhook, &[key])));
        }
        section.items(
            "col-rules",
            array(webhook, &["rules"]).iter().map(rule_text).collect(),
        );
        sections.push(section);
    }
}

/// `CREATE, UPDATE apps/deployments` for a rule of an admission webhook or policy.
fn rule_text(rule: &Value) -> String {
    let groups: Vec<String> = string_list(rule, &["apiGroups"])
        .into_iter()
        .filter(|group| !group.is_empty())
        .collect();
    let resources = join_or_dash(&string_list(rule, &["resources"]));
    let operations = join_or_dash(&string_list(rule, &["operations"]));
    if groups.is_empty() {
        format!("{operations} {resources}")
    } else {
        format!("{operations} {}/{resources}", groups.join(", "))
    }
}

fn describe_admission_policy(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::new("detail-configuration");
    let kind = text_at(raw, &["spec", "paramKind", "kind"]);
    if let Some(kind) = kind {
        section.cell("detail-parameters", plain(kind));
    }
    section.items(
        "col-rules",
        array(raw, &["spec", "matchConstraints", "resourceRules"])
            .iter()
            .map(rule_text)
            .collect(),
    );
    sections.push(section);
    let mut section =
        DetailSection::with_table("col-validations", &["detail-expression", "detail-message"]);
    for validation in array(raw, &["spec", "validations"]) {
        section.row(vec![
            text_or_dash(validation, &["expression"]),
            text_or_dash(validation, &["message"]),
        ]);
    }
    sections.push(section);
}

fn describe_crd(sections: &mut Vec<DetailSection>, raw: &Value) {
    let mut section = DetailSection::new("detail-names");
    section.scalar("detail-kind", raw, &["spec", "names", "kind"]);
    section.scalar("detail-plural", raw, &["spec", "names", "plural"]);
    section.scalar("detail-singular", raw, &["spec", "names", "singular"]);
    section.chips(
        "detail-short-names",
        string_list(raw, &["spec", "names", "shortNames"]),
    );
    section.chips(
        "detail-categories",
        string_list(raw, &["spec", "names", "categories"]),
    );
    push_conditions(&mut section, raw);
    sections.push(section);
    let mut section = DetailSection::with_table(
        "col-versions",
        &["col-name", "detail-served", "detail-stored"],
    );
    for version in array(raw, &["spec", "versions"]) {
        section.row(vec![
            text_or_dash(version, &["name"]),
            yes_no(bool_at(version, &["served"]).unwrap_or(false)),
            yes_no(bool_at(version, &["storage"]).unwrap_or(false)),
        ]);
    }
    sections.push(section);
}

// ----------------------------------------------------------------------- events

fn event_time(raw: &Value) -> Option<String> {
    [
        &["series", "lastObservedTime"][..],
        &["lastTimestamp"],
        &["eventTime"],
        &["metadata", "creationTimestamp"],
    ]
    .iter()
    .find_map(|path| text_at(raw, path))
}

fn event_source(raw: &Value) -> String {
    let component =
        text_at(raw, &["source", "component"]).or_else(|| text_at(raw, &["reportingComponent"]));
    let host = text_at(raw, &["source", "host"]);
    component
        .into_iter()
        .chain(host)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

fn events_from(items: &[Value]) -> Vec<DetailEvent> {
    let mut events: Vec<(Option<Timestamp>, DetailEvent)> = items
        .iter()
        .map(|raw| {
            let last_seen = event_time(raw);
            let at = last_seen.as_deref().and_then(|time| time.parse().ok());
            let event = DetailEvent {
                reason: text_at(raw, &["reason"]).unwrap_or_else(|| "—".to_owned()),
                message: clipped(&text_at(raw, &["message"]).unwrap_or_default()),
                warning: text_at(raw, &["type"]).as_deref() == Some("Warning"),
                count: u64_at(raw, &["series", "count"])
                    .or_else(|| u64_at(raw, &["count"]))
                    .unwrap_or(1),
                last_seen,
                source: event_source(raw),
            };
            (at, event)
        })
        .collect();
    events.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    events.truncate(MAX_SHOWN_EVENTS);
    events.into_iter().map(|(_, event)| event).collect()
}

// ------------------------------------------------------------- related resources

/// How to find the objects related to another one.
#[derive(Debug, PartialEq, Eq)]
struct RelatedQuery {
    title: &'static str,
    /// Page of the related kind.
    title_key: &'static str,
    label_selector: Option<String>,
    field_selector: Option<String>,
    /// Keeps only the objects owned by this uid.
    owner: Option<String>,
}

fn related_query(title_key: &str, raw: &Value) -> Option<RelatedQuery> {
    let name = text_at(raw, &["metadata", "name"])?;
    let query = |title, title_key| RelatedQuery {
        title,
        title_key,
        label_selector: None,
        field_selector: None,
        owner: None,
    };
    match title_key {
        "nav-deployments"
        | "nav-statefulsets"
        | "nav-daemonsets"
        | "nav-replicasets"
        | "nav-replicationcontrollers"
        | "nav-jobs" => {
            let terms = workload_selector(raw);
            // An empty selector would match every pod of the namespace.
            if terms.is_empty() {
                return None;
            }
            Some(RelatedQuery {
                label_selector: Some(terms.join(",")),
                ..query("nav-pods", "nav-pods")
            })
        }
        "nav-services" => Some(RelatedQuery {
            label_selector: Some(format!("kubernetes.io/service-name={name}")),
            ..query("nav-endpointslices", "nav-endpointslices")
        }),
        "nav-nodes" => Some(RelatedQuery {
            field_selector: Some(format!("spec.nodeName={name}")),
            ..query("nav-pods", "nav-pods")
        }),
        "nav-cronjobs" => Some(RelatedQuery {
            owner: Some(text_at(raw, &["metadata", "uid"])?),
            ..query("nav-jobs", "nav-jobs")
        }),
        _ => None,
    }
}

fn related_table(title_key: &'static str, items: &[Value]) -> DetailTable {
    let columns: &[&'static str] = match title_key {
        "nav-pods" => &[
            "col-name",
            "col-ready",
            "col-status",
            "detail-node",
            "col-age",
        ],
        "nav-endpointslices" => &["col-name", "col-endpoints", "col-ports", "col-age"],
        _ => &["col-name", "col-completions", "col-age"],
    };
    let rows = items
        .iter()
        .map(|raw| {
            let namespace = text_at(raw, &["metadata", "namespace"]);
            let name = text_at(raw, &["metadata", "name"]).unwrap_or_default();
            let mut row = vec![link(title_key, namespace.as_deref(), name)];
            match title_key {
                "nav-pods" => {
                    row.push(text(pod_ready(raw)));
                    row.push(DetailValue::Text(pod_state(raw)));
                    row.push(match text_at(raw, &["spec", "nodeName"]) {
                        Some(node) => link("nav-nodes", None, node),
                        None => text("—"),
                    });
                }
                "nav-endpointslices" => {
                    let endpoints = array(raw, &["endpoints"]);
                    let ready = endpoints
                        .iter()
                        .filter(|endpoint| {
                            bool_at(endpoint, &["conditions", "ready"]).unwrap_or(true)
                        })
                        .count();
                    row.push(text(format!("{ready}/{}", endpoints.len())));
                    row.push(text(join_or_dash(&endpoint_ports(raw))));
                }
                _ => row.push(text(format!(
                    "{}/{}",
                    u64_at(raw, &["status", "succeeded"]).unwrap_or(0),
                    u64_at(raw, &["spec", "completions"]).unwrap_or(1)
                ))),
            }
            row.push(text(age_at(raw, &["metadata", "creationTimestamp"])));
            row
        })
        .collect();
    DetailTable {
        columns: columns.to_vec(),
        rows,
    }
}

async fn list(
    client: &Client,
    title_key: &'static str,
    namespace: Option<&str>,
    query: &RawListQuery,
) -> Result<RawResourcePage, CoreError> {
    let definition = resource_def(title_key)
        .ok_or_else(|| CoreError::Invalid(format!("resource page `{title_key}` is unknown")))?;
    list_raw_resources(client.clone(), definition, namespace, query).await
}

async fn fetch_related(
    client: &Client,
    title_key: &str,
    namespace: Option<&str>,
    raw: &Value,
) -> Vec<RelatedSection> {
    let Some(related) = related_query(title_key, raw) else {
        return Vec::new();
    };
    let query = RawListQuery {
        label_selector: related.label_selector,
        field_selector: related.field_selector,
        limit: Some(MAX_RELATED),
        continue_token: None,
    };
    let page = list(client, related.title_key, namespace, &query).await;
    let truncated = page
        .as_ref()
        .is_ok_and(|page| page.continue_token.is_some());
    let table = page
        .map(|page| {
            let mut items = page.items;
            if let Some(owner) = &related.owner {
                items.retain(|item| {
                    array(item, &["metadata", "ownerReferences"])
                        .iter()
                        .any(|reference| {
                            text_at(reference, &["uid"]).as_deref() == Some(owner.as_str())
                        })
                });
            }
            related_table(related.title_key, &items)
        })
        .map_err(|error| error.to_string());
    vec![RelatedSection {
        title: related.title,
        table,
        truncated,
    }]
}

/// Selects the events of `raw`, and not those of a deleted object that had its name.
fn event_selector(kind: &str, name: &str, raw: &Value) -> String {
    let selector = format!("involvedObject.kind={kind},involvedObject.name={name}");
    // The kubelet reports events under the name of its node, and under its own id for a
    // static pod, which the API server only mirrors.
    let uid = match kind {
        "Node" => None,
        _ => text_at(raw, &["metadata", "annotations", MIRROR_POD])
            .or_else(|| text_at(raw, &["metadata", "uid"])),
    };
    match uid {
        Some(uid) => format!("{selector},involvedObject.uid={uid}"),
        None => selector,
    }
}

async fn fetch_events(
    client: &Client,
    kind: &str,
    namespace: Option<&str>,
    name: &str,
    raw: &Value,
) -> Result<Vec<DetailEvent>, String> {
    let query = RawListQuery {
        field_selector: Some(event_selector(kind, name, raw)),
        limit: Some(MAX_EVENTS),
        ..RawListQuery::default()
    };
    // Events of cluster-scoped objects may be stored in any namespace.
    list(client, "nav-events", namespace, &query)
        .await
        .map(|page| events_from(&page.items))
        .map_err(|error| error.to_string())
}

/// Describes one object with its events and related resources.
///
/// `raw` avoids a request when the caller already has the object. Events and related
/// resources that cannot be listed, for example without the RBAC permission, carry their own
/// error so that the rest is still shown.
pub async fn fetch_details(
    kubeconfig: Option<&Path>,
    context: &str,
    title_key: &'static str,
    namespace: Option<&str>,
    name: &str,
    raw: Option<Value>,
) -> Result<DetailSnapshot, CoreError> {
    let definition = resource_def(title_key)
        .ok_or_else(|| CoreError::Invalid(format!("resource page `{title_key}` is unknown")))?;
    let load = async {
        let client = match kubeconfig {
            Some(path) => crate::session::connect_from(path, context).await?,
            None => crate::session::connect(context).await?,
        };
        let raw = match raw {
            Some(raw) => raw,
            None => get_raw_resource(client.clone(), definition, namespace, name).await?,
        };
        let events = async {
            if title_key == "nav-events" {
                Ok(Vec::new())
            } else {
                fetch_events(&client, definition.kind, namespace, name, &raw).await
            }
        };
        let (related, events) =
            tokio::join!(fetch_related(&client, title_key, namespace, &raw), events);
        Ok(DetailSnapshot {
            sections: describe(title_key, &raw),
            related,
            events,
        })
    };
    tokio::time::timeout(DETAILS_TIMEOUT, load)
        .await
        .unwrap_or_else(|_| Err(no_answer(name)))
}

fn no_answer(name: &str) -> CoreError {
    CoreError::Timeout(format!(
        "no answer about {name} within {}s",
        DETAILS_TIMEOUT.as_secs()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn section<'a>(sections: &'a [DetailSection], title: &str) -> &'a DetailSection {
        sections
            .iter()
            .find(|section| match &section.title {
                DetailLabel::Key(key) => *key == title,
                DetailLabel::Name(name) => name == title,
            })
            .unwrap_or_else(|| panic!("no section {title}"))
    }

    fn field<'a>(section: &'a DetailSection, label: &str) -> Option<&'a DetailValue> {
        section
            .fields
            .iter()
            .find(|field| match &field.label {
                DetailLabel::Key(key) => *key == label,
                DetailLabel::Name(name) => name == label,
            })
            .map(|field| &field.value)
    }

    fn chips(value: Option<&DetailValue>) -> Vec<String> {
        match value {
            Some(DetailValue::Chips(chips)) => chips.iter().map(|chip| chip.text.clone()).collect(),
            other => panic!("not chips: {other:?}"),
        }
    }

    fn pod() -> Value {
        json!({
            "metadata": {
                "name": "web-1",
                "namespace": "shop",
                "creationTimestamp": "2026-01-02T03:04:05Z",
                "labels": { "app": "web" },
                "ownerReferences": [
                    { "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "web-abc" }
                ]
            },
            "spec": {
                "nodeName": "node-a",
                "serviceAccountName": "default",
                "tolerations": [
                    { "key": "node.kubernetes.io/not-ready", "effect": "NoExecute", "tolerationSeconds": 300 }
                ],
                "volumes": [
                    { "name": "tmp", "emptyDir": {} },
                    { "name": "config", "configMap": { "name": "web-config" } },
                    { "name": "certs", "secret": { "secretName": "web-tls" } }
                ],
                "containers": [{
                    "name": "nginx",
                    "image": "registry.example.test/web:1",
                    "command": ["nginx"],
                    "args": ["-g", "daemon off;"],
                    "ports": [{ "name": "http", "containerPort": 8080 }],
                    "env": [
                        { "name": "MODE", "value": "prod" },
                        { "name": "PASSWORD", "valueFrom": { "secretKeyRef": { "name": "db", "key": "password" } } },
                        { "name": "POD_IP", "valueFrom": { "fieldRef": { "fieldPath": "status.podIP" } } }
                    ],
                    "envFrom": [{ "secretRef": { "name": "extra" } }],
                    "volumeMounts": [{ "name": "tmp", "mountPath": "/tmp" }],
                    "livenessProbe": {
                        "httpGet": { "path": "/healthz", "port": 8080, "scheme": "HTTP" },
                        "initialDelaySeconds": 5, "timeoutSeconds": 3, "periodSeconds": 30
                    },
                    "resources": {
                        "requests": { "cpu": "10m", "memory": "32Mi" },
                        "limits": { "cpu": "200m" }
                    }
                }]
            },
            "status": {
                "phase": "Running",
                "podIPs": [{ "ip": "10.1.17.95" }],
                "conditions": [
                    { "type": "Ready", "status": "True" },
                    { "type": "ContainersReady", "status": "False", "reason": "ContainersNotReady" }
                ],
                "containerStatuses": [{
                    "name": "nginx", "ready": true, "restartCount": 2,
                    "state": { "running": { "startedAt": "2026-01-02T03:04:06Z" } },
                    "lastState": { "terminated": { "reason": "OOMKilled", "exitCode": 137 } }
                }]
            }
        })
    }

    #[test]
    fn pod_describes_its_containers_volumes_and_owner() {
        let sections = describe("nav-pods", &pod());
        assert_eq!(
            field(
                section(&sections, "detail-properties"),
                "detail-controlled-by"
            ),
            Some(&DetailValue::Link {
                text: "ReplicaSet/web-abc".to_owned(),
                link: ResourceLink {
                    title_key: "nav-replicasets",
                    namespace: Some("shop".to_owned()),
                    name: "web-abc".to_owned(),
                }
            })
        );
        let volumes = section(&sections, "detail-volumes");
        assert_eq!(field(volumes, "tmp"), Some(&text("emptyDir")));
        assert!(matches!(
            field(volumes, "certs"),
            Some(DetailValue::Link { link, .. })
                if link.title_key == "nav-secrets" && link.name == "web-tls"
        ));
        let nginx = section(&sections, "nginx");
        assert_eq!(nginx.group, Some("detail-containers"));
        assert_eq!(nginx.tone, Tone::Success);
        assert_eq!(
            field(nginx, "detail-last-state"),
            Some(&DetailValue::State(ContainerState {
                state: "terminated".to_owned(),
                reason: Some("OOMKilled".to_owned()),
                exit_code: Some(137),
                ready: false,
                tone: Tone::Error,
            }))
        );
        assert_eq!(
            chips(field(nginx, "detail-liveness")),
            [
                "http-get",
                "http://:8080/healthz",
                "delay=5s",
                "timeout=3s",
                "period=30s",
                "#success=1",
                "#failure=3"
            ]
        );
        assert_eq!(
            field(nginx, "detail-arguments"),
            Some(&DetailValue::Block("-g daemon off;".to_owned()))
        );
        assert_eq!(
            chips(field(nginx, "detail-requests")),
            ["cpu: 10m", "memory: 32Mi"]
        );
        assert_eq!(
            field(nginx, "detail-environment"),
            Some(&DetailValue::Items(vec![
                "* ← Secret extra".to_owned(),
                "MODE=prod".to_owned(),
                "PASSWORD ← Secret db/password".to_owned(),
                "POD_IP ← status.podIP".to_owned(),
            ]))
        );
        let status = section(&sections, "detail-status");
        assert_eq!(
            chips(field(status, "detail-conditions")),
            ["Ready", "ContainersReady: ContainersNotReady"]
        );
    }

    #[test]
    fn pod_state_prefers_the_reason_over_the_phase() {
        let mut raw = pod();
        raw["status"]["containerStatuses"][0]["state"] =
            json!({ "waiting": { "reason": "CrashLoopBackOff" } });
        assert_eq!(pod_state(&raw), toned("CrashLoopBackOff", Tone::Error));
        raw["metadata"]["deletionTimestamp"] = json!("2026-01-02T03:04:05Z");
        assert_eq!(pod_state(&raw).text, "Terminating");
    }

    #[test]
    fn pod_state_reports_failed_containers_but_not_past_or_expected_exits() {
        let mut raw = pod();
        // The last state of the fixture is an OOM kill, but the container runs again.
        assert_eq!(pod_state(&raw).text, "Running");
        raw["status"]["initContainerStatuses"] =
            json!([{ "state": { "terminated": { "reason": "Completed", "exitCode": 0 } } }]);
        assert_eq!(pod_state(&raw).text, "Running");
        raw["status"]["containerStatuses"][0]["state"] =
            json!({ "terminated": { "reason": "Error", "exitCode": 2 } });
        assert_eq!(pod_state(&raw), toned("Error", Tone::Error));
        raw["status"]["containerStatuses"][0]["state"] = json!({ "terminated": { "exitCode": 2 } });
        assert_eq!(pod_state(&raw).text, "ExitCode:2");
        raw["status"]["phase"] = json!("Succeeded");
        assert_eq!(pod_state(&raw).text, "Succeeded");
    }

    #[test]
    fn endpoint_targets_keep_their_own_namespace() {
        let namespace_of = |target: Value| match target_value(Some(&target), Some("front")) {
            DetailValue::Link { link, .. } => link.namespace,
            other => panic!("not a link: {other:?}"),
        };
        assert_eq!(
            namespace_of(json!({ "kind": "Pod", "name": "api-0", "namespace": "back" })).as_deref(),
            Some("back")
        );
        assert_eq!(
            namespace_of(json!({ "kind": "Pod", "name": "api-0" })).as_deref(),
            Some("front")
        );
    }

    #[test]
    fn events_are_selected_by_the_id_the_kubelet_reports() {
        let plain = json!({ "metadata": { "uid": "u1" } });
        assert_eq!(
            event_selector("Pod", "web", &plain),
            "involvedObject.kind=Pod,involvedObject.name=web,involvedObject.uid=u1"
        );
        let mirror = json!({ "metadata": { "uid": "u1", "annotations": { MIRROR_POD: "hash" } } });
        assert!(event_selector("Pod", "etcd", &mirror).ends_with("involvedObject.uid=hash"));
        assert_eq!(
            event_selector("Node", "node-a", &plain),
            "involvedObject.kind=Node,involvedObject.name=node-a"
        );
    }

    #[test]
    fn autoscaler_metrics_with_one_name_are_told_apart_by_selector() {
        let metric = |queue: &str, side: &str, value: &str| {
            json!({ "type": "External", "external": {
                "metric": { "name": "depth", "selector": { "matchLabels": { "queue": queue } } },
                side: { "averageValue": value }
            } })
        };
        let raw = json!({
            "spec": { "metrics": [metric("a", "target", "10"), metric("b", "target", "20")] },
            "status": { "currentMetrics": [metric("b", "current", "70"), metric("a", "current", "3")] }
        });
        let sections = describe("nav-hpa", &raw);
        let table = section(&sections, "detail-metrics")
            .table
            .as_ref()
            .expect("table");
        assert_eq!(
            table.rows,
            [
                vec![text("depth"), text("3"), text("10")],
                vec![text("depth"), text("70"), text("20")]
            ]
        );
    }

    #[test]
    fn secret_data_never_reaches_the_sections() {
        let raw = json!({
            "metadata": {
                "name": "db",
                "annotations": {
                    LAST_APPLIED: "{\"data\":{\"password\":\"c2VjcmV0\"}}",
                    "team": "shop"
                }
            },
            "type": "Opaque",
            "data": { "password": "c2VjcmV0" },
            "stringData": { "password": "c2VjcmV0" },
            "immutable": true
        });
        let sections = describe("nav-secrets", &raw);
        let shown = format!("{sections:?}");
        assert!(!shown.contains("c2VjcmV0"));
        assert!(!shown.contains("password"));
        assert!(shown.contains("team=shop"));
    }

    #[test]
    fn long_config_map_entries_are_clipped_on_a_character_boundary() {
        let raw = json!({ "data": { "text": "é".repeat(MAX_BLOCK_CHARS + 10) } });
        let sections = describe("nav-configmaps", &raw);
        let Some(DetailValue::Block(block)) = field(section(&sections, "col-data"), "text") else {
            panic!("no text entry");
        };
        assert_eq!(block.chars().count(), MAX_BLOCK_CHARS + 1);
        assert!(block.ends_with('…'));
    }

    #[test]
    fn every_page_accepts_partial_and_malformed_objects() {
        for definition in crate::resources::all_resource_definitions() {
            for raw in [
                Value::Null,
                json!({}),
                json!({ "metadata": 3, "spec": [], "status": "x", "webhooks": [null, 1] }),
                json!({ "spec": { "containers": [null, {}], "volumes": [{}], "rules": [{}] } }),
            ] {
                let _ = describe(definition.title_key, &raw);
                let _ = related_query(definition.title_key, &raw);
            }
        }
        let _ = events_from(&[Value::Null, json!({})]);
    }

    #[test]
    fn service_shows_its_addresses_and_finds_its_slices() {
        let raw = json!({
            "metadata": { "name": "web", "namespace": "shop" },
            "spec": {
                "selector": { "app": "web" },
                "clusterIPs": ["10.0.0.1"],
                "ipFamilies": ["IPv4"],
                "sessionAffinity": "None"
            }
        });
        let sections = describe("nav-services", &raw);
        let connection = section(&sections, "detail-connection");
        assert_eq!(chips(field(connection, "detail-selector")), ["app=web"]);
        assert_eq!(
            field(connection, "detail-session-affinity"),
            Some(&text("None"))
        );
        let query = related_query("nav-services", &raw).expect("query");
        assert_eq!(
            query.label_selector.as_deref(),
            Some("kubernetes.io/service-name=web")
        );
    }

    #[test]
    fn workload_selectors_become_label_queries() {
        let deployment = json!({
            "metadata": { "name": "web" },
            "spec": { "selector": {
                "matchLabels": { "app": "web" },
                "matchExpressions": [
                    { "key": "tier", "operator": "In", "values": ["a", "b"] },
                    { "key": "old", "operator": "DoesNotExist" }
                ]
            } }
        });
        assert_eq!(
            related_query("nav-deployments", &deployment)
                .and_then(|query| query.label_selector)
                .as_deref(),
            Some("app=web,tier in (a,b),!old")
        );
        let controller = json!({
            "metadata": { "name": "web" }, "spec": { "selector": { "app": "web" } }
        });
        assert_eq!(
            related_query("nav-replicationcontrollers", &controller)
                .and_then(|query| query.label_selector)
                .as_deref(),
            Some("app=web")
        );
        let empty = json!({ "metadata": { "name": "web" }, "spec": { "selector": {} } });
        assert_eq!(related_query("nav-deployments", &empty), None);
    }

    #[test]
    fn healthy_node_conditions_hide_absent_pressures() {
        let raw = json!({ "status": { "conditions": [
            { "type": "MemoryPressure", "status": "False", "reason": "KubeletHasSufficientMemory" },
            { "type": "DiskPressure", "status": "True", "reason": "KubeletHasDiskPressure" },
            { "type": "Ready", "status": "True", "reason": "KubeletReady" }
        ] } });
        assert_eq!(
            condition_chips(&raw),
            [
                toned("DiskPressure: KubeletHasDiskPressure", Tone::Error),
                toned("Ready", Tone::Success)
            ]
        );
    }

    #[test]
    fn events_are_sorted_by_time_whatever_field_holds_it() {
        let events = events_from(&[
            json!({ "reason": "Old", "lastTimestamp": "2026-01-01T00:00:00Z", "count": 4 }),
            json!({ "reason": "New", "type": "Warning", "eventTime": "2026-01-01T02:00:00.5Z" }),
            json!({ "reason": "Middle", "series": {
                "count": 7, "lastObservedTime": "2026-01-01T01:00:00Z"
            } }),
        ]);
        let reasons: Vec<&str> = events.iter().map(|event| event.reason.as_str()).collect();
        assert_eq!(reasons, ["New", "Middle", "Old"]);
        assert!(events[0].warning);
        assert_eq!(events[1].count, 7);
        assert_eq!(events[2].count, 4);
    }

    #[test]
    fn autoscaler_metrics_pair_current_and_target_values() {
        let raw = json!({
            "spec": { "metrics": [{ "type": "Resource", "resource": {
                "name": "cpu", "target": { "type": "Utilization", "averageUtilization": 80 }
            } }] },
            "status": { "currentMetrics": [{ "type": "Resource", "resource": {
                "name": "cpu", "current": { "averageUtilization": 35, "averageValue": "70m" }
            } }] }
        });
        let sections = describe("nav-hpa", &raw);
        let table = section(&sections, "detail-metrics")
            .table
            .as_ref()
            .expect("table");
        assert_eq!(table.rows, [vec![text("cpu"), text("35%"), text("80%")]]);
    }
}
