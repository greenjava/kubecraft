# Kubecraft MCP server

Kubecraft can expose selected Kubernetes contexts to Model Context Protocol (MCP) clients
through a local **stdio** server. The desktop app owns the access policy, approvals,
activity journal and client diagnostics; the stdio process re-reads the policy on every
tool call, so enabling, disabling, narrowing or expiring access in the app applies to a
running client on its next call after the policy save succeeds.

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
kubeconfig; without it the server uses `$KUBECONFIG` or `~/.kube/config`. The **Clients**
tab in the app builds the exact command or JSON snippet, including `--kubeconfig` when
needed.

## Permissions

Access is **denied by default**. The MCP page has three tabs:

- **Access** selects a cluster/context and edits its policy:
  - an `Enabled` switch;
  - a default rule and namespace rules with four levels:
    - `disabled` (Blocked): no request may name that scope. Listing across all namespaces
      still reads its objects from the API server, and the server drops them before
      answering;
    - `read-only`: list, get, pod logs (when the logs flag is on), metrics;
    - `modify`: read plus create, update, patch and scale — **not** delete;
    - `full`: `modify` plus delete.
  - exact namespace rules and `prefix-*` wildcard rules (the prefix must end with `-`
    before `*`, so `dev*` is rejected and `dev-*` is required). A context accepts at most 1000 rules,
    and the policy at most 1000 blocked clients with names of up to 128 bytes. The editor
    offers autocompletion and a picker populated from the selected cluster's namespaces, while
    still accepting hand-written `prefix-*` patterns. The **most specific rule wins**:
    exact namespace first, then longest matching prefix, then the default rule. A new
    context starts disabled.
  - quick profiles: **Observation** (default rule `read-only`, logs off, cluster-scoped
    resources off) and **Debugging** (default rule `read-only`, logs on, cluster-scoped
    resources on, still read-only). Both profiles keep blocked (`disabled`) namespace
    rules and, after confirmation, reset every other rule to the default rule, keep
    `Confirm modifications` on, turn exec and port-forward off and remove any write expiry. Any manual edit switches the displayed profile to
    `Custom`.
  - write safeguards: `Confirm modifications` (interactive approval for `apply_resource`
    and `scale_resource`; deletions and Secret writes are always approved), `Allow exec`
    and `Allow port-forward` (only in namespaces with `modify` or `full`, always approved), and
    `Expire after 1 hour` (write levels downgrade to `read-only` at the absolute deadline;
    blocked rules stay blocked; the server enforces expiry even when the app is closed).
  - data and scope: pod logs flag, read-only access to cluster-scoped resources (nodes,
    CRDs, ClusterRoles, ...; normally off), and Secrets are **always masked** (`data` and
    `stringData` values are replaced; there is no switch to expose them). Namespace names
    remain enumerable for discovering readable scopes even when other cluster-scoped
    resources are disabled; with `cluster_resources` off, namespace list/get return a
    name-only projection. A context may be enabled solely for read-only cluster-scoped
    resources. Cluster-scoped resources are never writable through MCP.
- **Activity** shows pending approval requests with what will change and a 60-second
  countdown, plus the local activity journal with filtering and JSON/CSV export.
- **Clients** lists recently seen clients with a `Block`/`Unblock` guardrail, runs local
  diagnostics (stdio handshake, policy file, API-server connectivity) and provides client
  snippets for Claude Code, Claude Desktop, Cursor, Codex, OpenCode or another JSON client.

Edits are drafts until **Apply** (discard reverts them) and are saved off the UI thread.
Applying changes that add or widen write access, turn off write confirmation or enable
exec/port-forward, remove/extend write expiry, or re-bind write access to a different API
server asks for confirmation first. The policy is
stored in `<config>/mcp.json` under the Kubecraft user configuration directory (on Linux
`$XDG_CONFIG_HOME/kubecraft/mcp.json`; the Clients tab's diagnostics and errors refer to the
file). Files are written with owner-only permissions on Unix:

```json
{
  "default_mode": "disabled",
  "contexts": {
    "prod": {
      "enabled": true,
      "mode": "read-only",
      "namespace_rules": [
        { "pattern": "staging", "mode": "modify" },
        { "pattern": "dev-*", "mode": "full" },
        { "pattern": "kube-system", "mode": "disabled" }
      ],
      "server": "https://prod.example.test:6443",
      "logs": false,
      "cluster_resources": false,
      "confirm_writes": true,
      "allow_exec": false,
      "allow_port_forward": false,
      "write_expires_at": 1798330000
    }
  },
  "blocked_clients": ["Some Client"]
}
```

Legacy v1 policies using `"mode": "read-only"` and a flat `namespaces` allowlist are
migrated on load: the allowlist becomes exact `read-only` namespace rules and the default
rule becomes `disabled`, preserving the old restriction. Old files missing the newer flags
default to logs and cluster-scoped resources enabled and write confirmation enabled.
Entries that already have `enabled` but omit `logs` or `cluster_resources` do not get pod
log or cluster-scoped access.

Contexts are discovered from the main kubeconfig (`--kubeconfig <file>` on the mcp
subcommand, otherwise `$KUBECONFIG` or `~/.kube/config`) and kubeconfigs added in the app.
When two files define the same context name, the main kubeconfig wins; the MCP page lists
only that effective set so each row matches what the server enforces. Client configuration
is bound to the sanitized server URL recorded when the grant was authored and fails closed
on mismatch. It does not isolate kubeconfig sources or credentials when a same-named
context with the same server URL exists elsewhere. Kubeconfig files containing duplicate
context or cluster names are rejected during MCP discovery and reported in
`list_contexts.errors` rather than risking a binding/connection mismatch; the app keeps
listing their contexts but skips those rows on the MCP page. Saves merge only the updated
context (and optional blocked-client list) into the latest on-disk policy under a lock
file, so another Kubecraft instance changing a different context is not overwritten.
External edits to `mcp.json` are reloaded by the running app, and edits are disabled when
the file cannot be loaded so a broken file is not overwritten. A malformed policy file
(including unknown keys, invalid namespaces or invalid patterns) fails closed (tool calls
return an error). Contexts without an explicit entry are denied regardless of
`default_mode`: every grant must record the context's `server` and is verified against
the resolved context before access.

## Approvals, expiry and client blocking

- Write approvals use owner-only JSON files under `<config>/mcp-approvals/`: the server
  writes `<id>.request.json`, the app's background worker polls it, shows the **Activity**
  card and writes `<id>.response.json` when the user approves or refuses. The server waits
  up to 60 seconds, then fails closed (denies the request) and removes the files. If the
  desktop app is not running, requests time out and are refused. The app localizes the
  request from structured action fields (create/modify/delete/scale/exec/port-forward)
  and its placeables instead of server-built sentences; request files are bounded to the
  same 256 KiB cap enforced on read. Answered files get an hour of grace after expiry for
  the waiting server to consume, and malformed, stray response or long-expired files are
  pruned so the directory cannot grow without bound.
- Runtime errors reading the approval directory or activity journal are reported on the
  MCP page instead of being rendered as empty Activity data; failed activity appends are
  logged to the stdio server's stderr.
- After an approval, the server **re-reads the policy**, re-checks context enablement,
  namespace level, write expiry, exec/port-forward flags and the saved server binding,
  and reconnects with a verified client before executing. Resource updates/deletes/scales
  bind to the approved UID/resourceVersion shown for approval, re-check the object after
  the wait and pass optimistic preconditions to Kubernetes (scale stays a merge patch with
  `metadata` preconditions); concurrent edits or a recreated object fail instead of being
  overwritten or deleted. Exec and port-forward also capture and re-verify the target pod
  (and service) UID after approval, and use the verified client directly rather than
  reconnecting from the kubeconfig path. Port-forward approvals show the resolved pod, pod
  port and requested local port; exec approvals show the target container, and `container` is required for a pod with
  several containers.
- Approval diffs descend into lists, so a change such as a container image is shown on its
  own line. Diffs are limited to 80 lines and 6000 bytes and end with an explicit marker
  when lines are hidden; a single long value is shortened with `…`.
  Previews are built from the normalized object that is sent, with the name, namespace,
  kind and apiVersion forced to the requested target.
- Approval files are published atomically and never replaced, so neither process can read a
  partial request and the first decision wins. A decision made after the 60-second deadline
  is refused, and at most 16 approvals wait at a time, across all server processes. On Unix, approvals and journal writes fail
  when their directories or files belong to another user or cannot be restricted to the owner;
  the approval directory and files, `mcp.json`, lock files and journal must be regular owned
  paths, not symbolic links, and the server refuses a configuration directory it cannot
  restrict.
- Approval requests cap manifests at 128 KiB, 32 nesting levels, 50,000 values and 1 MiB of
  strings after YAML alias expansion, exec commands at 64
  arguments / 512 bytes per argument / 2 KiB total, and audit fields to 160 bytes per
  field; activity appends are serialized under a lock, write the full line atomically and
  rotate before crossing the 2 MiB cap.
- `apply_resource` and `scale_resource` ask for approval when `confirm_writes` is enabled,
  and Secret writes always ask for approval. A Secret whose `data` or `stringData` is neither
  a map nor `null` is refused before any approval. `delete_resource` always asks; `exec_pod` and
  `port_forward` always ask and additionally require their safeguard flag and a namespace
  rule of at least `modify`.
- `write_expires_at` is an absolute Unix timestamp. After it passes, every `modify` and
  `full` default/rule level is treated as `read-only` (blocked rules stay blocked) on the
  server, even when the app is closed. The policy is read again right before each write is
  sent, so revoking or expiring access also stops calls in progress up to that point. The app shows the remaining time and a `Renew`
  action; applying unrelated policy changes does not silently extend an unchanged expiry.
- Client identity comes from the MCP `initialize` handshake `clientInfo` (name and
  version). Names are **self-declared by the client**, so the `blocked_clients` list and the
  Clients tab `Block` button are a local guardrail (the server refuses tools from a blocked
  name and logs the denial), **not a security boundary**. Access control remains the policy
  in `mcp.json` plus filesystem/OS permissions. The Activity journal and Clients list
  include the declared name and version.
- The local activity journal is appended at `<config>/mcp-activity.jsonl` with the tool,
  client/version, context, namespace/resource/name, outcome (`allowed`, `denied`, `failed`)
  and a bounded reason. It rotates to `mcp-activity.old.jsonl` above 2 MiB and stores only
  metadata, never resource values or tool results. The Activity tab supports filters,
  JSON/CSV export (owner-only files on Unix) and clearing the journal; exported CSV fields starting with `=`, `+`, `-`
  or `@` are prefixed with `'` to neutralize spreadsheet formulas.

## Tools

All cluster-reading tools take an explicit `context` name and fail with an actionable,
`denied:`-prefixed error when the context is disabled, the server binding mismatches, or
the requested namespace/level is outside the policy. Every call is recorded in the
activity journal. `list_contexts` takes no parameters and is also refused for blocked
client names.

| Tool | Parameters | Result |
| --- | --- | --- |
| `list_contexts` | none | `{contexts, errors}` where `contexts` entries carry `enabled`, `mode` (`disabled`/`read-only`/`read-write`), `logs`, `cluster_resources`, `expires_at`, and `server` (null when disabled); `errors` lists unreadable kubeconfig files; no kubeconfig credentials are returned. |
| `list_resources` | `context`, `resource`, optional `namespace`, `label_selector`, `limit` (default 25, max 50), `continue_token` | `{context, resource, namespace, count, items, continue_token, truncated, omitted}` using built-in resource plurals. Secret data/stringData are redacted. For `namespaces` with `cluster_resources` off, items are projected to `{metadata: {name}}` only and `label_selector` is refused. When no namespace is passed, namespaced listings require the default rule to be readable and still filter out items in blocked namespace rules; a context whose default rule is disabled requires an explicit readable namespace. When blocked namespace rules filter such a listing, the server reads the pages itself (up to 100 of 500 items) and returns at most `limit` readable items with no `continue_token`; `truncated: true` then means more readable items exist, so pass a namespace or a narrower `label_selector`. Oversized pages stop before the first item that would exceed the response budget, set `truncated: true`, report `omitted` remaining items and clear `continue_token`; clients must discard items from a truncated page before retrying with a smaller limit because the retry re-requests the same page. A first item that fits the complete 256 KiB response on its own is retained even above the soft item budget. An item that alone exceeds the cap is omitted and blocks pagination (even `limit: 1` returns no item and clears `continue_token`); fetch it with `get_resource` only if its name is known independently (subject to the same response cap). |
| `get_resource` | `context`, `resource`, `name`, namespace for namespaced kinds | The resource as a JSON object with Secret data/stringData redacted. Cluster-scoped kinds other than namespace enumeration require `cluster_resources`; `namespaces` with `cluster_resources` off returns only `{metadata: {name}}`. |
| `get_pod_logs` | `context`, `namespace`, `pod`, optional `container`, `tail_lines` (default 200, clamped to 1..=1000) | Trailing pod log text. Requires the logs flag and readable namespace. |
| `list_pod_metrics` | `context`, optional `namespace` | `{samples, errors}` with `metrics.k8s.io/v1beta1` pod usage samples (each sample includes `dropped_containers`; `cpu_millicores` and `memory_bytes` are `null` when no container usage could be parsed). With a readable default rule and no namespace, one cluster-wide all-namespaces request is made and samples in blocked namespace rules or without a namespace are dropped; otherwise readable exact or wildcard namespace rules are resolved (at most 20 namespaces per call; with more, the call fails and needs an explicit namespace) and filtered by the namespace policy. Blocked samples do not count toward the sample cap. Kubernetes continue tokens are followed within the 500-sample and 100-page caps. Per-namespace failures and partial pod samples appear in `errors` while successful samples remain in `samples`. |
| `apply_resource` | `context`, `resource`, `namespace`, `name`, `manifest` (JSON/YAML object) | Creates or replaces one namespaced built-in resource. Requires `modify` or `full`; approval is requested when `confirm_writes` is on, and Secret writes always require approval. Metadata name/namespace and kind/apiVersion are enforced to the requested target; server-owned metadata and create status are stripped, and Secret values are redacted in the returned object while approval previews mark changed/added/removed secret keys without values. Errors if the resource or manifest kind mismatches. |
| `scale_resource` | `context`, `resource`, `namespace`, `name`, `replicas` | Scales a Deployment, StatefulSet, ReplicaSet or ReplicationController via a merge patch on `spec.replicas` (carrying approved `metadata.uid`/`metadata.resourceVersion` preconditions so concurrent changes fail). Requires `modify` or `full`; approval when `confirm_writes` is on. |
| `delete_resource` | `context`, `resource`, `namespace`, `name` | Deletes one namespaced resource. Requires `full` and always asks for interactive approval. |
| `exec_pod` | `context`, `namespace`, `pod`, optional `container`, `command` array | Runs one non-interactive command to completion (20 s timeout covering the pod attach and the command, but not the MCP client connection or the approval wait, 512 KiB stdout / 64 KiB stderr caps). Requires `allow_exec`, a namespace level of at least `modify`, and interactive approval on every call; the pod UID is captured before approval and re-verified after it; because the command attaches by name, a replacement between that check and the attach is not detected. |
| `port_forward` | `context`, `namespace`, `target_kind` (`pod`/`service`), `name`, `remote_port`, optional `local_port` | Opens a loopback-only (`127.0.0.1`) port-forward while the stdio server process runs and returns `{id, local_port, resolved_pod, pod_port}`. Requires `allow_port_forward`, a namespace level of at least `modify`, and interactive approval on every call; approval shows the resolved pod/pod port and requested local port, and target/service and resolved pod UIDs are re-verified after approval. The forward stays on the approved pod and port, also for a Service: it does not follow the Service to other pods, so open a new one after a rollout. Each connection also checks that the pod still has the approved UID; because the stream is opened by name, a replacement between that check and the stream is not detected. At most 16 active forwards per server process (each stdio client starts its own); the policy and the kubeconfig context are re-checked every 5 seconds, so a forward stops when its access expires or is revoked, its client is blocked, the context is removed or points to another server, or either file cannot be read; dead forwards are removed from the registry when their task ends, and all forwards stop when the MCP server process exits. |
| `stop_port_forward` | `id` | Stops a forward opened by the same declared client name. |

Supported resource kinds are the built-in `ResourceDef` table used by the sidebar (pods,
deployments, services, nodes, configmaps, secrets, events, CRDs, RBAC objects, ...); pass
the plural (`pods`, `deployments`, `services`, ...). Cluster-scoped resources are read-only
through MCP even for `full` contexts.

## Safety rules

- Secret `data` and `stringData` values are **always** replaced with `<redacted>` (there is
  no policy switch to reveal them), and the `kubectl.kubernetes.io/last-applied-configuration`
  annotation is removed from returned objects of every kind because it embeds the original
  manifest (`apply_resource` also removes it from the manifest it sends, so it never writes
  what the preview cannot show); key names, type and other annotations remain visible. Secret redaction applies
  to single objects, list results (including list items that omit `kind`, using the
  requested resource kind), write responses and approval previews; Secret write approvals
  always run and mark each key's value as unchanged, previous/new value, or added/removed
  with its byte length instead of exposing the value. Pod logs, ConfigMap data and other
  fields are returned as-is and may contain sensitive values.
- Every tool response is capped at 256 KiB of UTF-8 text (pod logs also keep the core
  512 KiB stream cap; exec output is capped at 512 KiB stdout / 64 KiB stderr before the
  response cap). Plain-text pod logs end with `[truncated by Kubecraft MCP]`; oversized JSON
  tool results are replaced by a valid JSON envelope `{truncated: true, message, preview}`
  that fits under the cap.
- `list_resources` pages are limited to 25 items by default and 50 maximum to bound memory;
  `list_pod_metrics` caps returned pod samples at 500 (with a truncation entry in `errors`)
  and queries at most 20 namespaces per call.
- Namespace rules are enforced before or on every Kubernetes request: namespaced listing,
  get, logs, metrics, apply, scale, delete, exec and port-forward target only scopes the
  most specific rule allows. Default-readable listings filter blocked rules from items and
  metrics samples.
- Cluster-scoped resources are read-only under every mode and only readable when
  `cluster_resources` is enabled; namespace name enumeration stays available so clients can
  discover readable namespaces, with namespace list/get returning only the name when
  `cluster_resources` is off. A failed namespace enumeration due to RBAC is surfaced as
  an error.
- Context discovery (`list_contexts`) never returns kubeconfig users, tokens or certificate
  data from credential fields; the sanitized server URL strips userinfo, query and fragment,
  but a server URL path is retained and could itself contain sensitive values in unusual
  proxy configurations. Resource objects, ConfigMaps and pod logs can also contain
  sensitive values and are returned as-is (Secret data/stringData are redacted).
- The server uses the same kubeconfig discovery as the app (`--kubeconfig`, `$KUBECONFIG`
  or the app kubeconfig store) and the local Kubernetes RBAC of the selected credentials;
  an MCP policy permission never grants Kubernetes access that the credentials lack.
- Write approvals, activity entries and policy updates are stored owner-only on Unix.
  Approval and journal files live under the user's Kubecraft config directory and are
  local-only; no network listener is opened.

## Client diagnostics

The Clients tab runs a local probe: it starts the current Kubecraft executable with
`mcp --stdio` (and `--kubeconfig` when configured), sends an MCP `initialize` request and
checks the server handshake in 5 seconds; it reads and validates `mcp.json`; and for the
selected cluster context it checks that an enabled policy is still bound to the context's
server, builds the client and queries the
API server `/version` endpoint with bounded timeouts. Diagnostics report status per probe
and can be rerun; they do not modify the policy.

## Limitations

- Stdio transport only; there is no HTTP listener.
- Interactive approvals require the Kubecraft desktop app to be open while the MCP client
  calls a guarded write/exec/port-forward tool; otherwise the request is denied after the
  60-second timeout. Deletions and Secret writes always require approval.
- Client names used by the `blocked_clients` guardrail are self-declared in the MCP
  handshake and cannot authenticate a client.
- Cluster-scoped resources are never writable through MCP; there is no apply/delete for
  nodes, CRDs, ClusterRoles or other cluster-scoped kinds. Built-in resource kinds only
  (no arbitrary CRDs through MCP yet).
- MCP port-forwards live only while the stdio server process is running and are bound to
  loopback (`127.0.0.1`); stopping the client process or revoking access ends its forwards.
- Context names are deduplicated across kubeconfigs, with the main kubeconfig taking
  precedence over kubeconfigs added in the app. Unreadable kubeconfig files are reported
  in `list_contexts.errors`; valid contexts from readable files remain usable.
- On Windows release builds `kubecraft.exe` uses the GUI subsystem, so running
  `kubecraft mcp --stdio` directly from cmd/PowerShell has no console handles. MCP clients
  that spawn the process with explicit stdin/stdout pipes (the configuration above) work
  normally.
