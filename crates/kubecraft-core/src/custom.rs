//! Custom resources: the kinds a cluster defines and requests about their instances.
//!
//! Built-in kinds are known at compile time as [`ResourceDef`](crate::ResourceDef)s. Custom
//! ones are read from the cluster as [`CustomKind`]s and named by a page key such as
//! `crd/cert-manager.io/certificates`, which is stable across contexts. [`ResourceKind`]
//! covers both, so that a caller does not need to tell them apart.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use k8s_openapi::ClusterResourceScope;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::Client;
use kube::api::{Api, ApiResource, DeleteParams, DynamicObject, PostParams, TypeMeta};
use serde::Deserialize;
use serde_json::Value;

use crate::details::{DetailLabel, DetailSnapshot};
use crate::error::CoreError;
use crate::pods::format_age_secs;
use crate::printer::{self, PrinterColumn};
use crate::resources::{ResourceList, ResourceRow, resource_def, text_at};
use crate::scope::{ListScope, ScopeRequest, Scoped, ScopedError, namespaced_api, with_fallback};
use crate::watch::{WatchUpdate, connect, list_pages, watch_objects};

/// Starts the page key of every custom resource.
const PAGE_PREFIX: &str = "crd/";
/// Most page keys made while the application runs. They are never freed.
const MAX_PAGE_KEYS: usize = 20_000;
/// Most custom kinds kept for one cluster.
pub const MAX_KINDS: usize = 5_000;
/// Most columns kept of one kind.
const MAX_COLUMNS: usize = 24;
/// Definitions carry their schemas, which are large and dropped at once.
const CRD_PAGE: u32 = 50;
const INSTANCE_PAGE: u32 = 500;
/// Versions of API groups asked at the same time, and at most, when definitions cannot be read.
const DISCOVERY_REQUESTS: usize = 8;
const MAX_DISCOVERY_VERSIONS: usize = 1_000;
/// How often the API groups are read again when definitions cannot be watched.
const REDISCOVER: Duration = Duration::from_secs(300);
/// The same after some groups did not answer, for the first time.
const REDISCOVER_FAILED: Duration = Duration::from_secs(30);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);
/// One group that hangs must not hide the others.
const DISCOVERY_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

// ------------------------------------------------------------------- page keys

/// The page key of a custom kind, or `None` for names Kubernetes does not allow.
pub fn page_key(group: &str, plural: &str) -> Option<&'static str> {
    let named = |name: &str, dots: bool| {
        (1..=253).contains(&name.len())
            && name.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || byte == b'-'
                    || (dots && byte == b'.')
            })
    };
    if !named(group, true) || !named(plural, false) {
        return None;
    }
    // Pages are compared and copied everywhere as static names, as built-in ones are.
    static KEYS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let key = format!("{PAGE_PREFIX}{group}/{plural}");
    let mut keys = KEYS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = keys.get(key.as_str()) {
        return Some(known);
    }
    if keys.len() >= MAX_PAGE_KEYS {
        return None;
    }
    let key: &'static str = Box::leak(key.into_boxed_str());
    keys.insert(key);
    Some(key)
}

/// The group and plural of the custom kind that `key` names.
pub fn parse_page_key(key: &str) -> Option<(&str, &str)> {
    key.strip_prefix(PAGE_PREFIX)?.split_once('/')
}

/// The page named by a stored key, such as a favorite.
pub fn stored_page_key(key: &str) -> Option<&'static str> {
    let (group, plural) = parse_page_key(key)?;
    page_key(group, plural)
}

/// The page of the instances of `definition`, a raw custom resource definition.
pub fn instances_page(definition: &Value) -> Option<&'static str> {
    page_key(
        &text_at(definition, &["spec", "group"])?,
        &text_at(definition, &["spec", "names", "plural"])?,
    )
}

// ---------------------------------------------------------------- custom kinds

/// A kind defined by the cluster, in the version that Kubecraft uses.
#[derive(Clone, Debug, PartialEq)]
pub struct CustomKind {
    pub page: &'static str,
    pub group: String,
    pub version: String,
    pub kind: String,
    pub plural: String,
    pub namespaced: bool,
    /// Columns that `kubectl get` shows by default, except the age.
    pub columns: Vec<PrinterColumn>,
}

impl CustomKind {
    /// Reads a raw custom resource definition. `None` when no version of it is served.
    pub fn from_definition(definition: &Value) -> Option<Self> {
        Definition::deserialize(definition).ok()?.into_kind()
    }

    pub fn api_resource(&self) -> ApiResource {
        ApiResource {
            group: self.group.clone(),
            version: self.version.clone(),
            api_version: self.api_version(),
            kind: self.kind.clone(),
            plural: self.plural.clone(),
        }
    }

    pub fn api_version(&self) -> String {
        format!("{}/{}", self.group, self.version)
    }

    fn column_labels(&self) -> Vec<DetailLabel> {
        self.columns
            .iter()
            .map(|column| DetailLabel::Name(column.name.clone()))
            .collect()
    }

    fn list_of(&self, rows: Vec<ResourceRow>) -> ResourceList {
        ResourceList {
            columns: self.column_labels(),
            namespaced: self.namespaced,
            has_age: true,
            rows,
        }
    }

    /// Converts an instance into a table row.
    pub fn row(&self, mut object: DynamicObject) -> ResourceRow {
        // Lists leave these out, but an edited object is refused without them.
        object.types.get_or_insert_with(|| TypeMeta {
            api_version: self.api_version(),
            kind: self.kind.clone(),
        });
        let age = object
            .metadata
            .creation_timestamp
            .as_ref()
            .map_or_else(String::new, |time| {
                format_age_secs(jiff::Timestamp::now().duration_since(time.0).as_secs())
            });
        let raw = serde_json::to_value(&object).unwrap_or(Value::Null);
        ResourceRow {
            name: object.metadata.name.unwrap_or_default(),
            namespace: object.metadata.namespace.filter(|_| self.namespaced),
            age,
            cells: printer::cells(&self.columns, &raw),
            raw,
        }
    }

    /// The handle of one object.
    fn object_api(
        &self,
        client: Client,
        namespace: Option<&str>,
    ) -> Result<Api<DynamicObject>, CoreError> {
        let scope = match namespace {
            Some(namespace) => ListScope::Namespace(namespace.to_owned()),
            None if self.namespaced => {
                return Err(CoreError::Invalid(format!(
                    "a namespace is required for {}.{}",
                    self.plural, self.group
                )));
            }
            None => ListScope::Cluster,
        };
        Ok(namespaced_api(
            client,
            &self.api_resource(),
            self.namespaced,
            &scope,
        ))
    }

    pub(crate) async fn get(
        &self,
        client: Client,
        namespace: Option<&str>,
        name: &str,
    ) -> Result<Value, CoreError> {
        let object = self
            .object_api(client, namespace)?
            .get(name)
            .await
            .map_err(CoreError::from_kube)?;
        Ok(self.row(object).raw)
    }

    /// Turns edited YAML into the object to send. It has to stay the same object.
    fn edited_object(
        &self,
        namespace: Option<&str>,
        name: &str,
        yaml: &str,
    ) -> Result<DynamicObject, CoreError> {
        let object: DynamicObject = serde_yaml::from_str(yaml)
            .map_err(|error| CoreError::Invalid(format!("invalid YAML: {error}")))?;
        let api_version = self.api_version();
        let types = object.types.as_ref();
        let namespace = namespace.filter(|_| self.namespaced);
        for (field, found, expected) in [
            (
                "apiVersion",
                types.map(|types| types.api_version.as_str()),
                Some(api_version.as_str()),
            ),
            (
                "kind",
                types.map(|types| types.kind.as_str()),
                Some(self.kind.as_str()),
            ),
            ("metadata.name", object.metadata.name.as_deref(), Some(name)),
            (
                "metadata.namespace",
                object.metadata.namespace.as_deref(),
                namespace,
            ),
        ] {
            if found != expected {
                return Err(CoreError::Invalid(format!(
                    "`{field}` must stay `{}`, found `{}`",
                    expected.unwrap_or_default(),
                    found.unwrap_or_default()
                )));
            }
        }
        Ok(object)
    }
}

/// The parts of a definition that matter here. The rest, schemas above all, is skipped
/// while an answer is read.
#[derive(Clone, Debug, Deserialize)]
struct Definition {
    #[serde(default)]
    metadata: ObjectMeta,
    spec: DefinitionSpec,
    #[serde(default)]
    status: DefinitionStatus,
}

#[derive(Clone, Debug, Deserialize)]
struct DefinitionSpec {
    group: String,
    names: DefinitionNames,
    scope: String,
    versions: Vec<DefinitionVersion>,
}

#[derive(Clone, Debug, Deserialize)]
struct DefinitionNames {
    kind: String,
    plural: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DefinitionVersion {
    name: String,
    #[serde(default)]
    served: bool,
    #[serde(default)]
    storage: bool,
    #[serde(default)]
    additional_printer_columns: Vec<DefinitionColumn>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DefinitionColumn {
    name: String,
    #[serde(default, rename = "type")]
    kind: String,
    json_path: String,
    #[serde(default)]
    priority: i32,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct DefinitionStatus {
    #[serde(default)]
    conditions: Option<Vec<DefinitionCondition>>,
}

#[derive(Clone, Debug, Deserialize)]
struct DefinitionCondition {
    #[serde(rename = "type")]
    kind: String,
    status: String,
}

impl kube::Resource for Definition {
    type DynamicType = ();
    type Scope = ClusterResourceScope;

    fn kind((): &()) -> Cow<'_, str> {
        "CustomResourceDefinition".into()
    }

    fn group((): &()) -> Cow<'_, str> {
        "apiextensions.k8s.io".into()
    }

    fn version((): &()) -> Cow<'_, str> {
        "v1".into()
    }

    fn plural((): &()) -> Cow<'_, str> {
        "customresourcedefinitions".into()
    }

    fn meta(&self) -> &ObjectMeta {
        &self.metadata
    }

    fn meta_mut(&mut self) -> &mut ObjectMeta {
        &mut self.metadata
    }
}

impl Definition {
    fn into_kind(self) -> Option<CustomKind> {
        let refused = self
            .status
            .conditions
            .iter()
            .flatten()
            .any(|condition| condition.kind == "Established" && condition.status == "False");
        if refused {
            return None;
        }
        let DefinitionSpec {
            group,
            names,
            scope,
            versions,
        } = self.spec;
        let version = pick_version(versions)?;
        let columns = version
            .additional_printer_columns
            .into_iter()
            // The others are for `kubectl get -o wide`; the details show their values.
            .filter(|column| column.priority == 0)
            .map(|column| PrinterColumn::new(&column.name, &column.kind, &column.json_path))
            .filter(|column| !column.is_creation_time())
            .take(MAX_COLUMNS)
            .collect();
        Some(CustomKind {
            page: page_key(&group, &names.plural)?,
            group,
            version: version.name,
            kind: names.kind,
            plural: names.plural,
            namespaced: scope == "Namespaced",
            columns,
        })
    }
}

/// The version to use: the stored one, which needs no conversion, if it is served, and the
/// one Kubernetes prefers otherwise.
fn pick_version(versions: Vec<DefinitionVersion>) -> Option<DefinitionVersion> {
    versions
        .into_iter()
        .filter(|version| version.served)
        .max_by_key(|version| (version.storage, version_rank(&version.name)))
}

/// Orders versions like Kubernetes: `v2`, `v1`, `v1beta2`, `v1alpha1`, then other names in
/// alphabetical order.
fn version_rank(name: &str) -> (u8, u64, u64, std::cmp::Reverse<String>) {
    let parse = || {
        let rest = name.strip_prefix('v')?;
        let end = rest
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(rest.len());
        let major: u64 = rest[..end].parse().ok()?;
        let (stability, minor) = match &rest[end..] {
            "" => (3, 0),
            stage => {
                let (rank, number) = match stage.strip_prefix("beta") {
                    Some(number) => (2, number),
                    None => (1, stage.strip_prefix("alpha")?),
                };
                (rank, number.parse().ok()?)
            }
        };
        Some((stability, major, minor))
    };
    let (stability, major, minor) = parse().unwrap_or((0, 0, 0));
    let other = if stability == 0 { name } else { "" };
    (stability, major, minor, std::cmp::Reverse(other.to_owned()))
}

// ------------------------------------------------------------------- discovery

/// The custom kinds of a cluster, sorted by group and plural.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CustomKinds {
    pub kinds: Vec<Arc<CustomKind>>,
    /// The cluster has more than [`MAX_KINDS`].
    pub truncated: bool,
    /// Definitions cannot be read, so these are the API groups that do not belong to
    /// Kubernetes. They come without columns and are only read again now and then.
    pub from_api_groups: bool,
}

impl CustomKinds {
    fn new(kinds: impl IntoIterator<Item = Arc<CustomKind>>, from_api_groups: bool) -> Self {
        let sorted: BTreeMap<_, _> = kinds
            .into_iter()
            .map(|kind| ((kind.group.clone(), kind.plural.clone()), kind))
            .collect();
        let truncated = sorted.len() > MAX_KINDS;
        Self {
            kinds: sorted.into_values().take(MAX_KINDS).collect(),
            truncated,
            from_api_groups,
        }
    }
}

/// Follows the custom kinds of a cluster until `stop` is set or its sender is dropped.
///
/// Without the right to list definitions it reports the failure, but still finds the kinds
/// through the API groups, which every authenticated user may read by default.
pub async fn watch_custom_kinds(
    kubeconfig: Option<PathBuf>,
    context: String,
    stop: tokio::sync::watch::Receiver<bool>,
    mut on_update: impl FnMut(WatchUpdate<CustomKinds>) + Send,
) {
    let (updates, mut received) = tokio::sync::mpsc::unbounded_channel();
    let definitions = watch_objects(
        || async {
            Ok(Api::<Definition>::all(
                connect(&kubeconfig, &context).await?,
            ))
        },
        |definition: Definition| {
            let name = definition.metadata.name.clone().unwrap_or_default();
            (name, definition.into_kind().map(Arc::new))
        },
        |(name, _)| name.clone(),
        |rows| CustomKinds::new(rows.into_iter().filter_map(|(_, kind)| kind), false),
        Some(CRD_PAGE),
        stop,
        move |update| {
            let _ = updates.send(update);
        },
    );
    let relay = async {
        let mut fallback = Fallback::default();
        let mut known = CustomKinds::default();
        while let Some(update) = received.recv().await {
            match &update {
                WatchUpdate::Snapshot(kinds) => {
                    fallback.listed();
                    known = kinds.clone();
                }
                WatchUpdate::Failed(error) if fallback.failed(error, Instant::now()) => {
                    let found = async {
                        discover_kinds(connect(&kubeconfig, &context).await?, &known).await
                    };
                    let found = tokio::time::timeout(DISCOVERY_TIMEOUT, found).await;
                    if let Ok(Ok((found, complete))) = found {
                        fallback.discovered(complete, Instant::now());
                        known = found.clone();
                        on_update(WatchUpdate::Snapshot(found));
                    }
                }
                _ => {}
            }
            on_update(update);
        }
    };
    tokio::select! {
        () = definitions => {}
        () = relay => {}
    }
}

/// Decides when to look for kinds through the API groups while definitions are refused.
struct Fallback {
    /// Whether the definitions were listed since the last failure. That failure is then about
    /// the watch, and the listed kinds are better: they have columns.
    listed: bool,
    /// When the API groups may be read again; `None` for at once.
    next: Option<Instant>,
    /// How long to wait after an incomplete discovery.
    retry: Duration,
}

impl Default for Fallback {
    fn default() -> Self {
        Self {
            listed: false,
            next: None,
            retry: REDISCOVER_FAILED,
        }
    }
}

impl Fallback {
    fn listed(&mut self) {
        *self = Self {
            listed: true,
            ..Self::default()
        };
    }

    /// Whether a failure calls for a discovery now.
    fn failed(&mut self, error: &CoreError, now: Instant) -> bool {
        let listed = std::mem::take(&mut self.listed);
        error.is_forbidden() && !listed && self.next.is_none_or(|next| next <= now)
    }

    /// Plans the next discovery: soon if some groups did not answer, but less and less often,
    /// because the server of a group may be down for good.
    fn discovered(&mut self, complete: bool, now: Instant) {
        let wait = if complete {
            self.retry = REDISCOVER_FAILED;
            REDISCOVER
        } else {
            let wait = self.retry;
            self.retry = (wait * 2).min(REDISCOVER);
            wait
        };
        self.next = Some(now + wait);
    }
}

/// Finds custom kinds through the API groups of the server. What does not answer keeps its kinds
/// of `known`. Returns whether everything answered.
async fn discover_kinds(
    client: Client,
    known: &CustomKinds,
) -> Result<(CustomKinds, bool), CoreError> {
    let groups = client
        .list_api_groups()
        .await
        .map_err(CoreError::from_kube)?;
    // A kind may be missing from the preferred version of its group, so all are asked.
    let mut versions: Vec<(usize, String, String, String)> = groups
        .groups
        .into_iter()
        .filter(|group| !is_builtin_group(&group.name))
        .flat_map(|group| {
            let preferred = group.preferred_version;
            let mut versions = group.versions;
            if let Some(preferred) = preferred {
                versions.retain(|version| version.version != preferred.version);
                versions.insert(0, preferred);
            }
            let name = group.name;
            versions
                .into_iter()
                .enumerate()
                .map(move |(rank, version)| {
                    (rank, name.clone(), version.version, version.group_version)
                })
        })
        .collect();
    // Should there be too many, every group comes before the other versions of one.
    versions.sort_by_key(|(rank, ..)| *rank);
    versions.truncate(MAX_DISCOVERY_VERSIONS);
    let answers: Vec<_> = futures_util::stream::iter(versions)
        .map(|(_, group, version, group_version)| {
            let client = client.clone();
            async move {
                let request = client.list_api_group_resources(&group_version);
                let resources = match tokio::time::timeout(DISCOVERY_REQUEST_TIMEOUT, request).await
                {
                    Ok(Ok(list)) => Some(list.resources),
                    // Removed since the groups were read.
                    Ok(Err(kube::Error::Api(status))) if status.code == 404 => Some(Vec::new()),
                    Ok(Err(_)) | Err(_) => None,
                };
                (group, version, resources)
            }
        })
        // In order, so that the first answer about a kind has its preferred version.
        .buffered(DISCOVERY_REQUESTS)
        .collect()
        .await;
    let mut complete = true;
    let mut found: BTreeMap<&'static str, Arc<CustomKind>> = BTreeMap::new();
    for (group, version, resources) in answers {
        let Some(resources) = resources else {
            complete = false;
            for kind in &known.kinds {
                if kind.group == group && kind.version == version {
                    found.entry(kind.page).or_insert_with(|| Arc::clone(kind));
                }
            }
            continue;
        };
        for resource in resources {
            if resource.name.contains('/') || !resource.verbs.iter().any(|verb| verb == "list") {
                continue;
            }
            let Some(page) = page_key(&group, &resource.name) else {
                continue;
            };
            found.entry(page).or_insert_with(|| {
                Arc::new(CustomKind {
                    page,
                    group: group.clone(),
                    version: version.clone(),
                    kind: resource.kind,
                    plural: resource.name,
                    namespaced: resource.namespaced,
                    columns: Vec::new(),
                })
            });
        }
    }
    Ok((CustomKinds::new(found.into_values(), true), complete))
}

/// Whether Kubernetes itself, or its metrics servers, own a group. Others under `k8s.io`,
/// such as the Gateway API, are custom resources.
fn is_builtin_group(group: &str) -> bool {
    !group.contains('.')
        || matches!(
            group.strip_suffix(".k8s.io"),
            Some(
                "admissionregistration"
                    | "apiextensions"
                    | "apiregistration"
                    | "authentication"
                    | "authorization"
                    | "certificates"
                    | "coordination"
                    | "custom.metrics"
                    | "discovery"
                    | "events"
                    | "external.metrics"
                    | "flowcontrol.apiserver"
                    | "internal.apiserver"
                    | "metrics"
                    | "networking"
                    | "node"
                    | "rbac.authorization"
                    | "resource"
                    | "scheduling"
                    | "storage"
                    | "storagemigration"
            )
        )
}

// -------------------------------------------------------------------- requests

/// Any kind that a page lists, with the requests the application makes about it.
#[derive(Clone, Debug, PartialEq)]
pub enum ResourceKind {
    /// The page key of a built-in kind.
    BuiltIn(&'static str),
    Custom(Arc<CustomKind>),
}

impl From<&'static str> for ResourceKind {
    fn from(title_key: &'static str) -> Self {
        Self::BuiltIn(title_key)
    }
}

impl ResourceKind {
    pub fn namespaced(&self) -> bool {
        match self {
            Self::BuiltIn(title_key) => resource_def(title_key).is_none_or(|def| def.namespaced),
            Self::Custom(kind) => kind.namespaced,
        }
    }

    /// The kind as `kubectl` and RBAC rules name it.
    pub fn rbac_resource(&self) -> String {
        match self {
            Self::BuiltIn(title_key) => match resource_def(title_key) {
                Some(def) if def.group.is_empty() => def.plural.to_owned(),
                Some(def) => format!("{}.{}", def.plural, def.group),
                // Helm keeps its releases in Secrets.
                None => "secrets".to_owned(),
            },
            Self::Custom(kind) => format!("{}.{}", kind.plural, kind.group),
        }
    }

    /// Lists the objects of the requested scope, see [`with_fallback`].
    pub async fn list(
        &self,
        kubeconfig: Option<&Path>,
        context: &str,
        request: &ScopeRequest,
    ) -> Result<Scoped<ResourceList>, ScopedError> {
        let kind = match self {
            Self::BuiltIn(title_key) => {
                return crate::fetch_scoped_resources(kubeconfig, context, title_key, request)
                    .await;
            }
            Self::Custom(kind) => kind,
        };
        let client =
            crate::session::connect_scoped(kubeconfig, context, request, kind.namespaced).await?;
        with_fallback(request, kind.namespaced, |scope| {
            let api = namespaced_api(
                client.clone(),
                &kind.api_resource(),
                kind.namespaced,
                &scope,
            );
            async move {
                let (mut rows, _) =
                    list_pages(&api, Some(INSTANCE_PAGE), |object| kind.row(object)).await?;
                rows.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
                Ok(kind.list_of(rows))
            }
        })
        .await
    }

    /// Watches the objects in `scope`, see [`watch_objects`].
    pub async fn watch(
        &self,
        kubeconfig: Option<PathBuf>,
        context: String,
        scope: ListScope,
        stop: tokio::sync::watch::Receiver<bool>,
        on_update: impl FnMut(WatchUpdate<ResourceList>) + Send,
    ) {
        let kind = match self {
            Self::BuiltIn(title_key) => {
                return crate::watch::watch_resource(
                    title_key, kubeconfig, context, scope, stop, on_update,
                )
                .await;
            }
            Self::Custom(kind) => kind,
        };
        let resource = kind.api_resource();
        watch_objects(
            || async {
                let client = connect(&kubeconfig, &context).await?;
                Ok(namespaced_api(client, &resource, kind.namespaced, &scope))
            },
            |object| kind.row(object),
            |row| (row.namespace.clone(), row.name.clone()),
            |rows| kind.list_of(rows),
            Some(INSTANCE_PAGE),
            stop,
            on_update,
        )
        .await;
    }

    /// Describes one object, see [`fetch_details`](crate::fetch_details).
    pub async fn details(
        &self,
        kubeconfig: Option<&Path>,
        context: &str,
        namespace: Option<&str>,
        name: &str,
        raw: Option<Value>,
    ) -> Result<DetailSnapshot, CoreError> {
        match self {
            Self::BuiltIn(title_key) => {
                crate::fetch_details(kubeconfig, context, title_key, namespace, name, raw).await
            }
            Self::Custom(kind) => {
                crate::details::fetch_custom_details(
                    kubeconfig, context, kind, namespace, name, raw,
                )
                .await
            }
        }
    }

    pub async fn delete(
        &self,
        kubeconfig: Option<&Path>,
        context: &str,
        namespace: Option<&str>,
        name: &str,
    ) -> Result<(), CoreError> {
        match (self, kubeconfig) {
            (Self::BuiltIn(title_key), None) => {
                crate::actions::delete_resource(context, title_key, namespace, name).await
            }
            (Self::BuiltIn(title_key), Some(path)) => {
                crate::actions::delete_resource_from(path, context, title_key, namespace, name)
                    .await
            }
            (Self::Custom(kind), _) => kind
                .object_api(client(kubeconfig, context).await?, namespace)?
                .delete(name, &DeleteParams::default())
                .await
                .map(|_| ())
                .map_err(CoreError::from_kube),
        }
    }

    /// Replaces one object by its edited YAML.
    pub async fn replace(
        &self,
        kubeconfig: Option<&Path>,
        context: &str,
        namespace: Option<&str>,
        name: &str,
        yaml: &str,
    ) -> Result<(), CoreError> {
        match (self, kubeconfig) {
            (Self::BuiltIn(title_key), None) => {
                crate::actions::replace_resource(context, title_key, namespace, name, yaml).await
            }
            (Self::BuiltIn(title_key), Some(path)) => {
                crate::actions::replace_resource_from(
                    path, context, title_key, namespace, name, yaml,
                )
                .await
            }
            (Self::Custom(kind), _) => {
                let object = kind.edited_object(namespace, name, yaml)?;
                kind.object_api(client(kubeconfig, context).await?, namespace)?
                    .replace(name, &PostParams::default(), &object)
                    .await
                    .map(|_| ())
                    .map_err(CoreError::from_kube)
            }
        }
    }
}

/// Connects to `context` of `kubeconfig`, or of the default one.
pub(crate) async fn client(kubeconfig: Option<&Path>, context: &str) -> Result<Client, CoreError> {
    match kubeconfig {
        Some(path) => crate::session::connect_from(path, context).await,
        None => crate::session::connect(context).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::Tone;
    use crate::watch::tests::api_server;
    use serde_json::json;
    use tokio::sync::{mpsc, watch};

    const DENIED: &str = r#"{"apiVersion":"v1","kind":"Status","status":"Failure",
        "message":"refused","reason":"Forbidden","code":403}"#;
    const EXPIRED: &str = r#"{"apiVersion":"v1","kind":"Status","status":"Failure",
        "message":"too old","reason":"Expired","code":410}"#;

    /// A definition with `(name, served, storage)` versions.
    fn definition(group: &str, plural: &str, versions: &[(&str, bool, bool)]) -> Value {
        let versions: Vec<Value> = versions
            .iter()
            .map(|(name, served, storage)| {
                json!({
                    "name": name, "served": served, "storage": storage,
                    "schema": { "openAPIV3Schema": { "type": "object" } },
                    "additionalPrinterColumns": [
                        { "name": "Ready", "type": "string",
                          "jsonPath": ".status.conditions[?(@.type==\"Ready\")].status" },
                        { "name": "Issuer", "type": "string", "priority": 1,
                          "jsonPath": ".spec.issuerRef.name" },
                        { "name": "Age", "type": "date",
                          "jsonPath": ".metadata.creationTimestamp" },
                        { "name": "From", "type": "string", "jsonPath": format!(".{name}") }
                    ]
                })
            })
            .collect();
        json!({
            "metadata": { "name": format!("{plural}.{group}") },
            "spec": {
                "group": group, "scope": "Namespaced", "versions": versions,
                "names": { "kind": "Certificate", "plural": plural }
            }
        })
    }

    fn certificates() -> CustomKind {
        CustomKind::from_definition(&definition(
            "cert-manager.io",
            "certificates",
            &[("v1", true, true)],
        ))
        .expect("a served kind")
    }

    fn list_of(items: &[Value], next: &str) -> String {
        json!({
            "apiVersion": "v1", "kind": "List",
            "metadata": { "resourceVersion": "5", "continue": next },
            "items": items
        })
        .to_string()
    }

    #[test]
    fn page_keys_are_stable_and_checked() {
        let key = page_key("cert-manager.io", "certificates").expect("valid");
        assert_eq!(key, "crd/cert-manager.io/certificates");
        assert_eq!(
            parse_page_key(key),
            Some(("cert-manager.io", "certificates"))
        );
        let again = stored_page_key(&String::from(key)).expect("valid");
        assert!(std::ptr::eq(key, again), "made once");
        assert_ne!(Some(key), page_key("example.test", "certificates"));

        for stored in [
            "nav-pods",
            "crd/",
            "crd/group",
            "crd//certificates",
            "crd/cert-manager.io/",
            "crd/cert-manager.io/a/b",
            "crd/cert-manager.io/a.b",
            "crd/Cert/certificates",
            "crd/../certificates?",
        ] {
            assert_eq!(stored_page_key(stored), None, "{stored}");
        }
        assert_eq!(page_key(&"a".repeat(254), "b"), None);
        assert_eq!(
            instances_page(&definition("cert-manager.io", "certificates", &[])),
            Some(key)
        );
        assert!(resource_def(key).is_none(), "not a built-in page");
    }

    #[test]
    fn the_stored_version_is_preferred_when_it_is_served() {
        for (versions, expected) in [
            (
                &[("v1", true, false), ("v1beta1", true, true)][..],
                "v1beta1",
            ),
            // Otherwise the order of Kubernetes decides, not that of the definition.
            (
                &[
                    ("v1alpha1", true, false),
                    ("v3", false, true),
                    ("v1beta2", true, false),
                    ("v1beta10", true, false),
                ],
                "v1beta10",
            ),
            (
                &[
                    ("v2", true, false),
                    ("v10", true, false),
                    ("v11beta1", true, false),
                ],
                "v10",
            ),
            (&[("zeta", true, false), ("alpha", true, false)], "alpha"),
            (
                &[("zeta", true, false), ("v1alpha1", true, false)],
                "v1alpha1",
            ),
        ] {
            let kind = CustomKind::from_definition(&definition("a.test", "b", versions))
                .expect("a served version");
            assert_eq!(kind.version, expected);
        }
        let unserved = definition("a.test", "b", &[("v1", false, true)]);
        assert_eq!(CustomKind::from_definition(&unserved), None);

        let mut refused = definition("a.test", "b", &[("v1", true, true)]);
        refused["status"] = json!({ "conditions": [{ "type": "Established", "status": "False" }] });
        assert_eq!(CustomKind::from_definition(&refused), None);
    }

    #[test]
    fn columns_come_from_the_picked_version() {
        let versions = [("v1beta1", true, false), ("v1", true, true)];
        let kind = CustomKind::from_definition(&definition("a.test", "b", &versions))
            .expect("a served version");
        let names: Vec<&str> = kind
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        // Neither the age, which every page has, nor those of `-o wide`.
        assert_eq!(names, ["Ready", "From"]);
        let object: DynamicObject = serde_json::from_value(json!({
            "metadata": { "name": "web", "namespace": "shop" },
            "status": { "conditions": [{ "type": "Ready", "status": "True" }] },
            "v1": "stored"
        }))
        .expect("an object");
        let row = kind.row(object);
        assert_eq!(row.namespace.as_deref(), Some("shop"));
        assert_eq!(row.cells[0].tone, Tone::Success);
        assert_eq!(row.cells[1].text, "stored");
        assert_eq!(row.raw["apiVersion"], "a.test/v1");
        assert_eq!(row.raw["kind"], "Certificate");
    }

    #[test]
    fn edited_yaml_has_to_stay_the_same_object() {
        let kind = certificates();
        let yaml = "apiVersion: cert-manager.io/v1\nkind: Certificate\n\
                    metadata:\n  name: web\n  namespace: shop\nspec:\n  a: 1\n";
        let object = kind
            .edited_object(Some("shop"), "web", yaml)
            .expect("unchanged identity");
        assert_eq!(object.data["spec"]["a"], 1);
        for (from, to) in [
            ("cert-manager.io/v1", "cert-manager.io/v2"),
            ("kind: Certificate", "kind: Issuer"),
            ("name: web", "name: other"),
            ("namespace: shop", "namespace: other"),
            ("kind: Certificate\n", ""),
            ("spec:", "spec: ["),
        ] {
            let edited = yaml.replacen(from, to, 1);
            assert!(
                matches!(
                    kind.edited_object(Some("shop"), "web", &edited),
                    Err(CoreError::Invalid(_))
                ),
                "{to}"
            );
        }
    }

    #[test]
    fn a_removed_namespace_is_refused_with_the_one_to_keep() {
        let yaml = "apiVersion: cert-manager.io/v1\nkind: Certificate\n\
                    metadata:\n  name: web\n";
        let error = certificates()
            .edited_object(Some("shop"), "web", yaml)
            .expect_err("no namespace");
        assert_eq!(
            error.to_string(),
            "`metadata.namespace` must stay `shop`, found ``"
        );
        let cluster_wide = CustomKind {
            namespaced: false,
            ..certificates()
        };
        assert!(cluster_wide.edited_object(None, "web", yaml).is_ok());
    }

    #[test]
    fn kinds_are_sorted_and_bounded() {
        let kind = |plural: String| {
            Arc::new(CustomKind {
                plural,
                ..certificates()
            })
        };
        let kinds = CustomKinds::new(
            (0..MAX_KINDS + 5).rev().map(|i| kind(format!("k{i:05}"))),
            false,
        );
        assert!(kinds.truncated);
        assert_eq!(kinds.kinds.len(), MAX_KINDS);
        assert_eq!(kinds.kinds[0].plural, "k00000");
        assert!(!CustomKinds::new([kind("a".to_owned())], false).truncated);
    }

    async fn next<T>(receiver: &mut mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(Duration::from_secs(20), receiver.recv())
            .await
            .expect("in time")
            .expect("open channel")
    }

    fn follow(
        kubeconfig: PathBuf,
    ) -> (
        watch::Sender<bool>,
        mpsc::UnboundedReceiver<WatchUpdate<CustomKinds>>,
    ) {
        let (stop, stopped) = watch::channel(false);
        let (updates, received) = mpsc::unbounded_channel();
        tokio::spawn(watch_custom_kinds(
            Some(kubeconfig),
            "test".to_owned(),
            stopped,
            move |update| {
                let _ = updates.send(update);
            },
        ));
        (stop, received)
    }

    #[tokio::test]
    async fn definitions_are_read_in_pages_and_followed() {
        let (_dir, kubeconfig, _requested) = api_server(|path| {
            let certificates = definition("cert-manager.io", "certificates", &[("v1", true, true)]);
            if path.contains("watch=true") {
                let event = json!({ "type": "DELETED", "object": certificates });
                (200, format!("{event}\n"))
            } else if path.contains("continue=more") {
                let other = definition("a.test", "others", &[("v1", true, true)]);
                (200, list_of(&[other], ""))
            } else {
                assert!(path.contains("limit=50"), "{path}");
                (200, list_of(&[certificates], "more"))
            }
        })
        .await;
        let (_stop, mut updates) = follow(kubeconfig);
        for expected in [&["others", "certificates"][..], &["others"]] {
            let WatchUpdate::Snapshot(kinds) = next(&mut updates).await else {
                panic!("expected a snapshot");
            };
            let plurals: Vec<&str> = kinds
                .kinds
                .iter()
                .map(|kind| kind.plural.as_str())
                .collect();
            assert_eq!(plurals, expected);
            assert!(!kinds.from_api_groups);
        }
    }

    #[tokio::test]
    async fn definitions_that_cannot_be_watched_are_still_used() {
        let (_dir, kubeconfig, mut requested) = api_server(|path| {
            if path.contains("watch=true") {
                (403, DENIED.to_owned())
            } else {
                let certificates =
                    definition("cert-manager.io", "certificates", &[("v1", true, true)]);
                (200, list_of(&[certificates], ""))
            }
        })
        .await;
        let (_stop, mut updates) = follow(kubeconfig);
        let WatchUpdate::Snapshot(kinds) = next(&mut updates).await else {
            panic!("expected a snapshot");
        };
        assert_eq!(kinds.kinds.len(), 1);
        assert!(!kinds.from_api_groups);
        // Kinds of the API groups would replace these and have no columns.
        assert!(matches!(
            next(&mut updates).await,
            WatchUpdate::Failed(CoreError::Forbidden(_))
        ));
        while let Ok(path) = requested.try_recv() {
            assert_ne!(path, "/apis");
        }
    }

    #[tokio::test]
    async fn without_definitions_the_api_groups_are_used() {
        let (_dir, kubeconfig, _requested) = api_server(|path| match path {
            "/apis" => (
                200,
                json!({ "kind": "APIGroupList", "apiVersion": "v1", "groups": [
                    { "name": "apps", "versions": [{ "groupVersion": "apps/v1", "version": "v1" }] },
                    { "name": "metrics.k8s.io",
                      "versions": [{ "groupVersion": "metrics.k8s.io/v1beta1", "version": "v1beta1" }] },
                    { "name": "broken.test",
                      "versions": [{ "groupVersion": "broken.test/v1", "version": "v1" }] },
                    { "name": "gateway.networking.k8s.io",
                      "versions": [{ "groupVersion": "gateway.networking.k8s.io/v1beta1", "version": "v1beta1" }],
                      "preferredVersion": { "groupVersion": "gateway.networking.k8s.io/v1", "version": "v1" } }
                ] })
                .to_string(),
            ),
            "/apis/gateway.networking.k8s.io/v1" => (
                200,
                json!({ "kind": "APIResourceList", "apiVersion": "v1",
                    "groupVersion": "gateway.networking.k8s.io/v1", "resources": [
                    { "name": "gateways", "singularName": "gateway", "namespaced": true,
                      "kind": "Gateway", "verbs": ["get", "list"] },
                    { "name": "gateways/status", "singularName": "", "namespaced": true,
                      "kind": "Gateway", "verbs": ["get"] },
                    { "name": "reviews", "singularName": "", "namespaced": false,
                      "kind": "Review", "verbs": ["create"] }
                ] })
                .to_string(),
            ),
            _ => (403, DENIED.to_owned()),
        })
        .await;
        let (_stop, mut updates) = follow(kubeconfig);
        let WatchUpdate::Snapshot(kinds) = next(&mut updates).await else {
            panic!("expected a snapshot");
        };
        assert!(kinds.from_api_groups);
        assert_eq!(kinds.kinds.len(), 1);
        assert_eq!(
            kinds.kinds[0].page,
            "crd/gateway.networking.k8s.io/gateways"
        );
        assert_eq!(kinds.kinds[0].api_version(), "gateway.networking.k8s.io/v1");
        assert!(matches!(
            next(&mut updates).await,
            WatchUpdate::Failed(CoreError::Forbidden(_))
        ));
    }

    /// An API server with one group, and the answers for each of its versions.
    async fn discover(
        versions: &[&str],
        known: &CustomKinds,
        answer: impl Fn(&str) -> (u16, String) + Send + 'static,
    ) -> (CustomKinds, bool) {
        let version =
            |name: &&str| json!({ "groupVersion": format!("a.test/{name}"), "version": name });
        let groups = json!({ "kind": "APIGroupList", "apiVersion": "v1", "groups": [{
            "name": "a.test",
            "versions": versions.iter().map(version).collect::<Vec<_>>(),
            "preferredVersion": version(&"v1")
        }] })
        .to_string();
        let (_dir, kubeconfig, _requested) =
            api_server(move |path| match path.strip_prefix("/apis/a.test/") {
                Some(version) => answer(version),
                None => (200, groups.clone()),
            })
            .await;
        let client = connect(&Some(kubeconfig), "test").await.expect("a client");
        discover_kinds(client, known).await.expect("the groups")
    }

    fn resources(version: &str, plurals: &[&str]) -> (u16, String) {
        let resources: Vec<Value> = plurals
            .iter()
            .map(|plural| {
                json!({ "name": plural, "singularName": "", "namespaced": true,
                        "kind": plural, "verbs": ["list"] })
            })
            .collect();
        let list = json!({ "kind": "APIResourceList", "apiVersion": "v1",
            "groupVersion": format!("a.test/{version}"), "resources": resources });
        (200, list.to_string())
    }

    fn names(kinds: &CustomKinds) -> Vec<(&str, &str)> {
        kinds
            .kinds
            .iter()
            .map(|kind| (kind.plural.as_str(), kind.version.as_str()))
            .collect()
    }

    #[tokio::test]
    async fn kinds_outside_the_preferred_version_are_discovered() {
        let (kinds, complete) = discover(
            &["v2beta1", "v1", "v1beta1"],
            &CustomKinds::default(),
            |version| match version {
                "v1" => resources(version, &["widgets"]),
                "v1beta1" => resources(version, &["gadgets", "widgets"]),
                _ => (404, EXPIRED.replace("410", "404")),
            },
        )
        .await;
        assert_eq!(names(&kinds), [("gadgets", "v1beta1"), ("widgets", "v1")]);
        // A version that is gone is an answer.
        assert!(complete);
    }

    #[tokio::test]
    async fn groups_that_do_not_answer_keep_their_kinds() {
        let (known, _) =
            discover(
                &["v1", "v1beta1"],
                &CustomKinds::default(),
                |version| match version {
                    "v1" => resources(version, &["widgets", "gadgets"]),
                    _ => resources(version, &["widgets", "old"]),
                },
            )
            .await;
        let down = || (500, EXPIRED.replace("410", "500"));
        let (kinds, complete) = discover(&["v1", "v1beta1"], &known, move |version| {
            if version == "v1" {
                down()
            } else {
                resources(version, &["widgets"])
            }
        })
        .await;
        assert!(!complete);
        // `old` is really gone, and `widgets` does not change its version for now.
        assert_eq!(names(&kinds), [("gadgets", "v1"), ("widgets", "v1")]);
    }

    #[test]
    fn refused_lists_lead_to_the_api_groups_and_refused_watches_do_not() {
        let refused = CoreError::Forbidden("no".to_owned());
        let now = Instant::now();
        let mut fallback = Fallback::default();
        assert!(!fallback.failed(&CoreError::Unreachable("down".to_owned()), now));
        assert!(fallback.failed(&refused, now));
        fallback.discovered(true, now);
        assert!(!fallback.failed(&refused, now + REDISCOVER / 2));
        assert!(fallback.failed(&refused, now + REDISCOVER));

        // Listed each time, but not watched.
        for _ in 0..3 {
            fallback.listed();
            assert!(!fallback.failed(&refused, now));
        }
        // The right to list is gone too: nothing was listed before this failure.
        assert!(fallback.failed(&refused, now));
    }

    #[test]
    fn an_incomplete_discovery_is_repeated_sooner_but_not_for_ever() {
        let now = Instant::now();
        let mut fallback = Fallback::default();
        let mut waits = Vec::new();
        for complete in [false, false, false, false, false, true, false] {
            fallback.discovered(complete, now);
            waits.push((fallback.next.expect("planned") - now).as_secs());
        }
        assert_eq!(waits, [30, 60, 120, 240, 300, 300, 30]);
    }

    #[tokio::test]
    async fn instances_follow_the_scope_and_its_fallback() {
        let item = json!({ "metadata": { "name": "web", "namespace": "shop" } });
        let (_dir, kubeconfig, mut requested) = api_server(move |path| {
            if !path.contains("/namespaces/shop/") {
                (403, DENIED.to_owned())
            } else if path.contains("continue=") {
                // The rest of the list is gone, so it has to be read again.
                (410, EXPIRED.to_owned())
            } else if path.contains("limit=") {
                (200, list_of(std::slice::from_ref(&item), "more"))
            } else {
                (200, list_of(&[item.clone(), item.clone()], ""))
            }
        })
        .await;
        let kind = ResourceKind::Custom(Arc::new(certificates()));
        let request = ScopeRequest::new(None, Some("shop"));
        let list = kind
            .list(Some(&kubeconfig), "test", &request)
            .await
            .expect("the fallback answers");
        assert!(list.fell_back);
        assert_eq!(list.scope, ListScope::Namespace("shop".to_owned()));
        assert_eq!(list.value.rows.len(), 2);
        assert_eq!(list.value.columns[0], DetailLabel::Name("Ready".to_owned()));
        let first = next(&mut requested).await;
        assert!(
            first.starts_with("/apis/cert-manager.io/v1/certificates?"),
            "{first}"
        );
        assert_eq!(kind.rbac_resource(), "certificates.cert-manager.io");
    }

    #[tokio::test]
    async fn an_object_is_deleted_in_its_namespace() {
        let (_dir, kubeconfig, mut requested) =
            api_server(|_| (200, r#"{"kind":"Status","status":"Success"}"#.to_owned())).await;
        let kind = ResourceKind::Custom(Arc::new(certificates()));
        kind.delete(Some(&kubeconfig), "test", Some("shop"), "web")
            .await
            .expect("deleted");
        assert_eq!(
            next(&mut requested).await.trim_end_matches('?'),
            "/apis/cert-manager.io/v1/namespaces/shop/certificates/web"
        );
        let error = kind.delete(Some(&kubeconfig), "test", None, "web").await;
        assert!(matches!(error, Err(CoreError::Invalid(_))));
        assert!(requested.try_recv().is_err(), "nothing was sent");
    }
}
