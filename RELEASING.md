# Releasing Kubecraft

Releases are cut from a tag `vMAJOR.MINOR.PATCH` (or `vMAJOR.MINOR.PATCH-PRERELEASE`) on
`main`. Pushing the tag starts the **Release** GitHub Actions workflow, which checks the
tag against the workspace version, runs the Rust checks, builds Linux, Windows and macOS
packages, and publishes a GitHub Release with changelog notes and artifacts.

## Changelog

Every pull request adds its user-visible change as a fragment in `changelog.d/<name>.<category>.md`
where category is `added`, `changed`, `deprecated`, `removed`, `fixed` or `security` (see
[`changelog.d/README.md`](changelog.d/README.md)). Do not append to `CHANGELOG.md` in
feature PRs.

Preview the notes for a tag with:

```sh
node scripts/changelog.mjs notes v0.1.0
```

After a release is published, archive its fragments in a regular PR against `dev` from a
clone that has the release tag (`v0.1.0` by default):

```sh
node scripts/changelog.mjs archive 0.1.0 2026-12-24
```

The script reads the release fragments from the tag `v0.1.0` (or an explicit third `ref`
argument), inserts a dated `## [0.1.0] - 2026-12-24` section into `CHANGELOG.md`, and
deletes only fragments whose working-tree content still matches the tag. Fragments added
or edited after the tag are preserved for the next release, and `changelog.d/README.md`
stays in place. Commit the result in a changelog PR.

## Release checklist

1. **Green `dev`**: all feature PRs are merged into `dev` and CI plus review are green.
   Check `cargo test --workspace` and the changelog fragments you expect.
2. **Version**: set `version = "X.Y.Z"` under `[workspace.package]` in the root `Cargo.toml`
   (workspace members inherit it). Run `cargo check --workspace` so `Cargo.lock` records the
   new workspace version (release checks use `--locked`), then
   `node scripts/check-release-tag.mjs vX.Y.Z` to confirm the tag name matches. Commit both
   `Cargo.toml` and `Cargo.lock` in a release PR into `dev` if the version differs from the
   previous release.
3. **Fetch `dev`, then fast-forward `main` to it**:

   ```sh
   git fetch origin
   git switch dev
   git pull --ff-only origin dev
   git switch main
   git pull --ff-only origin main
   git merge --ff-only dev
   git push origin main
   ```

   Check that the local `dev` you promoted is the reviewed `origin/dev` tip (CI green)
   before merging into `main`.

4. **Tag the release** on `main` and push the tag:

   ```sh
   git tag -a vX.Y.Z -m "Kubecraft vX.Y.Z"
   git push origin vX.Y.Z
   ```

   The tag must match the workspace version, and its commit must be reachable from `main`
   (the workflow checks both). Tags containing a hyphen (for example `v0.2.0-rc.1`) publish
   as a GitHub prerelease.

5. **Watch the Release workflow**: it runs:
   - `verify`: checks the tag/version and `main` ancestry, then `cargo fmt --all --check`,
     `cargo clippy --locked --workspace --all-targets -- -D warnings` and
     `cargo test --locked --workspace`;
   - `linux`: builds x86_64 and aarch64 packages: DEB (cargo-packager), AppImage
     (cargo-packager) and RPM (cargo-generate-rpm);
   - `windows`: builds the x86_64 NSIS installer with cargo-packager;
   - `macos`: builds arm64 and x64 unsigned `.app` bundles and DMGs with cargo-packager;
   - `publish`: writes and signs `SHA256SUMS`, creates the GitHub Release with generated notes
     from `changelog.d`, uploads every artifact, and publishes it (prerelease when the tag has a hyphen).
6. **Archive the changelog** in a follow-up PR to `dev` with
   `node scripts/changelog.mjs archive X.Y.Z YYYY-MM-DD`.
7. **Verify the release page**: download the packages, check filenames and notes, and make
   sure the GitHub Release is marked latest only for a stable tag.

If a job fails before publication, fix the problem on `dev`, fast-forward `main` and re-run
the failed workflow job for the same tag when the commit did not change; otherwise delete
the unpublished tag/release, bump to a new patch version and tag again. Once an asset is
published, prefer a new patch release over replacing the tag.

## Update signing key

Installed copies offer the latest stable GitHub Release and install it only if
`SHA256SUMS.minisig` is a valid [Minisign](https://jedisct1.github.io/minisign/) signature of
`SHA256SUMS` for the public key in `crates/kubecraft-core/update-key.pub`, which is built into
the app. The Release workflow stops when that file has no key or does not match the secret.

Set it up once, before the first release that contains the updater:

1. Create the key pair with a password, outside the repository:

   ```sh
   minisign -G -p kubecraft-update.pub -s kubecraft-update.key
   ```

2. Replace `crates/kubecraft-core/update-key.pub` with `kubecraft-update.pub` in a PR to `dev`.
3. In the repository settings, create the `release` environment, limit it to `v*` tags, and add
   the secrets `UPDATE_SIGNING_KEY` (the whole content of `kubecraft-update.key`) and
   `UPDATE_SIGNING_PASSWORD`.
4. Keep an offline backup of the private key and its password.

Installed copies trust only the key they were built with. If the private key is lost, they
refuse every later release and users must install a new version by hand. If it leaks, replace
it, publish a release and tell users to install that release by hand.

The updater looks up packages by their exact file names. Renaming an artifact
needs the same change in `InstallTarget::package_name` in `crates/kubecraft-core/src/update.rs`,
and copies that are already installed will only link to the release page.

## Package formats and requirements

| Platform | Artifacts | Notes |
| --- | --- | --- |
| Linux x86_64 / aarch64 | `.deb`, `.rpm`, `.AppImage` | Built on Ubuntu 22.04 runners (glibc 2.35+). The AppImage bundles `libxkbcommon`/`libxcb-xkb` for winit keyboard input. |
| Windows x86_64 | NSIS `.exe` installer | Built on `windows-2022`; currently x64 only. |
| macOS arm64 / x64 | `.app` directory in DMG | Built on `macos-15` (arm64) and `macos-15-intel` (x64); one DMG per architecture, **unsigned** for now. |
| All | `SHA256SUMS`, `SHA256SUMS.minisig` | Checksums of the packages and their signature, used by the updater. |

Runtime expectations on Linux: glibc 2.35+, a desktop session with X11 or Wayland, and the
usual desktop libraries (`libxkbcommon0`, `libxkbcommon-x11-0`, `libwayland-client0`). The
DEB declares those dependencies, and the RPM explicitly requires the provider of
`libxkbcommon-x11.so.0()(64bit)` because winit loads it dynamically on X11.

Every release build uses `--locked` so `Cargo.lock` must be committed and current. Release
artifacts are written under `dist/` in each packaging job and uploaded as workflow
artifacts with a 7-day retention for the publish job.

### Manual packaging (dry run)

The same package steps run locally on each target OS after installing
`cargo-packager` 0.11.8 (and `cargo-generate-rpm` 0.21.1 for RPM):

```sh
cargo install cargo-packager --locked --version 0.11.8
cargo build --release --locked -p kubecraft
mkdir -p dist

# Linux AppImage: stage AppRun and the xkbcommon library mappings first, then restore the manifest
bash scripts/prepare-appimage.sh
cargo packager --release -p kubecraft --out-dir dist
git checkout -- crates/kubecraft/Cargo.toml

# Linux RPM (after building):
cargo install cargo-generate-rpm --locked --version 0.21.1
cargo generate-rpm -p crates/kubecraft -o dist
```

On Windows use `--formats nsis --out-dir dist\windows` (create the directory first) and on
macOS `--formats app,dmg --out-dir dist\macos` (create it first); the workflow renames the
DMG and archives the `.app` bundle per architecture before uploading. Format selection is
also automatic from the metadata in `crates/kubecraft/Cargo.toml`.

## What is not automated yet

- **Code signing**: no Windows Authenticode certificate and no Apple Developer ID
  notarization. Windows SmartScreen and macOS Gatekeeper will warn on first launch; users
  can allow the app manually. macOS builds are per-architecture and unsigned.
- **macOS universal binary**: arm64 and x64 are separate DMGs instead of one `lipo` binary.
- **ARM64 Windows** and **MSIX**: not packaged yet.
- **Homebrew/WinGet/Snap/Flatpak publishing**: not part of the workflow yet.

These can be added in later release PRs without changing the tag-driven process; signing
and notarization secrets should be stored in protected GitHub Environments before enabling
them.
