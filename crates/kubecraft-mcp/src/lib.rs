//! Model Context Protocol server exposing Kubecraft's Kubernetes tools over stdio.
//!
//! The server is started by an MCP client with `kubecraft mcp --stdio`. It reads the shared
//! policy from `<config>/mcp.json` on every call, so contexts, namespace rules and
//! safeguards enabled in the app apply to a running server without restarting the client.
//! Write operations can require interactive approval through approval files shared with
//! the desktop app; Secret data/stringData values are always redacted and every tool
//! response is bounded in size.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kubecraft_core::manifest;
use kubecraft_core::mcp::{
    ContextPolicy, MAX_CLIENT_NAME_BYTES, McpContext, McpContextList, McpMode, McpPolicy,
    is_valid_namespace, load_policy, locate_context_from, mcp_contexts_from, now_unix,
    redact_resource,
};
use kubecraft_core::mcp_runtime::{
    APPROVAL_POLL_INTERVAL, APPROVAL_TIMEOUT_SECS, ActivityEntry, ActivityOutcome, ApprovalAction,
    ApprovalRequest, MAX_PENDING_APPROVALS, append_activity, new_approval_id,
    read_approval_decision, remove_approval_files, write_approval_request,
};
use kubecraft_core::portforward::{
    PortForwardEvent, PortForwardSpec, PortForwardTarget, ResolvedTarget,
};
use kubecraft_core::resources::{
    RawListQuery, ResourceDef, get_raw_resource, get_raw_resource_opt, list_raw_resources,
    resource_def_by_plural,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResponse, CallToolResult, ContentBlock, Implementation, ServerCapabilities,
    ServerConfig,
};
use rmcp::{
    Peer, RoleServer, ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, oneshot, watch};

/// Upper bound on the UTF-8 text returned by one tool call.
pub const MAX_TOOL_OUTPUT_BYTES: usize = 256 * 1024;

const TRUNCATION_MARKER: &str = "\n[truncated by Kubecraft MCP]";

/// Default and maximum number of items returned by `list_resources`.
const DEFAULT_LIST_LIMIT: u32 = 25;
const MAX_LIST_LIMIT: u32 = 50;
const DEFAULT_LOG_TAIL: u32 = 200;
const MAX_LOG_TAIL: u32 = 1000;
const MAX_METRICS_NAMESPACES: usize = 20;
const MAX_METRICS_SAMPLES: usize = 500;
const MAX_NAMESPACE_LIST_PAGES: usize = 100;
const MAX_APPROVAL_DIFF_BYTES: usize = 6000;
const MAX_MANIFEST_BYTES: usize = 128 * 1024;
const MANIFEST_LIMITS: manifest::Limits = manifest::Limits {
    depth: 32,
    nodes: 50_000,
    string_bytes: 1024 * 1024,
    strict_keys: false,
};
const MAX_EXEC_ARGS: usize = 64;
const MAX_EXEC_ARG_BYTES: usize = 512;
const MAX_EXEC_COMMAND_BYTES: usize = 2048;
const MAX_AUDIT_FIELD_BYTES: usize = 160;
const MAX_APPROVAL_DIFF_LINES: usize = 80;
const MAX_APPROVAL_DIFF_DEPTH: usize = 12;
const PORT_FORWARD_START_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_PORT_FORWARDS: usize = 16;
/// How often an open port-forward re-checks that the policy still allows it.
const PORT_FORWARD_POLICY_INTERVAL: Duration = Duration::from_secs(5);

/// Tool error text capped at the same 256 KiB limit as successful results.
#[derive(Debug)]
struct McpToolError(String);

impl From<String> for McpToolError {
    fn from(message: String) -> Self {
        Self(cap_output(message))
    }
}

impl From<&str> for McpToolError {
    fn from(message: &str) -> Self {
        Self::from(message.to_owned())
    }
}

impl IntoCallToolResult for McpToolError {
    fn into_call_tool_result(self) -> Result<CallToolResponse, rmcp::ErrorData> {
        Ok(CallToolResult::error(vec![ContentBlock::text(self.0)]).into())
    }
}

fn denied(message: impl Into<String>) -> McpToolError {
    McpToolError::from(format!("denied: {}", message.into()))
}

/// Runs the stdio MCP server to completion on a dedicated Tokio runtime.
///
/// `main_kubeconfig` selects the main kubeconfig file just like the app's `--kubeconfig`
/// flag; `None` uses `$KUBECONFIG` or the default kubeconfig. Kubeconfigs added in Kubecraft
/// are always discovered in addition to the main source.
pub fn run_stdio(main_kubeconfig: Option<PathBuf>) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("could not start the Tokio runtime: {error}"))?;
    runtime.block_on(async {
        serve_stdio(main_kubeconfig)
            .await
            .map_err(|error| format!("MCP server stopped: {error}"))
    })
}

async fn serve_stdio(
    main_kubeconfig: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let service = KubecraftMcp::new(main_kubeconfig)
        .serve(rmcp::transport::stdio())
        .await?;
    service.waiting().await?;
    Ok(())
}

#[derive(Clone)]
struct ForwardEntry {
    client: String,
    stop: watch::Sender<bool>,
}

/// Registry of the Kubecraft MCP tools.
#[derive(Clone)]
pub struct KubecraftMcp {
    tool_router: ToolRouter<Self>,
    main_kubeconfig: Option<PathBuf>,
    forwards: Arc<Mutex<HashMap<String, ForwardEntry>>>,
    /// Bounds the approval files and polling tasks of this server process.
    approval_slots: Arc<Semaphore>,
}

impl KubecraftMcp {
    pub fn new(main_kubeconfig: Option<PathBuf>) -> Self {
        Self {
            tool_router: Self::tool_router(),
            main_kubeconfig,
            forwards: Arc::new(Mutex::new(HashMap::new())),
            approval_slots: Arc::new(Semaphore::new(MAX_PENDING_APPROVALS)),
        }
    }

    fn remove_port_forward(&self, id: &str) {
        let mut forwards = self
            .forwards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        forwards.remove(id);
    }
}

impl Default for KubecraftMcp {
    fn default() -> Self {
        Self::new(None)
    }
}

#[derive(Clone)]
struct ClientIdentity {
    name: String,
    version: String,
}

fn truncate_text(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

fn truncated_option(value: Option<&str>, max_bytes: usize) -> Option<String> {
    value.map(|value| truncate_text(value, max_bytes))
}

fn client_identity(peer: &Peer<RoleServer>) -> ClientIdentity {
    match peer.peer_info() {
        Some(info) => {
            let name = truncate_text(info.client_info.name.trim(), MAX_CLIENT_NAME_BYTES);
            ClientIdentity {
                name: if name.is_empty() {
                    "unknown".to_owned()
                } else {
                    name
                },
                version: truncate_text(info.client_info.version.trim(), 64),
            }
        }
        None => ClientIdentity {
            name: "unknown".to_owned(),
            version: String::new(),
        },
    }
}

/// Exec and port-forward facts shown on the approval card, localized by the app.
#[derive(Default)]
struct ApprovalDetails {
    container: Option<String>,
    resolved_pod: Option<String>,
    pod_port: Option<u16>,
    local_port: Option<u16>,
}

struct ApprovalPrompt<'a> {
    namespace: Option<&'a str>,
    tool: &'a str,
    context: &'a str,
    resource: Option<&'a str>,
    name: Option<&'a str>,
    action: ApprovalAction,
    replicas: Option<i32>,
    command: Option<Vec<String>>,
    remote_port: Option<u16>,
    details: ApprovalDetails,
    diff: Option<ApprovalDiff>,
}

/// Changes shown to the approver; empty text means nothing visible changes.
#[derive(Debug, PartialEq, Eq)]
struct ApprovalDiff {
    text: String,
    truncated: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListResourcesParams {
    /// Kubeconfig context name; it must be enabled for MCP access in Kubecraft.
    pub context: String,
    /// Built-in resource plural, for example `pods`, `deployments`, `services`, `nodes` or `events`.
    pub resource: String,
    /// Namespace to list; required when the context has no readable default rule.
    pub namespace: Option<String>,
    /// Optional Kubernetes label selector, for example `app=web`.
    pub label_selector: Option<String>,
    /// Maximum number of items to return (default 25, maximum 50).
    pub limit: Option<u32>,
    /// Continuation token returned by a previous call.
    pub continue_token: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetResourceParams {
    /// Kubeconfig context name; it must be enabled for MCP access in Kubecraft.
    pub context: String,
    /// Built-in resource plural, for example `pods`, `deployments`, `services` or `nodes`.
    pub resource: String,
    /// Namespace of the resource; required for namespaced resources.
    pub namespace: Option<String>,
    /// Name of the resource.
    pub name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct GetPodLogsParams {
    /// Kubeconfig context name; it must be enabled for MCP access in Kubecraft.
    pub context: String,
    /// Namespace of the pod.
    pub namespace: String,
    /// Name of the pod.
    pub pod: String,
    /// Optional container name; required for multi-container pods (Kubernetes returns 400 otherwise).
    pub container: Option<String>,
    /// Number of trailing lines to fetch (default 200, clamped to 1..=1000).
    pub tail_lines: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListPodMetricsParams {
    /// Kubeconfig context name; it must be enabled for MCP access in Kubecraft.
    pub context: String,
    /// Optional namespace filter; omitted lists every readable namespace.
    pub namespace: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ApplyResourceParams {
    /// Kubeconfig context name; requires Modify or Full access on the target namespace.
    pub context: String,
    /// Built-in resource plural, for example `deployments`, `services` or `configmaps`.
    pub resource: String,
    /// Target namespace; required for namespaced resources.
    pub namespace: Option<String>,
    /// Name of the resource to create or replace.
    pub name: String,
    /// Kubernetes object as JSON or YAML. Metadata name/namespace are forced to the target.
    pub manifest: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct DeleteResourceParams {
    /// Kubeconfig context name; requires Full access on the target namespace.
    pub context: String,
    /// Built-in resource plural.
    pub resource: String,
    /// Target namespace; required for namespaced resources.
    pub namespace: Option<String>,
    /// Name of the resource to delete.
    pub name: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScaleResourceParams {
    /// Kubeconfig context name; requires Modify or Full access on the target namespace.
    pub context: String,
    /// Built-in workload plural (`deployments`, `statefulsets`, `replicasets`, `replicationcontrollers`).
    pub resource: String,
    /// Target namespace.
    pub namespace: String,
    /// Name of the workload.
    pub name: String,
    /// Desired replica count.
    pub replicas: i32,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ExecPodParams {
    /// Kubeconfig context name; requires Modify or Full access and the exec safeguard.
    pub context: String,
    /// Namespace of the pod.
    pub namespace: String,
    /// Name of the pod.
    pub pod: String,
    /// Optional container name.
    pub container: Option<String>,
    /// Command and arguments to run inside the container.
    pub command: Vec<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct PortForwardParams {
    /// Kubeconfig context name; requires Modify or Full access and the port-forward safeguard.
    pub context: String,
    /// Namespace of the target pod or service.
    pub namespace: String,
    /// Target kind: `pod` or `service`.
    pub target_kind: String,
    /// Name of the target pod or service.
    pub name: String,
    /// Remote port on the pod/service.
    pub remote_port: u16,
    /// Optional local port on 127.0.0.1; omitted lets the OS choose a free port.
    pub local_port: Option<u16>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct StopPortForwardParams {
    /// Identifier returned by `port_forward`.
    pub id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ResourceState {
    uid: Option<String>,
    resource_version: Option<String>,
}

fn resource_state(value: &Value) -> ResourceState {
    let metadata = value.get("metadata");
    ResourceState {
        uid: metadata
            .and_then(|metadata| metadata.get("uid"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        resource_version: metadata
            .and_then(|metadata| metadata.get("resourceVersion"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

fn resource_uid(value: &Value) -> Option<String> {
    value
        .get("metadata")
        .and_then(|metadata| metadata.get("uid"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Container an exec request runs in, so that the approver always sees it: the requested
/// one, or the only container of the pod.
fn exec_container(requested: Option<&str>, pod: &Value) -> Result<String, McpToolError> {
    if let Some(name) = requested {
        return Ok(name.to_owned());
    }
    let names: Vec<&str> = pod
        .pointer("/spec/containers")
        .and_then(Value::as_array)
        .map(|containers| {
            containers
                .iter()
                .filter_map(|container| container.get("name")?.as_str())
                .collect()
        })
        .unwrap_or_default();
    match names.as_slice() {
        [name] => Ok((*name).to_owned()),
        _ => Err(format!("`container` is required; the pod has: {}", names.join(", ")).into()),
    }
}

async fn verify_resource_uid(
    client: &kubecraft_core::Client,
    def: ResourceDef,
    namespace: &str,
    name: &str,
    expected_uid: &str,
) -> Result<(), McpToolError> {
    let current = get_raw_resource_opt(client.clone(), def, Some(namespace), name)
        .await
        .map_err(|error| error.to_string())?;
    if current.as_ref().and_then(resource_uid).as_deref() != Some(expected_uid) {
        return Err(changed_during_approval(def.plural, namespace, name));
    }
    Ok(())
}

fn secret_diff_preview(
    value: Option<&Value>,
    counterpart: Option<&Value>,
    current: bool,
) -> Option<Value> {
    let value = value?;
    let mut preview = value.clone();
    kubecraft_core::mcp::redact_sensitive(&mut preview);
    let preview_map = preview.as_object_mut()?;
    for field in ["data", "stringData"] {
        let Some(raw_entries) = value.get(field).and_then(Value::as_object) else {
            continue;
        };
        let other_entries = counterpart
            .and_then(|other| other.get(field))
            .and_then(Value::as_object);
        let mut entries = serde_json::Map::new();
        for (key, raw_value) in raw_entries {
            let other_value = other_entries.and_then(|entries| entries.get(key));
            let status = match (current, other_value) {
                (true, None) => "added",
                (true, Some(other)) if other == raw_value => "unchanged",
                (true, Some(_)) => "new value",
                (false, None) => "removed",
                (false, Some(other)) if other == raw_value => "unchanged",
                (false, Some(_)) => "previous value",
            };
            let bytes = raw_value
                .as_str()
                .map(str::len)
                .unwrap_or_else(|| raw_value.to_string().len());
            entries.insert(
                key.clone(),
                Value::String(format!("<redacted; {status}, {bytes} bytes>")),
            );
        }
        preview_map.insert(field.to_owned(), Value::Object(entries));
    }
    Some(preview)
}

fn too_many_approvals() -> McpToolError {
    denied(format!(
        "{MAX_PENDING_APPROVALS} requests are already waiting for approval; answer them on the Activity tab of Kubecraft first"
    ))
}

/// Refuses Secret values outside the maps the approval preview knows how to redact. The
/// error does not repeat the value.
fn validate_secret_fields(manifest: &Value) -> Result<(), McpToolError> {
    for field in ["data", "stringData"] {
        if manifest
            .get(field)
            .is_some_and(|value| !value.is_object() && !value.is_null())
        {
            return Err(format!("Secret `{field}` must be a map of keys to values").into());
        }
    }
    Ok(())
}

fn changed_during_approval(resource: &str, namespace: &str, name: &str) -> McpToolError {
    format!(
        "denied: {resource} `{namespace}/{name}` changed while approval was pending; request the operation again to review the new state"
    )
    .into()
}

fn validate_manifest_limits(manifest: &str) -> Result<(), McpToolError> {
    if manifest.len() > MAX_MANIFEST_BYTES {
        return Err(format!("manifest exceeds {MAX_MANIFEST_BYTES} bytes").into());
    }
    Ok(())
}

fn validate_command(command: &[String]) -> Result<(), McpToolError> {
    if command.is_empty() {
        return Err("exec command must not be empty".into());
    }
    if command.len() > MAX_EXEC_ARGS {
        return Err(format!("exec command exceeds {MAX_EXEC_ARGS} arguments").into());
    }
    let mut total = 0usize;
    for arg in command {
        if arg.len() > MAX_EXEC_ARG_BYTES {
            return Err(format!("exec argument exceeds {MAX_EXEC_ARG_BYTES} bytes").into());
        }
        if arg.contains('\0') {
            return Err("exec arguments must not contain NUL bytes".into());
        }
        total = total.saturating_add(arg.len()).saturating_add(1);
    }
    if total > MAX_EXEC_COMMAND_BYTES {
        return Err(format!("exec command exceeds {MAX_EXEC_COMMAND_BYTES} bytes").into());
    }
    Ok(())
}

#[tool_router]
impl KubecraftMcp {
    async fn context_inventory(&self) -> McpContextList {
        let main = self.main_kubeconfig.clone();
        match tokio::task::spawn_blocking(move || mcp_contexts_from(main.as_deref())).await {
            Ok(inventory) => inventory,
            Err(error) => McpContextList {
                contexts: Vec::new(),
                errors: vec![format!("context discovery task failed: {error}")],
            },
        }
    }

    async fn resolve_context(&self, context: &str) -> Result<McpContext, String> {
        let main = self.main_kubeconfig.clone();
        let context_name = context.to_owned();
        let found = tokio::task::spawn_blocking(move || {
            locate_context_from(&context_name, main.as_deref())
        })
        .await
        .map_err(|error| format!("context discovery task failed: {error}"))?
        .map_err(|error| error.to_string())?;
        found.ok_or_else(|| unknown_context(context))
    }

    #[allow(clippy::too_many_arguments)]
    async fn audit(
        &self,
        identity: &ClientIdentity,
        tool: &str,
        context: Option<&str>,
        namespace: Option<&str>,
        resource: Option<&str>,
        name: Option<&str>,
        result: &Result<String, McpToolError>,
    ) {
        let (outcome, reason) = match result {
            Ok(_) => (ActivityOutcome::Allowed, None),
            Err(error) => {
                if let Some(reason) = error.0.strip_prefix("denied: ") {
                    (ActivityOutcome::Denied, Some(reason.to_owned()))
                } else {
                    let first_line = error.0.lines().next().unwrap_or("tool failed");
                    (ActivityOutcome::Failed, Some(first_line.to_owned()))
                }
            }
        };
        let entry = ActivityEntry {
            timestamp: now_unix(),
            client: truncate_text(&identity.name, MAX_AUDIT_FIELD_BYTES),
            client_version: truncate_text(&identity.version, MAX_AUDIT_FIELD_BYTES),
            tool: truncate_text(tool, MAX_AUDIT_FIELD_BYTES),
            context: truncated_option(context, MAX_AUDIT_FIELD_BYTES),
            namespace: truncated_option(namespace, MAX_AUDIT_FIELD_BYTES),
            resource: truncated_option(resource, MAX_AUDIT_FIELD_BYTES),
            name: truncated_option(name, MAX_AUDIT_FIELD_BYTES),
            outcome,
            reason: reason
                .as_deref()
                .map(|reason| truncate_text(truncate_reason(reason), 320)),
        };
        match tokio::task::spawn_blocking(move || append_activity(&entry)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                eprintln!("kubecraft mcp: could not append activity journal entry: {error}");
            }
            Err(error) => {
                eprintln!("kubecraft mcp: activity journal task failed: {error}");
            }
        }
    }

    async fn policy_for_client(
        &self,
        identity: &ClientIdentity,
    ) -> Result<McpPolicy, McpToolError> {
        let policy = read_policy().await.map_err(McpToolError::from)?;
        if policy.is_client_blocked(&identity.name) {
            return Err(denied(format!(
                "client `{}` is blocked by the MCP policy; remove the block on the Clients tab of Kubecraft",
                identity.name
            )));
        }
        Ok(policy)
    }

    async fn authorize_write(
        &self,
        identity: &ClientIdentity,
        context: &str,
        namespace: &str,
        required: McpMode,
        verb: &str,
    ) -> Result<kubecraft_core::Client, McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        let now = now_unix();
        let context_policy = readable_context_policy(&policy, context, now)?;
        require_namespace_level(&context_policy, context, namespace, required, verb, now)?;
        let found = self.resolve_context(context).await?;
        check_binding(&context_policy, &found)?;
        kubecraft_core::session::connect_verified(
            context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string().into())
    }

    /// Last check before a write is sent. Connecting, reading the target and waiting for
    /// approval take time, so the policy is read again and expiry uses the current time.
    async fn confirm_write_allowed(
        &self,
        identity: &ClientIdentity,
        check: &WriteCheck<'_>,
    ) -> Result<(), McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        check_write_allowed(&policy, check, now_unix())
    }

    async fn request_approval(
        &self,
        identity: &ClientIdentity,
        prompt: ApprovalPrompt<'_>,
    ) -> Result<(), McpToolError> {
        let _slot = self
            .approval_slots
            .try_acquire()
            .map_err(|_| too_many_approvals())?;
        let now = now_unix();
        let expires_at = now + APPROVAL_TIMEOUT_SECS as i64;
        let id = new_approval_id();
        let request = ApprovalRequest {
            id: id.clone(),
            created_at: now,
            expires_at,
            client: identity.name.clone(),
            client_version: identity.version.clone(),
            context: prompt.context.to_owned(),
            namespace: prompt.namespace.map(str::to_owned),
            tool: prompt.tool.to_owned(),
            resource: prompt.resource.map(str::to_owned),
            name: prompt.name.map(str::to_owned),
            action: prompt.action,
            replicas: prompt.replicas,
            command: prompt.command,
            remote_port: prompt.remote_port,
            container: prompt.details.container,
            resolved_pod: prompt.details.resolved_pod,
            pod_port: prompt.details.pod_port,
            local_port: prompt.details.local_port,
            diff_truncated: prompt.diff.as_ref().is_some_and(|diff| diff.truncated),
            diff: prompt.diff.map(|diff| diff.text),
        };
        let write_id = id.clone();
        let queued = tokio::task::spawn_blocking(move || write_approval_request(&request))
            .await
            .map_err(|error| format!("approval task failed: {error}"))?
            .map_err(|error| format!("could not write approval request: {error}"))?;
        if !queued {
            return Err(too_many_approvals());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(APPROVAL_TIMEOUT_SECS);
        loop {
            let poll_id = write_id.clone();
            let decision = tokio::task::spawn_blocking(move || read_approval_decision(&poll_id))
                .await
                .map_err(|error| format!("approval task failed: {error}"))?;
            // Checked after the read, so a decision that arrives too late is not honored.
            if tokio::time::Instant::now() >= deadline || now_unix() >= expires_at {
                let cleanup_id = write_id.clone();
                let _ =
                    tokio::task::spawn_blocking(move || remove_approval_files(&cleanup_id)).await;
                return Err(denied(format!(
                    "approval for `{}` on `{}` timed out after {APPROVAL_TIMEOUT_SECS}s; open the Kubecraft Activity tab to approve write requests",
                    prompt.tool, prompt.context
                )));
            }
            match decision {
                Ok(Some(decision)) => {
                    let cleanup_id = write_id.clone();
                    let _ = tokio::task::spawn_blocking(move || remove_approval_files(&cleanup_id))
                        .await;
                    if decision.approved {
                        return Ok(());
                    }
                    return Err(denied(format!(
                        "the user refused the `{}` request on `{}`",
                        prompt.tool, prompt.context
                    )));
                }
                Ok(None) => {}
                Err(error) => {
                    let cleanup_id = write_id.clone();
                    let _ = tokio::task::spawn_blocking(move || remove_approval_files(&cleanup_id))
                        .await;
                    return Err(denied(format!("could not read approval decision: {error}")));
                }
            }
            tokio::time::sleep(APPROVAL_POLL_INTERVAL).await;
        }
    }

    #[tool(
        description = "List the Kubernetes contexts known to Kubecraft and whether each one is enabled for MCP access."
    )]
    async fn list_contexts(&self, peer: Peer<RoleServer>) -> Result<String, McpToolError> {
        let identity = client_identity(&peer);
        let result = self.list_contexts_inner(&identity).await;
        self.audit(&identity, "list_contexts", None, None, None, None, &result)
            .await;
        result
    }

    async fn list_contexts_inner(&self, identity: &ClientIdentity) -> Result<String, McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        let now = now_unix();
        let inventory = self.context_inventory().await;
        let entries: Vec<Value> = inventory
            .contexts
            .into_iter()
            .map(|context| {
                let access = policy.policy_for(&context.info.name);
                let enabled = access.enabled
                    && access.has_any_access_at(now)
                    && access.server_matches(context.info.server.as_deref());
                let summary = if enabled {
                    access.summary_mode_at(now)
                } else {
                    McpMode::Disabled
                };
                json!({
                    "name": context.info.name,
                    "cluster": context.info.cluster,
                    "server": if enabled { context.info.server } else { None },
                    "namespace": context.info.namespace,
                    "current": context.info.is_current,
                    "custom": context.custom,
                    "enabled": enabled,
                    "mode": mode_name(summary),
                    "logs": enabled && access.logs,
                    "cluster_resources": enabled && access.cluster_resources,
                    "expires_at": if enabled { access.write_expires_at } else { None },
                })
            })
            .collect();
        Ok(json_output(&json!({
            "contexts": entries,
            "errors": inventory.errors,
        }))?)
    }

    #[tool(
        description = "List built-in Kubernetes resources of one context as JSON objects with Secret data/stringData redacted, with namespace filtering, label selectors and pagination."
    )]
    async fn list_resources(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<ListResourcesParams>,
    ) -> Result<String, McpToolError> {
        let identity = client_identity(&peer);
        let result = self.list_resources_inner(&identity, &params).await;
        self.audit(
            &identity,
            "list_resources",
            Some(&params.context),
            params.namespace.as_deref(),
            Some(&params.resource),
            None,
            &result,
        )
        .await;
        result
    }

    async fn list_resources_inner(
        &self,
        identity: &ClientIdentity,
        params: &ListResourcesParams,
    ) -> Result<String, McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        let now = now_unix();
        let context_policy = readable_context_policy(&policy, &params.context, now)?;
        let def = resource_def_by_plural(&params.resource).ok_or_else(|| {
            format!(
                "unsupported resource `{}`; use a built-in plural such as pods, deployments, services, nodes, events or secrets",
                params.resource
            )
        })?;
        let limit = params
            .limit
            .unwrap_or(DEFAULT_LIST_LIMIT)
            .clamp(1, MAX_LIST_LIMIT);
        let query = RawListQuery {
            label_selector: params.label_selector.clone(),
            limit: Some(limit),
            continue_token: params.continue_token.clone(),
            ..RawListQuery::default()
        };
        validate_list_access(
            &context_policy,
            &params.context,
            def,
            params.namespace.as_deref(),
            now,
        )?;
        if def.plural == "namespaces"
            && !context_policy.cluster_resources
            && params.label_selector.is_some()
        {
            // Matching on labels would reveal metadata the name-only projection hides.
            return Err(denied(format!(
                "`label_selector` on namespaces requires reading cluster-scoped resources, which is disabled for context `{}`",
                params.context
            )));
        }
        let found = self.resolve_context(&params.context).await?;
        check_binding(&context_policy, &found)?;
        let client = kubecraft_core::session::connect_verified(
            &params.context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let listed_namespace = params.namespace.clone();
        let hides =
            def.namespaced && params.namespace.is_none() && hides_namespaces(&context_policy);
        if hides && params.continue_token.is_some() {
            return Err(
                "`continue_token` is not available while blocked namespaces are filtered out; pass a namespace"
                    .into(),
            );
        }
        // More readable items exist than were returned.
        let mut more = false;
        let (mut items, continue_token) = if hides {
            // Upstream tokens and page sizes also reflect blocked objects, so the pages are
            // read here and the answer depends on readable items only.
            let mut query = RawListQuery {
                limit: Some(500),
                ..query
            };
            let mut readable = Vec::new();
            let mut pages = 0usize;
            loop {
                let page = list_raw_resources(client.clone(), def, None, &query)
                    .await
                    .map_err(|error| error.to_string())?;
                pages += 1;
                more = take_readable(&mut readable, page.items, &context_policy, now, limit);
                if more || page.continue_token.is_none() {
                    break;
                }
                if pages >= MAX_NAMESPACE_LIST_PAGES {
                    return Err(format!(
                        "listing exceeded {MAX_NAMESPACE_LIST_PAGES} pages; pass a namespace or a narrower `label_selector`"
                    )
                    .into());
                }
                query.continue_token = page.continue_token;
            }
            (readable, None)
        } else if def.namespaced {
            if let Some(namespace) = params.namespace.as_deref() {
                let page = list_raw_resources(client, def, Some(namespace), &query)
                    .await
                    .map_err(|error| error.to_string())?;
                (page.items, page.continue_token)
            } else {
                let page = list_raw_resources(client, def, None, &query)
                    .await
                    .map_err(|error| error.to_string())?;
                (page.items, page.continue_token)
            }
        } else {
            let page = list_raw_resources(client, def, None, &query)
                .await
                .map_err(|error| error.to_string())?;
            (page.items, page.continue_token)
        };
        if def.namespaced && listed_namespace.is_none() {
            // A default readable rule still allows blocking specific namespaces; remove
            // items from namespaces the policy denies before applying the size budget.
            items.retain(|item| {
                item.get("metadata")
                    .and_then(|metadata| metadata.get("namespace"))
                    .and_then(Value::as_str)
                    .is_some_and(|namespace| {
                        context_policy
                            .access_for_namespace(namespace, now)
                            .allows_read()
                    })
            });
        }
        if def.plural == "namespaces" && !context_policy.cluster_resources {
            for item in &mut items {
                project_namespace_name(item);
            }
        }
        let budget = MAX_TOOL_OUTPUT_BYTES.saturating_sub(4096);
        let total = items.len();
        let mut kept = Vec::new();
        let mut estimated = 0usize;
        let mut omitted = 0usize;
        for (index, mut item) in items.drain(..).enumerate() {
            redact_resource(&mut item, def.kind);
            let pretty = serde_json::to_string_pretty(&item)
                .map_err(|error| format!("could not serialize resource item: {error}"))?;
            // Inside the response envelope every line of an item is indented 4 more spaces.
            let size = pretty
                .len()
                .saturating_add(4 * pretty.lines().count())
                .saturating_add(2);
            if size > budget || estimated.saturating_add(size) > budget {
                let keep_first = kept.is_empty()
                    && index == 0
                    && serde_json::to_string_pretty(&json!({
                        "context": params.context,
                        "resource": def.plural,
                        "namespace": listed_namespace,
                        "count": 1,
                        "items": [&item],
                        "continue_token": &continue_token,
                        "truncated": total > 1,
                        "omitted": total.saturating_sub(1),
                    }))
                    .is_ok_and(|candidate| candidate.len() <= MAX_TOOL_OUTPUT_BYTES);
                if !keep_first {
                    omitted = total - index;
                    break;
                }
            }
            estimated = estimated.saturating_add(size);
            kept.push(item);
        }
        let mut truncated = omitted > 0 || more;
        let mut token = if truncated { None } else { continue_token };
        loop {
            let output = json!({
                "context": params.context,
                "resource": def.plural,
                "namespace": listed_namespace,
                "count": kept.len(),
                "items": &kept,
                "continue_token": &token,
                "truncated": truncated,
                "omitted": omitted,
            });
            let text = serde_json::to_string_pretty(&output)
                .map_err(|error| format!("could not serialize the tool result: {error}"))?;
            if text.len() <= MAX_TOOL_OUTPUT_BYTES {
                return Ok(text);
            }
            if !kept.is_empty() {
                kept.pop();
                omitted = omitted.saturating_add(1);
                truncated = true;
                token = None;
                continue;
            }
            return Ok(json_output(&output)?);
        }
    }

    #[tool(
        description = "Get one built-in Kubernetes resource of one context as a JSON object with Secret data/stringData redacted."
    )]
    async fn get_resource(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<GetResourceParams>,
    ) -> Result<String, McpToolError> {
        let identity = client_identity(&peer);
        let result = self.get_resource_inner(&identity, &params).await;
        self.audit(
            &identity,
            "get_resource",
            Some(&params.context),
            params.namespace.as_deref(),
            Some(&params.resource),
            Some(&params.name),
            &result,
        )
        .await;
        result
    }

    async fn get_resource_inner(
        &self,
        identity: &ClientIdentity,
        params: &GetResourceParams,
    ) -> Result<String, McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        let now = now_unix();
        let context_policy = readable_context_policy(&policy, &params.context, now)?;
        let def = resource_def_by_plural(&params.resource)
            .ok_or_else(|| format!("unsupported resource `{}`", params.resource))?;
        validate_identifier("resource name", &params.name)?;
        if let Some(namespace) = params.namespace.as_deref() {
            validate_identifier("namespace", namespace)?;
        }
        if def.namespaced {
            let namespace = params
                .namespace
                .as_deref()
                .ok_or_else(|| format!("a namespace is required to get a {}", def.plural))?;
            require_namespace_level(
                &context_policy,
                &params.context,
                namespace,
                McpMode::ReadOnly,
                "reading",
                now,
            )?;
        } else if params.namespace.is_some() {
            return Err(format!(
                "{} is cluster-scoped and does not take a namespace",
                def.plural
            )
            .into());
        } else {
            require_cluster_read(&context_policy, &params.context, def)?;
        }
        let found = self.resolve_context(&params.context).await?;
        check_binding(&context_policy, &found)?;
        let client = kubecraft_core::session::connect_verified(
            &params.context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let mut object = get_raw_resource(client, def, params.namespace.as_deref(), &params.name)
            .await
            .map_err(|error| error.to_string())?;
        if def.plural == "namespaces" && !context_policy.cluster_resources {
            project_namespace_name(&mut object);
        }
        redact_resource(&mut object, def.kind);
        Ok(json_output(&object)?)
    }

    #[tool(description = "Fetch the trailing log lines of one pod in an MCP-enabled context.")]
    async fn get_pod_logs(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<GetPodLogsParams>,
    ) -> Result<String, McpToolError> {
        let identity = client_identity(&peer);
        let result = self.get_pod_logs_inner(&identity, &params).await;
        self.audit(
            &identity,
            "get_pod_logs",
            Some(&params.context),
            Some(&params.namespace),
            Some("pods"),
            Some(&params.pod),
            &result,
        )
        .await;
        result
    }

    async fn get_pod_logs_inner(
        &self,
        identity: &ClientIdentity,
        params: &GetPodLogsParams,
    ) -> Result<String, McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        let now = now_unix();
        let context_policy = readable_context_policy(&policy, &params.context, now)?;
        if !context_policy.logs {
            return Err(denied(format!(
                "pod logs are disabled for context `{}`; enable the logs safeguard or use the Debug profile in the MCP page of Kubecraft",
                params.context
            )));
        }
        validate_identifier("namespace", &params.namespace)?;
        validate_identifier("pod", &params.pod)?;
        if let Some(container) = params.container.as_deref() {
            validate_identifier("container", container)?;
        }
        require_namespace_level(
            &context_policy,
            &params.context,
            &params.namespace,
            McpMode::ReadOnly,
            "reading pod logs",
            now,
        )?;
        let tail = params
            .tail_lines
            .unwrap_or(DEFAULT_LOG_TAIL)
            .clamp(1, MAX_LOG_TAIL);
        let found = self.resolve_context(&params.context).await?;
        check_binding(&context_policy, &found)?;
        let client = kubecraft_core::session::connect_verified(
            &params.context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let logs = kubecraft_core::logs::fetch_pod_logs_with_client(
            client,
            &params.namespace,
            &params.pod,
            params.container.as_deref(),
            Some(i64::from(tail)),
        )
        .await
        .map_err(|error| error.to_string())?;
        Ok(cap_output(logs))
    }

    #[tool(
        description = "List current pod CPU and memory usage from metrics-server for an MCP-enabled context."
    )]
    async fn list_pod_metrics(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<ListPodMetricsParams>,
    ) -> Result<String, McpToolError> {
        let identity = client_identity(&peer);
        let result = self.list_pod_metrics_inner(&identity, &params).await;
        self.audit(
            &identity,
            "list_pod_metrics",
            Some(&params.context),
            params.namespace.as_deref(),
            Some("pods"),
            None,
            &result,
        )
        .await;
        result
    }

    async fn list_pod_metrics_inner(
        &self,
        identity: &ClientIdentity,
        params: &ListPodMetricsParams,
    ) -> Result<String, McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        let now = now_unix();
        let context_policy = readable_context_policy(&policy, &params.context, now)?;
        if let Some(namespace) = params.namespace.as_deref() {
            validate_identifier("namespace", namespace)?;
            require_namespace_level(
                &context_policy,
                &params.context,
                namespace,
                McpMode::ReadOnly,
                "reading metrics",
                now,
            )?;
        }
        let found = self.resolve_context(&params.context).await?;
        check_binding(&context_policy, &found)?;
        let client = kubecraft_core::session::connect_verified(
            &params.context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let allowed_all = context_policy.effective_default_mode(now).allows_read();
        let namespaces: Vec<Option<String>> = match params.namespace.as_deref() {
            Some(namespace) => vec![Some(namespace.to_owned())],
            None if allowed_all => vec![None],
            None => readable_namespace_names(client.clone(), &context_policy, now)
                .await?
                .into_iter()
                .map(Some)
                .collect(),
        };
        if namespaces.is_empty() {
            return Err(denied(format!(
                "context `{}` has no readable namespace rules for metrics",
                params.context
            )));
        }
        if namespaces.len() > MAX_METRICS_NAMESPACES {
            return Err(format!(
                "list_pod_metrics can query at most {MAX_METRICS_NAMESPACES} namespaces per call; pass an explicit namespace or narrow the allowlist"
            )
            .into());
        }
        let mut samples = Vec::new();
        let mut namespace_errors = Vec::new();
        let mut metrics_truncated = false;
        let mut page_cap_hit = false;
        let mut sample_cap_hit = false;
        let mut pages_fetched = 0usize;
        'namespaces: for namespace in &namespaces {
            let mut continue_token: Option<String> = None;
            loop {
                let remaining = MAX_METRICS_SAMPLES.saturating_sub(samples.len());
                if remaining == 0 {
                    metrics_truncated = true;
                    sample_cap_hit = true;
                    break 'namespaces;
                }
                if pages_fetched >= 100 {
                    metrics_truncated = true;
                    page_cap_hit = true;
                    break 'namespaces;
                }
                pages_fetched += 1;
                match kubecraft_core::metrics::fetch_pod_metrics_page_with_client(
                    client.clone(),
                    namespace.as_deref(),
                    // A cluster-wide page can hold many blocked samples, so its size does
                    // not shrink with the remaining budget.
                    Some(match namespace {
                        Some(_) => remaining + 1,
                        None => MAX_METRICS_SAMPLES + 1,
                    } as u32),
                    continue_token.as_deref(),
                )
                .await
                {
                    Ok(page) => {
                        let next_token = page.continue_token;
                        // Blocked samples must not consume the cap, or readable
                        // namespaces on later pages would never be returned.
                        let readable: Vec<_> = page
                            .samples
                            .into_iter()
                            .filter(|sample| {
                                metric_sample_readable(
                                    sample.namespace.as_deref(),
                                    params.namespace.as_deref(),
                                    &context_policy,
                                    now,
                                )
                            })
                            .collect();
                        if readable.len() > remaining {
                            samples.extend(readable.into_iter().take(remaining));
                            metrics_truncated = true;
                            sample_cap_hit = true;
                            break 'namespaces;
                        }
                        samples.extend(readable);
                        match next_token {
                            Some(token) => {
                                if samples.len() >= MAX_METRICS_SAMPLES {
                                    metrics_truncated = true;
                                    sample_cap_hit = true;
                                    break 'namespaces;
                                }
                                continue_token = Some(token);
                            }
                            None => break,
                        }
                    }
                    Err(error) => {
                        namespace_errors.push(format!(
                            "{}: {error}",
                            namespace.as_deref().unwrap_or("all namespaces")
                        ));
                        break;
                    }
                }
            }
        }
        if metrics_truncated {
            let message = if sample_cap_hit {
                format!(
                    "metrics truncated to {MAX_METRICS_SAMPLES} pod samples; pass a namespace filter for a narrower view"
                )
            } else {
                debug_assert!(page_cap_hit);
                format!(
                    "metrics truncated after {pages_fetched} pages; pass a namespace filter for a narrower view"
                )
            };
            namespace_errors.push(message);
        }
        samples.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
        let mut partial_pods = 0usize;
        let mut unavailable_pods = 0usize;
        let entries: Vec<Value> = samples
            .into_iter()
            .map(|sample| {
                if sample.is_partial() {
                    partial_pods += 1;
                } else if sample.is_unavailable() {
                    unavailable_pods += 1;
                }
                json!({
                    "name": sample.name,
                    "namespace": sample.namespace,
                    "cpu_millicores": sample.cpu_millicores,
                    "memory_bytes": sample.memory_bytes,
                    "dropped_containers": sample.dropped_containers,
                })
            })
            .collect();
        if partial_pods > 0 {
            namespace_errors.push(format!(
                "partial pod metrics for {partial_pods} pod(s): some container usage entries could not be parsed"
            ));
        }
        if unavailable_pods > 0 {
            namespace_errors.push(format!(
                "metrics unavailable for {unavailable_pods} pod(s): no usage reported"
            ));
        }
        Ok(json_output(&json!({
            "samples": entries,
            "errors": namespace_errors,
        }))?)
    }

    #[tool(
        description = "Create or replace one namespaced Kubernetes resource using the supplied JSON/YAML manifest. Requires Modify or Full access; may ask for interactive approval."
    )]
    async fn apply_resource(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<ApplyResourceParams>,
    ) -> Result<String, McpToolError> {
        let identity = client_identity(&peer);
        let result = self.apply_resource_inner(&identity, &params).await;
        self.audit(
            &identity,
            "apply_resource",
            Some(&params.context),
            params.namespace.as_deref(),
            Some(&params.resource),
            Some(&params.name),
            &result,
        )
        .await;
        result
    }

    async fn apply_resource_inner(
        &self,
        identity: &ClientIdentity,
        params: &ApplyResourceParams,
    ) -> Result<String, McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        let now = now_unix();
        let context_policy = readable_context_policy(&policy, &params.context, now)?;
        let def = resource_def_by_plural(&params.resource)
            .ok_or_else(|| format!("unsupported resource `{}`", params.resource))?;
        let namespace = namespaced_write_target(
            &context_policy,
            &params.context,
            def,
            params.namespace.as_deref(),
            &params.name,
            McpMode::Modify,
            "modifying",
            now,
        )?;
        validate_identifier("resource name", &params.name)?;
        validate_manifest_limits(&params.manifest)?;
        let manifest = manifest::parse(&params.manifest, &MANIFEST_LIMITS)
            .map_err(|error| format!("invalid YAML/JSON manifest: {error}"))?;
        if !manifest.is_object() {
            return Err("the resource manifest must be a YAML/JSON object".into());
        }
        if let Some(kind) = manifest.get("kind").and_then(Value::as_str)
            && kind != def.kind
        {
            return Err(format!(
                "manifest kind `{kind}` does not match resource `{}`",
                def.plural
            )
            .into());
        }
        let found = self.resolve_context(&params.context).await?;
        check_binding(&context_policy, &found)?;
        let client = kubecraft_core::session::connect_verified(
            &params.context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let existing = get_raw_resource_opt(client.clone(), def, Some(namespace), &params.name)
            .await
            .map_err(|error| error.to_string())?;
        let approved_state = existing.as_ref().map(resource_state);
        if approved_state
            .as_ref()
            .is_some_and(|state| state.uid.is_none() || state.resource_version.is_none())
        {
            return Err(
                "the resource has no uid or resourceVersion; cannot safely replace it".into(),
            );
        }
        let expected_uid = approved_state.as_ref().and_then(|state| state.uid.clone());
        let expected_resource_version = approved_state
            .as_ref()
            .and_then(|state| state.resource_version.clone());
        // The preview must describe the object that is actually sent.
        let mut manifest = kubecraft_core::actions::normalize_apply_manifest(
            def,
            Some(namespace),
            &params.name,
            manifest,
            expected_resource_version.is_none(),
        )
        .map_err(|error| error.to_string())?;
        kubecraft_core::mcp::strip_last_applied(&mut manifest);
        let secret_write = def.kind == "Secret";
        if secret_write {
            validate_secret_fields(&manifest)?;
        }
        let (old_for_diff, desired_for_diff) = if secret_write {
            (
                secret_diff_preview(existing.as_ref(), Some(&manifest), false),
                secret_diff_preview(Some(&manifest), existing.as_ref(), true)
                    .unwrap_or(Value::Null),
            )
        } else {
            let mut desired = manifest.clone();
            redact_resource(&mut desired, def.kind);
            let mut old = existing.clone();
            if let Some(old) = old.as_mut() {
                redact_resource(old, def.kind);
            }
            (old, desired)
        };
        let action = if existing.is_some() {
            ApprovalAction::Modify
        } else {
            ApprovalAction::Create
        };
        let diff = build_diff(old_for_diff.as_ref(), &desired_for_diff);
        let mut client = client;
        let needs_approval = context_policy.confirm_writes || secret_write;
        if needs_approval {
            self.request_approval(
                identity,
                ApprovalPrompt {
                    namespace: Some(namespace),
                    tool: "apply_resource",
                    context: &params.context,
                    resource: Some(def.plural),
                    name: Some(&params.name),
                    action,
                    replicas: None,
                    command: None,
                    remote_port: None,
                    details: ApprovalDetails::default(),
                    diff,
                },
            )
            .await?;
            let fresh_client = self
                .authorize_write(
                    identity,
                    &params.context,
                    namespace,
                    McpMode::Modify,
                    "modifying",
                )
                .await?;
            let current =
                get_raw_resource_opt(fresh_client.clone(), def, Some(namespace), &params.name)
                    .await
                    .map_err(|error| error.to_string())?;
            let current_state = current.as_ref().map(resource_state);
            if current_state != approved_state {
                return Err(changed_during_approval(def.plural, namespace, &params.name));
            }
            client = fresh_client;
        }
        self.confirm_write_allowed(
            identity,
            &WriteCheck {
                context: &params.context,
                namespace,
                server: found.info.server.as_deref(),
                required: McpMode::Modify,
                verb: "modifying",
                safeguard: None,
                approved: needs_approval,
            },
        )
        .await?;
        let outcome = kubecraft_core::actions::apply_raw_resource_with_client(
            client,
            def,
            Some(namespace),
            &params.name,
            manifest,
            expected_uid.as_deref(),
            expected_resource_version.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let mut object = outcome.object;
        redact_resource(&mut object, def.kind);
        Ok(json_output(&json!({
            "context": params.context,
            "resource": def.plural,
            "namespace": namespace,
            "name": params.name,
            "action": if outcome.created { "created" } else { "replaced" },
            "object": object,
        }))?)
    }

    #[tool(
        description = "Delete one namespaced Kubernetes resource. Requires Full access; always asks for interactive approval."
    )]
    async fn delete_resource(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<DeleteResourceParams>,
    ) -> Result<String, McpToolError> {
        let identity = client_identity(&peer);
        let result = self.delete_resource_inner(&identity, &params).await;
        self.audit(
            &identity,
            "delete_resource",
            Some(&params.context),
            params.namespace.as_deref(),
            Some(&params.resource),
            Some(&params.name),
            &result,
        )
        .await;
        result
    }

    async fn delete_resource_inner(
        &self,
        identity: &ClientIdentity,
        params: &DeleteResourceParams,
    ) -> Result<String, McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        let now = now_unix();
        let context_policy = readable_context_policy(&policy, &params.context, now)?;
        let def = resource_def_by_plural(&params.resource)
            .ok_or_else(|| format!("unsupported resource `{}`", params.resource))?;
        let namespace = namespaced_write_target(
            &context_policy,
            &params.context,
            def,
            params.namespace.as_deref(),
            &params.name,
            McpMode::Full,
            "deleting",
            now,
        )?;
        validate_identifier("resource name", &params.name)?;
        let found = self.resolve_context(&params.context).await?;
        check_binding(&context_policy, &found)?;
        let client = kubecraft_core::session::connect_verified(
            &params.context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let existing = get_raw_resource_opt(client, def, Some(namespace), &params.name)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                format!(
                    "{} `{namespace}/{}` was not found; nothing to approve for deletion",
                    def.plural, params.name
                )
            })?;
        let approved_state = resource_state(&existing);
        if approved_state.uid.is_none() || approved_state.resource_version.is_none() {
            // Without both, Kubernetes could not refuse deleting a recreated object.
            return Err(
                "the resource has no UID or resourceVersion; cannot safely delete it".into(),
            );
        }
        self.request_approval(
            identity,
            ApprovalPrompt {
                namespace: Some(namespace),
                tool: "delete_resource",
                context: &params.context,
                resource: Some(def.plural),
                name: Some(&params.name),
                action: ApprovalAction::Delete,
                replicas: None,
                command: None,
                remote_port: None,
                details: ApprovalDetails::default(),
                diff: None,
            },
        )
        .await?;
        let fresh_client = self
            .authorize_write(
                identity,
                &params.context,
                namespace,
                McpMode::Full,
                "deleting",
            )
            .await?;
        let current =
            get_raw_resource_opt(fresh_client.clone(), def, Some(namespace), &params.name)
                .await
                .map_err(|error| error.to_string())?;
        let current_state = current.as_ref().map(resource_state);
        if current_state.as_ref() != Some(&approved_state) {
            return Err(changed_during_approval(def.plural, namespace, &params.name));
        }
        self.confirm_write_allowed(
            identity,
            &WriteCheck {
                context: &params.context,
                namespace,
                server: found.info.server.as_deref(),
                required: McpMode::Full,
                verb: "deleting",
                safeguard: None,
                approved: true,
            },
        )
        .await?;
        kubecraft_core::actions::delete_raw_resource_with_client(
            fresh_client,
            def,
            Some(namespace),
            &params.name,
            approved_state.uid.as_deref(),
            approved_state.resource_version.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        Ok(json_output(&json!({
            "context": params.context,
            "resource": def.plural,
            "namespace": namespace,
            "name": params.name,
            "action": "deleted",
        }))?)
    }

    #[tool(
        description = "Scale a namespaced workload such as a Deployment or StatefulSet. Requires Modify or Full access; may ask for interactive approval."
    )]
    async fn scale_resource(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<ScaleResourceParams>,
    ) -> Result<String, McpToolError> {
        let identity = client_identity(&peer);
        let result = self.scale_resource_inner(&identity, &params).await;
        self.audit(
            &identity,
            "scale_resource",
            Some(&params.context),
            Some(&params.namespace),
            Some(&params.resource),
            Some(&params.name),
            &result,
        )
        .await;
        result
    }

    async fn scale_resource_inner(
        &self,
        identity: &ClientIdentity,
        params: &ScaleResourceParams,
    ) -> Result<String, McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        let now = now_unix();
        let context_policy = readable_context_policy(&policy, &params.context, now)?;
        let def = resource_def_by_plural(&params.resource)
            .ok_or_else(|| format!("unsupported resource `{}`", params.resource))?;
        let namespace = namespaced_write_target(
            &context_policy,
            &params.context,
            def,
            Some(&params.namespace),
            &params.name,
            McpMode::Modify,
            "modifying",
            now,
        )?;
        validate_identifier("resource name", &params.name)?;
        if !matches!(
            def.kind,
            "Deployment" | "StatefulSet" | "ReplicaSet" | "ReplicationController"
        ) {
            return Err(format!("resource `{}` cannot be scaled through MCP", def.plural).into());
        }
        if params.replicas < 0 {
            return Err("replicas must be zero or greater".into());
        }
        let found = self.resolve_context(&params.context).await?;
        check_binding(&context_policy, &found)?;
        let client = kubecraft_core::session::connect_verified(
            &params.context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let existing = get_raw_resource_opt(client.clone(), def, Some(namespace), &params.name)
            .await
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                format!(
                    "{} `{namespace}/{}` was not found; nothing to approve for scaling",
                    def.plural, params.name
                )
            })?;
        let approved_state = resource_state(&existing);
        if approved_state.uid.is_none() || approved_state.resource_version.is_none() {
            return Err(
                "the resource has no uid or resourceVersion; cannot safely scale it".into(),
            );
        }
        let old_replicas = existing.pointer("/spec/replicas").and_then(Value::as_i64);
        let diff = Some(match old_replicas {
            Some(old) => format!("- replicas: {old}\n+ replicas: {}", params.replicas),
            None => format!("+ replicas: {}", params.replicas),
        })
        .map(|text| ApprovalDiff {
            text,
            truncated: false,
        });
        let mut client = client;
        let needs_approval = context_policy.confirm_writes;
        if needs_approval {
            self.request_approval(
                identity,
                ApprovalPrompt {
                    namespace: Some(namespace),
                    tool: "scale_resource",
                    context: &params.context,
                    resource: Some(def.plural),
                    name: Some(&params.name),
                    action: ApprovalAction::Scale,
                    replicas: Some(params.replicas),
                    command: None,
                    remote_port: None,
                    details: ApprovalDetails::default(),
                    diff,
                },
            )
            .await?;
            let fresh_client = self
                .authorize_write(
                    identity,
                    &params.context,
                    namespace,
                    McpMode::Modify,
                    "modifying",
                )
                .await?;
            let current =
                get_raw_resource_opt(fresh_client.clone(), def, Some(namespace), &params.name)
                    .await
                    .map_err(|error| error.to_string())?;
            let current_state = current.as_ref().map(resource_state);
            if current_state.as_ref() != Some(&approved_state) {
                return Err(changed_during_approval(def.plural, namespace, &params.name));
            }
            client = fresh_client;
        }
        self.confirm_write_allowed(
            identity,
            &WriteCheck {
                context: &params.context,
                namespace,
                server: found.info.server.as_deref(),
                required: McpMode::Modify,
                verb: "modifying",
                safeguard: None,
                approved: needs_approval,
            },
        )
        .await?;
        kubecraft_core::actions::scale_raw_resource_with_client(
            client,
            def,
            Some(namespace),
            &params.name,
            params.replicas,
            approved_state.uid.as_deref(),
            approved_state.resource_version.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        Ok(json_output(&json!({
            "context": params.context,
            "resource": def.plural,
            "namespace": namespace,
            "name": params.name,
            "replicas": params.replicas,
            "action": "scaled",
        }))?)
    }

    #[tool(
        description = "Run one non-interactive command in a pod container. Requires Modify or Full access, the exec safeguard, and always asks for interactive approval."
    )]
    async fn exec_pod(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<ExecPodParams>,
    ) -> Result<String, McpToolError> {
        let identity = client_identity(&peer);
        let result = self.exec_pod_inner(&identity, &params).await;
        self.audit(
            &identity,
            "exec_pod",
            Some(&params.context),
            Some(&params.namespace),
            Some("pods"),
            Some(&params.pod),
            &result,
        )
        .await;
        result
    }

    async fn exec_pod_inner(
        &self,
        identity: &ClientIdentity,
        params: &ExecPodParams,
    ) -> Result<String, McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        let now = now_unix();
        let context_policy = readable_context_policy(&policy, &params.context, now)?;
        require_safeguard(&context_policy, &params.context, Safeguard::Exec)?;
        validate_identifier("namespace", &params.namespace)?;
        validate_identifier("pod", &params.pod)?;
        if let Some(container) = params.container.as_deref() {
            validate_identifier("container", container)?;
        }
        validate_command(&params.command)?;
        require_namespace_level(
            &context_policy,
            &params.context,
            &params.namespace,
            McpMode::Modify,
            "exec",
            now,
        )?;
        let found = self.resolve_context(&params.context).await?;
        check_binding(&context_policy, &found)?;
        let pod_def = resource_def_by_plural("pods")
            .ok_or_else(|| "pods resource definition missing".to_owned())?;
        let client = kubecraft_core::session::connect_verified(
            &params.context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let pod = get_raw_resource_opt(
            client.clone(),
            pod_def,
            Some(&params.namespace),
            &params.pod,
        )
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| {
            format!(
                "pod `{}/{}` was not found; nothing to approve for exec",
                params.namespace, params.pod
            )
        })?;
        let approved_uid = resource_uid(&pod)
            .ok_or_else(|| "the pod has no UID; cannot safely execute a command".to_owned())?;
        let container = exec_container(params.container.as_deref(), &pod)?;
        self.request_approval(
            identity,
            ApprovalPrompt {
                namespace: Some(&params.namespace),
                tool: "exec_pod",
                context: &params.context,
                resource: Some("pods"),
                name: Some(&params.pod),
                action: ApprovalAction::Exec,
                replicas: None,
                command: Some(params.command.clone()),
                remote_port: None,
                details: ApprovalDetails {
                    container: Some(container.clone()),
                    ..ApprovalDetails::default()
                },
                diff: None,
            },
        )
        .await?;
        let client = self
            .authorize_write(
                identity,
                &params.context,
                &params.namespace,
                McpMode::Modify,
                "exec",
            )
            .await?;
        verify_resource_uid(
            &client,
            pod_def,
            &params.namespace,
            &params.pod,
            &approved_uid,
        )
        .await?;
        self.confirm_write_allowed(
            identity,
            &WriteCheck {
                context: &params.context,
                namespace: &params.namespace,
                server: found.info.server.as_deref(),
                required: McpMode::Modify,
                verb: "exec",
                safeguard: Some(Safeguard::Exec),
                approved: true,
            },
        )
        .await?;
        let output = kubecraft_core::exec::exec_once_with_client(
            client,
            &params.namespace,
            &params.pod,
            Some(&container),
            params.command.clone(),
        )
        .await
        .map_err(|error| error.to_string())?;
        Ok(cap_output(output))
    }

    #[tool(
        description = "Open a local 127.0.0.1 port-forward to a pod or service. Requires Modify or Full access, the port-forward safeguard, and always asks for interactive approval."
    )]
    async fn port_forward(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<PortForwardParams>,
    ) -> Result<String, McpToolError> {
        let identity = client_identity(&peer);
        let result = self.port_forward_inner(&identity, &params).await;
        self.audit(
            &identity,
            "port_forward",
            Some(&params.context),
            Some(&params.namespace),
            Some(&params.target_kind),
            Some(&params.name),
            &result,
        )
        .await;
        result
    }

    async fn port_forward_inner(
        &self,
        identity: &ClientIdentity,
        params: &PortForwardParams,
    ) -> Result<String, McpToolError> {
        let policy = self.policy_for_client(identity).await?;
        let now = now_unix();
        let context_policy = readable_context_policy(&policy, &params.context, now)?;
        require_safeguard(&context_policy, &params.context, Safeguard::PortForward)?;
        validate_identifier("namespace", &params.namespace)?;
        validate_identifier("target name", &params.name)?;
        if params.remote_port == 0 {
            return Err("remote_port must be between 1 and 65535".into());
        }
        if params.local_port == Some(0) {
            return Err("local_port must be between 1 and 65535".into());
        }
        require_namespace_level(
            &context_policy,
            &params.context,
            &params.namespace,
            McpMode::Modify,
            "port-forwarding",
            now,
        )?;
        let target = match params.target_kind.as_str() {
            "pod" => PortForwardTarget::Pod {
                name: params.name.clone(),
            },
            "service" => PortForwardTarget::Service {
                name: params.name.clone(),
            },
            other => {
                return Err(
                    format!("unsupported target_kind `{other}`; use `pod` or `service`").into(),
                );
            }
        };
        // Refuse before asking the user to approve; the cap is enforced again on insert.
        let active = self
            .forwards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        if active >= MAX_PORT_FORWARDS {
            return Err(too_many_port_forwards());
        }
        let found = self.resolve_context(&params.context).await?;
        check_binding(&context_policy, &found)?;
        let spec = PortForwardSpec {
            context: params.context.clone(),
            kubeconfig: found.kubeconfig.clone(),
            namespace: params.namespace.clone(),
            target,
            remote_port: params.remote_port,
            local_port: params.local_port,
            auto_start: true,
            http_port_hint: None,
            https_port_hint: None,
        };
        let client = kubecraft_core::session::connect_verified(
            &params.context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let resolved = kubecraft_core::portforward::resolve_port_forward_target(&client, &spec)
            .await
            .map_err(|error| error.to_string())?;
        let target_uid = resolved.target_uid.clone().ok_or_else(|| {
            "the port-forward target has no UID; cannot safely approve it".to_owned()
        })?;
        let pod_uid = resolved.pod_uid.clone().ok_or_else(|| {
            "the resolved port-forward pod has no UID; cannot safely approve it".to_owned()
        })?;
        self.request_approval(
            identity,
            ApprovalPrompt {
                namespace: Some(&params.namespace),
                tool: "port_forward",
                context: &params.context,
                resource: Some(&params.target_kind),
                name: Some(&params.name),
                action: ApprovalAction::PortForward,
                replicas: None,
                command: None,
                remote_port: Some(params.remote_port),
                details: ApprovalDetails {
                    container: None,
                    resolved_pod: Some(resolved.pod.clone()),
                    pod_port: Some(resolved.port),
                    local_port: params.local_port,
                },
                diff: None,
            },
        )
        .await?;
        let client = self
            .authorize_write(
                identity,
                &params.context,
                &params.namespace,
                McpMode::Modify,
                "port-forwarding",
            )
            .await?;
        let pod_def = resource_def_by_plural("pods")
            .ok_or_else(|| "pods resource definition missing".to_owned())?;
        verify_resource_uid(&client, pod_def, &params.namespace, &resolved.pod, &pod_uid).await?;
        if params.target_kind == "service" {
            let service_def = resource_def_by_plural("services")
                .ok_or_else(|| "services resource definition missing".to_owned())?;
            verify_resource_uid(
                &client,
                service_def,
                &params.namespace,
                &params.name,
                &target_uid,
            )
            .await?;
        }
        self.confirm_write_allowed(
            identity,
            &WriteCheck {
                context: &params.context,
                namespace: &params.namespace,
                server: found.info.server.as_deref(),
                required: McpMode::Modify,
                verb: "port-forwarding",
                safeguard: Some(Safeguard::PortForward),
                approved: true,
            },
        )
        .await?;
        let id = new_approval_id();
        let (stop_tx, stop_rx) = watch::channel(false);
        {
            let mut forwards = self
                .forwards
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if forwards.len() >= MAX_PORT_FORWARDS {
                return Err(too_many_port_forwards());
            }
            forwards.insert(
                id.clone(),
                ForwardEntry {
                    client: identity.name.clone(),
                    stop: stop_tx.clone(),
                },
            );
        }
        let (started_tx, started_rx) = oneshot::channel();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));
        let notify_tx = Arc::clone(&started_tx);
        let forwards_cleanup = Arc::clone(&self.forwards);
        let task_id = id.clone();
        let monitor = tokio::spawn(stop_revoked_port_forward(
            self.clone(),
            identity.clone(),
            params.context.clone(),
            params.namespace.clone(),
            found.info.server.clone(),
            stop_tx.clone(),
        ));
        let spec = pin_to_approved_pod(spec, &resolved);
        tokio::spawn(async move {
            kubecraft_core::portforward::run_port_forward_with_client_resolved(
                spec,
                client,
                resolved,
                stop_rx,
                move |event| match event {
                    PortForwardEvent::Started {
                        local_port,
                        pod,
                        pod_port,
                    } => {
                        if let Ok(mut guard) = notify_tx.lock()
                            && let Some(tx) = guard.take()
                        {
                            let _ = tx.send(Ok((local_port, pod, pod_port)));
                        }
                    }
                    PortForwardEvent::Failed(message) | PortForwardEvent::Stopped(message) => {
                        if let Ok(mut guard) = notify_tx.lock()
                            && let Some(tx) = guard.take()
                        {
                            let _ = tx.send(Err(message));
                        }
                    }
                    PortForwardEvent::ConnectionFailed(_)
                    | PortForwardEvent::ConnectionSucceeded { .. } => {}
                },
            )
            .await;
            monitor.abort();
            let mut forwards = forwards_cleanup
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            forwards.remove(&task_id);
        });
        let started = match tokio::time::timeout(PORT_FORWARD_START_TIMEOUT, started_rx).await {
            Ok(Ok(Ok(started))) => started,
            Ok(Ok(Err(message))) => {
                self.remove_port_forward(&id);
                return Err(format!("port-forward failed: {message}").into());
            }
            Ok(Err(_)) => {
                self.remove_port_forward(&id);
                return Err("port-forward task stopped before starting".into());
            }
            Err(_) => {
                let _ = stop_tx.send(true);
                self.remove_port_forward(&id);
                return Err("port-forward timed out before the local listener started".into());
            }
        };
        let (local_port, pod, pod_port) = started;
        Ok(json_output(&json!({
            "id": id,
            "context": params.context,
            "namespace": params.namespace,
            "target_kind": params.target_kind,
            "target": params.name,
            "local_port": local_port,
            "resolved_pod": pod,
            "pod_port": pod_port,
        }))?)
    }

    #[tool(description = "Stop a port-forward opened by this MCP client.")]
    async fn stop_port_forward(
        &self,
        peer: Peer<RoleServer>,
        Parameters(params): Parameters<StopPortForwardParams>,
    ) -> Result<String, McpToolError> {
        let identity = client_identity(&peer);
        let result = self.stop_port_forward_inner(&identity, &params).await;
        self.audit(
            &identity,
            "stop_port_forward",
            None,
            None,
            None,
            Some(&params.id),
            &result,
        )
        .await;
        result
    }

    async fn stop_port_forward_inner(
        &self,
        identity: &ClientIdentity,
        params: &StopPortForwardParams,
    ) -> Result<String, McpToolError> {
        self.policy_for_client(identity).await?;
        let entry = {
            let mut forwards = self
                .forwards
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match forwards.get(&params.id) {
                Some(entry) if entry.client == identity.name => forwards.remove(&params.id),
                Some(_) => {
                    return Err(denied(format!(
                        "port-forward `{}` belongs to another client",
                        params.id
                    )));
                }
                None => None,
            }
        };
        let Some(entry) = entry else {
            return Err(format!("no active port-forward with id `{}`", params.id).into());
        };
        let _ = entry.stop.send(true);
        Ok(json_output(&json!({
            "id": params.id,
            "action": "stopped",
        }))?)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for KubecraftMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "kubecraft",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Kubecraft exposes Kubernetes tools for contexts enabled on the MCP page of the desktop app. Pass an explicit context to every tool call. Access is denied by default; namespace rules choose Disabled, read-only, Modify (create/update/patch/scale) or Full (also delete), with optional write expiry and interactive approvals shown in the Kubecraft Activity tab. Secret data and stringData values are always redacted; pod logs, ConfigMap data and other fields are returned as-is. Responses are size-limited.",
            )
    }
}

fn too_many_port_forwards() -> McpToolError {
    format!("too many active MCP port-forwards (maximum {MAX_PORT_FORWARDS})").into()
}

fn mode_name(mode: McpMode) -> &'static str {
    match mode {
        McpMode::Disabled => "disabled",
        McpMode::ReadOnly => "read-only",
        McpMode::Modify | McpMode::Full => "read-write",
    }
}

async fn read_policy() -> Result<McpPolicy, String> {
    tokio::task::spawn_blocking(load_policy)
        .await
        .map_err(|error| format!("MCP policy task failed: {error}"))?
        .map_err(|error| format!("could not read the MCP policy: {error}"))
}

/// Whether the current policy still grants an open port-forward.
fn port_forward_still_allowed(
    policy: &McpPolicy,
    client: &str,
    context: &str,
    namespace: &str,
    server: Option<&str>,
    now: i64,
) -> bool {
    let context_policy = policy.policy_for(context);
    !policy.is_client_blocked(client)
        && context_policy.enabled
        && context_policy.allow_port_forward
        && context_policy.server_matches(server)
        && context_policy
            .access_for_namespace(namespace, now)
            .allows_modify()
}

/// Stops an open port-forward once its access is revoked or expires. An unreadable policy
/// also stops it, as does a kubeconfig context that is gone or points to another server,
/// like every other tool call.
async fn stop_revoked_port_forward(
    mcp: KubecraftMcp,
    client: ClientIdentity,
    context: String,
    namespace: String,
    server: Option<String>,
    stop: watch::Sender<bool>,
) {
    loop {
        tokio::time::sleep(PORT_FORWARD_POLICY_INTERVAL).await;
        let bound = mcp
            .resolve_context(&context)
            .await
            .is_ok_and(|found| found.info.server == server);
        let allowed = bound
            && read_policy().await.is_ok_and(|policy| {
                port_forward_still_allowed(
                    &policy,
                    &client.name,
                    &context,
                    &namespace,
                    server.as_deref(),
                    now_unix(),
                )
            });
        if !allowed {
            eprintln!(
                "kubecraft mcp: stopping a port-forward in `{context}/{namespace}`: access was revoked or expired"
            );
            let _ = stop.send(true);
            return;
        }
    }
}

fn readable_context_policy(
    policy: &McpPolicy,
    context: &str,
    now: i64,
) -> Result<ContextPolicy, McpToolError> {
    let context_policy = policy.policy_for(context);
    if !context_policy.enabled || !context_policy.has_any_access_at(now) {
        return Err(denied(format!(
            "context `{context}` is disabled for MCP; enable access for it on the MCP page of Kubecraft"
        )));
    }
    Ok(context_policy)
}

fn check_binding(policy: &ContextPolicy, context: &McpContext) -> Result<(), McpToolError> {
    if policy.server_matches(context.info.server.as_deref()) {
        Ok(())
    } else {
        Err(denied(format!(
            "context `{}` server does not match the server recorded in the MCP policy; re-apply access in the MCP page of Kubecraft",
            context.info.name
        )))
    }
}

/// Opt-in switches that guard tools on top of the namespace level.
#[derive(Clone, Copy)]
enum Safeguard {
    Exec,
    PortForward,
}

fn require_safeguard(
    policy: &ContextPolicy,
    context: &str,
    safeguard: Safeguard,
) -> Result<(), McpToolError> {
    let (enabled, name) = match safeguard {
        Safeguard::Exec => (policy.allow_exec, "exec"),
        Safeguard::PortForward => (policy.allow_port_forward, "port-forward"),
    };
    if enabled {
        return Ok(());
    }
    Err(denied(format!(
        "{name} is disabled for context `{context}`; enable the {name} safeguard in the MCP page of Kubecraft"
    )))
}

/// What a guarded call is about to do, checked against the policy right before the write.
struct WriteCheck<'a> {
    context: &'a str,
    namespace: &'a str,
    /// Server the call was authorized for when it started.
    server: Option<&'a str>,
    required: McpMode,
    verb: &'a str,
    safeguard: Option<Safeguard>,
    /// Whether the user approved this call.
    approved: bool,
}

fn check_write_allowed(
    policy: &McpPolicy,
    check: &WriteCheck<'_>,
    now: i64,
) -> Result<(), McpToolError> {
    let context_policy = readable_context_policy(policy, check.context, now)?;
    if !context_policy.server_matches(check.server) {
        return Err(denied(format!(
            "the MCP policy of context `{}` was bound to another server during the call; request the operation again",
            check.context
        )));
    }
    if let Some(safeguard) = check.safeguard {
        require_safeguard(&context_policy, check.context, safeguard)?;
    }
    require_namespace_level(
        &context_policy,
        check.context,
        check.namespace,
        check.required,
        check.verb,
        now,
    )?;
    if context_policy.confirm_writes && !check.approved {
        return Err(denied(format!(
            "context `{}` now requires approval for modifications; request the operation again",
            check.context
        )));
    }
    Ok(())
}

fn require_namespace_level(
    policy: &ContextPolicy,
    context: &str,
    namespace: &str,
    required: McpMode,
    verb: &str,
    now: i64,
) -> Result<McpMode, McpToolError> {
    let level = policy.access_for_namespace(namespace, now);
    let allowed = match required {
        McpMode::Disabled => true,
        McpMode::ReadOnly => level.allows_read(),
        McpMode::Modify => level.allows_modify(),
        McpMode::Full => level.allows_delete(),
    };
    if allowed {
        return Ok(level);
    }
    let expiry_hint = if required.is_write() && policy.is_expired_at(now) {
        " (write access expired; renew it in Kubecraft)"
    } else {
        ""
    };
    Err(denied(format!(
        "namespace `{namespace}` in context `{context}` is `{}`; {verb} requires `{}`{expiry_hint}",
        level.as_str(),
        required.as_str()
    )))
}

fn project_namespace_name(item: &mut Value) {
    let name = item
        .get("metadata")
        .and_then(|metadata| metadata.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    *item = match name {
        Some(name) => json!({"metadata": {"name": name}}),
        None => json!({}),
    };
}

fn require_cluster_read(
    policy: &ContextPolicy,
    context: &str,
    def: ResourceDef,
) -> Result<(), McpToolError> {
    // Namespace names are metadata needed to discover readable scopes, even when other
    // cluster-scoped resources are disabled; list/get still project them to name-only.
    if def.plural == "namespaces" {
        return Ok(());
    }
    if !policy.cluster_resources {
        return Err(denied(format!(
            "cluster-scoped resource `{}` is disabled for context `{context}`; enable reading cluster-scoped resources (read-only) in the MCP page of Kubecraft",
            def.plural
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn namespaced_write_target<'a>(
    policy: &ContextPolicy,
    context: &str,
    def: ResourceDef,
    namespace: Option<&'a str>,
    name: &str,
    required: McpMode,
    verb: &str,
    now: i64,
) -> Result<&'a str, McpToolError> {
    if !def.namespaced {
        return Err(denied(format!(
            "{} is cluster-scoped; cluster-scoped resources are read-only for MCP",
            def.plural
        )));
    }
    let namespace =
        namespace.ok_or_else(|| format!("a namespace is required to modify a {}", def.plural))?;
    validate_identifier("namespace", namespace)?;
    let _ = name;
    require_namespace_level(policy, context, namespace, required, verb, now)?;
    Ok(namespace)
}

fn validate_list_access(
    policy: &ContextPolicy,
    context: &str,
    def: ResourceDef,
    namespace: Option<&str>,
    now: i64,
) -> Result<(), McpToolError> {
    if let Some(namespace) = namespace {
        validate_identifier("namespace", namespace)?;
    }
    if def.namespaced {
        if let Some(namespace) = namespace {
            require_namespace_level(
                policy,
                context,
                namespace,
                McpMode::ReadOnly,
                "listing",
                now,
            )?;
        } else if !policy.effective_default_mode(now).allows_read() {
            let allowed: Vec<&str> = policy
                .namespace_rules
                .iter()
                .filter(|rule| rule.mode.allows_read())
                .map(|rule| rule.pattern.as_str())
                .collect();
            return Err(denied(format!(
                "namespace is required for context `{context}` because its default rule is `{}` (readable rules: {})",
                policy.effective_default_mode(now).as_str(),
                if allowed.is_empty() {
                    "none".to_owned()
                } else {
                    allowed.join(", ")
                }
            )));
        }
    } else if namespace.is_some() {
        return Err(format!(
            "{} is cluster-scoped and does not take a namespace",
            def.plural
        )
        .into());
    } else {
        require_cluster_read(policy, context, def)?;
    }
    Ok(())
}

/// A Service forward would follow its selector to pods the approver never saw, so the
/// forward targets the approved pod and port only.
fn pin_to_approved_pod(mut spec: PortForwardSpec, resolved: &ResolvedTarget) -> PortForwardSpec {
    spec.target = PortForwardTarget::Pod {
        name: resolved.pod.clone(),
    };
    spec.remote_port = resolved.port;
    spec
}

/// Whether a readable default rule can still leave items out of a listing.
fn hides_namespaces(policy: &ContextPolicy) -> bool {
    policy
        .namespace_rules
        .iter()
        .any(|rule| !rule.mode.allows_read())
}

/// Appends the readable items of a page, up to `limit`. Returns whether some did not fit.
fn take_readable(
    kept: &mut Vec<Value>,
    page: Vec<Value>,
    policy: &ContextPolicy,
    now: i64,
    limit: u32,
) -> bool {
    for item in page {
        let readable = item
            .pointer("/metadata/namespace")
            .and_then(Value::as_str)
            .is_some_and(|namespace| policy.access_for_namespace(namespace, now).allows_read());
        if !readable {
            continue;
        }
        if kept.len() >= limit as usize {
            return true;
        }
        kept.push(item);
    }
    false
}

/// Whether a pod metrics sample is inside the requested and readable namespaces.
fn metric_sample_readable(
    sample_namespace: Option<&str>,
    requested: Option<&str>,
    policy: &ContextPolicy,
    now: i64,
) -> bool {
    if requested.is_some() && sample_namespace != requested {
        return false;
    }
    match sample_namespace {
        Some(namespace) => policy.access_for_namespace(namespace, now).allows_read(),
        // Pod metrics are namespaced: without one, the namespace rules cannot be applied.
        None => false,
    }
}

async fn readable_namespace_names(
    client: kubecraft_core::Client,
    policy: &ContextPolicy,
    now: i64,
) -> Result<Vec<String>, McpToolError> {
    let mut namespaces = BTreeSet::new();
    let has_wildcard = policy
        .namespace_rules
        .iter()
        .any(|rule| !rule.is_exact() && rule.mode.allows_read());
    for rule in &policy.namespace_rules {
        if rule.is_exact() && rule.mode.allows_read() {
            namespaces.insert(rule.pattern.clone());
        }
    }
    if has_wildcard {
        let def = resource_def_by_plural("namespaces")
            .ok_or_else(|| "namespaces resource definition missing".to_owned())?;
        let mut continue_token: Option<String> = None;
        let mut pages = 0usize;
        loop {
            if pages >= MAX_NAMESPACE_LIST_PAGES {
                if continue_token.is_some() {
                    return Err(format!(
                        "namespace enumeration exceeded {MAX_NAMESPACE_LIST_PAGES} pages; pass an explicit namespace or narrow the namespace rules"
                    )
                    .into());
                }
                break;
            }
            pages += 1;
            let page = list_raw_resources(
                client.clone(),
                def,
                None,
                &RawListQuery {
                    limit: Some(500),
                    continue_token: continue_token.clone(),
                    ..RawListQuery::default()
                },
            )
            .await
            .map_err(|error| error.to_string())?;
            for item in page.items {
                if let Some(name) = item
                    .get("metadata")
                    .and_then(|metadata| metadata.get("name"))
                    .and_then(Value::as_str)
                    && policy.access_for_namespace(name, now).allows_read()
                {
                    namespaces.insert(name.to_owned());
                }
            }
            if namespaces.len() > MAX_METRICS_NAMESPACES {
                return Ok(namespaces.into_iter().collect());
            }
            match page.continue_token {
                Some(token) if !token.is_empty() => continue_token = Some(token),
                _ => break,
            }
        }
    }
    Ok(namespaces.into_iter().collect())
}

/// Validates MCP-supplied Kubernetes identifiers before they enter API URL paths.
fn validate_identifier(label: &str, value: &str) -> Result<(), String> {
    let valid = match label {
        "namespace" | "container" => is_dns_label(value),
        "pod" | "target name" => is_dns_subdomain(value),
        _ => is_resource_name(value),
    };
    if valid {
        Ok(())
    } else {
        Err(format!("invalid {label} `{value}`"))
    }
}

fn is_dns_label(value: &str) -> bool {
    is_valid_namespace(value)
}

fn is_dns_subdomain(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
                && label
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
        })
}

fn is_resource_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b':' | b'@')
        })
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
}

fn unknown_context(context: &str) -> String {
    format!("context `{context}` was not found in any kubeconfig")
}

fn compact_json(value: &Value, truncated: &mut bool) -> String {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "?".to_owned());
    if text.len() <= 240 {
        text
    } else {
        let mut end = 240;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        *truncated = true;
        format!("{}…", &text[..end])
    }
}

fn build_diff(old: Option<&Value>, new: &Value) -> Option<ApprovalDiff> {
    let mut lines = Vec::new();
    // Set when a long value is cut, which can hide what changes in it.
    let mut truncated = false;
    match old {
        None => {
            let text = serde_json::to_string_pretty(new).ok()?;
            for line in text.lines().take(MAX_APPROVAL_DIFF_LINES + 1) {
                lines.push(format!("+ {line}"));
            }
        }
        Some(old) => diff_values("", old, new, &mut lines, &mut truncated, 0),
    }
    // One extra line is collected so the approver is told when changes are hidden.
    truncated |= lines.len() > MAX_APPROVAL_DIFF_LINES;
    lines.truncate(MAX_APPROVAL_DIFF_LINES);
    let mut text = lines.join("\n");
    if text.len() > MAX_APPROVAL_DIFF_BYTES {
        truncated = true;
        let mut end = MAX_APPROVAL_DIFF_BYTES;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    Some(ApprovalDiff { text, truncated })
}

fn diff_values(
    path: &str,
    old: &Value,
    new: &Value,
    lines: &mut Vec<String>,
    truncated: &mut bool,
    depth: usize,
) {
    if lines.len() > MAX_APPROVAL_DIFF_LINES {
        return;
    }
    match (old, new) {
        // Descend into lists: comparing them whole would cut long values such as
        // `containers` before the part that actually changed.
        (Value::Array(old_items), Value::Array(new_items)) if depth <= MAX_APPROVAL_DIFF_DEPTH => {
            for index in 0..old_items.len().max(new_items.len()) {
                let child = format!("{path}[{index}]");
                match (old_items.get(index), new_items.get(index)) {
                    (Some(old), Some(new)) => {
                        diff_values(&child, old, new, lines, truncated, depth + 1)
                    }
                    (Some(old), None) => {
                        lines.push(format!("- {child}: {}", compact_json(old, truncated)))
                    }
                    (None, Some(new)) => {
                        lines.push(format!("+ {child}: {}", compact_json(new, truncated)))
                    }
                    (None, None) => {}
                }
                if lines.len() > MAX_APPROVAL_DIFF_LINES {
                    return;
                }
            }
        }
        (Value::Object(old_map), Value::Object(new_map)) if depth <= MAX_APPROVAL_DIFF_DEPTH => {
            let mut keys: BTreeSet<&String> = old_map.keys().collect();
            keys.extend(new_map.keys());
            for key in keys {
                // Only the object's own metadata is server-owned; user data may use the
                // same key names.
                if path == "metadata"
                    && matches!(
                        key.as_str(),
                        "resourceVersion"
                            | "uid"
                            | "creationTimestamp"
                            | "managedFields"
                            | "generation"
                    )
                {
                    continue;
                }
                if path.is_empty() && key == "status" {
                    continue;
                }
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match (old_map.get(key), new_map.get(key)) {
                    (Some(old), Some(new)) => {
                        diff_values(&child, old, new, lines, truncated, depth + 1)
                    }
                    (Some(old), None) => {
                        lines.push(format!("- {child}: {}", compact_json(old, truncated)))
                    }
                    (None, Some(new)) => {
                        lines.push(format!("+ {child}: {}", compact_json(new, truncated)))
                    }
                    (None, None) => {}
                }
                if lines.len() > MAX_APPROVAL_DIFF_LINES {
                    return;
                }
            }
        }
        _ if old != new => {
            let label = if path.is_empty() { "<root>" } else { path };
            lines.push(format!("- {label}: {}", compact_json(old, truncated)));
            lines.push(format!("+ {label}: {}", compact_json(new, truncated)));
        }
        _ => {}
    }
}

fn truncate_reason(reason: &str) -> &str {
    let limit = 300;
    if reason.len() <= limit {
        return reason;
    }
    let mut end = limit;
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    &reason[..end]
}

fn json_output<T: serde::Serialize>(value: &T) -> Result<String, String> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| format!("could not serialize the tool result: {error}"))?;
    if text.len() <= MAX_TOOL_OUTPUT_BYTES {
        return Ok(text);
    }
    // Never return malformed JSON: wrap a bounded preview in a valid envelope that fits
    // inside the size cap even after JSON escaping.
    let mut keep = MAX_TOOL_OUTPUT_BYTES.saturating_sub(512);
    loop {
        let end = floor_char_boundary(&text, keep);
        let envelope = json!({
            "truncated": true,
            "message": "Kubecraft MCP truncated this JSON response to fit the 256 KiB limit; request a smaller page or narrower selector",
            "preview": &text[..end],
        });
        let serialized = serde_json::to_string_pretty(&envelope)
            .map_err(|error| format!("could not serialize the tool result: {error}"))?;
        if serialized.len() <= MAX_TOOL_OUTPUT_BYTES {
            return Ok(serialized);
        }
        if keep == 0 {
            let fallback = json!({
                "truncated": true,
                "message": "Kubecraft MCP response exceeded the 256 KiB limit",
            });
            return serde_json::to_string(&fallback)
                .map_err(|error| format!("could not serialize the tool result: {error}"));
        }
        let excess = serialized.len() - MAX_TOOL_OUTPUT_BYTES;
        keep = keep.saturating_sub(excess.max(256));
    }
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn cap_output(mut text: String) -> String {
    if text.len() <= MAX_TOOL_OUTPUT_BYTES {
        return text;
    }
    let keep = MAX_TOOL_OUTPUT_BYTES.saturating_sub(TRUNCATION_MARKER.len());
    let end = floor_char_boundary(&text, keep);
    text.truncate(end);
    text.push_str(TRUNCATION_MARKER);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured_policy(mode: McpMode, namespaces: &[(&str, McpMode)]) -> ContextPolicy {
        let mut policy = ContextPolicy::new(Some("https://prod:6443".to_owned()));
        policy.enabled = true;
        policy.mode = mode;
        policy.logs = true;
        policy.cluster_resources = true;
        policy.confirm_writes = false;
        policy.allow_exec = true;
        policy.allow_port_forward = true;
        policy.namespace_rules = namespaces
            .iter()
            .map(|(pattern, mode)| kubecraft_core::mcp::NamespaceRule {
                pattern: (*pattern).to_owned(),
                mode: *mode,
            })
            .collect();
        policy
    }

    #[test]
    fn tool_router_exposes_read_and_write_tools() {
        let router = KubecraftMcp::tool_router();
        let mut names: Vec<String> = router
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "apply_resource",
                "delete_resource",
                "exec_pod",
                "get_pod_logs",
                "get_resource",
                "list_contexts",
                "list_pod_metrics",
                "list_resources",
                "port_forward",
                "scale_resource",
                "stop_port_forward",
            ]
        );
    }

    #[test]
    fn cap_output_truncates_on_a_character_boundary_and_stays_under_the_cap() {
        let text = "é".repeat(MAX_TOOL_OUTPUT_BYTES);
        let capped = cap_output(text);
        assert!(capped.len() <= MAX_TOOL_OUTPUT_BYTES);
        assert!(capped.ends_with(TRUNCATION_MARKER.trim_start()));
        assert!(std::str::from_utf8(capped.as_bytes()).is_ok());
    }

    #[test]
    fn small_output_is_unchanged() {
        assert_eq!(cap_output("hello".to_owned()), "hello");
    }

    #[test]
    fn identifiers_reject_path_separators_and_url_metacharacters() {
        assert!(validate_identifier("namespace", "payments").is_ok());
        assert!(validate_identifier("pod", "web-0").is_ok());
        assert!(validate_identifier("pod", "web.example").is_ok());
        assert!(validate_identifier("resource name", "system:admin").is_ok());
        assert!(validate_identifier("resource name", "team@example.com").is_ok());
        assert!(validate_identifier("container", "app-1").is_ok());
        assert!(validate_identifier("pod", &"a".repeat(64)).is_ok());
        assert!(validate_identifier("pod", &"a".repeat(254)).is_err());
        assert!(validate_identifier("namespace", "payments/../kube-system").is_err());
        assert!(validate_identifier("pod", "..").is_err());
        assert!(validate_identifier("pod", "bad name").is_err());
        assert!(validate_identifier("pod", "web?watch=true").is_err());
        assert!(validate_identifier("resource name", "secret%2Fname").is_err());
        assert!(validate_identifier("namespace", "Upper").is_err());
    }

    #[test]
    fn policy_gates_modes_namespaces_and_cluster_resources() {
        let now = 100;
        let context = McpContext {
            info: kubecraft_core::ContextInfo {
                name: "prod".to_owned(),
                cluster: "prod-cluster".to_owned(),
                server: Some("https://prod:6443".to_owned()),
                user: None,
                namespace: None,
                is_current: true,
            },
            custom: false,
            kubeconfig: None,
        };
        let policy = configured_policy(
            McpMode::ReadOnly,
            &[
                ("payments", McpMode::Modify),
                ("kube-system", McpMode::Disabled),
            ],
        );
        assert!(
            require_namespace_level(&policy, "prod", "payments", McpMode::ReadOnly, "r", now)
                .is_ok()
        );
        assert!(
            require_namespace_level(&policy, "prod", "payments", McpMode::Modify, "m", now).is_ok()
        );
        assert!(
            require_namespace_level(&policy, "prod", "payments", McpMode::Full, "d", now).is_err()
        );
        assert!(
            require_namespace_level(&policy, "prod", "kube-system", McpMode::ReadOnly, "r", now)
                .is_err()
        );
        assert!(
            require_namespace_level(&policy, "prod", "default", McpMode::ReadOnly, "r", now)
                .is_ok()
        );

        let pods = kubecraft_core::resource_def("nav-pods").expect("pods def");
        let nodes = kubecraft_core::resource_def("nav-nodes").expect("nodes def");
        let namespaces = kubecraft_core::resource_def("nav-namespaces").expect("ns def");
        assert!(validate_list_access(&policy, "prod", pods, Some("payments"), now).is_ok());
        assert!(validate_list_access(&policy, "prod", pods, Some("kube-system"), now).is_err());
        assert!(validate_list_access(&policy, "prod", nodes, None, now).is_ok());
        assert!(validate_list_access(&policy, "prod", nodes, Some("payments"), now).is_err());
        let mut no_cluster = policy.clone();
        no_cluster.cluster_resources = false;
        assert!(validate_list_access(&no_cluster, "prod", nodes, None, now).is_err());
        assert!(validate_list_access(&no_cluster, "prod", namespaces, None, now).is_ok());

        // Disabled default with explicit namespace rules requires an explicit namespace.
        let mut restricted =
            configured_policy(McpMode::Disabled, &[("payments", McpMode::ReadOnly)]);
        restricted.enabled = true;
        assert!(validate_list_access(&restricted, "prod", pods, None, now).is_err());
        assert!(validate_list_access(&restricted, "prod", pods, Some("payments"), now).is_ok());

        assert!(check_binding(&policy, &context).is_ok());
        let other = McpContext {
            info: kubecraft_core::ContextInfo {
                server: Some("https://other:6443".to_owned()),
                ..context.info.clone()
            },
            ..context.clone()
        };
        assert!(check_binding(&policy, &other).is_err());
    }

    #[test]
    fn write_targets_require_namespaced_modify_and_allow_exec_port_forward_flags() {
        let now = 100;
        let policy = configured_policy(
            McpMode::ReadOnly,
            &[
                ("payments", McpMode::Full),
                ("kube-system", McpMode::Disabled),
            ],
        );
        let deployments = kubecraft_core::resource_def("nav-deployments").expect("dep def");
        let nodes = kubecraft_core::resource_def("nav-nodes").expect("nodes def");
        assert_eq!(
            namespaced_write_target(
                &policy,
                "prod",
                deployments,
                Some("payments"),
                "api",
                McpMode::Full,
                "delete",
                now
            )
            .expect("full"),
            "payments"
        );
        // Modify is implied by Full.
        assert!(
            namespaced_write_target(
                &policy,
                "prod",
                deployments,
                Some("payments"),
                "api",
                McpMode::Modify,
                "modify",
                now
            )
            .is_ok()
        );
        assert!(
            namespaced_write_target(
                &policy,
                "prod",
                deployments,
                Some("kube-system"),
                "api",
                McpMode::Modify,
                "modify",
                now
            )
            .is_err()
        );
        assert!(
            namespaced_write_target(
                &policy,
                "prod",
                deployments,
                Some("default"),
                "api",
                McpMode::Modify,
                "modify",
                now
            )
            .is_err()
        );
        assert!(
            namespaced_write_target(
                &policy,
                "prod",
                nodes,
                None,
                "node-1",
                McpMode::Modify,
                "modify",
                now
            )
            .is_err()
        );

        // Write expiry downgrades Full to ReadOnly everywhere.
        let mut expired = policy.clone();
        expired.write_expires_at = Some(now);
        assert!(
            namespaced_write_target(
                &expired,
                "prod",
                deployments,
                Some("payments"),
                "api",
                McpMode::Modify,
                "modify",
                now
            )
            .is_err()
        );
    }

    #[test]
    fn manifest_and_command_limits_reject_oversized_or_deep_inputs() {
        assert!(validate_manifest_limits("kind: Deployment").is_ok());
        assert!(validate_manifest_limits(&"x".repeat(MAX_MANIFEST_BYTES + 1)).is_err());
        assert!(validate_command(&["kubectl".to_owned(), "get".to_owned()]).is_ok());
        assert!(validate_command(&[]).is_err());
        assert!(validate_command(&vec!["x".to_owned(); MAX_EXEC_ARGS + 1]).is_err());
        assert!(validate_command(&["x".repeat(MAX_EXEC_ARG_BYTES + 1)]).is_err());
        assert!(validate_command(&["a\0b".to_owned()]).is_err());
        let mut large_total = vec!["x".repeat(MAX_EXEC_ARG_BYTES); 5];
        assert!(validate_command(&large_total).is_err());
        large_total.clear();
        assert!(validate_command(&large_total).is_err());
    }

    #[test]
    fn truncated_audit_fields_stay_on_character_boundaries() {
        let text = "é".repeat(200);
        let truncated = truncate_text(&text, 161);
        assert!(truncated.len() <= 161);
        assert!(truncated.is_char_boundary(truncated.len()));
        assert_eq!(truncated.chars().count(), 80);
        assert!(truncated_option(Some(&text), 10).expect("value").len() <= 10);
    }

    #[test]
    fn policy_mode_names_and_denied_prefix_classification() {
        assert_eq!(mode_name(McpMode::Disabled), "disabled");
        assert_eq!(mode_name(McpMode::ReadOnly), "read-only");
        assert_eq!(mode_name(McpMode::Modify), "read-write");
        assert_eq!(mode_name(McpMode::Full), "read-write");
        assert!(denied("x").0.starts_with("denied: "));
    }

    #[test]
    fn diffs_redact_nothing_but_skip_noisy_fields_and_bound_length() {
        let old =
            json!({"metadata": {"resourceVersion": "1", "name": "api"}, "spec": {"replicas": 2}});
        let new =
            json!({"metadata": {"resourceVersion": "2", "name": "api"}, "spec": {"replicas": 4}});
        let diff = build_diff(Some(&old), &new).expect("diff");
        assert!(diff.text.contains("- spec.replicas: 2"));
        assert!(diff.text.contains("+ spec.replicas: 4"));
        assert!(!diff.text.contains("resourceVersion"));
        let create = build_diff(None, &new).expect("create diff");
        assert!(create.text.starts_with("+ {"));
    }

    #[test]
    fn diffs_show_changes_inside_lists_and_mark_hidden_lines() {
        let container = |image: &str| {
            json!({"spec": {"containers": [
                {"args": ["x".repeat(400)], "image": image, "name": "api"}
            ]}})
        };
        assert_eq!(
            build_diff(Some(&container("api:1")), &container("api:2"))
                .map(|diff| diff.text)
                .as_deref(),
            Some("- spec.containers[0].image: \"api:1\"\n+ spec.containers[0].image: \"api:2\"")
        );

        let keys = |count: usize| {
            let map: serde_json::Map<String, Value> =
                (0..count).map(|i| (format!("k{i}"), json!(i))).collect();
            Value::Object(map)
        };
        let exact = build_diff(Some(&json!({})), &keys(80)).expect("diff");
        assert!(!exact.truncated);
        let over = build_diff(Some(&json!({})), &keys(81)).expect("diff");
        assert!(over.truncated);
        let created = build_diff(None, &keys(200)).expect("diff");
        assert!(created.truncated);

        let nested = |value: i32| (0..20).fold(json!(value), |inner, _| json!({"n": inner}));
        assert_ne!(
            build_diff(Some(&nested(1)), &nested(2)),
            build_diff(Some(&nested(1)), &nested(1))
        );
    }

    #[test]
    fn diffs_report_cut_values() {
        let value = |end: &str| json!({"data": {"config": format!("{}{end}", "x".repeat(400))}});
        let diff = build_diff(Some(&value("a")), &value("b")).expect("diff");
        assert!(diff.truncated);
    }

    #[test]
    fn diffs_only_hide_server_fields_of_the_object_metadata() {
        let object = |uid: &str| {
            json!({
                "metadata": {"uid": uid, "resourceVersion": uid},
                "data": {"uid": uid, "generation": "same"}
            })
        };
        assert_eq!(
            build_diff(Some(&object("a")), &object("b"))
                .map(|diff| diff.text)
                .as_deref(),
            Some("- data.uid: \"a\"\n+ data.uid: \"b\"")
        );
    }

    #[test]
    fn service_forwards_stay_on_the_approved_pod() {
        let spec = PortForwardSpec {
            context: "prod".to_owned(),
            kubeconfig: None,
            namespace: "app".to_owned(),
            target: PortForwardTarget::Service {
                name: "api".to_owned(),
            },
            remote_port: 80,
            local_port: None,
            auto_start: true,
            http_port_hint: None,
            https_port_hint: None,
        };
        let resolved = ResolvedTarget {
            pod: "api-1".to_owned(),
            port: 8080,
            service_port: Some(80),
            target_uid: None,
            pod_uid: None,
        };
        let pinned = pin_to_approved_pod(spec, &resolved);
        assert!(matches!(pinned.target, PortForwardTarget::Pod { name } if name == "api-1"));
        assert_eq!(pinned.remote_port, 8080);
    }

    #[test]
    fn filtered_listings_depend_on_readable_items_only() {
        let policy = configured_policy(McpMode::ReadOnly, &[("blocked", McpMode::Disabled)]);
        assert!(hides_namespaces(&policy));
        let item = |namespace: &str| json!({"metadata": {"namespace": namespace}});
        let mut kept = Vec::new();
        let page = vec![item("app"), item("blocked"), item("blocked")];
        assert!(!take_readable(&mut kept, page, &policy, 0, 1));
        assert!(take_readable(&mut kept, vec![item("web")], &policy, 0, 1));
        assert_eq!(kept, [item("app")]);
    }

    #[test]
    fn metric_samples_follow_the_requested_and_readable_namespaces() {
        let policy = configured_policy(McpMode::ReadOnly, &[("blocked", McpMode::Disabled)]);
        assert!(metric_sample_readable(Some("app"), None, &policy, 0));
        assert!(!metric_sample_readable(Some("blocked"), None, &policy, 0));
        assert!(!metric_sample_readable(None, None, &policy, 0));
        assert!(!metric_sample_readable(
            Some("app"),
            Some("other"),
            &policy,
            0
        ));
    }

    #[test]
    fn open_port_forwards_lose_access_with_the_policy() {
        let server = Some("https://prod:6443");
        let allowed = |edit: &dyn Fn(&mut ContextPolicy), blocked: &[&str], server| {
            let mut context = configured_policy(McpMode::Modify, &[]);
            context.allow_port_forward = true;
            edit(&mut context);
            let mut policy = McpPolicy::default();
            policy.contexts.insert("prod".to_owned(), context);
            policy.blocked_clients = blocked.iter().map(|name| (*name).to_owned()).collect();
            port_forward_still_allowed(&policy, "Cursor", "prod", "app", server, 100)
        };
        assert!(allowed(&|_| {}, &[], server));
        assert!(!allowed(&|_| {}, &["Cursor"], server));
        assert!(!allowed(&|_| {}, &[], Some("https://other:6443")));
        assert!(!allowed(&|policy| policy.enabled = false, &[], server));
        assert!(!allowed(
            &|policy| policy.allow_port_forward = false,
            &[],
            server
        ));
        assert!(!allowed(
            &|policy| policy.write_expires_at = Some(100),
            &[],
            server
        ));
    }

    #[test]
    fn writes_are_checked_against_the_latest_policy() {
        let server = Some("https://prod:6443");
        let denial = |change: &dyn Fn(&mut ContextPolicy), check: &dyn Fn(&mut WriteCheck<'_>)| {
            let mut context = ContextPolicy {
                enabled: true,
                mode: McpMode::Modify,
                server: server.map(str::to_owned),
                allow_exec: true,
                write_expires_at: Some(200),
                ..ContextPolicy::default()
            };
            context.confirm_writes = false;
            change(&mut context);
            let mut policy = McpPolicy::default();
            policy.contexts.insert("prod".to_owned(), context);
            let mut call = WriteCheck {
                context: "prod",
                namespace: "app",
                server,
                required: McpMode::Modify,
                verb: "modifying",
                safeguard: Some(Safeguard::Exec),
                approved: false,
            };
            check(&mut call);
            check_write_allowed(&policy, &call, 100)
                .err()
                .map(|error| error.0)
        };
        let denied_with = |change: &dyn Fn(&mut ContextPolicy), text: &str| {
            let message = denial(change, &|_| {}).expect("denied");
            assert!(message.starts_with("denied: "), "{message}");
            assert!(message.contains(text), "{message}");
        };
        assert_eq!(denial(&|_| {}, &|_| {}), None);
        denied_with(&|policy| policy.write_expires_at = Some(100), "expired");
        denied_with(&|policy| policy.mode = McpMode::ReadOnly, "requires");
        denied_with(&|policy| policy.enabled = false, "disabled");
        denied_with(&|policy| policy.allow_exec = false, "exec is disabled");
        denied_with(
            &|policy| policy.server = Some("https://other:6443".to_owned()),
            "another server",
        );
        denied_with(&|policy| policy.confirm_writes = true, "requires approval");
        assert_eq!(
            denial(&|policy| policy.confirm_writes = true, &|call| call
                .approved =
                true),
            None
        );
    }

    #[test]
    fn malformed_secret_values_are_refused_without_being_repeated() {
        for field in ["data", "stringData"] {
            for value in [json!("sensitive-text"), json!(["sensitive-text"])] {
                let error = validate_secret_fields(&json!({"kind": "Secret", field: value}))
                    .expect_err("refused");
                assert!(error.0.contains(field));
                assert!(!error.0.contains("sensitive-text"));
            }
        }
        assert!(
            validate_secret_fields(&json!({"data": {"a": "eA=="}, "stringData": null})).is_ok()
        );
    }

    #[tokio::test]
    async fn approvals_beyond_the_cap_are_refused_immediately() {
        let mcp = KubecraftMcp::default();
        let _held = mcp
            .approval_slots
            .try_acquire_many(MAX_PENDING_APPROVALS as u32)
            .expect("slots");
        let identity = ClientIdentity {
            name: "Cursor".to_owned(),
            version: String::new(),
        };
        let prompt = ApprovalPrompt {
            namespace: None,
            tool: "delete_resource",
            context: "prod",
            resource: None,
            name: None,
            action: ApprovalAction::Delete,
            replicas: None,
            command: None,
            remote_port: None,
            details: ApprovalDetails::default(),
            diff: None,
        };
        let error = mcp
            .request_approval(&identity, prompt)
            .await
            .expect_err("refused");
        assert!(error.0.contains("already waiting"));
    }

    #[test]
    fn exec_approvals_always_name_the_container() {
        let pod = |names: &[&str]| {
            let containers: Vec<Value> = names.iter().map(|name| json!({"name": name})).collect();
            json!({"spec": {"containers": containers}})
        };
        let container = |requested, names: &[&str]| exec_container(requested, &pod(names)).ok();
        assert_eq!(container(None, &["api"]).as_deref(), Some("api"));
        assert_eq!(container(None, &["api", "sidecar"]), None);
        assert_eq!(
            container(Some("sidecar"), &["api", "sidecar"]).as_deref(),
            Some("sidecar")
        );
    }

    #[test]
    fn secret_diff_preview_marks_key_changes_without_values() {
        let old = json!({
            "kind": "Secret",
            "metadata": {
                "name": "db",
                "annotations": {
                    "kubectl.kubernetes.io/last-applied-configuration": "{\"data\":{\"rotate\":\"b2xk\"}}"
                }
            },
            "data": {
                "keep": "a2VlcA==",
                "rotate": "b2xk",
                "remove": "eA=="
            }
        });
        let new = json!({
            "kind": "Secret",
            "metadata": {"name": "db"},
            "data": {
                "keep": "a2VlcA==",
                "rotate": "bmV3",
                "add": "eQ=="
            }
        });
        let old_preview = secret_diff_preview(Some(&old), Some(&new), false).expect("preview");
        let new_preview = secret_diff_preview(Some(&new), Some(&old), true).expect("preview");
        assert_eq!(
            old_preview["data"]["keep"],
            "<redacted; unchanged, 8 bytes>"
        );
        assert_eq!(
            old_preview["data"]["rotate"],
            "<redacted; previous value, 4 bytes>"
        );
        assert_eq!(
            old_preview["data"]["remove"],
            "<redacted; removed, 4 bytes>"
        );
        assert_eq!(
            new_preview["data"]["rotate"],
            "<redacted; new value, 4 bytes>"
        );
        assert_eq!(new_preview["data"]["add"], "<redacted; added, 4 bytes>");
        let diff = build_diff(Some(&old_preview), &new_preview).expect("diff");
        assert!(diff.text.contains("previous value"));
        assert!(diff.text.contains("new value"));
        assert!(diff.text.contains("removed"));
        assert!(diff.text.contains("added"));
        assert!(!diff.text.contains("b2xk"));
        assert!(!diff.text.contains("bmV3"));
        let create = build_diff(None, &new_preview).expect("create diff");
        assert!(create.text.contains("added"));
        assert!(!create.text.contains("bmV3"));
    }

    #[test]
    fn namespace_projection_keeps_only_the_name() {
        let mut item = json!({
            "metadata": {
                "name": "payments",
                "uid": "uid-1",
                "labels": {"env": "prod"},
                "annotations": {"note": "secret"}
            },
            "status": {"phase": "Active"}
        });
        project_namespace_name(&mut item);
        assert_eq!(item, json!({"metadata": {"name": "payments"}}));

        let mut missing = json!({"metadata": {"labels": {"env": "prod"}}});
        project_namespace_name(&mut missing);
        assert_eq!(missing, json!({}));
    }

    #[test]
    fn oversized_json_returns_a_valid_bounded_envelope() {
        let huge = json!({
            "items": (0..1500)
                .map(|index| json!({
                    "name": format!("item-{index}"),
                    "note": "\"quoted\" and\nmultiline".repeat(16),
                }))
                .collect::<Vec<_>>(),
        });
        let output = json_output(&huge).expect("json output");
        assert!(output.len() <= MAX_TOOL_OUTPUT_BYTES);
        let parsed: Value = serde_json::from_str(&output).expect("valid JSON envelope");
        assert_eq!(parsed["truncated"], true);
        assert!(
            parsed["preview"]
                .as_str()
                .is_some_and(|preview| !preview.is_empty())
        );
    }
}
