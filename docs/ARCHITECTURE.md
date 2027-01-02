# Kubecraft architecture

Kubecraft separates the headless Kubernetes back end from the immediate-mode UI so every
feature can be tested and automated without a window.

## Crates

| Crate | Responsibility |
| --- | --- |
| `kubecraft-core` | Kubeconfig inventory, client sessions, resource queries, later watches and actions. No egui dependency. |
| `kubecraft` | egui/eframe application: window, theme, context browser, resource views, worker bridge. |
| `kubecraft-l10n` | Fluent message catalogs and lookup. English in `locales/en` is the source language; French is in `locales/fr`. |
| `kubecraft-ext` | Extension manifest types and validation, and the component-model WIT contract for extensions. |
| `kubecraft-mcp` | Model Context Protocol server over stdio with per-namespace read/write access, approvals and an activity journal gated by the shared MCP policy. |

## UI layout

The window mirrors the Freelens layout and palette: top navigation bar, cluster sidebar
with context header and category tree, main resource area, right details drawer, bottom
dock and teal status bar. Colours, type sizes and radii come from `theme`; controls come
from the shared components in `widgets`. [DESIGN.md](DESIGN.md) describes both, with the
rules for contrast, emoji, icons and keyboard focus. The palette derives from the Freelens
dark and light themes. The Freelens teal stays as the accent, and a darker
`primary_fill` carries white text, so every text pair reaches 4.5:1 in both themes.

The `accesskit` feature of eframe exposes the interface to screen readers (AT-SPI on
Linux, UI Automation on Windows, NSAccessibility on macOS).

Preferences persist in `preferences.json` in the user configuration directory and open
from the top-bar gear in a tabbed Settings dialog (Application, Appearance, Kubernetes,
Editor, Terminal and Extensions). The Application page selects the interface language
(English/French, applied immediately; `--language` overrides it for one run), toggles the
integrated title bar, maximized startup and the automatic update check, and sets the locale
timezone used by the status-bar clock;
enabling the integrated title bar removes the system decorations and adds edge resize
handling, dragging and window controls to the top bar. On X11, Wayland, Windows and
macOS the integrated title bar requests client-side decorations, drags and resizes
through winit (Wayland relies on `xdg-decoration` or winit's fallback frame); when the
window backend cannot report a supported window handle, the toggle is unavailable and
the system title bar is kept. Appearance selects System (following the OS light/dark
theme through winit's theme events), Dark or Light, and an interface zoom percentage
(80–160%). The Kubernetes page points at an optional Helm binary (empty means `helm`
from `PATH`); Kubecraft's cluster operations use kube-rs directly through the Kubernetes
API and do not require kubectl. Helm pages run the configured Helm binary. Editor
settings control YAML/kubeconfig editor font size and line numbers. Both editors colour
their text with the tolerant YAML/JSON scanner in `crates/kubecraft/src/yaml_syntax.rs`,
which does not validate it. Terminal settings
control the shell executable (default `/bin/sh`), font size and scrollback (shell and
scrollback apply to new sessions, font size immediately).
The Extensions page sets an optional custom extensions directory (reloading the
extension host when it changes) and shows loaded command/error counts. Numeric fields
are clamped on load and save; unreadable or malformed preference files disable editing
until retry succeeds so they are not overwritten. There is no tray icon or login
autostart option.

## Resource browser

`kubecraft-core::resources` maps sidebar page keys to `ResourceDef` values containing the
group, version, kind, plural, scope, localized column keys and a cell extractor over the
raw JSON object. Lists use dynamic Kubernetes APIs (`Api::dynamic`), so adding a kind is
one definition and its extractor. Pods keep a typed model for their dedicated table.
Cells carry a semantic `Tone` for status colours. Secret cells expose only type and key
count, never values.

## Custom resources

`kubecraft-core::custom` covers the kinds that a cluster defines. `watch_custom_kinds` runs
`watch_objects` over the definitions, 50 at a time, and keeps one small `CustomKind` of each
(group, version, kind, plural, scope and columns); schemas are skipped while an answer is
read. At most 5000 kinds and 24 columns per kind are kept. The version is the stored one if
it is served, otherwise the one Kubernetes would prefer. When listing definitions is
Forbidden, the kinds come from API discovery instead: every version of every group that
Kubernetes does not own, each kind in the version its group prefers among those that have it,
without columns, read again every five minutes. Versions that do not answer keep the kinds
known before, and are asked again after 30 seconds, then less and less often.

Pages are `&'static str` keys everywhere, so a custom page is an interned key,
`crd/<group>/<plural>`, without the version. It is what favorites store and what the back and
forward history holds, and it stays valid in a context without that definition: the page then
says so and opens once the definition appears. `ResourceKind` is a built-in page key or a
`CustomKind` and has the requests about it (`list`, `watch`, `details`, `replace` and
`delete`), so callers do not tell them apart. `resource_def` only knows built-in kinds, and
extensions and the MCP server remain limited to those.

`kubecraft-core::printer` evaluates the printer columns with a bounded JSONPath subset.
`details/custom.rs` in the core shows conditions as a table and flattens `spec`, `status` and
other fields into dotted names, with a YAML block for what is nested deeper. The drawer adds
events but no related objects, because nothing tells how a custom kind refers to others.

In the app, `crates/kubecraft/src/custom.rs` starts the definition watch when something first
shows custom kinds and stops it with the context. It compares the kind a list was requested
with to the current one: a new version or other columns load the list again and keep the
selection, and a removed definition closes the list, its watch and the drawer, unless that has
unsaved edits. YAML without edits follows the new version; edited YAML stays, with a warning and
a button to reload it.

## Sorting, selection and bulk actions

`kubecraft-core::sort` turns a column into one `SortValue` per row. Ages and dates are read from
the object, since their cells are rounded; the other cells are parsed. Version and chart columns
have a fixed type, and any other column is a number, quantity, duration, percentage, ratio or
version only if all of its values are. Everything else is text, compared with the numbers inside
it. A sort names its column (`SortColumn`), so it survives a custom resource definition that
changes its columns; while the column is missing the default order is used.

`crates/kubecraft/src/table.rs` draws the pod table and the generic one. `Tables::refresh`
filters and sorts only when the list, filter, namespace or sort changed, and keeps positions in
the list; the code that stores a new list or edits its rows has to call `list_changed`. Above 200
rows only those near the visible ones are drawn. The selection is a set of `ObjectId`s (namespace,
name and UID): each new list drops the ones that are gone, and another context, page or namespace
clears it.

`kubecraft-core::bulk` runs one `BulkAction` on many objects of a `ResourceKind`, eight at a time
with 30 seconds each, and reports every result by position. Requests carry the UID, so an object
recreated under the same name is reported as replaced and not touched; an object without a UID is
refused. Stopping, or opening another context, starts no further request but waits for those
already sent.
`crates/kubecraft/src/bulk.rs` has the bar below the table and the dialog. To add an action, such
as a restart, add a `BulkAction` variant, its kinds in `offered`, its request in `apply` and its
wording in `wording`; confirmation, progress, results and retry follow.

## Search

`kubecraft-core::search` finds objects of any `ResourceKind`. `search_kinds` lists kinds sent
to it through a channel, six at a time and 250 objects per request, and reports the names page
by page. It asks for `PartialObjectMetadataList` only, so the API server never sends contents
such as the data of a Secret. Metadata still holds annotations, which can repeat a manifest.
Each page is held in memory until it is parsed; only names and namespaces are kept after that. An
answer over 32 MiB or a kind that takes over 30 seconds is reported as a failure.

A namespaced kind that may not be listed in all namespaces is listed in the picked namespace or
that of the kubeconfig, in the typed ones and in those the cluster lists, 20 at most.
`KindReport` records refusals, errors and limits (10,000 objects per kind, 100,000 in total).
`SearchIndex` keeps the names for 60 seconds and ranks them for a `Query`, so typing sends no
request for known kinds.

In the app, `crates/kubecraft/src/search.rs` asks the cluster 300 ms after the last change of
the text, and only then starts following the custom kinds. Closing the dialog or changing the
context aborts the requests; a generation number rejects updates that were already queued. Kinds
read to the end stay cached when the dialog closes, but not when the context changes. When these
namespaces change, only the kinds that were searched one namespace at a time are read again.

## Details drawer

`kubecraft-core::details` describes one object for the drawer. `describe` is a pure function
from the raw JSON to `DetailSection`s of labelled values (text, times, chips, lists, blocks,
tables and links to other objects); labels are localization keys, so the core stays
independent of the UI and of the catalogs. `fetch_details` adds related resources (pods of a
workload or node, jobs of a CronJob, EndpointSlices of a Service) and events through
`involvedObject` field selectors, with a 15-second deadline, at most 200 related objects and
500 events requested, and one error per part so that a missing RBAC permission hides only
that part. `crates/kubecraft/src/details.rs` draws the sections.

Built-in resources are described from the watched list whenever their resource version
changes. Pod rows only keep their columns, so the open pod is read with `get`. The app
repeats the request every ten seconds while the drawer is open, aborts it when the selection,
page or context changes, and ignores results of an older request.

The Details tab shows only the type, key count and metadata of a Secret; the YAML tab still
shows the whole object with its encoded data. The `last-applied-configuration`
annotation is left out for every kind because it can hold a copy of Secret data, and
references to Secrets in pods are named, never resolved.

## Kubeconfig sources

The main inventory comes from `--kubeconfig`, `$KUBECONFIG` (multiple files are merged by
`kube-rs`) or `~/.kube/config`. Kubeconfigs added in the app are written to
`<config>/kubeconfigs` with owner-only permissions on Unix and loaded alongside the main
inventory; each context keeps its source so connections use the matching file. A two-second
fingerprint check reloads contexts when kubeconfig files change on disk.

## Threading

The UI thread never performs network I/O. A Tokio multi-threaded runtime owned by the
application runs connection and query tasks. Tasks send plain result values back over a
channel; the egui context is asked to repaint when a result is ready and the UI drains the
channel at the start of the next frame.

## Updates

`kubecraft-core::update` reads the latest stable release from the GitHub API at startup and
every 24 hours, unless the preference is off or the preferences could not be read; debug builds
only check on request. `crates/kubecraft/src/updates.rs` shows a notice and a dialog, and runs
each step on Tokio. Nothing is downloaded before the user agrees.

`SHA256SUMS` and its Minisign signature are downloaded first. The signature must match the
public key compiled from `update-key.pub`, and the package must match its signed digest.
Package names contain the version, so an old signed list cannot be offered as a newer release.
Downloads are bounded and go to an owner-only cache directory per process; a file lock keeps
it until that process and any package manager it started have ended. A build without a key, or a
release without a signature, only links to the release page.

| Installation | Detected by | Replaced by |
| --- | --- | --- |
| DEB, RPM | `/usr/bin/kubecraft` owned by the `kubecraft` package | `pkexec` with `apt-get`, `dnf` or `zypper` |
| AppImage | executable inside the mount of `$APPIMAGE` | renaming the new file over the old one |
| macOS `.app` | bundle path, unless translocated | unpacking next to the bundle and swapping both |
| Windows NSIS | `uninstall.exe` next to the executable | running the installer after Kubecraft closes |

The restart happens in `main` once the window and the runtime are gone, so port forwards have
released their local ports. The signature does not replace platform code signing, which is
still missing on Windows and macOS.

## Actions, logs and Helm

`kubecraft-core::actions` deletes pods and built-in resources, and patches
`spec.replicas` for workloads through dynamic Kubernetes APIs.

`kubecraft-core::object_actions` holds the one-click actions of the details drawer.
`ObjectAction::offered` maps a page and the state of an object to its actions and `run`
performs one within 30 seconds. Changes are JSON merge patches that carry the UID of the object
on screen, so an object recreated under the same name is refused. A rollback reads the
Deployment and the ReplicaSets it controls, sends the difference between the two pod templates
without the `pod-template-hash` label, with the `resourceVersion` it read, and reads again
after a conflict. A trigger creates a Job owned by the Cron Job with the
`cronjob.kubernetes.io/instantiate: manual` annotation. Forbidden requests name the missing
verb, resource and namespace. `kubecraft/src/object_actions.rs` draws the action bar and the
dialogs, runs actions on Tokio, and drops results of a context that is no longer open. It keeps
track of requests in flight across context changes, so that their object is still busy when the
user comes back. To add an action, for another kind too, add an `ObjectAction` variant, its
arms in `offered` and `run_with`, and its `wording`; the bar, the confirmation and the progress
come with it.

`kubecraft-core::drain` drains a node. `plan` lists its pods and sorts them with the rules of
`kubectl drain`; unlike kubectl it does not check that the DaemonSet of a pod still exists.
`drain` cordons the node, plans again, and stops before any eviction when a pod needs a choice
that was not made. It then sends evictions (`pods/eviction`, at most 10 at once) with the UID
of each pod, and lists the pods of the node every 2 seconds until they are gone. Answers 429,
502, 503 and 504, conflicts, lost connections and namespaces being deleted are tried again
after 5 seconds, or after the delay the server asks for, up to 60; other errors fail that pod
and the others go on. Its client does not use the retries of `kube`, which would hide the
refusals of a PodDisruptionBudget. The time limit covers the whole drain and each request has
30 seconds. Before each batch of 10 evictions and at the end it reads the node again, and stops
when the node is not cordoned or has another UID. The API server cannot refuse a late uncordon
by resource version, because cordoning a cordoned node does not change that version, so a late
uncordon can still meet the evictions of one batch.

The drain only exists in the future that `drain` returns, and sending or dropping its `stop`
ends it. `crates/kubecraft/src/drain.rs` owns that sender, so the drain cannot outlive what
shows it: a dialog, or a notice on every page while the dialog is hidden. Leaving the context
drops the sender and shows how far the drain went; closing the window is held until the user
stops the drain or keeps it. A request in flight at that moment may still take effect, which the
dialog shows as an unknown answer.

`kubecraft-core::logs` fetches pod logs with a 1000-line tail for the MCP server and
extensions, and streams them for the Pod logs panel. Each stream writes into its own
`LogBuffer`, bounded to 10,000 lines and 4 MiB; `crates/kubecraft/src/pod_logs.rs` drains it
when it draws. Choosing another pod, container or context, closing the tab or hiding the
panel drops the stream, which closes the connection and discards late output. A panel shown
again opens a new stream from the last 1000 lines. `kubecraft-core::containers` lists the
containers of a pod and picks the default one for logs and terminals: the
`kubectl.kubernetes.io/default-container` annotation, otherwise the first regular container.

`kubecraft-core::helm` runs
the configured Helm binary, defaulting to `helm` from `PATH` (`list --all -o json`
with `--all-namespaces`, or `--namespace` for a picked or fallback namespace, and
`repo list -o json`) on Tokio's blocking pool, with a 30-second deadline,
bounded 4 MiB per-stream output capture and process-group/job-object tree termination on
timeout, cancellation when a newer load replaces it, or lingering output pipes, parses the
JSON into the same `ResourceList` rows as Kubernetes resources, and surfaces a clear error
when helm is missing. Helm 4 dropped `list --all`, so the list is asked again without it when
Helm rejects the flag.

`kubecraft-core::helm::release` reads and changes one release; `kubecraft/src/releases.rs`
draws its drawer and dialogs.

- **Target**: every command names the context, namespace and, when one was picked, kubeconfig
  as attached flags (`--namespace=x`), and the `HELM_*` connection variables are removed from
  its environment. Names, revisions, chart sources and versions are checked before Helm runs,
  so none can be read as a flag. A repository or OCI chart needs one exact version.
- **Upgrade**: values go to an owner-only temporary file that is deleted when the command
  ends, and replace the earlier ones (`--reset-values`). The preview is `--dry-run=server`,
  compared with the manifest and hooks of the revision it starts from. Repositories are only
  searched for suggestions; the source is never guessed.
- **Concurrent changes**: upgrade and rollback read the latest revision first and stop if it
  is not the one on screen. Another client can still write between that check and the change.
  Uninstall has no such check.
- **Deadlines**: 30 seconds to read, 2 minutes to preview and 10 minutes to change, with
  `--timeout=5m0s` for each Kubernetes operation. On Unix a stopped change gets SIGTERM and 10
  seconds to record its failure before its process group is killed; on Windows it is killed at
  once. Either way the result is reported as uncertain. Closing the window stops it too.
- **Secrets**: values and manifests are never logged. `mask_secrets` hides the data of Secrets,
  at any depth, and any document that cannot be parsed. It writes documents that hold a Secret
  again, without their comments and with another layout; the others stay as they are. Chart URLs
  with credentials, a query or a fragment are refused, since Helm repeats them in its errors.
  Values, notes and Helm's own error messages are shown as they are.

Favorites are persisted as a JSON list of sidebar keys in the user
configuration directory.

## YAML review and saving

`kubecraft-core::edit` turns edited YAML into a replacement, for built-in and custom kinds alike
(`EditTarget` holds a `ResourceKind`). It refuses invalid YAML, a text over 4 MiB or that
expands too far through aliases, duplicate and merge keys, and a changed API version, kind, name or
namespace, then sends the object with the UID and resourceVersion the edit started from, so the
API server rejects a stale write instead of overwriting someone else's. The same request is
first sent as a dry run (30-second deadline; 60 seconds for the write). A refusal by validation
or admission blocks the save, and so does an explicit denial by a webhook whatever its HTTP
code. When the check itself is denied by RBAC, unsupported by a webhook or fails, the message
says so and the user decides.

On a conflict the current object is read. If it already holds the edits, as after a write whose
answer got lost, the editor says so and goes on from it. Otherwise the user can go back to the
edits, reload, or reapply the edits on the current version. Reapplying merges maps key by key
and takes lists whole; fields changed on both sides keep the edit, are listed, and go through
the review again. The `stringData` of a Secret is compared as the `data` it is stored as. If a
custom kind is read in another version while its review is open, the review closes and the text
has to be checked again. Edits are not reapplied to an object that was deleted and created
again.

`kubecraft-core::diff` compares two objects as YAML lines with the `similar` crate. Comments
and key order are not part of an object, so they neither show nor get saved. In a Secret, every
value outside `metadata`, `type` and `immutable` and the last-applied annotation are replaced with
placeholders that still tell which keys changed. Other annotations and labels are shown as they
are, and so are all values of other kinds. Lines over 1000 characters are cut with a warning. The
YAML editor itself still shows the encoded values.

`crates/kubecraft/src/review.rs` is the review dialog. It takes a diff (from nothing, for an
object to create), a check result and button labels, and returns Confirm or Back.
`crates/kubecraft/src/yaml_edit.rs` holds the state of the YAML tab without any cluster
connection. Watch updates replace the text only while it has no unsaved edits. Every navigation
that would close the editor goes through `hold_unsaved` and asks first; while a write is on its
way it waits for the result instead. Closing the window asks about the edits before a running
drain asks its own question, and keeps them if the window stays open. Edits also outlive the
object, its list and its kind. While edits are unsaved, kubeconfig changes on disk are applied
later.

## Creating resources

`kubecraft-core::create` turns a text into objects and creates them. `manifest` splits the
documents while bounding size, nesting and alias expansion (the MCP server uses the same
parser), and refuses duplicate and merge keys. Namespaces and CustomResourceDefinitions are
moved to the front; the rest keeps its order. Everything that ends up in a request path is
checked to be a DNS name first. `prepare` asks discovery for each API version, or takes the kind
from a definition in the same text, fills in the namespace, and sends every object as a dry run
(eight at a time, 30 seconds each). An object whose namespace or definition comes from the same
text is reported as waiting rather than refused.

`create` sends the objects one after the other on the connection they were checked on, so a
kubeconfig changed in between cannot redirect them. It only uses `POST` with strict field
validation: a taken name is a 409 and stays as it is. This connection never repeats a request by
itself, unlike the default of `kube`, because the server may have stored an object before
answering 503 or 504. Such an answer, a timeout (60 seconds) or a lost connection is reported as
"may have been created". A retry skips what was created or exists, and objects with a generated
name whose answer was lost. Objects are not sent when their namespace or definition failed. A
new definition takes a moment to be served, as does the service account of a new namespace, so
these refusals are tried again for up to 30 seconds.

`crates/kubecraft/src/create.rs` holds the dialog and its own channel. The target is fixed when
the dialog opens, and answers to an older request are dropped. Secret values are hidden in the
review, and types that hold objects have no `Debug` output. Closing asks first when the text is
the user's own, and says so when a creation is running: leaving stops it. Files are read on the
Tokio runtime. Objects that the check refused are never sent, whatever the dialog asks for.

## Port forwarding

`kubecraft-core::portforward` runs local TCP listeners bound to `127.0.0.1` (a chosen port
or an OS-assigned free port) and bridges each accepted connection through the Kubernetes
portforward WebSocket. A Service target resolves its selector and service port (including
named `targetPort`s) to a backing pod, caches the resolution for five seconds and
re-resolves after the cache expires so rolling updates move the forward to the replacement
pod. The Port Forwarding page is the list of
forwards for the active context with search, status, resizable columns, an actions menu
(Open, Copy, Edit, Start/Retry, Stop, Delete) and a right-hand details panel when a row is
selected. Stop keeps the rule saved in a stopped state (`auto_start=false`) so it does not
restart automatically when the context opens again; Start resumes it and re-enables
auto-start; Delete removes it from the saved list. Edit reopens the port-forward dialog and
preserves the rule’s running/stopped state.
The Ports sections of the Service and Pod details drawers show a Forward… button per
declared TCP port that opens a port-forward dialog pre-filled with the target and port
(and still allows typing another port); when a forward already exists for that target and
port in the active context the button becomes Remove and deletes the matching forward.
Desired forwards are stored in `<config>/portforwards.json` with owner-only permissions on
Unix and atomic replace writes (bounded to 64 entries, validated on load and save). A
corrupt or unreadable store is reported to the user and refuses further saves rather than
overwriting the file. Auto-assigned local ports are ephemeral and may change on each start/restart; pick a
fixed local port if the address must stay stable.
Rules with auto-start enabled reconnect when their context is
opened; they are queued and at most four start concurrently, with queued rows visibly
marked and stoppable before they start. Tasks are stopped on context switch and app exit.
Service resolution requires
`get` services and `list` pods in the target namespace in addition to `pods/portforward`
and pod read access; RBAC denials explain the required verbs and namespace in the error.
Deletion asks for confirmation through a dedicated port-forward confirmation dialog in the
app's action dialogs, rules from other or removed contexts are listed separately for
removal, Open is offered for declared HTTP(S)-named ports or common web port numbers
(https:// is assumed for 443/8443) while other raw TCP forwards expose Copy address, and
declared non-TCP ports remain visible read-only in Service/Pod details, and Pods without
a declared TCP port keep a manual custom TCP port action.

## Live watch, terminal and metrics

`kubecraft-core::watch` lists a resource, keeps a map keyed by namespace/name, consumes
Kubernetes watch events, pushes snapshots to the UI and reconnects after stream closure.
Its engine, `watch_objects`, takes any `kube::Api` handle; it sends at most one snapshot every
200 ms however many events arrive, because each one copies the whole list. It reports a
refused request at once and other errors after three failures in a row, retries after 2 to
30 seconds and tells when live updates work again. The app runs at most one watch for the active
context/page/namespace behind a `tokio::sync::watch` stop channel.

`kubecraft-core::scope` decides which namespaces a request covers. A `ScopeRequest` holds the
picked namespace and a fallback (the kubeconfig context's namespace or `default`);
`with_fallback` retries a namespaced list there only when the cluster-wide one is Forbidden,
and returns the scope that answered so the watch and the metrics use the same one. A picked
namespace is never replaced, and cluster-scoped kinds ignore it. `namespaced_api` builds the
handle for any `ApiResource`, including custom resources. In the app, a change
of page or namespace makes the loaded scope stale, which starts a new load and a new watch;
request and watch numbers reject late answers. The Cluster, Workloads Overview and Nodes pages
keep asking for all namespaces, and pods of one namespace are never summed into node or
cluster totals. `kubecraft-core::namespaces` stores typed namespaces per context and
kubeconfig in `namespaces.json`, written atomically with owner-only permissions on Unix.
The app lists the namespaces once per context; a refused list waits for a refresh, any other
failure is tried again after 30 seconds.

`kubecraft-core::terminal` opens an interactive TTY exec through the
Kubernetes exec WebSocket (`AttachParams::interactive_tty`) and bridges stdin/stdout and
resize requests with async channels and output events. Each terminal dock tab owns its own
`alacritty_terminal` grid and exec session; opening a terminal for a pod always adds a new
tab, the dock draws cells/cursor with egui and sends key/text/paste events plus resize
messages back to the matching pod shell, and a tab closes automatically when its shell
exits normally. At most eight terminal sessions stay open at once; opening another closes
an error-closed session first, then the oldest live session, with its tab. Terminal
output is coalesced per session and capped at 64 KiB before the UI drains it, and the UI
drains at most 128 worker events and 256 KiB of terminal output per frame before
requesting another repaint, so a flooding shell cannot grow the event queue or freeze
rendering. Pending coalesced output is flushed into the session before a close event is
handled. Closing the active terminal only transfers keyboard focus to the next live
terminal when egui's live focus state still points at the closing terminal, preferring a
live terminal tab over a Logs fallback, and terminal tab titles include the namespace
and container. `kubecraft-core::metrics` lists `PodMetrics` and `NodeMetrics` from
`metrics.k8s.io/v1beta1`, lists pods and nodes for requests, limits, allocatable capacity
and pod slots, parses CPU/memory quantities and returns one `MetricsSnapshot` with
partial results and per-section errors. The app refreshes that snapshot every five
seconds on the overview and while a node or pod detail graph is open, keeps bounded
one-hour in-memory usage histories for the cluster, nodes and pods (capped to 64 node and
200 pod series, keeping the selected resource and already tracked active series first),
and draws native egui line charts and donut gauges (`crates/kubecraft/src/charts.rs`).
This metric history starts when the context is opened and is cleared on context switch; it
only covers CPU, memory and pod counts, as metrics-server does not provide network or
filesystem usage.

`kubecraft-core::prometheus` reads longer histories and the missing metrics from an
in-cluster Prometheus with `query_range` requests sent through the API server's Service
proxy (`get` on `services/proxy`). It finds the Service by well-known labels, preferring an
instance that has container or node metrics, or uses the endpoint saved per context in
`prometheus.json`; endpoint parts are validated before they enter the request path. Every
query aggregates to one series of about 240 points at most, `max by` drops samples scraped
twice and `or` falls back from node-exporter to kubelet metrics. Rates use a window of at
least five minutes. Service graphs match pods by the name pattern of their controller, so
they keep their history across rollouts. Responses are capped at 2 MiB and requests at 30
seconds. In the app, `history.rs` keeps the 16 most recent charts, runs one request at a
time for the graph on screen, refreshes it every 30 seconds to 5 minutes depending on the
range, aborts it when the graph leaves the screen and ignores stale answers. Ranges under
one hour, and any range up to one hour when Prometheus is unavailable, use the
metrics-server samples.

## Extensions (active)

`kubecraft-ext` is the active host: it scans `<config>/extensions/*/extension.toml` and
`extension.wasm` (or `extension.wat`), validates manifests, instantiates modules in the
Wasmi interpreter with fuel metering and an empty linker (no imports), calls
`kubecraft_commands` and `kubecraft_render` over a packed pointer/length JSON ABI, and
renders declarative `heading`, `text`, `badge`, `table` and `button` nodes with the app
theme. The Extensions page reloads the host, lists commands/errors/logs, and dispatches
button actions. Before rendering a command the app prefetches only the resource kinds
listed in the manifest's read capabilities; the Wasmi linker exposes `kubecraft.read`
(capability-checked snapshots), `kubecraft.log`, and async `kubecraft.logs`/
`kubecraft.exec` imports. Async imports return pending requests; the app fetches pod logs
or one-shot exec output through the selected context source, caches results in
`HostAccess` and re-renders the command (up to three rounds). The ABI, limits and JSON
schemas are documented in `docs/EXTENSIONS.md`; the WIT file remains the long-term
component-model contract.

## MCP server

`kubecraft mcp --stdio` runs the `kubecraft-mcp` crate: an rmcp stdio server exposing
read tools (`list_contexts`, `list_resources`, `get_resource`, `get_pod_logs`,
`list_pod_metrics`), namespaced write tools (`apply_resource`, `scale_resource`,
`delete_resource`, `exec_pod`, `port_forward`, `stop_port_forward`) backed by
`kubecraft-core`. The app's MCP page has Access, Activity and Clients tabs and edits
`<config>/mcp.json` (enabled contexts, default and namespace rules at Disabled / Read-only
/ Modify / Full levels, Observation/Debug profiles, logs and cluster-resource flags,
approval, expiry, exec/port-forward safeguards and blocked client names), applied
explicitly from the page and saved off the UI thread, authored in `kubecraft-core::mcp`.
The server re-reads the policy on every call so changes apply after a successful save
without restarting clients, and the app reloads external file edits. Contexts are
discovered from the main kubeconfig (`--kubeconfig` on the mcp subcommand, or
`$KUBECONFIG`/default) and the app's kubeconfig store, deduplicated main-first, and requests
go through `kubecraft-core::session` on Tokio. Secret data/stringData values and the
last-applied annotation are always redacted; namespace-scoped requests enforce the most
specific rule (exact, longest `prefix-*` wildcard ending in `-`, default), cluster-scoped
resources are read-only and gated separately (namespace names remain enumerable, with
name-only list/get projections when cluster reads are off), and responses are capped at
256 KiB (JSON results use a valid truncation envelope). Secret data/stringData values and
the last-applied annotation are always redacted, and Secret writes always require approval
with key-level redacted change markers. Write approvals use owner-only request and response
files under `<config>/mcp-approvals/` polled by the app worker with a 60-second server
timeout that fails closed; expired, answered and malformed files are pruned, runtime store
errors surface in the app, and post-approval checks re-verify policy, server binding,
resource versions and exec/port-forward target UIDs before executing. The activity journal
at `<config>/mcp-activity.jsonl` rotates at 2 MiB, and write expiry is enforced server-side
from an absolute timestamp. Client names and versions come from MCP `clientInfo` so blocking
is a local guardrail, not a security boundary. See `docs/MCP.md`.

## Non-goals

- Electron, Tauri or embedded browser engines in the core application.
- Compatibility with existing JavaScript extensions from other Kubernetes IDEs.
