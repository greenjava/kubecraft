# Kubecraft contributor and agent conventions

Kubecraft is a native Rust/egui Kubernetes IDE (Freelens-style UI) split into the
`kubecraft` app, headless `kubecraft-core`, sandboxed `kubecraft-ext` WebAssembly host and
`kubecraft-l10n` Fluent catalogs. User-facing documentation is English.

## Language

- Talk to the maintainer in French unless they switch languages.
- Keep code, comments, docs, changelog fragments, commit messages and PR bodies in English.
- Never expose real kubeconfigs, tokens, passwords, cluster secrets or personal data in
  commits, tests, screenshots or PR descriptions; use placeholders or temporary fixtures.

## Branch, PR and merge workflow

- `dev` is the integration branch. Open feature/fix PRs against `dev`, never `main`.
- Start each change from the latest `origin/dev` on a focused branch such as
  `feat/<slug>`, `fix/<slug>` or `docs/<slug>`.
- Use the template in `.github/pull_request_template.md`: problem/change, what changed,
  verification, visual evidence when UI changes, architecture/security/dependencies,
  risks/rollback, AI disclosure and review checklist.
- Run local checks before pushing:
  - `cargo fmt --all --check`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `cargo test --workspace`
- Wait for CI and CodeRabbit review; address or answer every CodeRabbit thread and resolve
  it after pushing the correction. Do not merge with failing or pending required checks.
- Merge with **squash and merge** using a conventional emoji subject line and an English
  bullet body, for example:
  - subject: `🐛 fix extension logs and exec review findings`
  - body: `- drain stdout/stderr to EOF while keeping capture limits`
- Delete the feature branch after merging. Keep `dev` clean and synchronized.
- `main` is the stable release branch: update it only at release time by fast-forwarding
  from `dev` (see `RELEASING.md`). Never force-push or delete `main` or `dev`; minimal
  branch protection blocks both (including for admins).

## Commit style

Use an emoji + concise English imperative summary (for example `✨ add ...`, `🐛 fix ...`,
`👷 add ...`, `🔧 address ...`, `📝 archive ...`). Add a short English bullet body when the
change is not obvious from the subject.

## Releases and changelog

- Follow `RELEASING.md` for version bumps, tags, package builds and limitations.
- Workspace version lives in root `Cargo.toml` `[workspace.package]`; refresh `Cargo.lock`
  with `cargo check --workspace` after bumping. `node scripts/check-release-tag.mjs vX.Y.Z`
  validates tag/version agreement.
- Every notable user-visible PR adds a fragment `changelog.d/<name>.<category>.md` where
  category is `added`, `changed`, `deprecated`, `removed`, `fixed` or `security` (see
  `changelog.d/README.md`). Do not edit `CHANGELOG.md` in feature PRs.
- Preview notes with `node scripts/changelog.mjs notes <tag>`.
- Publish releases from an annotated `vX.Y.Z` tag on `main`; the Release workflow verifies
  the tag, runs checks, packages Linux (DEB/RPM/AppImage), Windows (NSIS) and macOS (DMG)
  and publishes a GitHub Release. Tags containing `-` publish as prereleases.
- After publication, archive fragments in a follow-up PR against `dev` with
  `node scripts/changelog.mjs archive <version> <YYYY-MM-DD>`; it reads the tag, updates
  `CHANGELOG.md` and deletes only unchanged tagged fragments.
- Document packaging/signing limitations honestly (currently unsigned Windows/macOS builds,
  no auto-updater, no Homebrew/WinGet/Snap/Flatpak publishing).

## Code and documentation rules

- Keep `kubecraft-core` headless (no egui/UI state); run network and Kubernetes I/O on the
  Tokio runtime, not the egui UI thread, and send results back through channels while
  requesting repaint. Stop stale watches, terminals and extension runs on context/page
  changes and reject stale async results.
- Keep `kubecraft-ext` sandboxed: preserve fuel metering, input/output byte caps, pending
  request limits, manifest validation, guest memory bounds and capability checks for all
  host imports. Update `docs/EXTENSIONS.md` when the ABI or schema changes.
- User-facing UI text belongs in the Fluent catalogs under
  `crates/kubecraft-l10n/locales/en/`; English is the source language. Do not concatenate
  translated sentence fragments; keep new keys present in English catalogs.
- Protect secrets and permissions: only expose secret type/key count, keep stored custom
  kubeconfigs owner-only on Unix, bound memory/streams, and handle RBAC failures with
  actionable errors.
- Keep docs in sync with behavior and limitations, especially `README.md`,
  `RELEASING.md`, `docs/ARCHITECTURE.md` and `docs/EXTENSIONS.md`. Add focused tests for
  parsers, error paths and new behavior; include visual verification for UI changes when
  possible.
- CodeRabbit's path instructions live in `.coderabbit.yaml`; check them when touching core,
  extensions, UI, localization, workflows or docs.

## Session organization

- Use one session per PR/feature so context, branch and review stay focused; keep a separate
  project session for releases, branch protection, repository metadata and changelog
  housekeeping. Give sessions descriptive titles.
