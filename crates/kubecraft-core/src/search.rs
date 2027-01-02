//! Search for objects of any kind by name and namespace.
//!
//! [`search_kinds`] lists the metadata of many kinds and reports it page by page.
//! [`SearchIndex`] keeps the names for a short time and answers a [`Query`] from memory, so
//! typing does not send requests. Only names and namespaces are kept: labels, annotations and
//! everything else are dropped once a page is parsed, and contents are never asked for.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use futures_util::{AsyncRead, AsyncReadExt, StreamExt};
use kube::Client;
use kube::api::{ApiResource, ListParams, Request};
use serde::Deserialize;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::custom::ResourceKind;
use crate::error::CoreError;
use crate::resources::{all_resource_definitions, resource_def};
use crate::scope::{ListScope, namespaced_api};

/// Events are only searched when a query asks for them: they are many, short-lived and named
/// after the objects they are about.
pub const EVENTS: &str = "nav-events";
/// Most objects kept of one kind, and of all kinds together.
pub const MAX_PER_KIND: usize = 10_000;
pub const MAX_OBJECTS: usize = 100_000;
/// Most kinds that one search reads.
pub const MAX_KINDS: usize = 500;
/// Most namespaces read one by one when a kind cannot be listed in all of them.
pub const MAX_NAMESPACES: usize = 20;
/// Most hits returned for a query.
pub const MAX_HITS: usize = 200;
/// How long names are reused before they are read again.
pub const CACHE_TIME: Duration = Duration::from_secs(60);

const PAGE: u32 = 250;
/// Most bytes read of one page. Annotations can be large even though they are skipped.
const MAX_PAGE_BYTES: u64 = 32 * 1024 * 1024;
const REQUESTS: usize = 6;
/// Longest time spent on one kind.
const KIND_TIMEOUT: Duration = Duration::from_secs(30);

// ----------------------------------------------------------------------- query

/// What the user typed: words, `kind:` filters and `ns:` filters, all in lower case.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// Each has to be in the name or the namespace.
    pub words: Vec<String>,
    /// One of them has to name the kind.
    pub kinds: Vec<String>,
    /// The namespace has to start with one of them.
    pub namespaces: Vec<String>,
}

impl Query {
    /// Reads `api kind:deploy,svc ns:shop`. Other words with a colon, such as
    /// `system:node`, are names.
    pub fn parse(text: &str) -> Self {
        let mut query = Self::default();
        for word in text.to_lowercase().split_whitespace() {
            let (values, rest) = match word.split_once(':') {
                Some(("kind", rest)) => (&mut query.kinds, rest),
                Some(("ns" | "namespace", rest)) => (&mut query.namespaces, rest),
                _ => {
                    query.words.push(word.to_owned());
                    continue;
                }
            };
            values.extend(
                rest.split(',')
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned),
            );
        }
        query
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.kinds.is_empty() && self.namespaces.is_empty()
    }

    /// The kinds that can hold matches. A filter that is the exact name of a kind means only
    /// that one; others match the start of a name.
    pub fn select_kinds(&self, kinds: &[ResourceKind]) -> Vec<ResourceKind> {
        let names: Vec<Vec<String>> = if self.kinds.is_empty() {
            Vec::new()
        } else {
            kinds.iter().map(kind_names).collect()
        };
        let exact: Vec<bool> = self
            .kinds
            .iter()
            .map(|filter| names.iter().flatten().any(|name| name == filter))
            .collect();
        kinds
            .iter()
            .enumerate()
            .filter(|(index, kind)| {
                if !self.namespaces.is_empty() && !kind.namespaced() {
                    return false;
                }
                if self.kinds.is_empty() {
                    return !matches!(kind, ResourceKind::BuiltIn(EVENTS));
                }
                self.kinds.iter().zip(&exact).any(|(filter, exact)| {
                    names[*index].iter().any(|name| {
                        if *exact {
                            name == filter
                        } else {
                            name.starts_with(filter.as_str())
                        }
                    })
                })
            })
            .map(|(_, kind)| kind.clone())
            .collect()
    }

    /// How well an object matches, lower is better; `None` when it does not.
    fn rank(&self, name: &str, namespace: Option<&str>) -> Option<u8> {
        let namespace_rank = if self.namespaces.is_empty() {
            0
        } else {
            let namespace = lower(namespace?);
            self.namespaces
                .iter()
                .filter_map(|filter| match_rank(&namespace, filter))
                .filter(|rank| *rank < SUBSTRING)
                .min()?
        };
        // Every object in the namespace `shop` contains the word `shop`, so names go first.
        let words = self.words_rank(name, namespace.unwrap_or_default())?;
        Some(namespace_rank * 8 + words)
    }

    /// The rank of the worst word, with matches in `second` after those in `first`.
    pub fn words_rank(&self, first: &str, second: &str) -> Option<u8> {
        let (first, second) = (lower(first), lower(second));
        self.words.iter().try_fold(0, |worst, word| {
            let rank = match_rank(&first, word)
                .or_else(|| match_rank(&second, word).map(|rank| rank + SUBSTRING + 1))?;
            Some(rank.max(worst))
        })
    }
}

const SUBSTRING: u8 = 2;

/// 0 for the same text, 1 for its start, 2 for a part of it.
fn match_rank(text: &str, word: &str) -> Option<u8> {
    match text.find(word)? {
        0 if text.len() == word.len() => Some(0),
        0 => Some(1),
        _ => Some(SUBSTRING),
    }
}

/// Kubernetes names are nearly always in lower case already.
fn lower(text: &str) -> Cow<'_, str> {
    if text.chars().any(char::is_uppercase) {
        Cow::Owned(text.to_lowercase())
    } else {
        Cow::Borrowed(text)
    }
}

/// The names that `kind:` accepts: singular, plural, with the group, and usual short ones.
fn kind_names(kind: &ResourceKind) -> Vec<String> {
    let resource = api_resource(kind);
    let Some(resource) = resource else {
        return Vec::new();
    };
    let mut names = vec![resource.kind.to_lowercase(), resource.plural.clone()];
    if !resource.group.is_empty() {
        names.push(format!("{}.{}", resource.plural, resource.group));
    }
    if matches!(kind, ResourceKind::BuiltIn(_)) {
        names.extend(
            short_names(&resource.plural)
                .iter()
                .map(|name| (*name).to_owned()),
        );
    }
    names
}

/// The short names of `kubectl` for built-in kinds.
fn short_names(plural: &str) -> &'static [&'static str] {
    match plural {
        "pods" => &["po"],
        "nodes" => &["no"],
        "namespaces" => &["ns"],
        "deployments" => &["deploy"],
        "daemonsets" => &["ds"],
        "statefulsets" => &["sts"],
        "replicasets" => &["rs"],
        "replicationcontrollers" => &["rc"],
        "cronjobs" => &["cj"],
        "configmaps" => &["cm"],
        "resourcequotas" => &["quota"],
        "limitranges" => &["limits"],
        "horizontalpodautoscalers" => &["hpa"],
        "poddisruptionbudgets" => &["pdb"],
        "priorityclasses" => &["pc"],
        "services" => &["svc"],
        "endpoints" => &["ep"],
        "ingresses" => &["ing"],
        "networkpolicies" => &["netpol"],
        "persistentvolumes" => &["pv"],
        "persistentvolumeclaims" => &["pvc"],
        "storageclasses" => &["sc"],
        "events" => &["ev"],
        "serviceaccounts" => &["sa"],
        "customresourcedefinitions" => &["crd", "crds"],
        _ => &[],
    }
}

fn api_resource(kind: &ResourceKind) -> Option<ApiResource> {
    match kind {
        ResourceKind::BuiltIn(key) => resource_def(key).map(|def| def.api_resource()),
        ResourceKind::Custom(kind) => Some(kind.api_resource()),
    }
}

/// The page key of a kind, which names it in a search.
pub fn kind_page(kind: &ResourceKind) -> &'static str {
    match kind {
        ResourceKind::BuiltIn(key) => key,
        ResourceKind::Custom(kind) => kind.page,
    }
}

/// Every built-in kind, in the order that breaks ties between hits.
pub fn built_in_kinds() -> Vec<ResourceKind> {
    all_resource_definitions()
        .iter()
        .map(|def| ResourceKind::BuiltIn(def.title_key))
        .collect()
}

// -------------------------------------------------------------------- requests

/// An object found in a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: Box<str>,
    pub namespace: Option<Box<str>>,
}

/// How the search of one kind ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KindReport {
    /// The namespaces that answered, when listing all of them was refused.
    pub only_in: Option<Vec<String>>,
    /// The last failure. Objects found before it are kept.
    pub error: Option<CoreError>,
    /// A limit was reached, so objects are missing.
    pub truncated: bool,
    /// There were more namespaces than [`MAX_NAMESPACES`] to look in.
    pub namespaces_left: bool,
}

/// Why objects of a kind may be missing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Issue {
    Denied,
    /// Only these namespaces could be read.
    Limited(Vec<String>),
    Truncated,
    Failed(String),
}

impl KindReport {
    /// Every reason, as one namespace may fail while others answer.
    pub fn issues(&self) -> Vec<Issue> {
        let answered = self.only_in.as_deref().unwrap_or_default();
        let failed = self.error.as_ref().filter(|error| !error.is_forbidden());
        let mut issues = Vec::new();
        if let Some(error) = failed {
            issues.push(Issue::Failed(error.to_string()));
        }
        if !answered.is_empty() {
            issues.push(Issue::Limited(answered.to_vec()));
        } else if failed.is_none() && (self.error.is_some() || self.only_in.is_some()) {
            issues.push(Issue::Denied);
        }
        if self.truncated {
            issues.push(Issue::Truncated);
        }
        issues
    }
}

/// Progress of [`search_kinds`]. Kinds are named by their page key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchUpdate {
    Found(&'static str, Vec<Entry>),
    /// What was found of the kind so far does not count: it is searched again in another way.
    Restarted(&'static str),
    Done(&'static str, KindReport),
    /// No request could be sent.
    Failed(CoreError),
}

/// Lists the names of all objects of the kinds sent through `kinds`, a few kinds at a time,
/// until its sender is dropped.
///
/// Kinds that cannot be listed in all namespaces are listed in each of `namespaces` instead,
/// up to [`MAX_NAMESPACES`]. At most `room` objects are reported. Dropping the future cancels
/// the requests in flight.
pub async fn search_kinds(
    kubeconfig: Option<PathBuf>,
    context: String,
    mut kinds: UnboundedReceiver<ResourceKind>,
    namespaces: Vec<String>,
    room: usize,
    on_update: impl Fn(SearchUpdate) + Send + Sync,
) {
    let connecting = crate::watch::connect(&kubeconfig, &context);
    let client = match tokio::time::timeout(KIND_TIMEOUT, connecting).await {
        Ok(Ok(client)) => client,
        Ok(Err(error)) => return on_update(SearchUpdate::Failed(error)),
        Err(_) => return on_update(SearchUpdate::Failed(timed_out())),
    };
    let room = Mutex::new(room);
    let (room, namespaces, on_update) = (&room, &namespaces, &on_update);
    futures_util::stream::poll_fn(|cx| kinds.poll_recv(cx))
        .for_each_concurrent(REQUESTS, |kind| {
            let client = client.clone();
            async move {
                let mut report = KindReport::default();
                let search = search_kind(client, &kind, namespaces, room, on_update, &mut report);
                if tokio::time::timeout(KIND_TIMEOUT, search).await.is_err() {
                    report.error = Some(timed_out());
                }
                on_update(SearchUpdate::Done(kind_page(&kind), report));
            }
        })
        .await;
}

fn timed_out() -> CoreError {
    CoreError::Timeout(format!("no answer after {} s", KIND_TIMEOUT.as_secs()))
}

async fn search_kind(
    client: Client,
    kind: &ResourceKind,
    namespaces: &[String],
    room: &Mutex<usize>,
    on_update: &(impl Fn(SearchUpdate) + Sync),
    report: &mut KindReport,
) {
    let Some(resource) = api_resource(kind) else {
        return;
    };
    let mut lister = Lister {
        client,
        resource,
        namespaced: kind.namespaced(),
        page: kind_page(kind),
        left: MAX_PER_KIND,
        room,
        on_update,
    };
    let all = lister
        .list(&ListScope::Cluster, &mut report.truncated)
        .await;
    match all {
        Err(error) if error.is_forbidden() && lister.namespaced => {
            report.error = Some(error);
            // A refusal after the first page: the namespaces would repeat what was found.
            lister.restart();
        }
        other => {
            report.error = other.err();
            return;
        }
    }
    report.namespaces_left = namespaces.len() > MAX_NAMESPACES;
    report.only_in = Some(Vec::new());
    let mut answered = Vec::new();
    for namespace in namespaces.iter().take(MAX_NAMESPACES) {
        let scope = ListScope::Namespace(namespace.clone());
        match lister.list(&scope, &mut report.truncated).await {
            Ok(()) => answered.push(namespace.clone()),
            Err(error) if error.is_forbidden() => {}
            Err(error) => report.error = Some(error),
        }
        report.only_in = Some(answered.clone());
    }
}

struct Lister<'a, F> {
    client: Client,
    resource: ApiResource,
    namespaced: bool,
    page: &'static str,
    /// Objects that this kind may still report.
    left: usize,
    /// Objects that all kinds together may still report.
    room: &'a Mutex<usize>,
    on_update: &'a F,
}

impl<F: Fn(SearchUpdate)> Lister<'_, F> {
    async fn list(&mut self, scope: &ListScope, truncated: &mut bool) -> Result<(), CoreError> {
        let api = namespaced_api(self.client.clone(), &self.resource, self.namespaced, scope);
        let request = Request::new(api.resource_url());
        let mut params = ListParams::default().limit(PAGE);
        loop {
            if self.left == 0 || *self.room() == 0 {
                *truncated = true;
                return Ok(());
            }
            let list = match self.read_page(&request, &params).await {
                Ok(list) => list,
                // The cluster does not serve this built-in kind, so it has no objects.
                Err(PageError::Request(kube::Error::Api(status))) if status.code == 404 => {
                    return Ok(());
                }
                Err(PageError::Request(error)) => return Err(CoreError::from_kube(error)),
                Err(PageError::TooLarge) => {
                    return Err(CoreError::Api(format!(
                        "the answer is larger than {} MiB",
                        MAX_PAGE_BYTES / (1024 * 1024)
                    )));
                }
            };
            let mut entries: Vec<Entry> =
                list.items.into_iter().flatten().map(Entry::from).collect();
            let granted = self.take(entries.len());
            *truncated |= granted < entries.len();
            entries.truncate(granted);
            if !entries.is_empty() {
                (self.on_update)(SearchUpdate::Found(self.page, entries));
            }
            match list.metadata.next {
                Some(token) if !token.is_empty() && !*truncated => {
                    params = params.continue_token(&token);
                }
                _ => return Ok(()),
            }
        }
    }

    fn room(&self) -> MutexGuard<'_, usize> {
        self.room.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes back what was reported and frees its room.
    fn restart(&mut self) {
        let reported = MAX_PER_KIND - self.left;
        if reported > 0 {
            (self.on_update)(SearchUpdate::Restarted(self.page));
            *self.room() += reported;
            self.left = MAX_PER_KIND;
        }
    }

    /// Reserves room for up to `wanted` objects and returns how many fit.
    fn take(&mut self, wanted: usize) -> usize {
        let granted = {
            let mut room = self.room();
            let granted = wanted.min(self.left).min(*room);
            *room -= granted;
            granted
        };
        self.left -= granted;
        granted
    }

    async fn read_page(
        &self,
        request: &Request,
        params: &ListParams,
    ) -> Result<NameList, PageError> {
        // The `Accept` header only allows metadata, so a server never answers with contents.
        let request = request
            .list_metadata(params)
            .map_err(kube::Error::BuildRequest)?;
        let stream = self.client.request_stream(request).await?;
        let body = read_body(stream, MAX_PAGE_BYTES).await?;
        Ok(serde_json::from_slice(&body).map_err(kube::Error::SerdeError)?)
    }
}

/// Why a page of a list could not be read.
#[derive(Debug)]
enum PageError {
    Request(kube::Error),
    TooLarge,
}

impl From<kube::Error> for PageError {
    fn from(error: kube::Error) -> Self {
        Self::Request(error)
    }
}

/// Reads all of `stream`, unless it is longer than `max` bytes.
async fn read_body(stream: impl AsyncRead, max: u64) -> Result<Vec<u8>, PageError> {
    let mut body = Vec::new();
    // One more byte tells an answer that just fits from one that is cut.
    let mut limited = std::pin::pin!(stream.take(max + 1));
    limited
        .read_to_end(&mut body)
        .await
        .map_err(kube::Error::ReadEvents)?;
    if body.len() as u64 > max {
        return Err(PageError::TooLarge);
    }
    Ok(body)
}

/// The parts of a metadata list that are kept.
#[derive(Deserialize)]
struct NameList {
    #[serde(default)]
    metadata: NameListMeta,
    /// `null` when a metadata list is empty.
    #[serde(default)]
    items: Option<Vec<NameItem>>,
}

#[derive(Default, Deserialize)]
struct NameListMeta {
    #[serde(default, rename = "continue")]
    next: Option<String>,
}

#[derive(Deserialize)]
struct NameItem {
    metadata: NameMeta,
}

#[derive(Deserialize)]
struct NameMeta {
    name: Box<str>,
    #[serde(default)]
    namespace: Option<Box<str>>,
}

impl From<NameItem> for Entry {
    fn from(item: NameItem) -> Self {
        Self {
            name: item.metadata.name,
            namespace: item.metadata.namespace,
        }
    }
}

// ----------------------------------------------------------------------- index

/// What is known about one kind.
struct Indexed {
    started: Instant,
    entries: Vec<Entry>,
    /// `None` while the kind is being read.
    report: Option<KindReport>,
}

/// An object that matches a query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// Page key of the kind.
    pub page: &'static str,
    pub name: String,
    pub namespace: Option<String>,
}

/// The best hits of a query, and how many there are in total.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hits {
    pub hits: Vec<Hit>,
    pub total: usize,
}

/// The names read for the open context.
#[derive(Default)]
pub struct SearchIndex {
    kinds: HashMap<&'static str, Indexed>,
}

impl SearchIndex {
    pub fn clear(&mut self) {
        self.kinds.clear();
    }

    /// Forgets kinds whose names are too old at `now`, except those being read.
    pub fn expire(&mut self, now: Instant) {
        self.kinds.retain(|_, kind| {
            kind.report.is_none() || now.saturating_duration_since(kind.started) < CACHE_TIME
        });
    }

    /// Forgets kinds that were not read to the end, after their requests were cancelled.
    pub fn drop_unfinished(&mut self) {
        self.kinds.retain(|_, kind| kind.report.is_some());
    }

    /// Forgets kinds that were only searched in some namespaces, when these change. What was
    /// listed in all namespaces stays valid.
    pub fn drop_limited(&mut self) {
        self.kinds.retain(|_, kind| {
            kind.report
                .as_ref()
                .is_none_or(|report| report.only_in.is_none())
        });
    }

    /// The kinds of `wanted` that have to be read. They count as being read from now on.
    pub fn start(&mut self, wanted: &[ResourceKind], now: Instant) -> Vec<ResourceKind> {
        let missing: Vec<ResourceKind> = wanted
            .iter()
            .filter(|kind| !self.kinds.contains_key(kind_page(kind)))
            .cloned()
            .collect();
        for kind in &missing {
            self.kinds.insert(
                kind_page(kind),
                Indexed {
                    started: now,
                    entries: Vec::new(),
                    report: None,
                },
            );
        }
        missing
    }

    /// How many more objects fit.
    pub fn room(&self) -> usize {
        let used: usize = self.kinds.values().map(|kind| kind.entries.len()).sum();
        MAX_OBJECTS.saturating_sub(used)
    }

    /// Adds an update of the current search.
    pub fn apply(&mut self, update: SearchUpdate) {
        match update {
            SearchUpdate::Found(page, entries) => {
                if let Some(kind) = self.kinds.get_mut(page) {
                    kind.entries.extend(entries);
                }
            }
            SearchUpdate::Restarted(page) => {
                if let Some(kind) = self.kinds.get_mut(page) {
                    kind.entries.clear();
                }
            }
            SearchUpdate::Done(page, report) => {
                if let Some(kind) = self.kinds.get_mut(page) {
                    kind.entries.shrink_to_fit();
                    kind.report = Some(report);
                }
            }
            SearchUpdate::Failed(error) => {
                for kind in self.kinds.values_mut() {
                    kind.report.get_or_insert_with(|| KindReport {
                        error: Some(error.clone()),
                        ..KindReport::default()
                    });
                }
            }
        }
    }

    /// Whether any kind is still being read.
    pub fn is_loading(&self) -> bool {
        self.kinds.values().any(|kind| kind.report.is_none())
    }

    /// How a kind ended; `None` while it is being read or was not asked for.
    pub fn report(&self, page: &str) -> Option<&KindReport> {
        self.kinds.get(page)?.report.as_ref()
    }

    /// The best matches among `kinds`, whose order breaks ties.
    pub fn hits(&self, query: &Query, kinds: &[ResourceKind]) -> Hits {
        let mut found = Vec::new();
        for (order, kind) in kinds.iter().enumerate() {
            let page = kind_page(kind);
            let Some(indexed) = self.kinds.get(page) else {
                continue;
            };
            for entry in &indexed.entries {
                if let Some(rank) = query.rank(&entry.name, entry.namespace.as_deref()) {
                    found.push((rank, &*entry.name, entry.namespace.as_deref(), order, page));
                }
            }
        }
        let total = found.len();
        if total > MAX_HITS {
            found.select_nth_unstable(MAX_HITS);
            found.truncate(MAX_HITS);
        }
        found.sort_unstable();
        Hits {
            hits: found
                .into_iter()
                .map(|(_, name, namespace, _, page)| Hit {
                    page,
                    name: name.to_owned(),
                    namespace: namespace.map(str::to_owned),
                })
                .collect(),
            total,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::custom::CustomKind;
    use crate::watch::tests::api_server;
    use serde_json::{Value, json};
    use std::sync::Arc;

    fn custom(group: &str, plural: &str, kind: &str) -> ResourceKind {
        let definition = json!({
            "spec": {
                "group": group, "scope": "Namespaced",
                "names": { "kind": kind, "plural": plural },
                "versions": [{ "name": "v1", "served": true, "storage": true }]
            }
        });
        ResourceKind::Custom(Arc::new(
            CustomKind::from_definition(&definition).expect("a served kind"),
        ))
    }

    fn entry(namespace: &str, name: &str) -> Entry {
        Entry {
            name: name.into(),
            namespace: (!namespace.is_empty()).then(|| namespace.into()),
        }
    }

    fn pages(kinds: &[ResourceKind]) -> Vec<&'static str> {
        kinds.iter().map(kind_page).collect()
    }

    /// An index that finished reading `kinds`.
    fn index(kinds: &[(&'static str, Vec<Entry>)]) -> (SearchIndex, Vec<ResourceKind>) {
        let mut index = SearchIndex::default();
        let wanted: Vec<ResourceKind> = kinds.iter().map(|(page, _)| (*page).into()).collect();
        index.start(&wanted, Instant::now());
        for (page, entries) in kinds {
            index.apply(SearchUpdate::Found(page, entries.clone()));
            index.apply(SearchUpdate::Done(page, KindReport::default()));
        }
        (index, wanted)
    }

    fn names(hits: &Hits) -> Vec<String> {
        hits.hits
            .iter()
            .map(|hit| format!("{}/{}", hit.namespace.as_deref().unwrap_or("-"), hit.name))
            .collect()
    }

    #[test]
    fn queries_have_words_and_filters() {
        let query = Query::parse("  API kind:Deploy,svc ns:shop namespace:dev kind:po ");
        assert_eq!(query.words, ["api"]);
        assert_eq!(query.kinds, ["deploy", "svc", "po"]);
        assert_eq!(query.namespaces, ["shop", "dev"]);
        // Names of RBAC objects contain colons.
        assert_eq!(Query::parse("system:node").words, ["system:node"]);
        // A filter being typed does not count yet.
        for text in ["", "   ", "kind:", "ns:,"] {
            assert!(Query::parse(text).is_empty(), "{text:?}");
        }
    }

    #[test]
    fn kind_filters_prefer_exact_names() {
        let mut kinds = built_in_kinds();
        kinds.push(custom("cert-manager.io", "certificates", "Certificate"));
        kinds.push(custom("serving.knative.dev", "services", "Service"));
        let select = |text: &str| pages(&Query::parse(text).select_kinds(&kinds));

        // Not pod disruption budgets, nor service accounts.
        assert_eq!(select("kind:pod"), ["nav-pods"]);
        assert_eq!(
            select("kind:svc,Services"),
            ["nav-services", "crd/serving.knative.dev/services"]
        );
        assert_eq!(
            select("kind:services.serving.knative.dev"),
            ["crd/serving.knative.dev/services"]
        );
        assert_eq!(select("kind:cert"), ["crd/cert-manager.io/certificates"]);
        assert_eq!(
            select("kind:persistentvol"),
            ["nav-persistentvolumes", "nav-persistentvolumeclaims"]
        );
        assert!(select("kind:unknown").is_empty());
    }

    #[test]
    fn events_and_cluster_kinds_are_left_out_when_they_cannot_help() {
        let kinds = built_in_kinds();
        let select = |text: &str| pages(&Query::parse(text).select_kinds(&kinds));
        assert!(!select("api").contains(&EVENTS));
        assert_eq!(select("kind:event"), [EVENTS]);
        assert!(select("api").contains(&"nav-nodes"));
        assert!(!select("api ns:shop").contains(&"nav-nodes"));
    }

    #[test]
    fn exact_names_come_before_prefixes_and_parts() {
        let (index, kinds) = index(&[
            (
                "nav-pods",
                vec![
                    entry("api", "worker"),
                    entry("shop", "my-api"),
                    entry("shop", "api-2"),
                    entry("shop", "API"),
                    entry("shop", "other"),
                ],
            ),
            ("nav-services", vec![entry("shop", "api")]),
            ("nav-nodes", vec![entry("", "api-node")]),
        ]);
        let hits = index.hits(&Query::parse("api"), &kinds);
        assert_eq!(
            names(&hits),
            [
                "shop/API",
                "shop/api",
                "shop/api-2",
                "-/api-node",
                "shop/my-api",
                "api/worker"
            ]
        );
        assert_eq!(hits.total, 6);
        // Every word has to match, in the name or in the namespace.
        let hits = index.hits(&Query::parse("shop my"), &kinds);
        assert_eq!(names(&hits), ["shop/my-api"]);
    }

    #[test]
    fn namespace_filters_match_the_start() {
        let (index, kinds) = index(&[(
            "nav-pods",
            vec![
                entry("shop-dev", "api"),
                entry("shop", "api-1"),
                entry("my-shop", "api"),
            ],
        )]);
        let hits = index.hits(&Query::parse("api ns:shop"), &kinds);
        assert_eq!(names(&hits), ["shop/api-1", "shop-dev/api"]);
    }

    #[test]
    fn hits_are_limited_to_the_best_ones() {
        let mut entries: Vec<Entry> = (0..MAX_HITS * 3)
            .map(|index| entry("shop", &format!("my-api-{index}")))
            .collect();
        entries.push(entry("shop", "api"));
        let (index, kinds) = index(&[("nav-pods", entries)]);
        let hits = index.hits(&Query::parse("api"), &kinds);
        assert_eq!(hits.hits.len(), MAX_HITS);
        assert_eq!(hits.total, MAX_HITS * 3 + 1);
        assert_eq!(hits.hits[0].name, "api");
    }

    #[test]
    fn names_are_reused_until_they_expire() {
        let now = Instant::now();
        let mut index = SearchIndex::default();
        let pods: [ResourceKind; 1] = ["nav-pods".into()];
        let both: [ResourceKind; 2] = ["nav-pods".into(), "nav-nodes".into()];
        assert_eq!(index.start(&pods, now).len(), 1);
        assert!(index.is_loading());
        assert!(index.start(&pods, now).is_empty(), "already being read");
        index.apply(SearchUpdate::Found("nav-pods", vec![entry("shop", "api")]));
        index.apply(SearchUpdate::Done("nav-pods", KindReport::default()));
        assert_eq!(index.room(), MAX_OBJECTS - 1);
        assert_eq!(pages(&index.start(&both, now)), ["nav-nodes"]);

        // A cancelled kind is read again, and what was not asked for is ignored.
        index.drop_unfinished();
        index.apply(SearchUpdate::Found("nav-nodes", vec![entry("", "late")]));
        assert_eq!(index.room(), MAX_OBJECTS - 1);
        index.expire(now + CACHE_TIME / 2);
        assert!(index.start(&pods, now).is_empty());
        index.expire(now + CACHE_TIME);
        assert_eq!(index.start(&pods, now).len(), 1);
    }

    #[test]
    fn a_failed_connection_ends_every_kind() {
        let mut index = SearchIndex::default();
        index.start(&["nav-pods".into()], Instant::now());
        index.apply(SearchUpdate::Failed(CoreError::Unreachable("down".into())));
        assert!(!index.is_loading());
        assert!(matches!(
            index.report("nav-pods").map(KindReport::issues).as_deref(),
            Some([Issue::Failed(_)])
        ));
    }

    fn page(items: &[(&str, &str)], next: &str) -> (u16, String) {
        let items: Vec<Value> = items
            .iter()
            .map(|(namespace, name)| {
                json!({ "metadata": {
                    "name": name, "namespace": namespace,
                    "annotations": { "note": "left out" }
                }})
            })
            .collect();
        let list = json!({ "metadata": { "continue": next }, "items": items });
        (200, list.to_string())
    }

    fn status(code: u16) -> (u16, String) {
        let status = json!({
            "apiVersion": "v1", "kind": "Status", "status": "Failure",
            "message": "refused", "reason": "Other", "code": code
        });
        (code, status.to_string())
    }

    /// Searches a server and returns what was found, the reports and the requested paths.
    async fn run(
        kinds: &[&'static str],
        namespaces: &[&str],
        room: usize,
        answer: impl Fn(&str) -> (u16, String) + Send + 'static,
    ) -> (Vec<String>, HashMap<&'static str, KindReport>, Vec<String>) {
        let (_dir, kubeconfig, mut requested) = api_server(answer).await;
        let updates = Mutex::new(Vec::new());
        let (send, receive) = tokio::sync::mpsc::unbounded_channel();
        for kind in kinds {
            send.send((*kind).into()).expect("open");
        }
        drop(send);
        search_kinds(
            Some(kubeconfig),
            "test".to_owned(),
            receive,
            namespaces.iter().map(|name| (*name).to_owned()).collect(),
            room,
            |update| updates.lock().expect("lock").push(update),
        )
        .await;
        let (mut found, mut reports) = (Vec::new(), HashMap::new());
        for update in updates.into_inner().expect("lock") {
            match update {
                SearchUpdate::Restarted(_) => found.clear(),
                SearchUpdate::Found(_, entries) => {
                    found.extend(entries.into_iter().map(|entry| entry.name.into_string()));
                }
                SearchUpdate::Done(page, report) => {
                    reports.insert(page, report);
                }
                SearchUpdate::Failed(error) => panic!("{error}"),
            }
        }
        let mut paths = Vec::new();
        while let Ok(path) = requested.try_recv() {
            paths.push(path);
        }
        (found, reports, paths)
    }

    #[tokio::test]
    async fn lists_are_read_page_by_page() {
        let (found, reports, paths) = run(&["nav-pods"], &[], 100, |path| {
            if path.contains("continue=more") {
                page(&[("shop", "b")], "")
            } else {
                page(&[("shop", "a")], "more")
            }
        })
        .await;
        assert_eq!(found, ["a", "b"]);
        assert_eq!(reports["nav-pods"].issues(), []);
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().all(|path| path.contains("limit=250")));
    }

    #[tokio::test]
    async fn an_empty_list_may_be_null() {
        let (found, reports, _) = run(&["nav-pods"], &[], 1, |_| {
            (200, r#"{"metadata":{},"items":null}"#.to_owned())
        })
        .await;
        assert!(found.is_empty());
        assert_eq!(reports["nav-pods"], KindReport::default());
    }

    #[tokio::test]
    async fn an_answer_that_is_too_large_is_not_cut() {
        let read = |max| read_body(&b"12345"[..], max);
        assert_eq!(read(5).await.expect("fits"), b"12345");
        assert!(matches!(read(4).await, Err(PageError::TooLarge)));

        let (_, reports, _) = run(&["nav-pods"], &[], 1, |_| {
            (200, " ".repeat(MAX_PAGE_BYTES as usize + 1))
        })
        .await;
        assert_eq!(
            reports["nav-pods"].issues(),
            [Issue::Failed(
                "Kubernetes API: the answer is larger than 32 MiB".to_owned()
            )]
        );
    }

    #[tokio::test]
    async fn a_refused_kind_is_read_in_a_limited_number_of_namespaces() {
        let names: Vec<String> = (0..=MAX_NAMESPACES).map(|i| format!("ns-{i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let (_, reports, paths) = run(&["nav-pods"], &names, 100, |_| status(403)).await;
        assert_eq!(paths.len(), 1 + MAX_NAMESPACES);
        let report = &reports["nav-pods"];
        assert!(report.namespaces_left);
        assert_eq!(report.issues(), [Issue::Denied]);
    }

    #[test]
    fn other_namespaces_only_matter_to_limited_kinds() {
        let (mut index, kinds) = index(&[
            ("nav-pods", vec![entry("shop", "api")]),
            ("nav-secrets", Vec::new()),
        ]);
        index.apply(SearchUpdate::Done(
            "nav-secrets",
            KindReport {
                only_in: Some(Vec::new()),
                ..KindReport::default()
            },
        ));
        index.drop_limited();
        assert_eq!(pages(&index.start(&kinds, Instant::now())), ["nav-secrets"]);
    }

    #[tokio::test]
    async fn a_limit_is_reported_and_ends_the_list() {
        let (found, reports, paths) = run(&["nav-pods"], &[], 1, |_| {
            page(&[("shop", "a"), ("shop", "b")], "more")
        })
        .await;
        assert_eq!(found, ["a"]);
        assert_eq!(reports["nav-pods"].issues(), [Issue::Truncated]);
        assert_eq!(paths.len(), 1);
    }

    #[tokio::test]
    async fn refused_kinds_are_read_in_the_known_namespaces() {
        let (found, reports, _) = run(
            &["nav-pods", "nav-secrets", "nav-nodes"],
            &["shop", "dev"],
            100,
            |path| {
                if path.starts_with("/api/v1/namespaces/shop/pods") {
                    page(&[("shop", "a")], "")
                } else {
                    status(403)
                }
            },
        )
        .await;
        assert_eq!(found, ["a"]);
        assert_eq!(
            reports["nav-pods"].issues(),
            [Issue::Limited(vec!["shop".to_owned()])]
        );
        assert_eq!(reports["nav-secrets"].issues(), [Issue::Denied]);
        assert_eq!(reports["nav-nodes"].issues(), [Issue::Denied]);
    }

    #[tokio::test]
    async fn a_refusal_after_the_first_page_repeats_no_object() {
        // There is only room for both objects if the first page gives its own back.
        let (found, reports, _) = run(&["nav-pods"], &["shop"], 2, |path| {
            if path.starts_with("/api/v1/namespaces/shop/pods") {
                page(&[("shop", "a"), ("shop", "b")], "")
            } else if path.contains("continue=more") {
                status(403)
            } else {
                page(&[("shop", "a")], "more")
            }
        })
        .await;
        assert_eq!(found, ["a", "b"]);
        assert_eq!(
            reports["nav-pods"].issues(),
            [Issue::Limited(vec!["shop".to_owned()])]
        );

        let mut index = SearchIndex::default();
        index.start(&["nav-pods".into()], Instant::now());
        index.apply(SearchUpdate::Found("nav-pods", vec![entry("shop", "a")]));
        index.apply(SearchUpdate::Restarted("nav-pods"));
        assert_eq!(index.room(), MAX_OBJECTS);
        assert!(index.is_loading());
    }

    #[tokio::test]
    async fn a_failing_namespace_does_not_hide_the_others() {
        let (found, reports, _) = run(&["nav-pods"], &["shop", "dev", "ops"], 100, |path| {
            if path.starts_with("/api/v1/namespaces/shop/") {
                page(&[("shop", "a")], "")
            } else if path.starts_with("/api/v1/namespaces/dev/") {
                status(500)
            } else {
                status(403)
            }
        })
        .await;
        assert_eq!(found, ["a"]);
        let issues = reports["nav-pods"].issues();
        assert!(
            matches!(&issues[..], [Issue::Failed(_), Issue::Limited(names)]
            if names == &["shop"])
        );
    }

    #[tokio::test]
    async fn one_failing_kind_does_not_stop_the_others() {
        let (found, reports, _) = run(
            &["nav-pods", "nav-services", "nav-leases"],
            &["shop"],
            100,
            |path| match path {
                path if path.contains("/pods") => status(500),
                path if path.contains("/leases") => status(404),
                _ => page(&[("shop", "api")], ""),
            },
        )
        .await;
        assert_eq!(found, ["api"]);
        assert!(matches!(
            reports["nav-pods"].issues()[..],
            [Issue::Failed(_)]
        ));
        assert_eq!(reports["nav-leases"].issues(), [], "not served");
    }
}
