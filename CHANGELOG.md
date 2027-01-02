# Changelog

All notable changes to Kubecraft are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2027-01-02

### Added

- Get told about new Kubecraft versions, read their notes, and install them from the app after their signature is verified. Settings can turn the daily check off.
- Create resources from YAML with the plus button in the top bar: paste, open a file or start from a template, with several objects and custom resources in one text. Each object is checked by the API server and reviewed first, existing objects are never overwritten, and after a partial failure only the rest is retried.
- Browse custom resources: the sidebar lists the kinds of the cluster by API group and follows their definitions, and each kind has a live list with its own columns, details with conditions and events, YAML editing, deletion and favorites. Without the right to list definitions, kinds are found through the API groups.
- Search the whole context with Ctrl+K (Cmd+K on macOS) or the top-bar magnifier: pages and resources of any kind, custom ones included, by name and namespace, with `kind:` and `ns:` filters. The dialog says which kinds could not be searched completely.
- Manage Helm releases from their details: read values, manifest, notes and history, upgrade with edited values after a dry-run preview, roll back to a chosen revision, and uninstall. Secret data in manifests stays hidden until asked for.
- Use Kubecraft with credentials limited to some namespaces: picking a namespace now limits lists, live updates, pod metrics and Helm releases to it, a refused cluster-wide list falls back to the namespace of the kubeconfig context, and namespaces that cannot be listed can be typed and are remembered per context.
- Cordon, uncordon and drain nodes from the details drawer. A drain previews the pods to evict, respects PodDisruptionBudgets, shows the progress of each pod and can be stopped. The node list shows whether scheduling is disabled.
- Follow pod logs live: choose the container, pause, read the log from before the last restart, show timestamps, search, and copy or save the displayed lines. Terminals can also be opened in a chosen container.
- Sort pods, resources, custom resources and Helm releases by any column, with ages, counts, ratios, quantities and versions compared by value, and select several rows to delete or scale them together: the confirmation lists every object, each one gets its own result, and failures can be retried.
- Restart Deployments, Stateful Sets and Daemon Sets, roll a Deployment back to an earlier revision, pause or resume its rollout, and suspend, resume or trigger Cron Jobs from the details drawer.
- Saving an edited YAML now opens a review first: a line diff of the change, with Secret values hidden, and a server-side dry run that reports validation and admission errors before you confirm.

### Fixed

- The Cluster page header names the namespace whose pods are shown instead of the one set in the kubeconfig.
- List Helm releases with Helm 4, which no longer accepts `helm list --all`.
- Keep the window responsive when many objects of a long list change at once: live updates are now grouped instead of copying the whole list for every change.
- Interrupted live updates, such as a missing `watch` right, are now shown above the list instead of being retried silently, and access errors name the missing RBAC verbs and resource.
- YAML edits are no longer lost when the resource changes on the server, the list reloads or you navigate away: conflicts show what changed and let you reapply your edits or reload, and leaving with unsaved edits asks first.

## [0.3.0] - 2026-12-31

### Added

- Pod, node, cluster and Service graphs can read CPU, memory, network and filesystem usage from Prometheus over 1 hour to 2 months. Prometheus is detected automatically or set per context from the gear beside the time range, and graphs show the values under the pointer.
- The details drawer now shows far more about every resource: labels, annotations, owner, conditions, volumes, containers (state, image, environment, mounts, probes, command, requests and limits), Service endpoints, rules, related pods or jobs, and recent events. Links open the related node, volume source, owner or pod. The Details tab leaves out the `data` and `stringData` of Secrets; the YAML tab still shows their encoded data.
- The resource YAML and kubeconfig editors now color keys, values, comments and other YAML syntax in both themes.

### Fixed

- Correct the 0.2.0 release note that called the MCP server read-only: access is denied by default, but namespaces set to Modify allow create, update, patch and scale, and Full also allows delete. Deletions and Secret writes always ask for approval; other changes ask while `Confirm modifications` is on.
- The status bar shows the version of the running app instead of always 0.1.0.

## [0.2.0] - 2026-12-28

### Added

- Add an optional integrated title bar in Settings that folds window dragging and minimize, maximize and close controls into the top bar to save vertical space; the choice is saved across launches.
- Manage MCP access per cluster and namespace with Disabled, Read-only, Modify and Full rules, Observation and Debug profiles, write approvals, expiry and exec/port-forward safeguards, plus an Activity tab (approvals and local journal) and a Clients tab (snippets, blocking guardrail and diagnostics).
- Add a read-only Model Context Protocol server over stdio (`kubecraft mcp --stdio`) with an MCP page in the app to enable contexts per policy bound to their server URL, filter allowed namespaces for namespaced resources/logs/metrics (cluster-scoped kinds remain readable), redact Secret `data`/`stringData` values and last-applied annotations, and cap response sizes.
- Add Port Forwarding for pods and services: start a forward from the Ports section of a Service or Pod details panel, choose or auto-assign a loopback local port, then manage forwards in the Port Forwarding list with resizable columns, search, an actions menu (Open, Copy, Edit, Start/Retry, Stop, Delete), a details panel on row selection, status/address display and automatic reconnect when the context opens again.
- Expand Preferences into a tabbed Settings dialog with application (interface language, integrated title bar, maximized startup, locale timezone and status-bar clock), appearance (System/Dark/Light theme, zoom), Kubernetes (Helm binary path), editor (font size and line numbers), terminal (shell, font size, scrollback) and extensions (custom folder, reload and counts) settings. Add French translations and remove the redundant top-bar theme toggle now that appearance is configured in Settings.
- Add Freelens-style resource graphs on the cluster overview and in node and pod details, with CPU, memory and pod counts, usage history, requests, limits, allocatable capacity and capacity legends, plus cluster CPU/memory/pods donut gauges.
- Support screen readers, show which control has the keyboard focus, open the sidebar search with Ctrl+K, close dialogs with Escape, and mark statuses and chart lines with shapes as well as colours.

### Changed

- Give every screen the same buttons, cards, tabs, messages, tables and dialogs, with one text scale, aligned search fields and evenly spaced table rows, and add emoji to pages, sections, statuses and buttons.

### Fixed

- Raise the contrast of white text on teal in the dark theme, and of placeholders, disabled icons, selected rows, chart lines and coloured log text in both themes.
- Terminate exec-auth plugin descendants on a best-effort timeout (detached/daemonized helpers and a narrow PID-reuse window are not guaranteed to be handled), surface runtime warnings in the app status bar, and classify raw resource validation and non-zero exec exits with neutral error messages.
- Fix unreadable light-theme buttons, menu buttons and selectors by using a white default button surface with a high-contrast border, align input borders with the same control border, improve warning, error, success and info text contrast and darken the primary teal in the light theme, and use the active foreground for sidebar pins on active rows.
- Close a pod terminal tab automatically when its shell exits, and open every new pod terminal in its own dock tab instead of replacing the previous session.
- Render ANSI colors in the pod logs dock, make the add-cluster page scrollable so its action button stays reachable, and explain the `get`/`create` RBAC verbs required when pod exec is forbidden.
- Allow the integrated title bar on Wayland windows instead of keeping the system title bar.

## [0.1.0] - 2026-12-24

### Added

- Add clusters from kubeconfig inside the app by pasting YAML or choosing a file, stored as private files under the user configuration folder and reloaded on change.
- Enable system clipboard integration so pasted kubeconfig text works in the editor.
- Add a GitHub Actions CI workflow that runs rustfmt, Clippy with warnings denied, and workspace tests on Linux, macOS and Windows for pushes and pull requests targeting `dev` and `main`.
- Add a pull request template covering change summary, verification, visual evidence, architecture/security, risks, AI disclosure and a review checklist.
- Add CodeRabbit configuration for `dev`/`main` with repository-specific review instructions for the core, extension host, UI, localisation, workflow and documentation paths.
- Add capability-checked `kubecraft.read` and `kubecraft.log` host imports for WebAssembly extensions, with prefetched read-only resource snapshots from the current cluster and extension logs shown in the Extensions page.
- Replace the line-based pod terminal with a full VT emulator backed by alacritty_terminal: raw TTY input, arrows/control keys, colors, cursor, paste, scrollback and resize events over the exec WebSocket.
- Add capability-checked `kubecraft.logs` and `kubecraft.exec` host imports for WebAssembly extensions with a pending-then-cached render loop, bounded request queues, tail clamps and one-shot exec output limits.
- Clarify logs/exec host ABI, request JSON schemas, error codes and async render rounds in the extensions documentation.
- Add the Kubecraft workspace: native egui application shell, kubeconfig context inventory, cluster connection and pod listing, Fluent localization catalogs, and the WebAssembly extension contract skeleton.
- Add Favorites with sidebar pin stars and persisted keys, Workloads Overview, Helm Releases and Charts pages (via the helm CLI), and User Management RBAC resource pages.
- Add real pod log retrieval in the dock Logs tab with refresh, opened from pod details.
- Add delete confirmation dialogs for pods and resources, scale dialogs for workloads, and editable YAML with save in the resource details drawer.
- Add a tag-driven release workflow that verifies the tag against the workspace version, runs checks, packages Linux (DEB, RPM, AppImage), Windows (NSIS) and macOS (DMG) builds, and publishes a GitHub Release with changelog notes and assets.
- Add changelog assembly/archive scripts, release notes workflow, packaging metadata, icons, desktop entry, GPL license file and release documentation.
- Add AppImage preparation script with checksum-verified AppRun and xkbcommon mappings, X11 keyboard dependencies for DEB/RPM, and archive-safe macOS uploads.
- Browse built-in Kubernetes resources from the sidebar (workloads, config, network, storage, events, CRDs) with per-kind columns, namespace and text filters, refresh and a details drawer.
- Enable back and forward navigation history in the top bar.
- Add Logs and Terminal shortcuts in pod details that open the matching dock tabs.
- Hide the namespace selector on cluster-scoped resource pages and ignore stale namespace filters.
- Add an active Wasmi WebAssembly extension host that loads extensions from the config folder, executes the JSON ABI with fuel limits and renders declarative views on a new Extensions page.
- Add Mutating/Validating Webhook Configuration and Mutating/Validating Admission Policy and Binding pages with dedicated columns.
- Ship a hello-extension example and document the extension manifest, ABI and node schema.
- Stream pods, the overview and built-in resource pages with Kubernetes watch streams that update tables live and reconnect on closure.
- Add an interactive pod terminal in the dock over the Kubernetes exec WebSocket with line input and live sanitized output.
- Query metrics-server every five seconds on the cluster overview and draw CPU and memory sparklines plus top pods by CPU and memory.

### Changed

- Redesign the window after the Freelens workspace: top navigation bar, cluster sidebar with context switcher and resource categories, cluster overview, pod list with details drawer, bottom dock and status bar, in Freelens dark and light palettes.

