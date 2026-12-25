//! Model Context Protocol server exposing Kubecraft's read-only Kubernetes tools over stdio.
//!
//! The server is started by an MCP client with `kubecraft mcp --stdio`. It reads the shared
//! policy from `<config>/mcp.json` on every call, so contexts enabled or disabled in the app
//! apply to a running server without restarting the client. Secret data/stringData values
//! are redacted and every tool response is bounded in size.

use std::path::PathBuf;

use kubecraft_core::mcp::{
    ContextPolicy, McpContext, McpContextList, McpMode, McpPolicy, load_policy,
    locate_context_from, mcp_contexts_from, redact_resource,
};
use kubecraft_core::resources::{
    RawListQuery, get_raw_resource, list_raw_resources, resource_def_by_plural,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResponse, CallToolResult, ContentBlock, Implementation, ServerCapabilities,
    ServerConfig,
};
use rmcp::{ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router};
use serde::Deserialize;
use serde_json::{Value, json};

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

/// Tool error text capped at the same 256 KiB limit as successful results.
struct McpToolError(String);

impl From<String> for McpToolError {
    fn from(message: String) -> Self {
        Self(cap_output(message))
    }
}

impl IntoCallToolResult for McpToolError {
    fn into_call_tool_result(self) -> Result<CallToolResponse, rmcp::ErrorData> {
        Ok(CallToolResult::error(vec![ContentBlock::text(self.0)]).into())
    }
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

/// Registry of the Kubecraft MCP tools.
#[derive(Clone)]
pub struct KubecraftMcp {
    tool_router: ToolRouter<Self>,
    main_kubeconfig: Option<PathBuf>,
}

impl KubecraftMcp {
    pub fn new(main_kubeconfig: Option<PathBuf>) -> Self {
        Self {
            tool_router: Self::tool_router(),
            main_kubeconfig,
        }
    }
}

impl Default for KubecraftMcp {
    fn default() -> Self {
        Self::new(None)
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListResourcesParams {
    /// Kubeconfig context name; it must be enabled for read-only access in Kubecraft.
    pub context: String,
    /// Built-in resource plural, for example `pods`, `deployments`, `services`, `nodes` or `events`.
    pub resource: String,
    /// Namespace to list; required when the context has a namespace allowlist.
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
    /// Kubeconfig context name; it must be enabled for read-only access in Kubecraft.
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
    /// Kubeconfig context name; it must be enabled for read-only access in Kubecraft.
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
    /// Kubeconfig context name; it must be enabled for read-only access in Kubecraft.
    pub context: String,
    /// Optional namespace filter; omitted lists every allowed namespace.
    pub namespace: Option<String>,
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

    #[tool(
        description = "List the Kubernetes contexts known to Kubecraft and whether each one is enabled for MCP access."
    )]
    async fn list_contexts(&self) -> Result<String, McpToolError> {
        let policy = read_policy().await?;
        let inventory = self.context_inventory().await;
        let entries: Vec<Value> = inventory
            .contexts
            .into_iter()
            .map(|context| {
                let access = policy.policy_for(&context.info.name);
                let enabled = access.mode.allows_read()
                    && access.server_matches(context.info.server.as_deref());
                json!({
                    "name": context.info.name,
                    "cluster": context.info.cluster,
                    "server": if enabled { context.info.server } else { None },
                    "namespace": context.info.namespace,
                    "current": context.info.is_current,
                    "custom": context.custom,
                    "enabled": enabled,
                    "mode": if enabled {
                        mode_name(access.mode)
                    } else {
                        "disabled"
                    },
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
        Parameters(params): Parameters<ListResourcesParams>,
    ) -> Result<String, McpToolError> {
        let policy = readable_policy(&params.context).await?;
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
        validate_list_namespace(&policy, &params.context, def, params.namespace.as_deref())?;
        let found = self.resolve_context(&params.context).await?;
        validate_context_binding(&policy, &found)?;
        let client = kubecraft_core::session::connect_verified(
            &params.context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
        let listed_namespace = params.namespace.clone();
        let (mut items, continue_token) = if def.namespaced {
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
        let mut truncated = omitted > 0;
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
        Parameters(params): Parameters<GetResourceParams>,
    ) -> Result<String, McpToolError> {
        let policy = readable_policy(&params.context).await?;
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
            require_namespace(&policy, &params.context, namespace)?;
        } else if params.namespace.is_some() {
            return Err(format!(
                "{} is cluster-scoped and does not take a namespace",
                def.plural
            )
            .into());
        }
        let found = self.resolve_context(&params.context).await?;
        validate_context_binding(&policy, &found)?;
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
        redact_resource(&mut object, def.kind);
        Ok(json_output(&object)?)
    }

    #[tool(description = "Fetch the trailing log lines of one pod in an MCP-enabled context.")]
    async fn get_pod_logs(
        &self,
        Parameters(params): Parameters<GetPodLogsParams>,
    ) -> Result<String, McpToolError> {
        let policy = readable_policy(&params.context).await?;
        validate_identifier("namespace", &params.namespace)?;
        validate_identifier("pod", &params.pod)?;
        if let Some(container) = params.container.as_deref() {
            validate_identifier("container", container)?;
        }
        require_namespace(&policy, &params.context, &params.namespace)?;
        let tail = params
            .tail_lines
            .unwrap_or(DEFAULT_LOG_TAIL)
            .clamp(1, MAX_LOG_TAIL);
        let found = self.resolve_context(&params.context).await?;
        validate_context_binding(&policy, &found)?;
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
        Parameters(params): Parameters<ListPodMetricsParams>,
    ) -> Result<String, McpToolError> {
        let policy = readable_policy(&params.context).await?;
        if let Some(namespace) = params.namespace.as_deref() {
            validate_identifier("namespace", namespace)?;
            require_namespace(&policy, &params.context, namespace)?;
        }
        let found = self.resolve_context(&params.context).await?;
        validate_context_binding(&policy, &found)?;
        let namespaces: Vec<Option<String>> = match params.namespace.as_deref() {
            Some(namespace) => vec![Some(namespace.to_owned())],
            None if policy.namespaces.is_empty() => vec![None],
            None => policy
                .namespaces
                .iter()
                .map(|namespace| Some(namespace.clone()))
                .collect(),
        };
        if namespaces.len() > MAX_METRICS_NAMESPACES {
            return Err(format!(
                "list_pod_metrics can query at most {MAX_METRICS_NAMESPACES} namespaces per call; pass an explicit namespace or narrow the allowlist"
            )
            .into());
        }
        let client = kubecraft_core::session::connect_verified(
            &params.context,
            found.kubeconfig.as_deref(),
            found.info.server.as_deref(),
        )
        .await
        .map_err(|error| error.to_string())?;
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
                    Some((remaining + 1) as u32),
                    continue_token.as_deref(),
                )
                .await
                {
                    Ok(page) => {
                        let next_token = page.continue_token;
                        if page.samples.len() > remaining {
                            samples.extend(page.samples.into_iter().take(remaining));
                            metrics_truncated = true;
                            sample_cap_hit = true;
                            break 'namespaces;
                        }
                        samples.extend(page.samples);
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
            .filter(|sample| {
                if let Some(namespace) = params.namespace.as_deref()
                    && sample.namespace.as_deref() != Some(namespace)
                {
                    return false;
                }
                match sample.namespace.as_deref() {
                    Some(namespace) => policy.allows_namespace(namespace),
                    None => policy.namespaces.is_empty(),
                }
            })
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
                "Kubecraft exposes read-only Kubernetes tools for contexts enabled on the MCP page of the desktop app. Pass an explicit context to every tool call. Secret data and stringData values are redacted from resource responses; pod logs, ConfigMap data and other fields are returned as-is. Responses are size-limited.",
            )
    }
}

fn mode_name(mode: McpMode) -> &'static str {
    match mode {
        McpMode::Disabled => "disabled",
        McpMode::ReadOnly => "read-only",
    }
}

async fn read_policy() -> Result<McpPolicy, String> {
    tokio::task::spawn_blocking(load_policy)
        .await
        .map_err(|error| format!("MCP policy task failed: {error}"))?
        .map_err(|error| format!("could not read the MCP policy: {error}"))
}

fn ensure_context_readable(policy: &McpPolicy, context: &str) -> Result<ContextPolicy, String> {
    let context_policy = policy.policy_for(context);
    if !context_policy.mode.allows_read() {
        return Err(format!(
            "context `{context}` is disabled for MCP; enable read-only access for it on the MCP page of Kubecraft"
        ));
    }
    Ok(context_policy)
}

async fn readable_policy(context: &str) -> Result<ContextPolicy, String> {
    let policy = read_policy().await?;
    ensure_context_readable(&policy, context)
}

fn validate_list_namespace(
    policy: &ContextPolicy,
    context: &str,
    def: kubecraft_core::ResourceDef,
    namespace: Option<&str>,
) -> Result<(), String> {
    if let Some(namespace) = namespace {
        validate_identifier("namespace", namespace)?;
        require_namespace(policy, context, namespace)?;
    }
    if def.namespaced {
        if namespace.is_none() && !policy.namespaces.is_empty() {
            return Err(format!(
                "namespace is required for context `{context}` because it has a namespace allowlist (allowed: {})",
                policy.namespaces.join(", ")
            ));
        }
    } else if namespace.is_some() {
        return Err(format!(
            "{} is cluster-scoped and does not take a namespace",
            def.plural
        ));
    }
    Ok(())
}

fn require_namespace(policy: &ContextPolicy, context: &str, namespace: &str) -> Result<(), String> {
    if policy.allows_namespace(namespace) {
        Ok(())
    } else {
        Err(denied_namespace(context, namespace))
    }
}

fn validate_context_binding(policy: &ContextPolicy, context: &McpContext) -> Result<(), String> {
    if policy.server_matches(context.info.server.as_deref()) {
        Ok(())
    } else {
        Err(format!(
            "context `{}` server does not match the server recorded in the MCP policy; refusing access",
            context.info.name
        ))
    }
}

/// Validates MCP-supplied Kubernetes identifiers before they enter API URL paths.
fn validate_identifier(label: &str, value: &str) -> Result<(), String> {
    let valid = match label {
        "namespace" | "container" => is_dns_label(value),
        "pod" => is_dns_subdomain(value),
        _ => is_resource_name(value),
    };
    if valid {
        Ok(())
    } else {
        Err(format!("invalid {label} `{value}`"))
    }
}

fn is_dns_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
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

fn denied_namespace(context: &str, namespace: &str) -> String {
    format!("namespace `{namespace}` is not allowed for context `{context}` by the MCP policy")
}

fn unknown_context(context: &str) -> String {
    format!("context `{context}` was not found in any kubeconfig")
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

    #[test]
    fn tool_router_exposes_the_read_only_tools() {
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
                "get_pod_logs",
                "get_resource",
                "list_contexts",
                "list_pod_metrics",
                "list_resources",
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
    fn authorization_gates_are_explicit() {
        use kubecraft_core::mcp::{ContextPolicy, McpMode, McpPolicy};
        use kubecraft_core::{ContextInfo, mcp::McpContext};
        let default_read = McpPolicy {
            default_mode: McpMode::ReadOnly,
            ..McpPolicy::default()
        };

        let context = |server: Option<&str>| McpContext {
            info: ContextInfo {
                name: "prod".to_owned(),
                cluster: "prod-cluster".to_owned(),
                server: server.map(str::to_owned),
                user: None,
                namespace: None,
                is_current: true,
            },
            custom: false,
            kubeconfig: None,
        };

        // Disabled contexts are refused by the mode gate.
        let policy = McpPolicy::default();
        assert!(ensure_context_readable(&policy, "prod").is_err());

        // Entry-less contexts are refused by the binding gate even with default_mode=read-only.
        let entry_less = ensure_context_readable(&default_read, "prod").expect("mode readable");
        assert!(
            validate_context_binding(&entry_less, &context(Some("https://prod:6443"))).is_err()
        );

        // Server binding requires the exact sanitized server.
        let bound = ContextPolicy {
            mode: McpMode::ReadOnly,
            namespaces: Vec::new(),
            server: Some("https://prod:6443".to_owned()),
        };
        assert!(validate_context_binding(&bound, &context(Some("https://prod:6443"))).is_ok());
        assert!(validate_context_binding(&bound, &context(Some("https://other:6443"))).is_err());
        assert!(validate_context_binding(&bound, &context(None)).is_err());

        // Namespace allowlist denies outside the list and allows inside (empty list = all).
        let restricted = ContextPolicy {
            mode: McpMode::ReadOnly,
            namespaces: vec!["payments".to_owned()],
            server: Some("https://prod:6443".to_owned()),
        };
        assert!(require_namespace(&restricted, "prod", "payments").is_ok());
        assert!(require_namespace(&restricted, "prod", "default").is_err());
        assert!(require_namespace(&bound, "prod", "default").is_ok());

        let pods = kubecraft_core::resource_def("nav-pods").expect("pods def");
        let nodes = kubecraft_core::resource_def("nav-nodes").expect("nodes def");
        assert!(validate_list_namespace(&restricted, "prod", pods, Some("payments")).is_ok());
        assert!(validate_list_namespace(&restricted, "prod", pods, Some("default")).is_err());
        assert!(validate_list_namespace(&restricted, "prod", pods, None).is_err());
        assert!(validate_list_namespace(&restricted, "prod", nodes, None).is_ok());
        assert!(validate_list_namespace(&restricted, "prod", nodes, Some("payments")).is_err());
    }

    #[tokio::test]
    async fn oversized_context_errors_are_bounded() {
        let server = KubecraftMcp::new(None);
        let huge = "x".repeat(MAX_TOOL_OUTPUT_BYTES + 4096);
        let error = server
            .list_resources(Parameters(ListResourcesParams {
                context: huge,
                resource: "pods".to_owned(),
                namespace: None,
                label_selector: None,
                limit: None,
                continue_token: None,
            }))
            .await
            .expect_err("oversized context is not enabled");
        assert!(error.0.len() <= MAX_TOOL_OUTPUT_BYTES);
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
