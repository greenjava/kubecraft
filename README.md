# Kubecraft

A native Kubernetes IDE for the desktop, written in Rust with egui, in the Craft Apps style.

Kubecraft is a clean-room implementation: it shares no code with Freelens, Lens or other
Kubernetes IDEs. Extensions target a WebAssembly (component model) host ABI and are not
compatible with JavaScript extensions written for other applications.

## Layout

- `crates/kubecraft-core` — headless Kubernetes back end, independent of the UI: kubeconfig
  inventory, client sessions, resource queries.
- `crates/kubecraft` — the desktop application: egui window, context browser, pod list.
- `crates/kubecraft-l10n` — interface text as Fluent catalogs under `locales/`.
- `crates/kubecraft-ext` — extension manifest contract and the WIT interface for the
  future WebAssembly extension host.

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
```

## Interface

The window follows the Freelens workspace layout in native egui:

- top bar with home, back and forward navigation and a theme toggle;
- cluster sidebar with the context avatar and dropdown, menu search, and the
  Cluster / Nodes / Workloads / Config / Network / Storage / Namespaces / Events /
  Helm / User Management / Custom Resources navigation tree;
- cluster overview with context facts, pod summary cards and pods needing attention;
- Pods list with namespace selector, filter, striped table, status dots and the
  right-hand details drawer;
- bottom dock with Terminal and Pod logs tabs, and the teal status bar.

The default palette mirrors the Freelens dark and light tokens (`#00a7a0` primary,
`#36393e` sidebar, `#1e2124` main background, `#262b2f` content panels).

## Supported resource pages

Pods plus a generic browser for built-in Kubernetes kinds: Nodes, Namespaces,
Deployments, Daemon Sets, Stateful Sets, Replica Sets, Replication Controllers, Jobs,
Cron Jobs, Config Maps, Secrets (type and key count only), Resource Quotas, Limit Ranges,
Horizontal/Vertical Pod Autoscalers, Pod Disruption Budgets, Priority Classes, Runtime
Classes, Leases, Services, Endpoints, Endpoint Slices, Ingresses, Ingress Classes,
Network Policies, Persistent Volumes, Persistent Volume Claims, Storage Classes, Volume
Attachments, Events and Custom Resource Definitions. Each page has the shared namespace
filter (for namespaced kinds), text filter, refresh action, per-kind columns and a
details drawer. Helm, Favorites, Workloads Overview and User Management remain
placeholders for later milestones.

## Status

Milestone 2: Freelens-style workspace, kubeconfig sources and file picker/paste flow,
context switching and navigation history, generic resource browser with details drawer,
pod details with dock shortcuts. Live watches, actions, real logs/terminal and the
WebAssembly extension host come next. See `docs/ARCHITECTURE.md`.
