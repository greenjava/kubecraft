//! Reading and changing one Helm release.
//!
//! Every command names the kubeconfig, context and namespace it works on, runs without a shell
//! and only takes arguments that Helm cannot read as flags. Values and manifests can hold
//! secrets: they are returned to the caller, never logged, and [`mask_secrets`] hides the data
//! of Secrets before a manifest is shown.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::Value;
use serde_yaml::Value as Yaml;

use super::{HELM_TIMEOUT, HelmFailure, HelmLimits, MAX_HELM_OUTPUT_BYTES, run_helm};
use crate::error::CoreError;

/// A preview may have to download the chart first.
const PREVIEW_TIMEOUT: Duration = Duration::from_secs(120);
/// The answer to a preview also holds the chart itself.
const MAX_PREVIEW_BYTES: usize = 16 * 1024 * 1024;
/// How long a change may take in all, hooks included.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Helm's own limit for each Kubernetes operation, below ours so that Helm gives up first.
const HELM_OPERATION_TIMEOUT: &str = "--timeout=5m0s";
/// Time for Helm to record that a change was interrupted.
const WRITE_GRACE: Duration = Duration::from_secs(10);
const MAX_HISTORY: &str = "--max=256";
/// Most bytes of values an upgrade accepts; Kubernetes stores a whole release in about 1 MiB.
const MAX_VALUES_BYTES: usize = 1024 * 1024;
const LAST_APPLIED: &str = "kubectl.kubernetes.io/last-applied-configuration";
const MASK: &str = "••••••";

/// One release and where it lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseTarget {
    /// `None` uses `$KUBECONFIG` or `~/.kube/config`, like the rest of Kubecraft.
    pub kubeconfig: Option<PathBuf>,
    pub context: String,
    pub namespace: String,
    pub name: String,
}

/// The Helm binary to run and the flag that stops it.
#[derive(Clone, Copy)]
pub struct HelmCommand<'a> {
    pub binary: &'a str,
    pub cancel: &'a AtomicBool,
}

/// An input refused before Helm runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    Context,
    Namespace,
    Release,
    Revision,
    /// No chart source was given.
    ChartMissing,
    Chart,
    /// The chart URL holds a user name or password, which other processes could read.
    ChartCredentials,
    /// The chart URL holds a query or a fragment. It can carry a token, which other processes
    /// could read and which Helm repeats in its errors.
    ChartQuery,
    /// A `repo/chart` reference that Helm would read as a folder of the working directory.
    ChartAmbiguous,
    /// Repository and registry charts need one exact version.
    Version,
    /// The values are not a YAML mapping; the line is known for syntax errors.
    Values {
        line: Option<usize>,
    },
    ValuesTooLarge,
}

impl fmt::Display for InputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Context => f.write_str("the context name is empty or invalid"),
            Self::Namespace => f.write_str("the namespace is not a valid Kubernetes name"),
            Self::Release => f.write_str("the release name is not valid"),
            Self::Revision => f.write_str("the revision is not valid"),
            Self::ChartMissing => f.write_str("the chart source is missing"),
            Self::Chart => f.write_str(
                "the chart source must be repo/chart, an oci:// or https:// URL, or an absolute path",
            ),
            Self::ChartCredentials => f.write_str("the chart URL must not hold credentials"),
            Self::ChartQuery => f.write_str("the chart URL must not hold a query or a fragment"),
            Self::ChartAmbiguous => {
                f.write_str("the chart reference is also a local folder; use its absolute path")
            }
            Self::Version => f.write_str("an exact chart version such as 1.2.3 is needed"),
            Self::Values { line: Some(line) } => {
                write!(f, "the values are not valid YAML (line {line})")
            }
            Self::Values { line: None } => f.write_str("the values must be a YAML mapping"),
            Self::ValuesTooLarge => write!(f, "the values exceed {MAX_VALUES_BYTES} bytes"),
        }
    }
}

impl std::error::Error for InputError {}

impl From<InputError> for CoreError {
    fn from(error: InputError) -> Self {
        Self::Invalid(error.to_string())
    }
}

/// Why a preview or a change did not succeed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseError {
    /// Nothing was run.
    Input(InputError),
    /// Someone else changed the release since it was read; nothing was changed.
    Changed { expected: u64, found: u64 },
    /// Helm rendered another chart version than the one asked for; nothing was changed.
    OtherVersion { expected: String, found: String },
    /// Helm reported an error. A failed change can still leave a failed revision.
    Failed(String),
    /// Helm was stopped while it was changing the release, whose state is now unknown.
    Uncertain(String),
}

impl From<InputError> for ReleaseError {
    fn from(error: InputError) -> Self {
        Self::Input(error)
    }
}

impl From<CoreError> for ReleaseError {
    fn from(error: CoreError) -> Self {
        Self::Failed(error.to_string())
    }
}

/// One line of the revision history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
    pub revision: u64,
    pub updated: String,
    pub status: String,
    pub chart: String,
    pub app_version: String,
    pub description: String,
}

/// What an upgrade starts from.
#[derive(Clone, PartialEq, Eq)]
pub struct UpgradeBase {
    /// The latest revision, which must still be the latest when the upgrade runs.
    pub revision: u64,
    /// The values the user supplied for it.
    pub values: String,
}

/// An upgrade as it is previewed and then applied.
#[derive(Clone, PartialEq, Eq)]
pub struct UpgradeRequest {
    pub base_revision: u64,
    pub chart: String,
    pub version: String,
    pub values: String,
}

impl fmt::Debug for UpgradeBase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpgradeBase")
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for UpgradeRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpgradeRequest")
            .field("base_revision", &self.base_revision)
            .field("chart", &self.chart)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

/// What an upgrade does to one resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Added,
    Changed,
    Removed,
}

/// A resource an upgrade would touch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceChange {
    pub change: Change,
    /// `Kind name` or `Kind namespace/name`.
    pub resource: String,
}

/// What an upgrade would install.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct UpgradePreview {
    /// Resources and hooks, with unmasked Secrets.
    pub manifest: String,
    /// The differences with the revision the upgrade starts from.
    pub changes: Vec<ResourceChange>,
    pub chart_name: String,
    pub chart_version: String,
}

impl fmt::Debug for UpgradePreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpgradePreview")
            .field("chart_name", &self.chart_name)
            .field("chart_version", &self.chart_version)
            .finish_non_exhaustive()
    }
}

/// A chart version found in the configured repositories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChartCandidate {
    /// `repo/chart`.
    pub source: String,
    pub version: String,
}

impl ReleaseTarget {
    /// The values supplied by the user, or with `all` those computed with the chart's defaults.
    /// Empty when there are none.
    pub fn values(&self, helm: HelmCommand<'_>, all: bool) -> Result<String, CoreError> {
        let flags: &[&str] = if all { &["--all"] } else { &[] };
        self.get(helm, "values", flags).map(clean_values)
    }

    /// The manifest as Helm stores it, with unmasked Secrets.
    pub fn manifest(&self, helm: HelmCommand<'_>) -> Result<String, CoreError> {
        self.get(helm, "manifest", &[])
    }

    pub fn notes(&self, helm: HelmCommand<'_>) -> Result<String, CoreError> {
        let notes = self.get(helm, "notes", &[])?;
        let notes = notes.trim();
        Ok(notes
            .strip_prefix("NOTES:")
            .unwrap_or(notes)
            .trim()
            .to_owned())
    }

    /// The revisions Helm kept, newest first.
    pub fn history(&self, helm: HelmCommand<'_>) -> Result<Vec<Revision>, CoreError> {
        let args = self.arguments(&["history", &self.name, "--output=json", MAX_HISTORY])?;
        parse_history(&self.read(helm, &args)?)
    }

    /// The latest revision with its values, to edit for an upgrade.
    pub fn upgrade_base(&self, helm: HelmCommand<'_>) -> Result<UpgradeBase, CoreError> {
        let revision = self.latest_revision(helm)?;
        let pinned = format!("--revision={revision}");
        let values = self.get(helm, "values", &[&pinned]).map(clean_values)?;
        Ok(UpgradeBase { revision, values })
    }

    /// Renders an upgrade on the server without changing anything.
    pub fn preview_upgrade(
        &self,
        helm: HelmCommand<'_>,
        request: &UpgradeRequest,
    ) -> Result<UpgradePreview, ReleaseError> {
        let (args, _values) = self.upgrade_arguments(request, true)?;
        self.check_latest(helm, request.base_revision)?;
        let limits = HelmLimits {
            timeout: PREVIEW_TIMEOUT,
            output: MAX_PREVIEW_BYTES,
            grace: Duration::ZERO,
        };
        let output = self
            .run(helm, &args, &limits)
            .map_err(|failure| ReleaseError::Failed(failure.message))?;
        let mut preview = parse_preview(&output)?;
        // Helm ignores the version for an archive or a folder.
        let expected = request.version.trim();
        if !expected.is_empty()
            && !preview.chart_version.is_empty()
            && expected.trim_start_matches('v') != preview.chart_version.trim_start_matches('v')
        {
            return Err(ReleaseError::OtherVersion {
                expected: expected.to_owned(),
                found: preview.chart_version,
            });
        }
        let pinned = format!("--revision={}", request.base_revision);
        let mut current = self.get(helm, "manifest", &[&pinned])?;
        current.push('\n');
        current.push_str(&self.get(helm, "hooks", &[&pinned])?);
        preview.changes = resource_changes(&current, &preview.manifest);
        Ok(preview)
    }

    /// Upgrades the release. The values replace all those supplied before.
    pub fn upgrade(
        &self,
        helm: HelmCommand<'_>,
        request: &UpgradeRequest,
    ) -> Result<String, ReleaseError> {
        // The file with the values is removed when this is dropped.
        let (args, _values) = self.upgrade_arguments(request, false)?;
        self.check_latest(helm, request.base_revision)?;
        self.write(helm, &args).map(|_| String::new())
    }

    /// Goes back to `revision`, which Helm records as a new revision. `latest` is the newest
    /// revision the user saw.
    pub fn rollback(
        &self,
        helm: HelmCommand<'_>,
        revision: u64,
        latest: u64,
    ) -> Result<String, ReleaseError> {
        // Helm reads 0 as "the previous one".
        if revision == 0 {
            return Err(InputError::Revision.into());
        }
        let args = self.arguments(&[
            "rollback",
            &self.name,
            &revision.to_string(),
            HELM_OPERATION_TIMEOUT,
        ])?;
        self.check_latest(helm, latest)?;
        self.write(helm, &args).map(|_| String::new())
    }

    /// Removes the release and its history. Returns Helm's answer, which lists the resources
    /// it kept.
    pub fn uninstall(&self, helm: HelmCommand<'_>) -> Result<String, ReleaseError> {
        let args = self.arguments(&["uninstall", &self.name, HELM_OPERATION_TIMEOUT])?;
        self.write(helm, &args)
    }

    /// `words` followed by the flags that say where the release is.
    fn arguments(&self, words: &[&str]) -> Result<Vec<OsString>, InputError> {
        if self.context.trim().is_empty() || self.context.chars().any(char::is_control) {
            return Err(InputError::Context);
        }
        if !is_dns_label(&self.namespace) {
            return Err(InputError::Namespace);
        }
        if self.name.len() > 53 || !self.name.split('.').all(is_dns_label) {
            return Err(InputError::Release);
        }
        let mut args: Vec<OsString> = words.iter().map(OsString::from).collect();
        // Attached with `=`, a value that starts with a dash stays a value.
        args.push(format!("--kube-context={}", self.context).into());
        args.push(format!("--namespace={}", self.namespace).into());
        if let Some(path) = &self.kubeconfig {
            args.push(flag_with_path("--kubeconfig=", path));
        }
        Ok(args)
    }

    fn upgrade_arguments(
        &self,
        request: &UpgradeRequest,
        preview: bool,
    ) -> Result<(Vec<OsString>, tempfile::NamedTempFile), ReleaseError> {
        let chart = request.chart.trim();
        let version = request.version.trim();
        check_chart(chart, version)?;
        check_values(&request.values)?;
        let mut args = self.arguments(&["upgrade", &self.name, chart])?;
        if !version.is_empty() {
            args.push(format!("--version={version}").into());
        }
        args.push("--reset-values".into());
        let values = write_values(&request.values)?;
        args.push(flag_with_path("--values=", values.path()));
        if preview {
            args.push("--dry-run=server".into());
            args.push("--output=json".into());
        } else {
            args.push(HELM_OPERATION_TIMEOUT.into());
        }
        Ok((args, values))
    }

    fn latest_revision(&self, helm: HelmCommand<'_>) -> Result<u64, CoreError> {
        let args = self.arguments(&["history", &self.name, "--output=json", "--max=1"])?;
        parse_history(&self.read(helm, &args)?)?
            .first()
            .map(|entry| entry.revision)
            .ok_or_else(|| CoreError::Helm("the release has no revision".to_owned()))
    }

    fn check_latest(&self, helm: HelmCommand<'_>, expected: u64) -> Result<(), ReleaseError> {
        let found = self.latest_revision(helm)?;
        if found == expected {
            Ok(())
        } else {
            Err(ReleaseError::Changed { expected, found })
        }
    }

    fn get(&self, helm: HelmCommand<'_>, what: &str, flags: &[&str]) -> Result<String, CoreError> {
        let mut words = vec!["get", what, self.name.as_str()];
        if what == "values" {
            words.push("--output=yaml");
        }
        words.extend_from_slice(flags);
        let args = self.arguments(&words)?;
        self.read(helm, &args)
    }

    fn read(&self, helm: HelmCommand<'_>, args: &[OsString]) -> Result<String, CoreError> {
        let limits = HelmLimits {
            timeout: HELM_TIMEOUT,
            output: MAX_HELM_OUTPUT_BYTES,
            grace: Duration::ZERO,
        };
        let output = self.run(helm, args, &limits)?;
        Ok(String::from_utf8_lossy(&output).into_owned())
    }

    fn write(&self, helm: HelmCommand<'_>, args: &[OsString]) -> Result<String, ReleaseError> {
        let limits = HelmLimits {
            timeout: WRITE_TIMEOUT,
            output: MAX_HELM_OUTPUT_BYTES,
            grace: WRITE_GRACE,
        };
        self.run(helm, args, &limits)
            .map(|output| String::from_utf8_lossy(&output).trim().to_owned())
            .map_err(write_error)
    }

    fn run(
        &self,
        helm: HelmCommand<'_>,
        args: &[OsString],
        limits: &HelmLimits,
    ) -> Result<Vec<u8>, HelmFailure> {
        run_helm(
            args,
            self.kubeconfig.as_deref(),
            helm.binary,
            limits,
            Some(helm.cancel),
        )
    }
}

fn write_error(failure: HelmFailure) -> ReleaseError {
    if failure.interrupted {
        ReleaseError::Uncertain(failure.message)
    } else {
        ReleaseError::Failed(failure.message)
    }
}

/// The versions of `chart` in the configured repositories. Helm does not record where a
/// release came from, so these are only suggestions for the user to choose from.
pub fn find_charts(
    kubeconfig: Option<&Path>,
    helm: HelmCommand<'_>,
    chart: &str,
) -> Result<Vec<ChartCandidate>, CoreError> {
    if !is_chart_segment(chart) {
        return Err(InputError::Chart.into());
    }
    let limits = HelmLimits {
        timeout: HELM_TIMEOUT,
        output: MAX_HELM_OUTPUT_BYTES,
        grace: Duration::ZERO,
    };
    let output = run_helm(
        &["search", "repo", chart, "--versions", "--output=json"],
        kubeconfig,
        helm.binary,
        &limits,
        Some(helm.cancel),
    )
    .or_else(HelmFailure::no_repositories_as_empty)?;
    if output.trim_ascii().is_empty() {
        return Ok(Vec::new());
    }
    let found: Value = serde_json::from_slice(&output)
        .map_err(|error| CoreError::Helm(format!("invalid helm search output: {error}")))?;
    Ok(found
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let source = item.get("name")?.as_str()?;
            let version = item.get("version")?.as_str()?;
            (source.rsplit('/').next() == Some(chart)).then(|| ChartCandidate {
                source: source.to_owned(),
                version: version.to_owned(),
            })
        })
        .collect())
}

/// Splits the `name-version` Helm shows for a chart.
pub fn split_chart(chart: &str) -> Option<(&str, &str)> {
    chart.match_indices('-').find_map(|(at, _)| {
        let version = &chart[at + 1..];
        (at > 0 && is_exact_version(version)).then(|| (&chart[..at], version))
    })
}

fn is_exact_version(version: &str) -> bool {
    semver::Version::parse(version.strip_prefix('v').unwrap_or(version)).is_ok()
}

fn is_dns_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    bytes.len() <= 63
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
        && bytes.first().is_some_and(|byte| *byte != b'-')
        && bytes.last().is_some_and(|byte| *byte != b'-')
}

fn is_chart_segment(segment: &str) -> bool {
    segment
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.+".contains(&byte))
}

/// Checks where the chart comes from, and that one exact version is named where Helm would
/// otherwise choose.
fn check_chart(chart: &str, version: &str) -> Result<(), InputError> {
    if chart.is_empty() {
        return Err(InputError::ChartMissing);
    }
    if chart.starts_with('-') || chart.chars().any(char::is_control) {
        return Err(InputError::Chart);
    }
    let version_needed = if let Some((scheme, rest)) = chart.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if authority.contains('@') {
            return Err(InputError::ChartCredentials);
        }
        if rest.contains(['?', '#']) {
            return Err(InputError::ChartQuery);
        }
        if authority.is_empty() || !matches!(scheme, "oci" | "https" | "http") {
            return Err(InputError::Chart);
        }
        scheme == "oci"
    } else if Path::new(chart).is_absolute() {
        false
    } else {
        if !chart.contains('/') || !chart.split('/').all(is_chart_segment) {
            return Err(InputError::Chart);
        }
        if Path::new(chart).exists() {
            return Err(InputError::ChartAmbiguous);
        }
        true
    };
    if (version.is_empty() && !version_needed) || is_exact_version(version) {
        Ok(())
    } else {
        Err(InputError::Version)
    }
}

/// The parser's own message could quote a value, so only the line is kept.
fn check_values(values: &str) -> Result<(), InputError> {
    if values.len() > MAX_VALUES_BYTES {
        return Err(InputError::ValuesTooLarge);
    }
    match serde_yaml::from_str::<Yaml>(values) {
        Ok(Yaml::Null | Yaml::Mapping(_)) => Ok(()),
        Ok(_) => Err(InputError::Values { line: None }),
        Err(error) => Err(InputError::Values {
            line: error.location().map(|location| location.line()),
        }),
    }
}

/// Writes the values to a new file only its owner can read, removed when dropped.
fn write_values(values: &str) -> Result<tempfile::NamedTempFile, CoreError> {
    let failed = |error| CoreError::Helm(format!("could not write the values file: {error}"));
    let mut file = tempfile::Builder::new()
        .prefix("kubecraft-values-")
        .suffix(".yaml")
        .tempfile()
        .map_err(failed)?;
    // Helm reads the flag as a comma-separated list.
    if file.path().to_string_lossy().contains([',', '"']) {
        return Err(CoreError::Helm(
            "the temporary folder's path holds a comma or a quote, which Helm cannot read"
                .to_owned(),
        ));
    }
    file.write_all(values.as_bytes())
        .and_then(|()| file.flush())
        .map_err(failed)?;
    Ok(file)
}

fn flag_with_path(flag: &str, path: &Path) -> OsString {
    let mut argument = OsString::from(flag);
    argument.push(path);
    argument
}

fn clean_values(values: String) -> String {
    match values.trim() {
        "null" | "{}" => String::new(),
        _ => values,
    }
}

fn parse_history(text: &str) -> Result<Vec<Revision>, CoreError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| CoreError::Helm(format!("invalid helm history output: {error}")))?;
    let field = |item: &Value, key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let mut revisions: Vec<Revision> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let revision = item.get("revision")?;
            Some(Revision {
                revision: revision
                    .as_u64()
                    .or_else(|| revision.as_str()?.parse().ok())?,
                updated: field(item, "updated"),
                status: field(item, "status"),
                chart: field(item, "chart"),
                app_version: field(item, "app_version"),
                description: field(item, "description"),
            })
        })
        .collect();
    revisions.sort_by_key(|entry| std::cmp::Reverse(entry.revision));
    Ok(revisions)
}

fn parse_preview(output: &[u8]) -> Result<UpgradePreview, CoreError> {
    // The message of the parser could quote the rendered manifest.
    let value: Value = serde_json::from_slice(output)
        .map_err(|_| CoreError::Helm("invalid helm upgrade preview".to_owned()))?;
    let mut manifest = value
        .get("manifest")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreError::Helm("the helm preview has no manifest".to_owned()))?
        .trim_end()
        .to_owned();
    manifest.push('\n');
    for hook in value
        .get("hooks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let text = |key| hook.get(key).and_then(Value::as_str).unwrap_or_default();
        manifest.push_str(&format!(
            "---\n# Source: {}\n{}\n",
            text("path"),
            text("manifest").trim_end()
        ));
    }
    let chart = |key: &str| {
        value
            .pointer(&format!("/chart/metadata/{key}"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    Ok(UpgradePreview {
        manifest,
        changes: Vec::new(),
        chart_name: chart("name"),
        chart_version: chart("version"),
    })
}

/// The resources that differ between two manifests, whatever their order and layout.
fn resource_changes(old: &str, new: &str) -> Vec<ResourceChange> {
    let old = resources(old);
    let new = resources(new);
    let change = |change, resource: &String| ResourceChange {
        change,
        resource: resource.clone(),
    };
    let mut changes: Vec<_> = new
        .iter()
        .filter_map(|(resource, content)| match old.get(resource) {
            None => Some(change(Change::Added, resource)),
            Some(before) if before != content => Some(change(Change::Changed, resource)),
            Some(_) => None,
        })
        .collect();
    changes.extend(
        old.keys()
            .filter(|resource| !new.contains_key(*resource))
            .map(|resource| change(Change::Removed, resource)),
    );
    changes
}

/// The parsed documents of a manifest by resource. Documents sharing a name are kept together.
fn resources(manifest: &str) -> BTreeMap<String, Vec<Yaml>> {
    let mut found: BTreeMap<String, Vec<Yaml>> = BTreeMap::new();
    for document in documents(manifest) {
        let value = match serde_yaml::from_str::<Yaml>(document) {
            Ok(Yaml::Null) => continue,
            Ok(value) => value,
            // Compared as text, under the template it came from.
            Err(_) => Yaml::from(document.trim_end()),
        };
        let text = |value: Option<&Yaml>| value.and_then(Yaml::as_str).map(str::to_owned);
        let metadata = value.get("metadata");
        let name = text(metadata.and_then(|metadata| metadata.get("name")));
        let namespace = text(metadata.and_then(|metadata| metadata.get("namespace")));
        let resource = match (text(value.get("kind")), name, namespace) {
            (Some(kind), Some(name), Some(namespace)) => format!("{kind} {namespace}/{name}"),
            (Some(kind), Some(name), None) => format!("{kind} {name}"),
            _ => document
                .lines()
                .find_map(|line| line.strip_prefix("# Source: "))
                .unwrap_or("?")
                .to_owned(),
        };
        found.entry(resource).or_default().push(value);
    }
    found
}

/// Hides the data of every Secret of a manifest and keeps the other documents as they are. A
/// document with a Secret is written again from what was parsed: its comments are dropped, so
/// that none can give a value away, and its quotes and layout can differ. A
/// document that cannot be parsed is hidden whole, since it could be a Secret.
pub fn mask_secrets(manifest: &str) -> String {
    let mut masked = String::with_capacity(manifest.len());
    for document in documents(manifest) {
        let parsed = serde_yaml::from_str::<Yaml>(document).and_then(|mut value| {
            value.apply_merge()?;
            Ok(value)
        });
        let replacement = match parsed {
            Ok(mut value) => {
                if !mask_value(&mut value) {
                    masked.push_str(document);
                    continue;
                }
                serde_yaml::to_string(&value).ok()
            }
            Err(_) => None,
        };
        masked.push_str("---\n");
        for line in document
            .lines()
            .filter(|line| line.starts_with("# Source: "))
        {
            masked.push_str(line);
            masked.push('\n');
        }
        match replacement {
            Some(text) => masked.push_str(&text),
            None => {
                masked.push_str("# ");
                masked.push_str(MASK);
                masked.push('\n');
            }
        }
    }
    masked
}

/// Splits at the `---` lines, which start the document that follows them.
fn documents(manifest: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    for line in manifest.split_inclusive('\n') {
        let marker = line
            .strip_prefix("---")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace));
        if marker && offset > start {
            found.push(&manifest[start..offset]);
            start = offset;
        }
        offset += line.len();
    }
    if start < manifest.len() {
        found.push(&manifest[start..]);
    }
    found
}

/// Masks Secrets at any depth, such as the items of a List. Returns whether there were any.
fn mask_value(value: &mut Yaml) -> bool {
    match value {
        Yaml::Tagged(tagged) => mask_value(&mut tagged.value),
        Yaml::Sequence(items) => items
            .iter_mut()
            .fold(false, |found, item| mask_value(item) | found),
        Yaml::Mapping(map) => {
            // The items of a SecretList need no kind of their own.
            if map.get("kind").and_then(Yaml::as_str) == Some("SecretList")
                && let Some(items) = map.get_mut("items")
            {
                *items = Yaml::from(MASK);
                return true;
            }
            if map.get("kind").and_then(Yaml::as_str) != Some("Secret") {
                return map
                    .values_mut()
                    .fold(false, |found, item| mask_value(item) | found);
            }
            for key in ["data", "stringData"] {
                match map.get_mut(key) {
                    Some(Yaml::Mapping(entries)) => {
                        for entry in entries.values_mut() {
                            *entry = Yaml::from(MASK);
                        }
                    }
                    Some(other) => *other = Yaml::from(MASK),
                    None => {}
                }
            }
            if let Some(applied) = map
                .get_mut("metadata")
                .and_then(|metadata| metadata.get_mut("annotations"))
                .and_then(|annotations| annotations.get_mut(LAST_APPLIED))
            {
                *applied = Yaml::from(MASK);
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> ReleaseTarget {
        ReleaseTarget {
            kubeconfig: None,
            context: "dev".to_owned(),
            namespace: "shop".to_owned(),
            name: "api".to_owned(),
        }
    }

    fn request() -> UpgradeRequest {
        UpgradeRequest {
            base_revision: 3,
            chart: "stable/api".to_owned(),
            version: "1.2.0".to_owned(),
            values: "password: hunter2\n".to_owned(),
        }
    }

    #[test]
    fn names_that_could_be_flags_are_refused() {
        for name in ["", "-x", "--debug", "a b", "API", "a..b", "a\n", "é"] {
            let release = ReleaseTarget {
                name: name.to_owned(),
                ..target()
            };
            assert_eq!(
                release.arguments(&[]),
                Err(InputError::Release),
                "release {name:?}"
            );
            let release = ReleaseTarget {
                namespace: name.to_owned(),
                ..target()
            };
            assert_eq!(
                release.arguments(&[]),
                Err(InputError::Namespace),
                "namespace {name:?}"
            );
        }
        let no_context = ReleaseTarget {
            context: " ".to_owned(),
            ..target()
        };
        assert_eq!(no_context.arguments(&[]), Err(InputError::Context));
        let dashed = ReleaseTarget {
            context: "--debug".to_owned(),
            ..target()
        };
        assert!(
            dashed
                .arguments(&[])
                .expect("an attached value is safe")
                .contains(&OsString::from("--kube-context=--debug"))
        );
    }

    #[test]
    fn chart_sources_are_explicit_and_pinned() {
        for (chart, version) in [
            ("stable/api", "1.2.0"),
            ("harbor/team/api", "v1.2.0-rc.1+build"),
            ("oci://registry.example.com/team/api", "1.2.0"),
            ("https://example.com/api-1.2.0.tgz", ""),
            #[cfg(unix)]
            ("/srv/my charts/api", ""),
        ] {
            assert_eq!(check_chart(chart, version), Ok(()), "{chart} {version}");
        }
        for (chart, version, error) in [
            ("", "1.2.0", InputError::ChartMissing),
            ("--post-renderer=x", "1.2.0", InputError::Chart),
            ("api", "1.2.0", InputError::Chart),
            ("../api", "1.2.0", InputError::Chart),
            ("stable/../api", "1.2.0", InputError::Chart),
            ("file:///srv/api", "1.2.0", InputError::Chart),
            ("https://", "", InputError::Chart),
            (
                "https://me:secret@example.com/api.tgz",
                "",
                InputError::ChartCredentials,
            ),
            (
                "https://example.com/api.tgz?token=secret",
                "",
                InputError::ChartQuery,
            ),
            (
                "oci://registry.example.com/api#secret",
                "1.2.0",
                InputError::ChartQuery,
            ),
            // The tests run in the crate's folder.
            ("src/helm", "1.2.0", InputError::ChartAmbiguous),
            ("stable/api", "", InputError::Version),
            ("stable/api", ">=1.0.0", InputError::Version),
            ("stable/api", "1.2", InputError::Version),
            ("oci://registry.example.com/api", "", InputError::Version),
        ] {
            assert_eq!(check_chart(chart, version), Err(error), "{chart} {version}");
        }
    }

    #[test]
    fn value_errors_never_quote_the_values() {
        assert_eq!(check_values(""), Ok(()));
        assert_eq!(check_values("a: 1\n"), Ok(()));
        assert_eq!(
            check_values("hunter2"),
            Err(InputError::Values { line: None })
        );
        let error = check_values("ok: 1\npassword: [hunter2\n").expect_err("open list");
        assert!(matches!(error, InputError::Values { line: Some(_) }));
        assert!(!error.to_string().contains("hunter2"));
        assert_eq!(
            check_values(&"#".repeat(MAX_VALUES_BYTES + 1)),
            Err(InputError::ValuesTooLarge)
        );
        assert!(!format!("{:?}", request()).contains("hunter2"));
    }

    #[test]
    fn chart_names_and_versions_are_split() {
        assert_eq!(split_chart("api-1.2.0"), Some(("api", "1.2.0")));
        assert_eq!(
            split_chart("cert-manager-v1.14.0-rc.1"),
            Some(("cert-manager", "v1.14.0-rc.1"))
        );
        assert_eq!(split_chart("api"), None);
        assert_eq!(split_chart("—"), None);
    }

    #[test]
    fn changes_ignore_order_and_layout_but_see_secret_values() {
        let old = "kind: A\nmetadata: {name: one}\n---\nkind: Secret\nmetadata: {name: s, namespace: n}\ndata: {k: old}\n---\nkind: B\nmetadata: {name: gone}\n";
        let new = "---\n# only a comment\n---\nkind: Secret\nmetadata: {name: s, namespace: n}\ndata: {k: new}\n---\nmetadata:\n  name: one\nkind: A\n";
        let changes = resource_changes(old, new);
        assert_eq!(
            changes
                .iter()
                .map(|one| (one.change, one.resource.as_str()))
                .collect::<Vec<_>>(),
            [(Change::Changed, "Secret n/s"), (Change::Removed, "B gone")]
        );
    }

    #[test]
    fn only_secrets_are_masked() {
        let plain = "---\n# Source: a.yaml\nkind: ConfigMap\ndata:\n  key:   kept as is # yes\n";
        let secret = "---\n# Source: b.yaml\n# password hunter2\nkind: Secret\nmetadata:\n  name: login\n  annotations:\n    kubectl.kubernetes.io/last-applied-configuration: '{\"x\":\"hunter2\"}'\ndata:\n  token: hunter2\nstringData:\n  text: |\n    hunter2\n";
        let masked = mask_secrets(&format!("{plain}{secret}"));
        assert!(masked.starts_with(plain), "{masked}");
        assert!(!masked.contains("hunter2"), "{masked}");
        for kept in ["# Source: b.yaml", "name: login", "token:", MASK] {
            assert!(masked.contains(kept), "{kept} is missing from {masked}");
        }
    }

    #[test]
    fn unusual_secrets_are_masked_too() {
        for manifest in [
            "kind: List\nitems:\n- kind: Secret\n  data: {token: hunter2}\n",
            "kind: SecretList\nitems:\n- data: {token: hunter2}\n",
            "{\"kind\": \"Secret\", \"data\": {\"token\": \"hunter2\"}}",
            "--- {kind: Secret, data: {token: hunter2}}\n",
            "kind: &kind Secret\ndata: hunter2\n",
            "kind: !!str Secret\ndata: {token: hunter2}\n",
            "base: &base\n  kind: Secret\n  data: {token: hunter2}\nitem:\n  <<: *base\n",
            // Not parseable: two values for one key, broken syntax, a second document.
            "kind: Secret\ndata: {token: hunter2}\ndata: {token: hunter2}\n",
            "kind: Secret\ndata: {token: hunter2\n",
            "kind: ConfigMap\n...\nkind: Secret\ndata: {token: hunter2}\n",
        ] {
            let masked = mask_secrets(manifest);
            assert!(!masked.contains("hunter2"), "{manifest} became {masked}");
        }
        assert_eq!(mask_secrets(""), "");
    }

    #[cfg(unix)]
    mod fake {
        use super::*;
        use std::fs;
        use std::sync::atomic::Ordering;
        use std::time::Instant;

        const BINARY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/fake-helm.sh");
        const LATEST_3: &str = r#"[{"revision":3,"status":"deployed","chart":"api-1.1.0"}]"#;
        const PREVIEW: &str = r##"{"chart":{"metadata":{"name":"api","version":"1.2.0"}},
            "manifest":"---\n# Source: a.yaml\nkind: Secret\ndata:\n  a: hunter2\n\n\n",
            "hooks":[{"path":"b.yaml","manifest":"kind: Job\n"}]}"##;

        struct Fake {
            dir: tempfile::TempDir,
            cancel: AtomicBool,
        }

        impl Fake {
            fn new(files: &[(&str, &str)]) -> Self {
                let dir = tempfile::tempdir().expect("temp dir");
                for (name, text) in files {
                    fs::write(dir.path().join(name), text).expect("fixture");
                }
                Self {
                    dir,
                    cancel: AtomicBool::new(false),
                }
            }

            fn helm(&self) -> HelmCommand<'_> {
                HelmCommand {
                    binary: BINARY,
                    cancel: &self.cancel,
                }
            }

            fn target(&self) -> ReleaseTarget {
                ReleaseTarget {
                    kubeconfig: Some(self.dir.path().join("config")),
                    ..target()
                }
            }

            fn text(&self, name: &str) -> String {
                fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
            }

            /// The arguments of each call, without those every call must have.
            fn calls(&self) -> Vec<String> {
                let place = format!(
                    " --kube-context=dev --namespace=shop --kubeconfig={}",
                    self.dir.path().join("config").display()
                );
                self.text("calls")
                    .split("\n\n")
                    .filter(|call| !call.is_empty())
                    .map(|call| {
                        let call = call.trim().replace('\n', " ");
                        assert!(call.contains(&place), "no target in {call}");
                        call.replace(&place, "")
                    })
                    .collect()
            }
        }

        #[test]
        fn reads_name_the_release_and_its_place() {
            let fake = Fake::new(&[
                ("get-values.out", "null\n"),
                ("get-manifest.out", "kind: Pod\n"),
                ("get-notes.out", "NOTES:\nHello.\n\n"),
                (
                    "history.out",
                    r#"[{"revision":1,"status":"superseded"},{"revision":"2","status":"deployed","description":"Upgrade complete"}]"#,
                ),
            ]);
            let release = fake.target();
            assert_eq!(release.values(fake.helm(), false).as_deref(), Ok(""));
            assert_eq!(release.values(fake.helm(), true).as_deref(), Ok(""));
            assert_eq!(release.manifest(fake.helm()).as_deref(), Ok("kind: Pod\n"));
            assert_eq!(release.notes(fake.helm()).as_deref(), Ok("Hello."));
            let history = release.history(fake.helm()).expect("history");
            assert_eq!(
                history.iter().map(|one| one.revision).collect::<Vec<_>>(),
                [2, 1]
            );
            assert_eq!(history[0].description, "Upgrade complete");
            assert_eq!(
                fake.calls(),
                [
                    "get values api --output=yaml",
                    "get values api --output=yaml --all",
                    "get manifest api",
                    "get notes api",
                    "history api --output=json --max=256",
                ]
            );
        }

        #[test]
        fn read_errors_reach_the_caller() {
            let fake = Fake::new(&[
                ("get-manifest.err", "Error: release: not found"),
                ("history.out", "not json"),
            ]);
            assert_eq!(
                fake.target().manifest(fake.helm()),
                Err(CoreError::Helm("Error: release: not found".to_owned()))
            );
            assert!(fake.target().history(fake.helm()).is_err());
        }

        #[test]
        fn an_upgrade_is_previewed_then_applied_from_a_private_file() {
            let fake = Fake::new(&[
                ("history.out", LATEST_3),
                ("get-values.out", "password: old\n"),
                ("preview.out", PREVIEW),
                (
                    "get-manifest.out",
                    "---\n# Source: old.yaml\nkind: Pod\nmetadata: {name: old}\n",
                ),
                ("get-hooks.out", "---\n# Source: b.yaml\nkind:  Job\n"),
            ]);
            let release = fake.target();
            let base = release.upgrade_base(fake.helm()).expect("base");
            assert_eq!(
                (base.revision, base.values.as_str()),
                (3, "password: old\n")
            );

            let preview = release
                .preview_upgrade(fake.helm(), &request())
                .expect("preview");
            assert_eq!(preview.chart_name, "api");
            assert!(preview.manifest.contains("# Source: b.yaml\nkind: Job"));
            assert!(!mask_secrets(&preview.manifest).contains("hunter2"));
            assert_eq!(
                preview.changes,
                [
                    ResourceChange {
                        change: Change::Added,
                        resource: "a.yaml".to_owned()
                    },
                    ResourceChange {
                        change: Change::Removed,
                        resource: "Pod old".to_owned()
                    },
                ]
            );
            let first_file = fake.text("values-path");
            assert!(!Path::new(&first_file).exists(), "the values file is left");

            release.upgrade(fake.helm(), &request()).expect("upgrade");
            let file = fake.text("values-path");
            assert!(!Path::new(&file).exists(), "the values file is left");
            assert_eq!(fake.text("values"), "password: hunter2\n");
            assert_eq!(fake.text("values-mode").trim(), "-rw-------");
            assert!(!fake.text("calls").contains("hunter2"));
            let upgrade = "upgrade api stable/api";
            assert_eq!(
                fake.calls(),
                [
                    "history api --output=json --max=1".to_owned(),
                    "get values api --output=yaml --revision=3".to_owned(),
                    "history api --output=json --max=1".to_owned(),
                    format!(
                        "{upgrade} --version=1.2.0 --reset-values --values={first_file} --dry-run=server --output=json"
                    ),
                    "get manifest api --revision=3".to_owned(),
                    "get hooks api --revision=3".to_owned(),
                    "history api --output=json --max=1".to_owned(),
                    format!(
                        "{upgrade} --version=1.2.0 --reset-values --values={file} --timeout=5m0s"
                    ),
                ]
            );
        }

        #[test]
        fn a_failed_upgrade_leaves_no_values_file() {
            let fake = Fake::new(&[
                ("history.out", LATEST_3),
                // A change must not take this for the empty list it means elsewhere.
                ("upgrade.err", "Error: no repositories configured"),
            ]);
            assert_eq!(
                fake.target().upgrade(fake.helm(), &request()),
                Err(ReleaseError::Failed(
                    "Error: no repositories configured".to_owned()
                ))
            );
            assert!(!Path::new(&fake.text("values-path")).exists());
        }

        #[test]
        fn a_preview_of_another_version_is_refused() {
            let fake = Fake::new(&[("history.out", LATEST_3), ("preview.out", PREVIEW)]);
            let other = UpgradeRequest {
                chart: "https://example.com/api.tgz".to_owned(),
                version: "2.0.0".to_owned(),
                ..request()
            };
            assert_eq!(
                fake.target().preview_upgrade(fake.helm(), &other),
                Err(ReleaseError::OtherVersion {
                    expected: "2.0.0".to_owned(),
                    found: "1.2.0".to_owned(),
                })
            );
        }

        #[test]
        fn a_release_changed_meanwhile_is_left_alone() {
            let fake = Fake::new(&[("history.out", r#"[{"revision":4}]"#)]);
            let changed = ReleaseError::Changed {
                expected: 3,
                found: 4,
            };
            let release = fake.target();
            assert_eq!(
                release.preview_upgrade(fake.helm(), &request()),
                Err(changed.clone())
            );
            assert_eq!(
                release.upgrade(fake.helm(), &request()),
                Err(changed.clone())
            );
            assert_eq!(release.rollback(fake.helm(), 1, 3), Err(changed));
            assert!(fake.calls().iter().all(|call| call.starts_with("history")));
        }

        #[test]
        fn refused_input_runs_nothing() {
            let fake = Fake::new(&[]);
            let request = UpgradeRequest {
                chart: String::new(),
                ..request()
            };
            assert_eq!(
                fake.target().upgrade(fake.helm(), &request),
                Err(ReleaseError::Input(InputError::ChartMissing))
            );
            assert_eq!(
                fake.target().rollback(fake.helm(), 0, 3),
                Err(ReleaseError::Input(InputError::Revision))
            );
            assert_eq!(fake.text("calls"), "");
        }

        #[test]
        fn rollback_and_uninstall_arguments() {
            let fake = Fake::new(&[
                ("history.out", LATEST_3),
                ("uninstall.out", "These resources were kept\n"),
            ]);
            let release = fake.target();
            release.rollback(fake.helm(), 1, 3).expect("rollback");
            assert_eq!(
                release.uninstall(fake.helm()).as_deref(),
                Ok("These resources were kept")
            );
            assert_eq!(
                fake.calls()[1..],
                [
                    "rollback api 1 --timeout=5m0s",
                    "uninstall api --timeout=5m0s"
                ]
            );
        }

        #[test]
        fn a_cancelled_change_is_uncertain_and_lets_helm_finish_recording() {
            let fake = Fake::new(&[(
                "uninstall.sh",
                "trap 'touch \"$dir/recorded\"; exit 1' TERM; touch \"$dir/started\"; while :; do sleep 0.05; done",
            )]);
            let started = Instant::now();
            let result = std::thread::scope(|scope| {
                let change = scope.spawn(|| fake.target().uninstall(fake.helm()));
                while !fake.dir.path().join("started").exists()
                    && started.elapsed() < Duration::from_secs(20)
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                fake.cancel.store(true, Ordering::Relaxed);
                change.join().expect("no panic")
            });
            assert!(
                matches!(&result, Err(ReleaseError::Uncertain(message)) if message.contains("cancelled")),
                "{result:?}"
            );
            assert!(fake.dir.path().join("recorded").exists());
        }

        #[test]
        fn a_change_that_ignores_the_request_to_stop_is_killed() {
            let fake = Fake::new(&[("rollback.sh", "trap '' TERM; while :; do sleep 0.05; done")]);
            let release = fake.target();
            let args = release.arguments(&["rollback", "api", "1"]).expect("valid");
            let limits = HelmLimits {
                timeout: Duration::from_millis(300),
                output: 1024,
                grace: Duration::from_millis(300),
            };
            let started = Instant::now();
            let failure = release
                .run(fake.helm(), &args, &limits)
                .expect_err("timed out");
            assert!(started.elapsed() < Duration::from_secs(10));
            assert!(failure.message.contains("timed out"));
            assert!(matches!(write_error(failure), ReleaseError::Uncertain(_)));
        }

        #[test]
        fn a_change_stopped_for_its_output_is_uncertain() {
            let fake = Fake::new(&[("uninstall.out", "0123456789")]);
            let release = fake.target();
            let args = release.arguments(&["uninstall", "api"]).expect("valid");
            let limits = HelmLimits {
                timeout: Duration::from_secs(20),
                output: 4,
                grace: Duration::ZERO,
            };
            let failure = release
                .run(fake.helm(), &args, &limits)
                .expect_err("too much output");
            assert!(matches!(write_error(failure), ReleaseError::Uncertain(_)));
        }

        #[test]
        fn suggestions_are_exact_chart_names() {
            let fake = Fake::new(&[(
                "search.out",
                r#"[{"name":"stable/api","version":"1.2.0"},{"name":"stable/api-gateway","version":"9.0.0"},{"name":"other/api","version":"1.1.0"}]"#,
            )]);
            let config = fake.dir.path().join("config");
            let found = find_charts(Some(&config), fake.helm(), "api").expect("search");
            assert_eq!(
                found
                    .iter()
                    .map(|one| (one.source.as_str(), one.version.as_str()))
                    .collect::<Vec<_>>(),
                [("stable/api", "1.2.0"), ("other/api", "1.1.0")]
            );
            assert!(find_charts(Some(&config), fake.helm(), "--debug").is_err());

            let empty = Fake::new(&[("search.err", "Error: no repositories configured")]);
            let config = empty.dir.path().join("config");
            assert_eq!(find_charts(Some(&config), empty.helm(), "api"), Ok(vec![]));
        }

        #[test]
        fn the_list_works_without_the_flag_helm_4_removed() {
            let fake = Fake::new(&[
                (
                    "list.sh",
                    "case \"$*\" in *--all\\ *|*--all) echo 'Error: unknown flag: --all' >&2; exit 1;; esac",
                ),
                ("list.out", r#"[{"name":"api","namespace":"shop"}]"#),
            ]);
            let config = fake.dir.path().join("config");
            let list = crate::helm::releases(Some(&config), "dev", BINARY).expect("list");
            assert_eq!(list.rows[0].name, "api");
        }

        #[test]
        fn a_refused_list_falls_back_with_helm_4_too() {
            let fake = Fake::new(&[
                (
                    "list.sh",
                    "case \"$*\" in\n\
                     *--all\\ *|*--all) echo 'Error: unknown flag: --all' >&2; exit 1;;\n\
                     *--all-namespaces*) echo 'Error: list: failed to list: secrets is forbidden: User \"dev\" cannot list resource \"secrets\"' >&2; exit 1;;\n\
                     esac",
                ),
                ("list.out", r#"[{"name":"api","namespace":"shop"}]"#),
            ]);
            let config = fake.dir.path().join("config");
            let request = crate::scope::ScopeRequest::new(None, Some("shop"));
            let list = crate::helm::scoped_releases_with_cancel(
                Some(&config),
                "dev",
                BINARY,
                &request,
                &AtomicBool::new(false),
            )
            .expect("list of the fallback namespace");
            assert!(list.fell_back);
            assert_eq!(list.value.rows[0].name, "api");
            assert!(fake.text("calls").contains("--namespace\nshop\n"));
        }
    }
}
