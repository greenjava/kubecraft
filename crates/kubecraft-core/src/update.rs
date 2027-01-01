//! Finds, verifies and installs newer Kubecraft releases.
//!
//! Releases come from GitHub. A release lists the SHA-256 of its packages in `SHA256SUMS`,
//! signed with the project's Minisign key. A package is installed only when that signature
//! matches the public key built into this binary and the file matches its signed digest.
//! Package names contain the version, so an older signed list cannot be passed off as a newer
//! release.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::Deserialize;
use tokio::io::AsyncWriteExt as _;

use crate::error::CoreError;

const REPOSITORY: &str = "greenjava/kubecraft";
const PUBLIC_KEY: &str = include_str!("../update-key.pub");
const CHECKSUMS: &str = "SHA256SUMS";
const SIGNATURE: &str = "SHA256SUMS.minisig";

const MAX_RELEASE_BYTES: usize = 1024 * 1024;
const MAX_CHECKSUMS_BYTES: usize = 64 * 1024;
const MAX_SIGNATURE_BYTES: usize = 16 * 1024;
const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_NOTES_CHARS: usize = 16_000;
const MAX_LOG_TAIL_CHARS: usize = 1_500;
const MAX_LOG_TAIL_BYTES: u64 = 8 * 1024;
const INSTALL_LOG: &str = "install.log";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest silence accepted while a response is being read.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(any(target_os = "linux", test))]
const LINUX_EXECUTABLE: &str = "/usr/bin/kubecraft";

fn failed(message: impl Into<String>) -> CoreError {
    CoreError::Update(message.into())
}

fn io_error(path: &Path, error: std::io::Error) -> CoreError {
    failed(format!("{}: {error}", path.display()))
}

/// A request error with its causes, which `reqwest` leaves out of its own message.
fn request_error(error: reqwest::Error) -> CoreError {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        let _ = write!(message, ": {cause}");
        source = cause.source();
    }
    failed(message)
}

/// The version of this build.
pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version::new(0, 0, 0))
}

/// A published release that is newer than the running version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    /// Markdown notes, shortened when very long.
    pub notes: String,
    /// Asset sizes by file name.
    assets: BTreeMap<String, u64>,
}

impl Release {
    /// A release without assets, for tests of the interface.
    #[doc(hidden)]
    pub fn for_tests(version: &str, notes: &str) -> Self {
        Self {
            version: Version::parse(version).unwrap_or(Version::new(0, 0, 0)),
            notes: notes.to_owned(),
            assets: BTreeMap::new(),
        }
    }

    fn tag(&self) -> String {
        format!("v{}", self.version)
    }

    /// The page that describes the release and lists its packages.
    pub fn page_url(&self) -> String {
        format!(
            "https://github.com/{REPOSITORY}/releases/tag/{}",
            self.tag()
        )
    }

    fn from_github(text: &[u8]) -> Result<Self, CoreError> {
        #[derive(Deserialize)]
        struct Asset {
            name: String,
            size: u64,
        }
        #[derive(Deserialize)]
        struct Latest {
            tag_name: String,
            #[serde(default)]
            body: Option<String>,
            #[serde(default)]
            assets: Vec<Asset>,
        }
        let latest: Latest = serde_json::from_slice(text)
            .map_err(|error| failed(format!("unexpected answer from GitHub: {error}")))?;
        let version = latest
            .tag_name
            .strip_prefix('v')
            .and_then(|version| Version::parse(version).ok())
            .filter(|version| version.build.is_empty())
            .ok_or_else(|| failed("the latest release has no usable version"))?;
        Ok(Self {
            version,
            notes: latest
                .body
                .unwrap_or_default()
                .chars()
                .take(MAX_NOTES_CHARS)
                .collect(),
            assets: latest
                .assets
                .into_iter()
                .map(|asset| (asset.name, asset.size))
                .collect(),
        })
    }
}

/// How the running copy was installed, which decides how it is replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallTarget {
    Deb,
    Rpm,
    /// The AppImage file.
    AppImage(PathBuf),
    /// The per-user NSIS installation.
    WindowsInstaller,
    /// The `.app` bundle.
    MacApp(PathBuf),
}

impl InstallTarget {
    /// Whether the system asks for an administrator password.
    pub fn needs_authorization(&self) -> bool {
        matches!(self, Self::Deb | Self::Rpm)
    }

    /// The release asset for this installation, or `None` when none is built for `arch`.
    /// The names are the ones the Release workflow produces.
    fn package_name(&self, version: &Version, arch: &str) -> Option<String> {
        let (deb, short) = match arch {
            "x86_64" => ("amd64", "x64"),
            "aarch64" => ("arm64", "arm64"),
            _ => return None,
        };
        Some(match self {
            Self::Deb => format!("kubecraft_{version}_{deb}.deb"),
            Self::Rpm => format!("kubecraft-{version}-1.{arch}.rpm"),
            Self::AppImage(_) => format!("kubecraft_{version}_{arch}.AppImage"),
            Self::WindowsInstaller if arch == "x86_64" => {
                format!("kubecraft_{version}_x64-setup.exe")
            }
            Self::WindowsInstaller => return None,
            Self::MacApp(_) => format!("Kubecraft-v{version}-{short}.app.tar.gz"),
        })
    }
}

/// Finds how the running copy was installed. Runs the package manager, so call it off the UI
/// thread. `None` means the copy cannot replace itself: a local build, a read-only location or
/// a system without the needed tools.
pub fn detect_install_target() -> Option<InstallTarget> {
    let exe = std::env::current_exe().ok()?;
    #[cfg(target_os = "linux")]
    return detect_linux(&exe);
    #[cfg(target_os = "macos")]
    return mac_bundle(&exe)
        .filter(|bundle| bundle.parent().is_some_and(writable_dir))
        .map(InstallTarget::MacApp);
    #[cfg(windows)]
    return exe
        .parent()
        .is_some_and(|dir| dir.join("uninstall.exe").is_file())
        .then_some(InstallTarget::WindowsInstaller);
    #[allow(unreachable_code)]
    {
        let _ = exe;
        None
    }
}

#[cfg(target_os = "linux")]
fn detect_linux(exe: &Path) -> Option<InstallTarget> {
    if let Some(image) = appimage_path(
        exe,
        std::env::var_os("APPIMAGE").as_deref(),
        std::env::var_os("APPDIR").as_deref(),
    ) {
        return image
            .parent()
            .is_some_and(writable_dir)
            .then_some(InstallTarget::AppImage(image));
    }
    // Image-based systems do not install packages into the running system.
    if exe != Path::new(LINUX_EXECUTABLE)
        || Path::new("/run/ostree-booted").exists()
        || system_tool("pkexec").is_none()
    {
        return None;
    }
    let owned_by_us = |tool: &str, args: &[&str], owner: &str| {
        system_tool(tool).is_some_and(|tool| {
            std::process::Command::new(tool)
                .args(args)
                .arg(LINUX_EXECUTABLE)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .is_ok_and(|output| {
                    output.status.success()
                        && String::from_utf8_lossy(&output.stdout).starts_with(owner)
                })
        })
    };
    if system_tool("apt-get").is_some() && owned_by_us("dpkg-query", &["-S"], "kubecraft:") {
        return Some(InstallTarget::Deb);
    }
    if (system_tool("dnf").is_some() || system_tool("zypper").is_some())
        && owned_by_us("rpm", &["-q", "--qf", "%{NAME}:", "-f"], "kubecraft:")
    {
        return Some(InstallTarget::Rpm);
    }
    None
}

/// The AppImage `exe` runs from. Programs started by another AppImage inherit its variables,
/// so the executable must be inside the mounted image.
#[cfg(any(target_os = "linux", test))]
fn appimage_path(
    exe: &Path,
    appimage: Option<&std::ffi::OsStr>,
    appdir: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let appdir = Path::new(appdir?);
    if !appdir.is_absolute() || !exe.starts_with(appdir) {
        return None;
    }
    std::fs::canonicalize(appimage?).ok()
}

/// The bundle `exe` belongs to. macOS runs a quarantined app from a random read-only copy,
/// which cannot be updated.
#[cfg(any(target_os = "macos", test))]
fn mac_bundle(exe: &Path) -> Option<PathBuf> {
    let contents = exe.parent()?.parent()?;
    let bundle = contents.parent()?;
    let translocated = exe
        .components()
        .any(|part| part.as_os_str() == "AppTranslocation");
    (!translocated
        && contents.file_name()? == "Contents"
        && bundle
            .extension()
            .is_some_and(|extension| extension == "app"))
    .then(|| bundle.to_path_buf())
}

#[cfg(unix)]
fn writable_dir(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the duration of the call.
    unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// Absolute path of a system tool. `PATH` is not used because these run as root.
fn system_tool(name: &str) -> Option<PathBuf> {
    ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|path| path.is_file())
}

/// Where releases are read from and which key signs them.
pub struct UpdateSource {
    api: String,
    downloads: String,
    key: Option<PublicKey>,
    client: reqwest::Client,
}

impl UpdateSource {
    /// The project's GitHub releases.
    pub fn github() -> Result<Self, CoreError> {
        Self::new(
            format!("https://api.github.com/repos/{REPOSITORY}/releases/latest"),
            format!("https://github.com/{REPOSITORY}/releases/download"),
            PublicKey::decode(PUBLIC_KEY).ok(),
            true,
        )
    }

    fn new(
        api: String,
        downloads: String,
        key: Option<PublicKey>,
        https_only: bool,
    ) -> Result<Self, CoreError> {
        let client = reqwest::Client::builder()
            .user_agent("kubecraft-updater")
            .https_only(https_only)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .build()
            .map_err(request_error)?;
        Ok(Self {
            api,
            downloads,
            key,
            client,
        })
    }

    /// Returns the latest stable release when it is newer than `current`.
    pub async fn check(&self, current: &Version) -> Result<Option<Release>, CoreError> {
        let response = self
            .client
            .get(&self.api)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(request_error)?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let release = Release::from_github(&read_bounded(response, MAX_RELEASE_BYTES).await?)?;
        Ok((release.version > *current).then_some(release))
    }

    /// Whether `release` has a signed package that can replace `target`.
    pub fn installable(&self, release: &Release, target: &InstallTarget) -> bool {
        self.key.is_some()
            && [CHECKSUMS, SIGNATURE]
                .iter()
                .all(|name| release.assets.contains_key(*name))
            && target
                .package_name(&release.version, std::env::consts::ARCH)
                .is_some_and(|name| release.assets.contains_key(&name))
    }

    /// Downloads the package for `target` into a private cache directory and verifies it.
    /// `progress` receives the bytes read so far and the expected total.
    pub async fn download(
        &self,
        release: &Release,
        target: &InstallTarget,
        progress: impl Fn(u64, u64),
    ) -> Result<PathBuf, CoreError> {
        let root = update_root()?;
        let dir = blocking(move || process_dir(&root)).await?;
        self.download_to(&dir, release, target, progress).await
    }

    async fn download_to(
        &self,
        dir: &Path,
        release: &Release,
        target: &InstallTarget,
        progress: impl Fn(u64, u64),
    ) -> Result<PathBuf, CoreError> {
        let key = self
            .key
            .as_ref()
            .ok_or_else(|| failed("this build has no release signing key"))?;
        let name = target
            .package_name(&release.version, std::env::consts::ARCH)
            .ok_or_else(|| failed("no package is published for this system"))?;
        let total = *release
            .assets
            .get(&name)
            .ok_or_else(|| failed(format!("the release has no {name}")))?;
        if total > MAX_PACKAGE_BYTES {
            return Err(failed(format!("{name} is unexpectedly large")));
        }

        let sums = read_bounded(self.asset(release, CHECKSUMS).await?, MAX_CHECKSUMS_BYTES).await?;
        let signature =
            read_bounded(self.asset(release, SIGNATURE).await?, MAX_SIGNATURE_BYTES).await?;
        let expected = signed_digest(key, &sums, &signature, &name)?;

        let private = dir.to_path_buf();
        blocking(move || recreate_private_dir(&private)).await?;
        let partial = dir.join("download.part");
        let mut file = tokio::fs::File::create(&partial)
            .await
            .map_err(|error| io_error(&partial, error))?;
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        let mut response = self.asset(release, &name).await?;
        let mut done = 0u64;
        progress(0, total);
        while let Some(chunk) = response.chunk().await.map_err(request_error)? {
            done += chunk.len() as u64;
            if done > total {
                return Err(failed(format!("{name} is larger than announced")));
            }
            digest.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|error| io_error(&partial, error))?;
            progress(done, total);
        }
        file.sync_all()
            .await
            .map_err(|error| io_error(&partial, error))?;
        drop(file);
        if digest.finish().as_ref() != expected {
            let _ = tokio::fs::remove_file(&partial).await;
            return Err(failed(format!(
                "{name} does not match its signed checksum and was deleted"
            )));
        }
        let package = dir.join(&name);
        tokio::fs::rename(&partial, &package)
            .await
            .map_err(|error| io_error(&package, error))?;
        Ok(package)
    }

    async fn asset(&self, release: &Release, name: &str) -> Result<reqwest::Response, CoreError> {
        self.client
            .get(format!("{}/{}/{name}", self.downloads, release.tag()))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(request_error)
    }
}

async fn read_bounded(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, CoreError> {
    let mut response = response.error_for_status().map_err(request_error)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if bytes.len() + chunk.len() > limit {
            return Err(failed(format!("the answer exceeds {limit} bytes")));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Checks the signature of a `sha256sum` list and returns the digest it gives for `name`.
fn signed_digest(
    key: &PublicKey,
    sums: &[u8],
    signature: &[u8],
    name: &str,
) -> Result<Vec<u8>, CoreError> {
    let signature = std::str::from_utf8(signature)
        .ok()
        .and_then(|text| Signature::decode(text).ok())
        .ok_or_else(|| failed("the release signature is not readable"))?;
    key.verify(sums, &signature, false)
        .map_err(|_| failed("the release signature is not valid; nothing was installed"))?;
    std::str::from_utf8(sums)
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let (digest, file) = line.split_once(' ')?;
                let file = file.strip_prefix([' ', '*']).unwrap_or(file);
                (file == name).then(|| decode_sha256(digest)).flatten()
            })
        })
        .ok_or_else(|| failed(format!("the signed checksums do not list {name}")))
}

fn decode_sha256(text: &str) -> Option<Vec<u8>> {
    if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    (0..64)
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

/// Runs filesystem work off the async workers. Once started it is not cancelled: closing the
/// application waits for it.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, CoreError> + Send + 'static,
) -> Result<T, CoreError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| failed(format!("a file operation stopped: {error}")))?
}

fn update_root() -> Result<PathBuf, CoreError> {
    directories::ProjectDirs::from("app", "kubecraft", "Kubecraft")
        .map(|dirs| dirs.cache_dir().join("updates"))
        .ok_or_else(|| failed("cannot determine the user cache directory"))
}

/// A directory that other Kubecraft processes keep while `_lock` is held. The system releases
/// the lock when the process ends.
struct Claim {
    dir: PathBuf,
    _lock: File,
}

/// Returns this process's own directory, claimed in `root` on first use.
fn process_dir(root: &Path) -> Result<PathBuf, CoreError> {
    static CLAIM: Mutex<Option<Claim>> = Mutex::new(None);
    let mut claim = CLAIM.lock().unwrap_or_else(PoisonError::into_inner);
    if claim.is_none() {
        *claim = Some(claim_dir(root, std::process::id())?);
    }
    claim
        .as_ref()
        .map(|claim| claim.dir.clone())
        .ok_or_else(|| failed("no update directory was claimed"))
}

/// Removes the directories in `root` whose process ended, then claims a new one. One process
/// at a time does this, so no directory is claimed while its removal is being decided.
fn claim_dir(root: &Path, process: u32) -> Result<Claim, CoreError> {
    std::fs::create_dir_all(root).map_err(|error| io_error(root, error))?;
    let path = root.join("claims");
    let turn = File::create(&path).map_err(|error| io_error(&path, error))?;
    // Without lock support every lock check of the cleanup fails too, and nothing is removed.
    let _ = turn.lock();
    remove_ended(root);
    let claim = claim_unused(root, process);
    let _ = turn.unlock();
    claim
}

/// Claims a name that is not in use. Process ids are reused, so the id alone is not enough.
fn claim_unused(root: &Path, process: u32) -> Result<Claim, CoreError> {
    for attempt in 0..1000_u32 {
        let dir = root.join(format!("{process}-{attempt}"));
        let path = dir.with_extension("lock");
        match File::create_new(&path) {
            Ok(lock) => {
                let _ = lock.lock();
                return Ok(Claim { dir, _lock: lock });
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error(&path, error)),
        }
    }
    Err(failed(format!("{} is full", root.display())))
}

/// Removes the directories in `root` whose process ended. Failures are left for the next
/// update. The caller holds the `claims` lock.
fn remove_ended(root: &Path) {
    let unlocked = |path: &Path| match File::options().read(true).write(true).open(path) {
        // Closing is not enough: a child being started can briefly hold a copy of the lock.
        Ok(file) => file.try_lock().is_ok() && file.unlock().is_ok(),
        Err(error) => error.kind() == ErrorKind::NotFound,
    };
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let lock = entry.path();
        let dir = lock.with_extension("");
        if lock.extension().is_some_and(|extension| extension == "lock")
            && unlocked(&lock)
            // A package manager can outlive the Kubecraft that started it.
            && unlocked(&dir.join(INSTALL_LOG))
            && !std::fs::remove_dir_all(&dir)
                .is_err_and(|error| error.kind() != ErrorKind::NotFound)
        {
            let _ = std::fs::remove_file(&lock);
        }
    }
}

/// Empties `dir` and keeps it private on Unix.
fn recreate_private_dir(dir: &Path) -> Result<(), CoreError> {
    match std::fs::remove_dir_all(dir) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(io_error(dir, error)),
        _ => {}
    }
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(|error| io_error(dir, error))
}

/// What starts the new version once this process has closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Restart {
    /// The new version is in place.
    Executable(PathBuf),
    /// The new macOS bundle is in place.
    MacApp(PathBuf),
    /// Windows cannot replace a running program: this installer does it, then starts it.
    WindowsInstaller(PathBuf),
}

impl Restart {
    /// Whether the installation still has to happen after closing.
    pub fn installs(&self) -> bool {
        matches!(self, Self::WindowsInstaller(_))
    }

    /// Starts the new version, or its installer. `args` are the arguments of this process; the
    /// Windows installer cannot pass them on.
    pub fn launch(&self, args: impl IntoIterator<Item = OsString>) -> std::io::Result<()> {
        let mut command = match self {
            Self::Executable(path) => {
                let mut command = std::process::Command::new(path);
                command.args(args);
                command
            }
            Self::MacApp(bundle) => {
                let mut command = std::process::Command::new("/usr/bin/open");
                command.arg("-n").arg(bundle).arg("--args").args(args);
                command
            }
            Self::WindowsInstaller(path) => {
                let mut command = std::process::Command::new(path);
                // Show progress without questions, then start Kubecraft.
                command.args(["/P", "/R"]);
                command
            }
        };
        // These describe the mounted image of the version that is closing.
        for name in ["APPIMAGE", "APPDIR", "ARGV0", "OWD"] {
            command.env_remove(name);
        }
        command.spawn().map(drop)
    }
}

/// Replaces the installed copy with a package returned by [`UpdateSource::download`].
pub async fn install(target: &InstallTarget, package: &Path) -> Result<Restart, CoreError> {
    let restart = replace_installed(target, package).await?;
    if !restart.installs() {
        let _ = tokio::fs::remove_file(package).await;
    }
    Ok(restart)
}

async fn replace_installed(target: &InstallTarget, package: &Path) -> Result<Restart, CoreError> {
    match target {
        InstallTarget::Deb => {
            let tool = system_tool("apt-get").ok_or_else(|| failed("apt-get was not found"))?;
            let args = ["-o", "DPkg::Lock::Timeout=60", "install", "-y"];
            install_as_root(&tool, &args, package).await
        }
        InstallTarget::Rpm => {
            // The packages carry no RPM signature; the signed checksum was verified instead.
            if let Some(tool) = system_tool("dnf") {
                install_as_root(&tool, &["install", "-y"], package).await
            } else if let Some(tool) = system_tool("zypper") {
                let args = ["--non-interactive", "install", "--allow-unsigned-rpm"];
                install_as_root(&tool, &args, package).await
            } else {
                Err(failed("neither dnf nor zypper was found"))
            }
        }
        InstallTarget::AppImage(image) => {
            let (image_path, package) = (image.clone(), package.to_path_buf());
            blocking(move || replace_file(&image_path, &package)).await?;
            Ok(Restart::Executable(image.clone()))
        }
        InstallTarget::MacApp(bundle) => {
            let (bundle_path, archive) = (bundle.clone(), package.to_path_buf());
            blocking(move || replace_bundle(&bundle_path, &archive)).await?;
            Ok(Restart::MacApp(bundle.clone()))
        }
        InstallTarget::WindowsInstaller => Ok(Restart::WindowsInstaller(package.to_path_buf())),
    }
}

/// Runs a package manager through `pkexec`, which asks for the password.
async fn install_as_root(tool: &Path, args: &[&str], package: &Path) -> Result<Restart, CoreError> {
    let pkexec = system_tool("pkexec").ok_or_else(|| failed("pkexec was not found"))?;
    // A file instead of a pipe: the package manager must be able to finish if Kubecraft closes.
    let log_path = package.with_file_name(INSTALL_LOG);
    let path = log_path.clone();
    let (log, log_copy) = blocking(move || {
        let open = || {
            let log = File::create(&path)?;
            // The package manager inherits the lock, which keeps the package while it runs.
            let _ = log.lock();
            Ok((log.try_clone()?, log))
        };
        open().map_err(|error| io_error(&path, error))
    })
    .await?;
    let status = tokio::process::Command::new(pkexec)
        .arg(tool)
        .args(args)
        .arg(package)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log_copy)
        .status()
        .await
        .map_err(|error| failed(format!("could not run pkexec: {error}")))?;
    if status.success() {
        return Ok(Restart::Executable(PathBuf::from("/usr/bin/kubecraft")));
    }
    let output = blocking(move || Ok(read_tail(&log_path).unwrap_or_default())).await?;
    Err(root_install_error(
        status.code(),
        &String::from_utf8_lossy(&output),
    ))
}

/// The last [`MAX_LOG_TAIL_BYTES`] of a file.
fn read_tail(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(MAX_LOG_TAIL_BYTES)))?;
    let mut tail = Vec::new();
    file.take(MAX_LOG_TAIL_BYTES).read_to_end(&mut tail)?;
    Ok(tail)
}

fn root_install_error(code: Option<i32>, output: &str) -> CoreError {
    // 126: the password dialog was dismissed. 127: not authorized, or pkexec itself failed.
    if code == Some(126) {
        return failed("the administrator permission was not given");
    }
    let output = output.trim();
    let skipped = output.chars().count().saturating_sub(MAX_LOG_TAIL_CHARS);
    let tail: String = output.chars().skip(skipped).collect();
    match code {
        Some(127) => failed(format!("the installation was not authorized. {tail}")),
        _ => failed(format!("the package could not be installed. {tail}")),
    }
}

/// Swaps `target` for `package` in one rename, so an interruption leaves a working file.
fn replace_file(target: &Path, package: &Path) -> Result<(), CoreError> {
    let staged = target.with_file_name(format!(".kubecraft-update-{}", std::process::id()));
    let swap = || {
        std::fs::copy(package, &staged)?;
        File::options().write(true).open(&staged)?.sync_all()?;
        let mut permissions = std::fs::metadata(target)?.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            permissions.set_mode(permissions.mode() | 0o100);
        }
        #[cfg(not(unix))]
        permissions.set_readonly(false);
        std::fs::set_permissions(&staged, permissions)?;
        std::fs::rename(&staged, target)
    };
    if let Err(error) = swap() {
        let _ = std::fs::remove_file(&staged);
        return Err(io_error(target, error));
    }
    Ok(())
}

/// Unpacks the archive beside `bundle` and swaps the two, putting the old one back on failure.
fn replace_bundle(bundle: &Path, archive: &Path) -> Result<(), CoreError> {
    let staging = bundle.with_file_name(format!(".kubecraft-update-{}", std::process::id()));
    recreate_private_dir(&staging)?;
    let result = swap_bundle(bundle, archive, &staging);
    // Keep the staging directory if it holds the only copy of the application.
    if bundle.exists() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result
}

fn swap_bundle(bundle: &Path, archive: &Path, staging: &Path) -> Result<(), CoreError> {
    let tar = system_tool("tar").ok_or_else(|| failed("tar was not found"))?;
    let status = std::process::Command::new(tar)
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(staging)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| failed(format!("could not run tar: {error}")))?;
    let unpacked = staging.join("Kubecraft.app");
    if !status.success() || !unpacked.join("Contents/MacOS/kubecraft").is_file() {
        return Err(failed("the downloaded archive could not be unpacked"));
    }
    let previous = staging.join("previous.app");
    std::fs::rename(bundle, &previous).map_err(|error| io_error(bundle, error))?;
    if let Err(error) = std::fs::rename(&unpacked, bundle) {
        return Err(match std::fs::rename(&previous, bundle) {
            Ok(()) => io_error(bundle, error),
            Err(_) => failed(format!(
                "{}: {error}. The previous version is in {}",
                bundle.display(),
                previous.display()
            )),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncReadExt as _;

    struct Signer(minisign::KeyPair);

    impl Signer {
        fn new() -> Self {
            Self(
                minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
                    .expect("key pair"),
            )
        }

        fn key(&self) -> PublicKey {
            let text = self.0.pk.to_box().expect("public key").into_string();
            PublicKey::decode(&text).expect("decode public key")
        }

        fn sign(&self, data: &[u8]) -> Vec<u8> {
            minisign::sign(Some(&self.0.pk), &self.0.sk, data, None, None)
                .expect("sign")
                .into_string()
                .into_bytes()
        }
    }

    fn sha256(data: &[u8]) -> String {
        ring::digest::digest(&ring::digest::SHA256, data)
            .as_ref()
            .iter()
            .fold(String::new(), |mut text, byte| {
                let _ = write!(text, "{byte:02x}");
                text
            })
    }

    /// Serves fixed answers over HTTP and returns the base address.
    async fn serve(files: HashMap<String, Vec<u8>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                    match stream.read(&mut buffer).await {
                        Ok(count) if count > 0 => request.extend_from_slice(&buffer[..count]),
                        _ => break,
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let path = request.split(' ').nth(1).unwrap_or_default();
                let (status, body) = match files.get(path) {
                    Some(body) => ("200 OK", body.as_slice()),
                    None => ("404 Not Found", &b""[..]),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
            }
        });
        format!("http://{address}")
    }

    fn image() -> InstallTarget {
        InstallTarget::AppImage(PathBuf::from("/tmp/Kubecraft.AppImage"))
    }

    /// A server with release 9.8.7, whose package is `served` while `signed` is in the list.
    async fn release_server(signer: &Signer, signed: &[u8], served: &[u8]) -> UpdateSource {
        let version = Version::new(9, 8, 7);
        let name = image()
            .package_name(&version, std::env::consts::ARCH)
            .expect("package name");
        let sums = format!("{}  {name}\n", sha256(signed)).into_bytes();
        let signature = signer.sign(&sums);
        let latest = serde_json::json!({
            "tag_name": "v9.8.7",
            "body": "### Added\n- Updates",
            "assets": [
                {"name": name, "size": served.len()},
                {"name": CHECKSUMS, "size": sums.len()},
                {"name": SIGNATURE, "size": signature.len()},
            ],
        });
        let base = serve(HashMap::from([
            ("/latest".to_owned(), latest.to_string().into_bytes()),
            (format!("/dl/v9.8.7/{name}"), served.to_vec()),
            (format!("/dl/v9.8.7/{CHECKSUMS}"), sums),
            (format!("/dl/v9.8.7/{SIGNATURE}"), signature),
        ]))
        .await;
        source(&base, Some(signer.key()))
    }

    fn source(base: &str, key: Option<PublicKey>) -> UpdateSource {
        UpdateSource::new(format!("{base}/latest"), format!("{base}/dl"), key, false)
            .expect("source")
    }

    #[tokio::test]
    async fn a_signed_release_is_found_and_downloaded() {
        let source = release_server(&Signer::new(), b"new version", b"new version").await;
        let release = source
            .check(&Version::new(0, 3, 0))
            .await
            .expect("check")
            .expect("newer release");
        assert_eq!(release.version, Version::new(9, 8, 7));
        assert!(release.notes.contains("Updates"));
        assert!(source.installable(&release, &image()));

        let temp = tempfile::tempdir().expect("temp dir");
        let dir = temp.path().join("updates");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let package = source
            .download_to(&dir, &release, &image(), move |done, total| {
                record.lock().expect("lock").push((done, total));
            })
            .await
            .expect("download");
        assert_eq!(std::fs::read(&package).expect("package"), b"new version");
        assert_eq!(seen.lock().expect("lock").last(), Some(&(11, 11)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&dir)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
    }

    #[tokio::test]
    async fn the_same_or_an_older_release_is_not_an_update() {
        let source = release_server(&Signer::new(), b"x", b"x").await;
        for current in ["9.8.7", "10.0.0"] {
            let current = Version::parse(current).expect("version");
            assert_eq!(source.check(&current).await.expect("check"), None);
        }
        let candidate = Version::parse("9.8.7-rc.1").expect("version");
        assert!(source.check(&candidate).await.expect("check").is_some());
    }

    #[tokio::test]
    async fn a_repository_without_a_release_has_no_update() {
        let base = serve(HashMap::new()).await;
        let result = source(&base, None).check(&Version::new(0, 1, 0)).await;
        assert_eq!(result.expect("check"), None);
    }

    #[tokio::test]
    async fn a_package_that_differs_from_its_signed_digest_is_deleted() {
        let source = release_server(&Signer::new(), b"new version", b"bad version").await;
        let release = source
            .check(&Version::new(0, 3, 0))
            .await
            .expect("check")
            .expect("release");
        let temp = tempfile::tempdir().expect("temp dir");
        let dir = temp.path().join("updates");
        let error = source
            .download_to(&dir, &release, &image(), |_, _| {})
            .await
            .expect_err("tampered package");
        assert!(error.to_string().contains("signed checksum"), "{error}");
        assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 0);
    }

    #[tokio::test]
    async fn a_release_signed_with_another_key_is_refused() {
        let mut source = release_server(&Signer::new(), b"new", b"new").await;
        source.key = Some(Signer::new().key());
        let release = source
            .check(&Version::new(0, 3, 0))
            .await
            .expect("check")
            .expect("release");
        let temp = tempfile::tempdir().expect("temp dir");
        let error = source
            .download_to(&temp.path().join("updates"), &release, &image(), |_, _| {})
            .await
            .expect_err("wrong key");
        assert!(error.to_string().contains("signature"), "{error}");
    }

    #[test]
    fn signed_lists_must_name_the_expected_version() {
        let signer = Signer::new();
        let sums = format!("{}  kubecraft_0.3.0_amd64.deb\n", sha256(b"old")).into_bytes();
        let signature = signer.sign(&sums);
        let digest = |name: &str, sums: &[u8]| signed_digest(&signer.key(), sums, &signature, name);
        assert!(digest("kubecraft_0.3.0_amd64.deb", &sums).is_ok());
        assert!(digest("kubecraft_0.4.0_amd64.deb", &sums).is_err());
        let mut changed = sums.clone();
        changed[0] ^= 1;
        assert!(digest("kubecraft_0.3.0_amd64.deb", &changed).is_err());
    }

    #[test]
    fn unsigned_releases_and_builds_without_a_key_are_not_installable() {
        let name = image()
            .package_name(&Version::new(1, 0, 0), std::env::consts::ARCH)
            .expect("name");
        let mut release = Release {
            version: Version::new(1, 0, 0),
            notes: String::new(),
            assets: BTreeMap::from([(name, 1)]),
        };
        let signed = source("http://localhost", Some(Signer::new().key()));
        assert!(!signed.installable(&release, &image()));
        release.assets.insert(CHECKSUMS.to_owned(), 1);
        release.assets.insert(SIGNATURE.to_owned(), 1);
        assert!(signed.installable(&release, &image()));
        assert!(!source("http://localhost", None).installable(&release, &image()));
    }

    #[test]
    fn package_names_match_the_release_workflow() {
        let version = Version::new(0, 3, 0);
        let bundle = InstallTarget::MacApp(PathBuf::from("/Applications/Kubecraft.app"));
        for (target, arch, expected) in [
            (InstallTarget::Deb, "x86_64", "kubecraft_0.3.0_amd64.deb"),
            (InstallTarget::Deb, "aarch64", "kubecraft_0.3.0_arm64.deb"),
            (InstallTarget::Rpm, "x86_64", "kubecraft-0.3.0-1.x86_64.rpm"),
            (image(), "aarch64", "kubecraft_0.3.0_aarch64.AppImage"),
            (
                InstallTarget::WindowsInstaller,
                "x86_64",
                "kubecraft_0.3.0_x64-setup.exe",
            ),
            (
                bundle.clone(),
                "aarch64",
                "Kubecraft-v0.3.0-arm64.app.tar.gz",
            ),
            (bundle, "x86_64", "Kubecraft-v0.3.0-x64.app.tar.gz"),
        ] {
            assert_eq!(
                target.package_name(&version, arch).as_deref(),
                Some(expected)
            );
        }
        assert_eq!(
            InstallTarget::WindowsInstaller.package_name(&version, "aarch64"),
            None
        );
        assert_eq!(InstallTarget::Deb.package_name(&version, "riscv64"), None);
    }

    #[test]
    fn unusable_release_answers_are_errors() {
        for text in [
            "not json",
            r#"{"tag_name":"nightly"}"#,
            r#"{"tag_name":"v1.2.3+../../x"}"#,
            r#"{"tag_name":"v1.2.3+build"}"#,
        ] {
            assert!(Release::from_github(text.as_bytes()).is_err(), "{text}");
        }
    }

    #[test]
    fn an_inherited_appimage_variable_is_ignored() {
        let temp = tempfile::tempdir().expect("temp dir");
        let file = temp.path().join("Kubecraft.AppImage");
        std::fs::write(&file, b"image").expect("write");
        let mount = temp.path().join("mount");
        let inside = mount.join("usr/bin/kubecraft");
        let image = Some(file.as_os_str());
        assert_eq!(
            appimage_path(&inside, image, Some(mount.as_os_str())),
            std::fs::canonicalize(&file).ok()
        );
        let outside = Path::new(LINUX_EXECUTABLE);
        assert_eq!(appimage_path(outside, image, Some(mount.as_os_str())), None);
        assert_eq!(appimage_path(outside, image, Some(OsStr::new(""))), None);
        assert_eq!(appimage_path(&inside, image, None), None);
    }

    #[test]
    fn mac_bundles_are_found_unless_translocated() {
        assert_eq!(
            mac_bundle(Path::new(
                "/Applications/Kubecraft.app/Contents/MacOS/kubecraft"
            )),
            Some(PathBuf::from("/Applications/Kubecraft.app"))
        );
        for path in [
            "/private/var/folders/x/AppTranslocation/1/d/Kubecraft.app/Contents/MacOS/kubecraft",
            "/home/me/kubecraft/target/debug/kubecraft",
            "/kubecraft",
        ] {
            assert_eq!(mac_bundle(Path::new(path)), None, "{path}");
        }
    }

    #[test]
    fn files_of_running_processes_are_kept_and_the_rest_removed() {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = temp.path().join("updates");
        let add = |id: &str| {
            let dir = root.join(id);
            std::fs::create_dir_all(&dir).expect("dir");
            std::fs::write(dir.join("package"), b"package").expect("write");
            File::create(root.join(format!("{id}.lock"))).expect("lock file")
        };
        drop(add("ended"));
        let running = add("running");
        running.lock().expect("lock");
        drop(add("installing"));
        let log = File::create(root.join("installing").join(INSTALL_LOG)).expect("log");
        log.lock().expect("lock");

        let own = claim_dir(&root, 1).expect("claim");
        assert!(!root.join("ended").exists() && !root.join("ended.lock").exists());
        assert!(root.join("running/package").exists());
        assert!(root.join("installing/package").exists());
        // The same process id gets another directory while the first is in use.
        assert_ne!(claim_dir(&root, 1).expect("claim again").dir, own.dir);

        // Unlocked explicitly: a child started by another test can briefly hold a copy.
        running.unlock().expect("unlock");
        log.unlock().expect("unlock");
        remove_ended(&root);
        assert!(!root.join("running").exists() && !root.join("installing").exists());
    }

    #[test]
    fn a_claim_waits_for_a_running_cleanup() {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = temp.path().to_path_buf();
        let cleanup = File::create(root.join("claims")).expect("lock file");
        cleanup.lock().expect("lock");
        let (tx, rx) = std::sync::mpsc::channel();
        let claiming = root.clone();
        let thread = std::thread::spawn(move || {
            let claim = claim_dir(&claiming, 1).expect("claim");
            tx.send(()).expect("send");
            claim
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        assert!(!root.join("1-0.lock").exists());
        cleanup.unlock().expect("unlock");
        let claim = thread.join().expect("thread");
        assert_eq!(claim.dir, root.join("1-0"));
    }

    #[test]
    fn concurrent_cleanups_never_remove_a_claimed_directory() {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = temp.path();
        // Every thread uses the same process id, as after the id of an ended process is reused.
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..50 {
                        let claim = claim_dir(root, 1).expect("claim");
                        recreate_private_dir(&claim.dir).expect("own directory");
                        let package = claim.dir.join("package");
                        std::fs::write(&package, b"package").expect("write");
                        std::thread::yield_now();
                        assert!(package.exists());
                        assert!(claim.dir.with_extension("lock").exists());
                    }
                });
            }
        });
    }

    #[test]
    fn only_the_end_of_a_long_log_is_read() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join(INSTALL_LOG);
        std::fs::write(&path, format!("{}the end", "x".repeat(100_000))).expect("write");
        let tail = read_tail(&path).expect("tail");
        assert_eq!(tail.len() as u64, MAX_LOG_TAIL_BYTES);
        assert!(tail.ends_with(b"the end"));
        std::fs::write(&path, b"short").expect("write");
        assert_eq!(read_tail(&path).expect("tail"), b"short");
    }

    #[test]
    fn root_install_errors_say_what_happened() {
        let dismissed = root_install_error(Some(126), "ignored").to_string();
        assert!(dismissed.contains("permission was not given"));
        let long = format!("{}the end", "x".repeat(5_000));
        let message = root_install_error(Some(100), &long).to_string();
        assert!(message.ends_with("the end"));
        assert!(message.len() < 2_000);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_appimage_is_replaced_and_stays_executable() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().expect("temp dir");
        let installed = temp.path().join("Kubecraft.AppImage");
        let package = temp.path().join("package");
        std::fs::write(&installed, b"old").expect("write");
        std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o755))
            .expect("permissions");
        std::fs::write(&package, b"new").expect("write");
        let restart = install(&InstallTarget::AppImage(installed.clone()), &package)
            .await
            .expect("install");
        assert_eq!(restart, Restart::Executable(installed.clone()));
        assert_eq!(std::fs::read(&installed).expect("read"), b"new");
        let mode = std::fs::metadata(&installed)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        // Neither the staged copy nor the package stays behind.
        assert_eq!(std::fs::read_dir(temp.path()).expect("dir").count(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_mac_bundle_is_swapped_and_kept_when_the_archive_is_broken() {
        let temp = tempfile::tempdir().expect("temp dir");
        let bundle = temp.path().join("Applications/Kubecraft.app");
        let binary = |root: &Path| root.join("Contents/MacOS/kubecraft");
        let write = |root: &Path, text: &str| {
            std::fs::create_dir_all(root.join("Contents/MacOS")).expect("dirs");
            std::fs::write(binary(root), text).expect("write");
        };
        write(&bundle, "old");
        let broken = temp.path().join("broken.tar.gz");
        std::fs::write(&broken, b"not an archive").expect("write");
        let target = InstallTarget::MacApp(bundle.clone());
        assert!(install(&target, &broken).await.is_err());
        assert_eq!(std::fs::read(binary(&bundle)).expect("read"), b"old");

        write(&temp.path().join("new/Kubecraft.app"), "new");
        let archive = temp.path().join("new.tar.gz");
        let status = std::process::Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(temp.path().join("new"))
            .arg("Kubecraft.app")
            .status()
            .expect("tar");
        assert!(status.success());
        install(&target, &archive).await.expect("install");
        assert_eq!(std::fs::read(binary(&bundle)).expect("read"), b"new");
        let left = std::fs::read_dir(temp.path().join("Applications")).expect("dir");
        assert_eq!(left.count(), 1);
    }
}
