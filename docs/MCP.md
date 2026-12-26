# Kubecraft MCP server

Kubecraft can expose selected Kubernetes contexts to Model Context Protocol (MCP) clients
through a local **stdio** server. The desktop app owns the access policy; the stdio process
re-reads that policy on every tool call, so enabling, disabling or narrowing a context in
the app applies to a running client on its next call after the policy save succeeds.

## Running the server

Point your MCP client at the Kubecraft binary with the `mcp --stdio` subcommand:

```json
{
  "mcpServers": {
    "kubecraft": {
      "command": "kubecraft",
      "args": ["mcp", "--stdio"]
    }
  }
}
```

`kubecraft mcp --help` prints the subcommand usage. The server speaks standard MCP over
stdin/stdout and writes diagnostics to stderr only. Pass `--kubeconfig <file>` when
Kubecraft was launched with `--kubeconfig`, so the server resolves the same main
kubeconfig; without it the server uses `$KUBECONFIG` or `~/.kube/config`. The MCP page
shows the exact command including the flag when needed.

## Permissions

Access is **denied by default**. Enable contexts from the **MCP** page in the Kubecraft
sidebar:

- per context: `disabled` or `read-only`;
- optional allowed-namespace list (empty means every namespace);

The policy is stored in `<config>/mcp.json` under the Kubecraft user configuration
directory (on Linux `$XDG_CONFIG_HOME/kubecraft/mcp.json`; the MCP page shows the exact
path) with owner-only permissions on Unix:

```json
{
  "default_mode": "disabled",
  "contexts": {
    "prod": {
      "mode": "read-only",
      "namespaces": ["payments", "monitoring"],
      "server": "https://prod.example.test:6443"
    },
    "staging": {
      "mode": "read-only",
      "namespaces": [],
      "server": "https://staging.example.test:6443"
    }
  }
}
```

Contexts are discovered from the main kubeconfig (`--kubeconfig <file>` on the mcp
subcommand, otherwise `$KUBECONFIG` or `~/.kube/config`) and kubeconfigs added in the
app. When two files define the same context name, the main kubeconfig wins; the MCP page
lists only that effective set so each row matches what the server enforces. Client
configuration is bound to the sanitized server URL recorded when the grant was authored
and fails closed on mismatch. It does not isolate kubeconfig sources or credentials when a
same-named context with the same server URL exists elsewhere. Kubeconfig files containing
duplicate context or cluster names are rejected during MCP discovery and reported in
`list_contexts.errors` rather than risking a binding/connection mismatch; the app keeps
listing their contexts but skips those rows on the MCP page. Namespace
and mode edits stay local to the MCP page until you click **Apply**, so clearing or
half-typing a namespace list never widens access while you edit. Saves merge only the
updated context into the latest on-disk policy under a lock file, so another Kubecraft
instance changing a different context is not overwritten. External edits to `mcp.json` are
reloaded by the running app, and edits are disabled when the file cannot be loaded so a
broken file is not overwritten. A nonempty namespace allowlist whose entries are all blank
is rejected instead of becoming unrestricted. A malformed policy file (including unknown
keys) fails closed (tool calls return an error). Contexts without an explicit entry are
denied regardless of `default_mode`: every grant must record the context's `server` and
is verified against the resolved context before access. Namespace lists apply to namespaced
resources, `get_pod_logs` and `list_pod_metrics`; cluster-scoped resources such as
`nodes` and `namespaces` ignore the namespace list (so a client restricted to a namespace
allowlist can still enumerate namespaces and other cluster-scoped kinds).

Writes and `exec` are not exposed in this version: `read-only` is the only enabled
per-context mode. Write tools with explicit approval are a separate follow-up.

## Tools

All cluster-reading tools take an explicit `context` name and fail with an actionable error
when the context is disabled or the requested namespace is outside the allowlist;
`list_contexts` takes no parameters.

| Tool | Parameters | Result |
| --- | --- | --- |
| `list_contexts` | none | `{contexts, errors}` where `contexts` entries carry `enabled` and `mode`; `server` is `null` for disabled contexts, `errors` lists unreadable kubeconfig files, and no kubeconfig credentials are returned. |
| `list_resources` | `context`, `resource`, optional `namespace`, `label_selector`, `limit` (default 25, max 50), `continue_token` | `{context, resource, namespace, count, items, continue_token, truncated, omitted}` using built-in resource plurals. Oversized pages stop before the first item that would exceed the response budget, set `truncated: true`, report `omitted` remaining items and clear `continue_token`; clients must discard items from a truncated page before retrying with a smaller limit because the retry re-requests the same page. A first item that fits the complete 256 KiB response on its own is retained even above the soft item budget. An item that alone exceeds the cap is omitted and blocks pagination (even `limit: 1` returns no item and clears `continue_token`); fetch it with `get_resource` only if its name is known independently (subject to the same response cap). |
| `get_resource` | `context`, `resource`, `name`, namespace for namespaced kinds | The resource as a JSON object with Secret data/stringData redacted. |
| `get_pod_logs` | `context`, `namespace`, `pod`, optional `container` (required for multi-container pods), `tail_lines` (default 200, clamped to 1..=1000) | Trailing pod log text. |
| `list_pod_metrics` | `context`, optional `namespace` | `{samples, errors}` with `metrics.k8s.io/v1beta1` pod usage samples (each sample includes `dropped_containers`; `cpu_millicores` and `memory_bytes` are `null` when no container usage could be parsed). With an empty allowlist and no `namespace`, one cluster-wide all-namespaces request is made; otherwise one request is made per named/allowed namespace (at most 20 namespaces per call, reusing one client). Kubernetes continue tokens are followed within the 500-sample and 100-page caps. Per-namespace failures and partial pod samples appear in `errors` while successful samples remain in `samples`. |

Supported resource kinds are the built-in `ResourceDef` table used by the sidebar (pods,
deployments, services, nodes, configmaps, secrets, events, CRDs, RBAC objects, ...); pass
the plural (`pods`, `deployments`, `services`, ...). When a context has a namespace
allowlist, namespaced `list_resources` calls must pass an explicit `namespace` from the
list; omitting it returns an error naming the allowed namespaces. Calls still return the
Kubernetes `continue_token` for that namespace.

## Safety rules

- Secret `data` and `stringData` values are replaced with `<redacted>`, and the
  `kubectl.kubernetes.io/last-applied-configuration` annotation is removed from returned
  objects of every kind because it embeds the original manifest; key names, type and other
  annotations remain visible. Secret redaction applies to single objects and list results,
  including list items that omit `kind`, because it uses the requested resource kind. Pod
  logs, ConfigMap data and other fields are returned as-is and may contain sensitive values.
- Every tool response is capped at 256 KiB of UTF-8 text (pod logs also keep the core
  512 KiB stream cap). Plain-text pod logs end with `[truncated by Kubecraft MCP]`;
  oversized JSON tool results are replaced by a valid JSON envelope
  `{truncated: true, message, preview}` that fits under the cap.
- `list_resources` pages are limited to 25 items by default and 50 maximum to bound memory;
  `list_pod_metrics` caps returned pod samples at 500 (with a truncation entry in
  `errors`) and queries at most 20 namespaces per call.
- Namespace allowlists are enforced before or on every Kubernetes request: namespaced
  listing/get/log calls target only allowed namespaces, and `list_pod_metrics` queries
  each allowed namespace explicitly.
- Context discovery (`list_contexts`) never returns kubeconfig users, tokens or
  certificate data from credential fields; the sanitized server URL strips userinfo,
  query and fragment, but a server URL path is retained and could itself contain
  sensitive values in unusual proxy configurations. Resource objects, ConfigMaps and pod
  logs can also contain sensitive values and are returned as-is (Secret data/stringData
  are redacted).
- The server uses the same kubeconfig discovery as the app (`--kubeconfig`, `$KUBECONFIG`
  or the app kubeconfig store) and the local Kubernetes RBAC of the selected credentials;
  an MCP read permission does not grant Kubernetes access.

## Limitations

- Read-only tools only; the MCP server exposes no apply/delete/scale, `exec`, Helm or port-forwarding controls yet.
- Stdio transport only; there is no HTTP listener.
- Context names are deduplicated across kubeconfigs, with the main kubeconfig taking
  precedence over kubeconfigs added in the app. Unreadable kubeconfig files are reported
  in `list_contexts.errors`; valid contexts from readable files remain usable.
- On Windows release builds `kubecraft.exe` uses the GUI subsystem, so running
  `kubecraft mcp --stdio` directly from cmd/PowerShell has no console handles. MCP clients
  that spawn the process with explicit stdin/stdout pipes (the configuration above) work
  normally.
