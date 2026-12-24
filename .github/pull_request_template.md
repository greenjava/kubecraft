## Problem and change

<!-- Describe what happens today and what changes for users with this PR. For a bug fix, include the cause when known. -->

## Related issues

<!-- Link issues with "Closes #123" only when this PR completes the issue. -->

## What changed

<!-- Short bullets for the notable code, UI, documentation or tooling changes. -->

## Verification

<!-- List the exact checks that ran and their results. Say explicitly when a check or platform did not run.
     Examples:
     - `cargo fmt --all --check`
     - `cargo clippy --workspace --all-targets -- -D warnings`
     - `cargo test --workspace`
     - manual screenshot or mock cluster run, with the platform and command used
-->

## Visual evidence

<!-- For visible or interactive UI changes, attach before/after screenshots or a short recording with sample data. -->

## Architecture, security and dependencies

<!-- Cover the parts that apply, otherwise write "N/A":
     - new crates or dependency changes (purpose, licence, maintenance, transitive risk)
     - kubeconfig handling, file permissions, credentials or secrets
     - subprocess calls (helm/kubectl), argument handling and error paths
     - WebAssembly host ABI/capability changes and docs/EXTENSIONS.md updates
     - watch/terminal threads, cancellation and resource limits -->

## Risks and rollback

<!-- Biggest risk of the change, how it was mitigated, and how to revert or recover. Write "N/A" for low-risk changes. -->

## AI disclosure

AI assistance is allowed; complete this section for every PR.

- [ ] I did not use AI for this PR.
- [ ] I used AI for this PR.

### Tools and models

<!-- Name the tools and models used, for example "OpenCode with a coding model". -->

### How AI was used

<!-- Describe what AI helped with and which parts it affected. Summarize your own verification above. -->

## Review checklist

- [ ] The PR targets `dev` (not `main`) and stays focused on one feature or fix.
- [ ] I ran `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`, or explained what could not run.
- [ ] User-facing text goes through the Fluent catalogs in `crates/kubecraft-l10n/locales/en/`.
- [ ] No real kubeconfig, token, password, cluster secret or personal data is included in code, logs, fixtures or screenshots.
- [ ] Notable changes include a `changelog.d/<name>.<category>.md` fragment.
- [ ] Documentation is updated where behaviour or the extension ABI changed.
- [ ] CodeRabbit review comments were addressed or answered with a reason.
