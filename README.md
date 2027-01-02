# Kubecraft

A native Kubernetes IDE for the desktop, written in Rust with egui, in the Craft Apps style.

Its workspace is inspired by [Lens](https://lenshq.io/) and
[Freelens](https://github.com/freelensapp/freelens). Kubecraft is a clean-room
implementation: it shares no code with them or with other Kubernetes IDEs. Extensions are
WebAssembly modules and are not compatible with JavaScript extensions written for other
applications.

## Screenshots

All screenshots show a made-up demo cluster.

![Cluster overview with pod counts, pods needing attention and resource usage](docs/screenshots/overview.png)

| Usage history from Prometheus | Resource details |
| --- | --- |
| ![CPU usage of a pod over 24 hours, with its requests and limits](docs/screenshots/pod-usage.png) | ![Status, scheduling, volumes and containers of a pod that keeps restarting](docs/screenshots/pod-details.png) |

| YAML editor | Pod logs |
| --- | --- |
| ![Deployment manifest with syntax highlighting](docs/screenshots/yaml-editor.png) | ![Logs of a pod in the bottom dock](docs/screenshots/pod-logs.png) |

The MCP page sets what AI agents may read or change, per cluster and per namespace:

![MCP access page with read-only access and write safeguards](docs/screenshots/mcp-access.png)

## Layout

- `crates/kubecraft-core` — headless Kubernetes back end, independent of the UI: kubeconfig
  inventory, client sessions, resource queries.
- `crates/kubecraft` — the desktop application: egui window, context browser, pod list.
- `crates/kubecraft-l10n` — interface text as Fluent catalogs under `locales/`.
- `crates/kubecraft-ext` — extension manifest and sandboxed WebAssembly extension host, with
  fuel limits and capability checks (`docs/EXTENSIONS.md`).
- `crates/kubecraft-mcp` — Model Context Protocol server over stdio with per-context and
  per-namespace access policy, approvals, activity journal and client diagnostics,
  configured from the app's MCP page (`docs/MCP.md`).

## Releases

Tagging `vMAJOR.MINOR.PATCH` on `main` triggers the release workflow and publishes Linux
(DEB, RPM, AppImage), Windows (NSIS) and macOS (DMG) packages with changelog notes. See
[RELEASING.md](RELEASING.md) for the release checklist, version bump, tagging and packaging
details.

## Build and run

```sh
cargo run -p kubecraft
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Kubeconfig is read from `--kubeconfig <file>`, `$KUBECONFIG`, or `~/.kube/config`. Additional
kubeconfigs can be added in the app from the cluster menu or the welcome page
(*Add cluster from kubeconfig*): paste YAML or choose a file. They are stored as private files
under the user configuration folder (`$XDG_CONFIG_HOME/kubecraft/kubeconfigs` on Linux) and
are not merged into `~/.kube/config`. Changes to kubeconfig files are picked up automatically.

Run options:

```
kubecraft [--kubeconfig <path>] [--language <code>] [--page <view>] [--light] [--help]
kubecraft mcp --stdio
```

Interface languages: English (`en`) and French (`fr`); select the language in Settings
or pass `--language <code>` for a one-run override.

The MCP subcommand runs the Model Context Protocol server over stdio; see `docs/MCP.md`
and the MCP page in the sidebar for per-context and per-namespace permissions, write
safeguards, approvals, activity and client diagnostics. Pass `--kubeconfig <path>` to the
subcommand when the app uses a custom kubeconfig.

## Interface

The window follows the Freelens workspace layout in native egui:

- top bar with home, back and forward navigation, the search and a tabbed Settings dialog for
  application (interface language, integrated title bar, maximized startup, updates,
  locale timezone), appearance (System/Dark/Light and zoom), Kubernetes (Helm binary path),
  editor (font size and line numbers), terminal (shell path, font size and scrollback)
  and extensions (folder, reload and loaded command counts);
- cluster sidebar with the context avatar and dropdown, a menu filter, and the
  Cluster / Nodes / Workloads / Config / Network / Storage / Namespaces / Events /
  Helm / User Management / Custom Resources navigation tree;
- cluster overview with context facts, pod summary cards and pods needing attention;
- Pods list with namespace selector, filter, striped table, status dots and the
  right-hand details drawer;
- bottom dock with Terminal and Pod logs tabs, and the teal status bar.

The default palette mirrors the Freelens tokens (`#36393e` sidebar, `#1e2124` main
background, `#262b2f` content panels); the dark theme keeps the `#00a7a0` primary teal,
while the light theme darkens it to `#00807b` for readable text and icon contrast.

On Wayland the toggle relies on the compositor honouring client-side decorations
(`xdg-decoration`) or winit's fallback frame; when the window backend cannot report a
supported window handle, the integrated title bar toggle is hidden and the system title
bar is kept.

## Features

- **Pages**: Pods, Nodes, Namespaces, Workloads Overview, Deployments, Daemon Sets,
  Stateful Sets, Replica Sets, Replication Controllers, Jobs, Cron Jobs, Config Maps,
  Secrets (type and key count only), Resource Quotas, Limit Ranges, Horizontal/Vertical
  Pod Autoscalers, Pod Disruption Budgets, Priority Classes, Runtime Classes, Leases,
  Mutating/Validating Webhook Configs, Mutating/Validating Admission Policies and their
  Bindings, Services, Endpoints, Endpoint Slices,
  Ingresses, Ingress Classes, Network Policies, Persistent Volumes, Persistent Volume
  Claims, Storage Classes, Volume Attachments, Events, Custom Resource Definitions,
  User Management (Service Accounts, Roles, Role Bindings, Cluster Roles, Cluster Role
  Bindings), Helm Releases and Charts (through the configured Helm binary, defaulting to
  `helm` from PATH when installed).
- **Helm releases**: the drawer of a release shows its supplied and computed values, its
  manifest with the data of Secrets hidden until asked for, its notes and its history. A
  release can be rolled back to a chosen revision, uninstalled, or upgraded with edited values
  and a chosen chart version after a server-side dry run that lists the resources it changes.
  Helm does not record where a chart came from, so an upgrade asks for its source.
  Changing a release needs write access to `secrets`, where Helm stores it, and to the
  resources of its chart.
- **Custom resources**: the kinds defined by the cluster are listed in the sidebar by API
  group, follow added, changed and removed definitions, and can be searched, pinned and
  opened from the details of their definition. Instances are listed and watched live in the
  stored version when it is served, with the columns of the definition
  (`additionalPrinterColumns`, except those of `-o wide`), and have details, events, YAML
  editing and deletion. Paths of columns may use keys, indexes, `[*]` and filters on one
  field; a column with any other path shows `?`.
- **Sorting**: a column heading of pods, resources, custom resources and Helm releases sorts
  ascending, then descending, then back to the default order by namespace and name. Ages,
  counts, ready ratios, quantities such as `250m` or `1Gi`, durations and versions are compared
  by value, missing values come last, and each page remembers its sort until the app closes.
- **Actions on several rows**: select rows with their checkboxes, Shift for a range, Ctrl (Cmd
  on macOS) on a row, or the heading checkbox for every row that passes the filter. The
  selection follows the objects through live updates and ends with the context, page or
  namespace. Delete works for every kind except Helm pages; scale for Deployments, Stateful
  Sets, Replica Sets and Replication Controllers. The confirmation lists every object, with
  those hidden by the filter marked, and the context and namespaces. At most eight requests
  run at once, each object gets its own result, and failures can be retried. An object
  recreated under the same name in the meantime is left alone. Deleting needs the `delete`
  verb on the kind, scaling `patch`.
- **Search**: Ctrl+K (Cmd+K on macOS) or the magnifier in the top bar finds pages, and
  objects of any kind, custom ones included, by name and namespace. Exact names come first,
  then names that start with the words, then names that contain them, then matches in the
  namespace only. With `ns:`, objects in a namespace of exactly that name come before those in
  namespaces that only start with it. Arrows and Page Up/Down select, Enter opens the page
  with the details drawer, Escape closes.
  - `kind:deploy` limits the kinds: a singular, plural or usual short name, `plural.group`,
    or the start of one of them when no kind has that exact name.
  - `ns:shop` limits the namespaces to those that start with `shop`.
  - Each filter takes several values, as in `api kind:pod,svc ns:shop`. All words have to
    match.
  - The dialog says which kinds were refused, failed or were cut short. Events are only
    searched with `kind:event`. At most 10,000 objects per kind, 100,000 in total and 500
    kinds are read, and names are reused for a minute, so very recent objects may be missing.
    Results are not refreshed while the dialog stays open unchanged; **Search again** reads
    everything again.
- **Favorites**: every sidebar page can be pinned with its star; pinned pages are stored
  in `favorites.json` in the user configuration folder and listed on the Favorites page.
- **Namespace-limited access**: picking a namespace limits lists, watches, pod metrics and
  Helm releases to it. Credentials without cluster-wide rights work too: when listing every
  namespace is refused, Kubecraft shows the namespace of the kubeconfig context (or
  `default`) and says so. When the namespaces cannot be listed, type the ones you can use in
  the namespace menu; they are remembered per context in `namespaces.json` in the user
  configuration folder. See [Required RBAC](#required-rbac).
- **Logs**: pod details open the bottom dock on the pod logs, starting with the last 1000
  lines and following new output, with ANSI SGR colors. Choose the container (init and
  ephemeral ones included), pause, read the log of the instance before the last restart,
  show timestamps, search, and copy or save the displayed lines. The panel keeps the last
  10,000 lines (4 MiB at most). Hiding it closes the stream; showing it again starts over
  from the last 1000 lines. Logs need `get` on `pods/log` in the pod namespace; `get` on
  `pods` is optional and lets Kubecraft list the containers.
- **Terminal**: pod details open an interactive shell TTY (default `/bin/sh`, configurable
  in Settings) in the bottom dock over the Kubernetes exec WebSocket, rendered with a VT
  emulator (colors, cursor, resize, clipboard copy/paste, configurable font size and
  scrollback, control keys and arrows). A pod with several containers asks which one to
  use. Pod exec needs `get` and
  `create` on the `pods/exec` subresource in the pod namespace; Kubecraft reports the
  required RBAC verbs when the API returns Forbidden:
  `kubectl auth can-i get pods --subresource=exec -n <namespace>` and
  `kubectl auth can-i create pods --subresource=exec -n <namespace>`.
- **Live watch**: while viewing pods, the overview, or a built-in resource page, Kubernetes
  watch streams keep the table updated in real time and reconnect automatically.
- **Port forwarding**: the Port Forwarding page (Network section) lists saved local TCP
  forwards to pods and services with name, namespace, kind, pod port, local port, protocol,
  address, status, search, resizable columns, an actions menu (Open, Copy, Edit,
  Start/Retry, Stop, Delete) and a details panel on row selection. Start a forward directly from the Ports
  section of a Service or Pod details panel with its Forward… button (or Remove when a
  forward already exists for that port), choosing a specific local port or leaving it
  empty for an OS-assigned free port. Auto-assigned local ports are ephemeral per start or
  restart; set a fixed local port if you need a stable copied address. Service ports resolve to a backing pod (with a five-second resolution cache, so rolling updates are picked up shortly after). Ports are bound on loopback only. Saved forwards
  reconnect automatically when their cluster context is opened again. **Stop** stops the
  listener while keeping the rule saved in a stopped state (no automatic restart); **Start**
  resumes it; **Delete** removes the saved rule. Port forwarding needs `get` and `create`
  on `pods/portforward` and read access to the target pod; Service targets also need `get`
  on services and `list` on pods in the target namespace to resolve the selector. RBAC
  denials include the required verbs and namespace. Deleting a rule asks for confirmation;
  stopped rules from other/removed contexts remain listed in a separate section so they
  can be removed. Open is offered for ports whose declared name looks HTTP(S) or whose
  number is a common web port (HTTPS is assumed for 443/8443); other raw TCP targets keep
  Copy address. Declared non-TCP ports stay visible read-only in Service/Pod details, and
  Pods without a declared TCP port keep a manual TCP port action.
- **Metrics**: the cluster overview and open node/pod detail graphs query metrics-server
  (`metrics.k8s.io/v1beta1`) every five seconds and draw Freelens-style CPU, memory and pod
  graphs over 5 minutes, 15 minutes or 1 hour, with usage, requests, limits, allocatable
  capacity and capacity legends and cluster CPU/memory/pods donut gauges. History is kept
  in memory for the current context only (switching contexts clears it), capped to 64 node
  and 200 pod series, preferring the selected resource and already tracked active series.
  Requests and limits still display when metrics-server is unavailable if pod list
  permission is available, and capacity/allocatable with node list permission. Cluster
  and node limit lines are only shown when every active pod in scope declares a finite
  limit for that resource; otherwise the limit line is omitted. Cluster CPU/memory usage
  requires a NodeMetrics sample for every node in the Nodes list, with missing samples
  surfaced as a warning. metrics-server exposes neither network nor filesystem usage; those
  graphs need Prometheus.
- **Prometheus history**: with a Prometheus in the cluster, pod, node, cluster and Service
  graphs show CPU, memory, network and filesystem usage (plus running pods for nodes and the
  cluster) over 1 hour to 2 months. Kubecraft detects the services created by the Prometheus
  Operator and the usual Helm charts; the gear beside the time range sets another service,
  port, HTTPS or path prefix for the current context, or turns Prometheus off. Queries go
  through the Kubernetes API server, so they need `get` on `services/proxy` in the Prometheus
  namespace; detection also needs `list` on services across the cluster, and Service graphs
  `list` on pods. Without Prometheus, CPU, memory and pod graphs fall back to the
  metrics-server samples for up to 1 hour. Limits: how far back the graphs go depends on the
  retention of Prometheus (15 days by default); node graphs prefer node-exporter; some
  container runtimes report no filesystem usage per pod; a Service graph sums the workloads
  it selects now, including their earlier pods, but not workloads it no longer selects; a
  Prometheus that asks for its own login or that covers several clusters is not supported.
- **Admission pages**: Mutating/Validating Webhook Configs and Mutating/Validating
  Admission Policies and their Bindings are listed with webhook counts, failure policy,
  reinvocation policy, validations count and validation actions, with details and YAML.
- **Active WebAssembly extensions**: `kubecraft-ext` loads extensions from
  `<config>/extensions/` (or `$KUBECRAFT_EXTENSIONS_DIR`), runs them in the pure-Rust Wasmi
  interpreter with fuel limits and capability-checked host imports (`read`, `log`, async
  `logs`, async `exec`), calls the JSON ABI and renders declarative views. The Extensions page lists commands, errors
  and extension logs; see `docs/EXTENSIONS.md` and `examples/hello-extension/`.
- **Actions**: delete pods and resources with a confirmation dialog, scale Deployments,
  Stateful Sets, Replica Sets and Replication Controllers, and edit a resource YAML from
  the details drawer. Saving first shows a diff (Secret values stay hidden) and the result of a
  server-side dry run. If the resource changed in the meantime nothing is overwritten: the
  change is shown, and you can reapply your edits or reload. Comments are not saved, and
  reapplied edits replace whole lists.
- **Workload actions**: the details drawer restarts Deployments, Stateful Sets and Daemon
  Sets, rolls a Deployment back to a revision chosen from its Replica Sets (age, images and
  change cause), pauses and resumes its rollout, and suspends, resumes or triggers a Cron
  Job. They write the same fields as `kubectl rollout` and `kubectl create job --from`.
  Restart, rollback and trigger ask for confirmation; a paused Deployment has to be resumed
  before a restart or a rollback. Kubecraft reports that the request was accepted and does
  not wait for the rollout to finish. Trigger needs the `get` verb on `cronjobs` and `create`
  on `jobs`. The other actions need `patch` on the workload, plus `get` for restart and
  rollback, and `list` on `replicasets` for rollback.
- **Create**: the plus button in the top bar opens a YAML editor for the current cluster:
  paste, open a file, or start from a template (Deployment, Service, Config Map, Secret,
  Ingress, Job, Cron Job, Namespace). One text holds up to 100 objects and 1 MiB, separated by
  `---` or in a `List`. Kinds are looked up in the cluster, so custom resources work, and
  objects without a namespace go to the one shown in the dialog. Each object is dry-run and can
  be reviewed before anything is created; a misspelt field is refused. Namespaces and Custom
  Resource Definitions are created first, and what depends on them can only be checked at that
  point. Existing objects are skipped, never overwritten. Every object gets its own result, and
  after a partial failure only the rest is retried; nothing that was created is removed. Limits:
  YAML merge keys (`<<`) are refused, and an object whose dry run needs another new object that
  is neither its namespace nor its definition, such as a Pod with a new Service Account, has to
  be created after it. Creating needs the `create` verb, for the dry run too.
- **Node actions**: the details drawer cordons, uncordons and drains a node, and the node list
  has a Scheduling column. A drain works like `kubectl drain`: it cordons the node, evicts its
  pods through the Eviction API so that PodDisruptionBudgets are respected, asks again for
  refused evictions, and waits until the pods are gone. Static pods and Daemon Set pods stay.
  It stops if the node is uncordoned, deleted or replaced meanwhile.
  A preview lists what will be evicted; pods without a controller and pods with `emptyDir` data
  each need a choice that is off by default. The grace period and the time limit (10 minutes by
  default) can be changed. Kubecraft itself does the work, one drain at a time: leaving the
  context stops it, closing the window asks first, and if Kubecraft is killed it ends there.
  Ending a drain never uncordons the node, and evicted pods are not restored. Cordon and
  uncordon need `patch` on `nodes`; a drain also needs `get` on `nodes`, `list` on `pods` in the
  whole cluster and `create` on `pods/eviction`.
- **MCP server**: `kubecraft mcp --stdio` exposes read and write Kubernetes tools
  (`list_contexts`, `list_resources`, `get_resource`, `get_pod_logs`, `list_pod_metrics`,
  `apply_resource`, `scale_resource`, `delete_resource`, `exec_pod`, `port_forward`,
  `stop_port_forward`) to MCP clients. Contexts are disabled by default; the MCP page
  configures each cluster with Disabled / Read-only / Modify / Full namespace rules
  (exact names and `prefix-*` patterns), Observation and Debug quick profiles, write
  approvals, write expiry, exec/port-forward safeguards and read-only cluster-scoped
  resources. Secret `data` and `stringData` values are always redacted, responses are
  size-limited, and the Access / Activity / Clients tabs show inputs, pending approvals,
  the local activity journal, recently seen clients, blocking, client snippets and
  diagnostics; see `docs/MCP.md`.
- **Details drawer**: selecting a row shows the properties of the object (labels, annotations,
  owner, conditions) and what matters for its kind, such as the containers of a pod with
  their state, environment, mounts, probes, command, requests and limits, the rules of an
  Ingress or Role, or the entries of a Config Map. Related pods, jobs and Endpoint Slices and
  events are read every ten seconds while the drawer is open, and links open the related
  objects. The drawer shows the 30 newest of the first 500 events the API server returns, so
  newer ones can be missing for an object with more events than that. This needs `get` on pods and `list` on events and the related
  kinds; what cannot be listed shows its error and the rest stays visible. Variables and
  volumes that come from a Secret only name it, while literal environment values are shown as
  they are in the pod. Annotations, Config Map entries, environment values, commands and
  messages are cut at 4000 characters. The YAML tab shows the whole object, including the
  encoded data of a Secret.
- **Updates**: Kubecraft asks GitHub for the latest stable release at startup and once a day
  (Settings can turn this off) and shows its notes. Nothing is downloaded before you agree.
  The signature is verified before installing; DEB and RPM packages then ask for an
  administrator password through `pkexec`.
- **Navigation**: back/forward history, context switcher, shared namespace and text
  filters, refresh per page, details drawer.

## Required RBAC

Kubecraft only uses the rights of the selected kubeconfig context. Each page needs `list`
and `watch` on the kind it shows; without `watch` the list is read again every 30 seconds
and a message says that live updates are interrupted.

| To use | Verbs and resources | Where |
| --- | --- | --- |
| Pods and other namespaced pages | `list`, `watch` on the kind, such as `pods` or `deployments.apps` | A `Role` in each namespace, or a `ClusterRole` for all namespaces |
| Current pod usage | `list` on `pods.metrics.k8s.io` and `pods` | Same as the pods |
| Helm Releases | `list` and `get` on `secrets` | Same as the releases |
| Namespace menu | `list` on `namespaces` | `ClusterRole`; optional, names can be typed instead |
| Custom resources | `list`, `watch` on the kind, such as `certificates.cert-manager.io` | Same as built-in kinds of that scope |
| Columns and live changes of custom resources | `list`, `watch` on `customresourcedefinitions.apiextensions.k8s.io` | `ClusterRole`; optional, without it the kinds are read from the API groups every few minutes |
| Search | `list` on the kinds to find | Same as those kinds; without `ClusterRole` rights up to 20 namespaces are searched: the picked or kubeconfig one, the typed ones, then those of the cluster when they can be listed |
| Nodes, Persistent Volumes, Cluster Roles and other cluster-scoped pages | `list`, `watch` on the kind | `ClusterRole` |
| Node usage and cluster totals | `list` on `nodes`, `nodes.metrics.k8s.io` and, in all namespaces, `pods` | `ClusterRole` |

Logs, terminals, port forwards, usage history and changes need the additional rights listed
with each feature above. A minimal role to browse workloads in one namespace:

```yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: kubecraft-viewer
  namespace: team-a
rules:
  - apiGroups: [""]
    resources: [pods, services, configmaps, events]
    verbs: [get, list, watch]
  - apiGroups: [apps]
    resources: [deployments, statefulsets, daemonsets, replicasets]
    verbs: [get, list, watch]
  - apiGroups: [metrics.k8s.io]
    resources: [pods]
    verbs: [list]
```

Bind it with a `RoleBinding`, and set `namespace: team-a` in the kubeconfig context so that
Kubecraft opens there. Extensions still read every namespace at once, so they get no data
for the kinds these credentials cannot list cluster-wide.

## Status

Kubecraft is under active development. Its version is still 0.x, so settings, the extension
ABI and the MCP tools can change between releases. The features above are part of the
current version; [CHANGELOG.md](CHANGELOG.md) lists what each release brought.

Known limitations:

- Windows and macOS builds are not signed, so both systems warn on first launch.
- Kubecraft offers new versions and installs them when you agree, but copies up to 0.3.0
  cannot: install the next version once from the
  [releases page](https://github.com/greenjava/kubecraft/releases). Local builds, read-only
  locations and image-based Linux systems only link to that page.
- Windows packages are x64 only.

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for how the application is built.
