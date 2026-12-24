Review like a careful Rust maintainer: focus on correctness, panics, resource
limits, concurrency, secrets, capability checks and mismatches with docs or the
PR description. Skip style nitpicks already caught by rustfmt or Clippy. Do not
review `Cargo.lock` unless dependency changes affect security or supply chain.

Read the changed files thoroughly: read large files in full with read_file
line ranges and use search_code to check usages of new fields, error flags,
state and helpers across the workspace. Verify every new error field is consumed
and surfaced, partial failures and stale async results are handled, unavailable
metrics are not shown as zero, and Kubernetes semantics (pod-level resources,
pod overhead, restartable init containers) are respected. Treat failing cargo
fmt, clippy or test output as blocking findings with the exact error.

- `crates/kubecraft-core/**`: this crate is headless and must not depend on egui
  or UI state. Flag panics (`unwrap`, `expect`, indexing) in non-test code,
  blocking I/O in async tasks, unbounded memory growth, missing error
  propagation, and secret values exposed through resource cells or details.
  Kubeconfig storage writes must stay owner-only on Unix. Actions and watches
  must respect the selected context source (default kubeconfig or explicit
  file), cancellation and reconnect loops. Kubernetes API objects may be
  partial; check missing fields and RBAC failures are handled as user-visible
  errors.
- `crates/kubecraft-ext/**`: the extension host runs untrusted WebAssembly with
  fuel metering and no network or filesystem imports. Flag any path that removes
  or weakens fuel limits, output or input size caps, pending request limits,
  manifest validation, guest pointer bounds checks, UTF-8/JSON validation or
  capability checks for `kubecraft.read`. Host imports must never expose cluster
  data for kinds not allowed by the manifest's read capability. ABI or schema
  changes require updates to `docs/EXTENSIONS.md`.
- `crates/kubecraft/**`: this is the egui/eframe UI. Flag network or Kubernetes
  I/O on the UI thread, state borrowed or mutated across frames incorrectly,
  unbounded in-memory buffers, and UI text missing from the Fluent catalogs under
  `crates/kubecraft-l10n`. Check that new background tasks send results through
  channels and request repaint, that stale watch/terminal tasks stop on context
  or page changes, and that action dialogs handle errors. For user-facing
  changes, note where visual verification or screenshots are expected.
- `crates/kubecraft-l10n/**`: English under `locales/en` is the source language.
  Flag keys referenced in code but missing from English, untranslated keys that
  do not fall back gracefully, and sentences assembled by concatenating
  translated fragments.
- `.github/**`: flag unpinned or untrusted actions, missing least-privilege
  permissions, commands that could expose secrets, and cache or concurrency
  settings that could make required checks stale or flaky. Keep the PR template
  verification, security, AI disclosure and review notes clear.
- `docs/**`: documentation must match actual behavior, list limitations honestly
  and stay in sync with `docs/ARCHITECTURE.md` and `docs/EXTENSIONS.md`.
