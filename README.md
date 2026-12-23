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

## Status

Milestone 1: Freelens-style application shell, kubeconfig context inventory, cluster
connection, overview, pod listing with details drawer. Resource browser for other
kinds, actions, terminal, port-forward and the WebAssembly extension host come next.
See `docs/ARCHITECTURE.md`.
