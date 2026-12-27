//! Local files shared between Kubecraft's desktop app and stdio MCP processes:
//! interactive write approvals, the activity journal and local diagnostics helpers.
//!
//! Every file lives under the user's Kubecraft configuration directory and is written
//! with owner-only permissions on Unix. Approval requests and responses use one small
//! JSON file per request so several MCP clients and the desktop app can cooperate
//! without a network listener.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::mcp::now_unix;
use crate::store::config_dir;

/// How long an approval request waits for a decision in the desktop app.
pub const APPROVAL_TIMEOUT_SECS: u64 = 60;
/// Upper bound on a serialized approval request read from disk.
pub const MAX_APPROVAL_BYTES: u64 = 256 * 1024;
/// Upper bound on the active activity journal before it rotates.
pub const MAX_ACTIVITY_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum entries returned to the app for one activity refresh.
pub const MAX_ACTIVITY_ENTRIES: usize = 500;
/// Maximum pending approvals returned to the app.
pub const MAX_PENDING_APPROVALS: usize = 16;

const APPROVAL_DIR: &str = "mcp-approvals";
const APPROVAL_PRUNE_GRACE_SECS: i64 = 3600;
const TEMP_SUFFIX: &str = ".tmp";
const PUBLISH_LOCK_FILE: &str = "publish.lock";
const REQUEST_LOCK_FILE: &str = "request.lock";
const ACTIVITY_FILE: &str = "mcp-activity.jsonl";
const ACTIVITY_OLD_FILE: &str = "mcp-activity.old.jsonl";
static APPROVAL_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Machine-readable action of an approval request, localized by the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApprovalAction {
    Create,
    Modify,
    Delete,
    Scale,
    Exec,
    PortForward,
}

/// A pending write/exec/port-forward approval shown in the app's Activity tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRequest {
    pub id: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub client: String,
    #[serde(default)]
    pub client_version: String,
    pub context: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub action: ApprovalAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_port: Option<u16>,
    /// Container an exec request runs in, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// Pod a port-forward request resolved to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_pod: Option<String>,
    /// Port on the resolved pod.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pod_port: Option<u16>,
    /// Requested local port; `None` lets the OS choose one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// Whether `diff` leaves out changes. An empty `diff` means nothing visible changes.
    #[serde(default)]
    pub diff_truncated: bool,
}

/// The user's decision for one approval request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalDecision {
    pub approved: bool,
    pub decided_at: i64,
}

/// Outcome of one audited MCP tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActivityOutcome {
    Allowed,
    Denied,
    Failed,
}

/// One line of the local MCP activity journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivityEntry {
    pub timestamp: i64,
    pub client: String,
    #[serde(default)]
    pub client_version: String,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub outcome: ActivityOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Local diagnostic report displayed on the Clients tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticReport {
    pub stdio_ok: bool,
    pub stdio_detail: String,
    pub policy_ok: bool,
    pub policy_detail: String,
    pub cluster_ok: bool,
    pub cluster_detail: String,
}

/// Directory containing pending approval files.
pub fn approval_dir() -> Result<PathBuf, CoreError> {
    Ok(config_dir()?.join(APPROVAL_DIR))
}

/// Path of the activity journal.
pub fn activity_path() -> Result<PathBuf, CoreError> {
    Ok(config_dir()?.join(ACTIVITY_FILE))
}

fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn request_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.request.json"))
}

fn response_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.response.json"))
}

/// Generates a unique, filesystem-safe approval identifier.
pub fn new_approval_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let counter = APPROVAL_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{}-{nanos:x}-{counter:x}", std::process::id())
}

/// Creates the configuration directory when needed and makes sure only the current user can
/// write in it. It may be a link the user set up, so the directory it leads to is checked.
pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), CoreError> {
    fs::create_dir_all(path)
        .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))?;
    restrict_to_owner(path, 0o700)
}

/// Like [`ensure_private_dir`] for a directory Kubecraft creates itself, which must not be a
/// link: whoever planted one would choose where approvals are read from.
fn ensure_own_dir(path: &Path) -> Result<(), CoreError> {
    refuse_link(path)?;
    ensure_private_dir(path)
}

fn refuse_link(path: &Path) -> Result<(), CoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(CoreError::Store(format!(
            "{}: must not be a symbolic link",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(CoreError::Store(format!("{}: {error}", path.display()))),
    }
}

/// The approval directory, after checking it and the configuration directory holding it.
fn private_approval_dir() -> Result<PathBuf, CoreError> {
    ensure_private_dir(&config_dir()?)?;
    let dir = approval_dir()?;
    ensure_own_dir(&dir)?;
    Ok(dir)
}

#[cfg(unix)]
fn check_owner(path: &Path, meta: &fs::Metadata) -> Result<(), CoreError> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions and cannot fail.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(CoreError::Store(format!(
            "{}: is owned by another user",
            path.display()
        )));
    }
    Ok(())
}

/// Removes group and other access from an existing path the current user owns, failing when
/// that is impossible: another user able to write here could answer an approval request.
fn restrict_to_owner(path: &Path, mode: u32) -> Result<(), CoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let store_error = |error: std::io::Error| {
            CoreError::Store(format!(
                "{}: could not restrict access to the owner: {error}",
                path.display()
            ))
        };
        let meta = fs::metadata(path).map_err(store_error)?;
        check_owner(path, &meta)?;
        if meta.permissions().mode() & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(store_error)?;
        }
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// Opens (creating it when needed) and locks an owner-only lock file. The lock is released
/// when the returned file is dropped.
pub(crate) fn acquire_lock(path: &Path) -> Result<fs::File, CoreError> {
    refuse_link(path)?;
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(path)
        .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))?;
    restrict_to_owner(path, 0o600)?;
    lock_file_with_deadline(&lock, path)?;
    Ok(lock)
}

/// Publishes a new owner-only file atomically, failing when `path` already exists or, when
/// a deadline is given, once it has passed.
///
/// The app and the server poll these files, so a reader must never observe a partially
/// written request (which would be pruned as malformed) or decision.
fn write_new_private(path: &Path, text: &str, not_after: Option<i64>) -> Result<(), CoreError> {
    let temp = temp_sibling(path);
    let result = write_private_file(&temp, format!("{text}\n").as_bytes())
        .and_then(|()| publish_new(&temp, path, not_after));
    let _ = fs::remove_file(&temp);
    result
}

fn temp_sibling(path: &Path) -> PathBuf {
    // Independent of the destination name, which may already be near the length limit.
    path.with_file_name(format!(".{}{TEMP_SUFFIX}", new_approval_id()))
}

/// Moves a complete file into place without replacing an existing one. Rename alone would
/// replace it, so every writer serializes the check and the rename between processes.
fn publish_new(temp: &Path, path: &Path, not_after: Option<i64>) -> Result<(), CoreError> {
    let _lock = acquire_lock(&path.with_file_name(PUBLISH_LOCK_FILE))?;
    // Waiting for the lock may have outlasted the deadline.
    if not_after.is_some_and(|deadline| now_unix() >= deadline) {
        return Err(CoreError::Store(format!(
            "{}: the approval request has expired",
            path.display()
        )));
    }
    if path.exists() {
        return Err(CoreError::Store(format!(
            "{}: already exists",
            path.display()
        )));
    }
    fs::rename(temp, path).map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))
}

/// Writes a user-chosen export file, readable by its owner only on Unix. The complete file
/// replaces the destination, so a failure keeps the previous export and a symbolic link at
/// that path is replaced rather than followed.
pub fn write_private_export(path: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    let temp = temp_sibling(path);
    let result = write_private_file(&temp, bytes).and_then(|()| {
        fs::rename(&temp, path)
            .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))
    });
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))
}

/// Opens a file Kubecraft trusts: a regular file of the current user, not a link or
/// something another user left while its directory was still writable. `None` when missing.
pub(crate) fn open_owned(path: &Path) -> Result<Option<fs::File>, CoreError> {
    refuse_link(path)?;
    let store_error =
        |error: std::io::Error| CoreError::Store(format!("{}: {error}", path.display()));
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Without blocking: a planted pipe must not hang the reader.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(store_error(error)),
    };
    let meta = file.metadata().map_err(store_error)?;
    if !meta.is_file() {
        return Err(CoreError::Store(format!(
            "{}: is not a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    check_owner(path, &meta)?;
    Ok(Some(file))
}

fn read_bounded(path: &Path, max: u64) -> Result<Option<Vec<u8>>, CoreError> {
    let Some(file) = open_owned(path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))?;
    if bytes.len() as u64 > max {
        return Err(CoreError::Store(format!(
            "{}: exceeds {max} bytes",
            path.display()
        )));
    }
    Ok(Some(bytes))
}

fn write_approval_request_in(dir: &Path, request: &ApprovalRequest) -> Result<bool, CoreError> {
    if !is_safe_id(&request.id) {
        return Err(CoreError::Invalid(
            "approval request id contains invalid characters".to_owned(),
        ));
    }
    ensure_own_dir(dir)?;
    let text = serde_json::to_string_pretty(request)
        .map_err(|error| CoreError::Store(error.to_string()))?;
    if text.len() as u64 + 1 > MAX_APPROVAL_BYTES {
        return Err(CoreError::Store(format!(
            "approval request exceeds {MAX_APPROVAL_BYTES} bytes"
        )));
    }
    // Every MCP client runs its own server process, so the cap is shared through the
    // directory: a request the app would not list must not wait unseen.
    let _lock = acquire_lock(&dir.join(REQUEST_LOCK_FILE))?;
    if pending_approvals_in(dir, now_unix())?.len() >= MAX_PENDING_APPROVALS {
        return Ok(false);
    }
    write_new_private(&request_path(dir, &request.id), &text, None)?;
    Ok(true)
}

/// Writes an approval request file that the desktop app can display. Returns `false`,
/// writing nothing, when the queue shared by all server processes is full.
pub fn write_approval_request(request: &ApprovalRequest) -> Result<bool, CoreError> {
    write_approval_request_in(&private_approval_dir()?, request)
}

fn write_approval_decision_in(dir: &Path, id: &str, approved: bool) -> Result<(), CoreError> {
    if !is_safe_id(id) {
        return Err(CoreError::Invalid(
            "approval request id contains invalid characters".to_owned(),
        ));
    }
    ensure_own_dir(dir)?;
    let Some(bytes) = read_bounded(&request_path(dir, id), MAX_APPROVAL_BYTES)? else {
        return Err(CoreError::Store(format!(
            "approval request `{id}` is no longer pending"
        )));
    };
    let request: ApprovalRequest = serde_json::from_slice(&bytes)
        .map_err(|error| CoreError::Store(format!("invalid approval request: {error}")))?;
    if request.id != id || request.expires_at <= now_unix() {
        let _ = fs::remove_file(request_path(dir, id));
        return Err(CoreError::Store(format!(
            "approval request `{id}` has expired"
        )));
    }
    let decision = ApprovalDecision {
        approved,
        decided_at: now_unix(),
    };
    let text = serde_json::to_string_pretty(&decision)
        .map_err(|error| CoreError::Store(error.to_string()))?;
    write_new_private(&response_path(dir, id), &text, Some(request.expires_at))
}

/// Records the user's decision for a pending approval request.
pub fn write_approval_decision(id: &str, approved: bool) -> Result<(), CoreError> {
    write_approval_decision_in(&private_approval_dir()?, id, approved)
}

fn read_approval_decision_in(dir: &Path, id: &str) -> Result<Option<ApprovalDecision>, CoreError> {
    if !is_safe_id(id) {
        return Ok(None);
    }
    ensure_own_dir(dir)?;
    let Some(bytes) = read_bounded(&response_path(dir, id), MAX_APPROVAL_BYTES)? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| CoreError::Store(format!("invalid approval decision: {error}")))
}

/// Reads a decision file for `id`, if the app has answered it.
pub fn read_approval_decision(id: &str) -> Result<Option<ApprovalDecision>, CoreError> {
    read_approval_decision_in(&private_approval_dir()?, id)
}

fn remove_approval_files_in(dir: &Path, id: &str) {
    if is_safe_id(id) {
        let _ = fs::remove_file(request_path(dir, id));
        let _ = fs::remove_file(response_path(dir, id));
    }
}

/// Removes request and response files for one approval.
pub fn remove_approval_files(id: &str) {
    if let Ok(dir) = private_approval_dir() {
        remove_approval_files_in(&dir, id);
    }
}

fn pending_approvals_in(dir: &Path, now: i64) -> Result<Vec<ApprovalRequest>, CoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(CoreError::Store(format!("{}: {error}", dir.display())));
        }
    };
    let mut requests = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|error| CoreError::Store(format!("{}: {error}", dir.display())))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.ends_with(TEMP_SUFFIX) {
            // Left behind only when a writer crashed before publishing the file.
            let stale = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age.as_secs() > APPROVAL_PRUNE_GRACE_SECS as u64);
            if stale {
                let _ = fs::remove_file(entry.path());
            }
            continue;
        }
        if let Some(id) = name.strip_suffix(".response.json") {
            if is_safe_id(id) && !request_path(dir, id).exists() {
                let _ = fs::remove_file(entry.path());
            }
            continue;
        }
        let Some(id) = name.strip_suffix(".request.json") else {
            continue;
        };
        if !is_safe_id(id) {
            let _ = fs::remove_file(entry.path());
            continue;
        }
        let response_exists = response_path(dir, id).exists();
        let bytes = match read_bounded(&entry.path(), MAX_APPROVAL_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                if response_exists {
                    remove_approval_files_in(dir, id);
                }
                continue;
            }
            Err(_) => {
                // An unreadable or oversized request can never be approved; prune it so
                // the approval directory cannot grow without bound.
                remove_approval_files_in(dir, id);
                continue;
            }
        };
        let request = match serde_json::from_slice::<ApprovalRequest>(&bytes) {
            Ok(request) if request.id == id => request,
            _ => {
                remove_approval_files_in(dir, id);
                continue;
            }
        };
        if request.expires_at <= now {
            // Keep expired requests around briefly so the waiting server times them out
            // and cleans up, then prune stale files (answered or not).
            if now.saturating_sub(request.expires_at) > APPROVAL_PRUNE_GRACE_SECS {
                remove_approval_files_in(dir, id);
            }
            continue;
        }
        // If a response already exists, the waiting server will consume and remove the
        // pair (or the expiry grace above will clean it up after a crash). Hide it until
        // then so the app never deletes a decision the server has not read yet.
        if response_exists {
            continue;
        }
        // Keep only the oldest requests while scanning, so the list stays bounded.
        let position = requests.partition_point(|other: &ApprovalRequest| {
            (other.created_at, &other.id) < (request.created_at, &request.id)
        });
        if position < MAX_PENDING_APPROVALS {
            requests.insert(position, request);
            requests.truncate(MAX_PENDING_APPROVALS);
        }
    }
    Ok(requests)
}

/// Lists unexpired, unanswered approval requests ordered by creation time.
pub fn pending_approvals(now: i64) -> Result<Vec<ApprovalRequest>, CoreError> {
    pending_approvals_in(&private_approval_dir()?, now)
}

fn lock_file_with_deadline(lock: &fs::File, path: &Path) -> Result<(), CoreError> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(CoreError::Store(format!(
                        "timed out waiting for the lock {}",
                        path.display()
                    )));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(fs::TryLockError::Error(error)) => {
                return Err(CoreError::Store(format!("{}: {error}", path.display())));
            }
        }
    }
}

fn append_activity_in(path: &Path, entry: &ActivityEntry) -> Result<(), CoreError> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let line = serde_json::to_string(entry).map_err(|error| CoreError::Store(error.to_string()))?;
    let mut bytes = Vec::with_capacity(line.len() + 1);
    bytes.extend_from_slice(line.as_bytes());
    bytes.push(b'\n');
    if bytes.len() as u64 > MAX_ACTIVITY_BYTES {
        return Err(CoreError::Store(format!(
            "activity entry exceeds {MAX_ACTIVITY_BYTES} bytes"
        )));
    }
    let _lock = acquire_lock(&path.with_extension("lock"))?;
    {
        if let Ok(meta) = fs::metadata(path)
            && meta.len().saturating_add(bytes.len() as u64) > MAX_ACTIVITY_BYTES
        {
            let old = path.with_file_name(ACTIVITY_OLD_FILE);
            match fs::remove_file(&old) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(CoreError::Store(format!("{}: {error}", old.display())));
                }
            }
            match fs::rename(path, &old) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(CoreError::Store(format!("{}: {error}", path.display())));
                }
            }
        }
        let mut options = OpenOptions::new();
        // Not append mode: Windows would then refuse to truncate the file. Writers hold
        // the lock and seek to the end themselves.
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        refuse_link(path)?;
        let mut file = options
            .open(path)
            .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))?;
        restrict_to_owner(path, 0o600)?;
        append_line(&mut file, &bytes)
            .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))
    }
}

/// Appends one complete line, leaving no partial line behind: a failed write is rolled
/// back, and a tail left by a crashed writer is dropped so it cannot corrupt this entry.
fn append_line(file: &mut fs::File, line: &[u8]) -> std::io::Result<()> {
    let length = complete_lines_length(file)?;
    if length != file.metadata()?.len() {
        file.set_len(length)?;
    }
    file.seek(SeekFrom::Start(length))?;
    file.write_all(line).inspect_err(|_| {
        let _ = file.set_len(length);
    })
}

/// Length of the file up to and including its last newline.
fn complete_lines_length(file: &mut fs::File) -> std::io::Result<u64> {
    let mut end = file.metadata()?.len();
    let mut buffer = [0_u8; 4096];
    while end > 0 {
        let start = end.saturating_sub(buffer.len() as u64);
        let chunk = &mut buffer[..(end - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(chunk)?;
        if let Some(index) = chunk.iter().rposition(|byte| *byte == b'\n') {
            return Ok(start + index as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

/// Appends one entry to the user's activity journal.
pub fn append_activity(entry: &ActivityEntry) -> Result<(), CoreError> {
    append_activity_in(&activity_path()?, entry)
}

fn read_activity_in(path: &Path, limit: usize) -> Result<Vec<ActivityEntry>, CoreError> {
    let Some(bytes) = read_bounded(path, MAX_ACTIVITY_BYTES)? else {
        return Ok(Vec::new());
    };
    let mut entries: Vec<ActivityEntry> = Vec::new();
    for line in String::from_utf8_lossy(&bytes).lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<ActivityEntry>(line) {
            Ok(entry) => entries.push(entry),
            Err(_) => continue,
        }
    }
    let keep = limit.min(MAX_ACTIVITY_ENTRIES);
    if entries.len() > keep {
        entries.drain(..entries.len() - keep);
    }
    Ok(entries)
}

/// Reads up to `limit` most recent activity entries (oldest first).
pub fn read_activity(limit: usize) -> Result<Vec<ActivityEntry>, CoreError> {
    read_journal_in(&activity_path()?, limit)
}

fn read_journal_in(path: &Path, limit: usize) -> Result<Vec<ActivityEntry>, CoreError> {
    let old = path.with_file_name(ACTIVITY_OLD_FILE);
    if !path.exists() && !old.exists() {
        return Ok(Vec::new());
    }
    // A rotation between the two reads would duplicate or reorder entries.
    let _lock = acquire_lock(&path.with_extension("lock"))?;
    let mut entries = read_activity_in(path, limit)?;
    if entries.len() < limit.min(MAX_ACTIVITY_ENTRIES)
        && let Some(bytes) = read_bounded(&old, MAX_ACTIVITY_BYTES)?
    {
        let mut old_entries: Vec<ActivityEntry> = String::from_utf8_lossy(&bytes)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str::<ActivityEntry>(line).ok())
            .collect();
        let remaining = limit
            .min(MAX_ACTIVITY_ENTRIES)
            .saturating_sub(entries.len());
        if old_entries.len() > remaining {
            old_entries.drain(..old_entries.len() - remaining);
        }
        old_entries.extend(entries);
        entries = old_entries;
    }
    Ok(entries)
}

/// Removes the activity journal and its rotated predecessor.
pub fn clear_activity() -> Result<(), CoreError> {
    clear_journal_in(&activity_path()?)
}

fn clear_journal_in(path: &Path) -> Result<(), CoreError> {
    let old = path.with_file_name(ACTIVITY_OLD_FILE);
    if !path.exists() && !old.exists() {
        return Ok(());
    }
    let _lock = acquire_lock(&path.with_extension("lock"))?;
    // Rotated file first: a failure there leaves the journal whole.
    for candidate in [old, path.to_owned()] {
        match fs::remove_file(&candidate) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CoreError::Store(format!(
                    "{}: {error}",
                    candidate.display()
                )));
            }
        }
    }
    Ok(())
}

/// Formats a Unix timestamp as local `HH:MM`.
pub fn format_time_hm(unix_seconds: i64) -> String {
    match jiff::Timestamp::from_second(unix_seconds) {
        Ok(timestamp) => {
            let zoned = timestamp.to_zoned(jiff::tz::TimeZone::system());
            zoned.strftime("%H:%M").to_string()
        }
        Err(_) => "--:--".to_owned(),
    }
}

/// Formats a Unix timestamp as local `YYYY-MM-DD HH:MM`.
pub fn format_datetime(unix_seconds: i64) -> String {
    match jiff::Timestamp::from_second(unix_seconds) {
        Ok(timestamp) => {
            let zoned = timestamp.to_zoned(jiff::tz::TimeZone::system());
            zoned.strftime("%Y-%m-%d %H:%M").to_string()
        }
        Err(_) => "--".to_owned(),
    }
}

/// Sleep helper used by tests and approval polling in other crates.
pub const APPROVAL_POLL_INTERVAL: Duration = Duration::from_millis(150);

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(tool: &str, outcome: ActivityOutcome) -> ActivityEntry {
        ActivityEntry {
            timestamp: now_unix(),
            client: "Claude Code".to_owned(),
            client_version: "1.2.0".to_owned(),
            tool: tool.to_owned(),
            context: Some("prod".to_owned()),
            namespace: Some("payments".to_owned()),
            resource: Some("pods".to_owned()),
            name: Some("api".to_owned()),
            outcome,
            reason: None,
        }
    }

    #[test]
    fn private_files_are_published_whole_and_never_replaced() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("a.response.json");
        write_new_private(&path, "first", None).expect("write");
        assert!(write_new_private(&path, "second", None).is_err());
        let late = dir.path().join("b.response.json");
        assert!(write_new_private(&late, "late", Some(now_unix())).is_err());
        assert!(!late.exists());
        assert_eq!(fs::read(&path).expect("read"), b"first\n");
        let leftovers = fs::read_dir(dir.path())
            .expect("dir")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(TEMP_SUFFIX))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn concurrent_decisions_keep_exactly_one_winner() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("a.response.json");
        let winners: Vec<String> = std::thread::scope(|scope| {
            let writers: Vec<_> = (0..8)
                .map(|index| {
                    let path = &path;
                    scope.spawn(move || {
                        let text = index.to_string();
                        write_new_private(path, &text, None).is_ok().then_some(text)
                    })
                })
                .collect();
            writers
                .into_iter()
                .filter_map(|writer| writer.join().expect("writer"))
                .collect()
        });
        assert_eq!(winners.len(), 1);
        assert_eq!(
            fs::read_to_string(&path).expect("read").trim(),
            winners[0].as_str()
        );
    }

    #[test]
    fn requests_beyond_the_shared_cap_are_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = now_unix();
        let request = |index: usize| -> ApprovalRequest {
            serde_json::from_value(serde_json::json!({
                "id": format!("r{index}"),
                "created_at": now,
                "expires_at": now + 60,
                "client": "Cursor",
                "context": "prod",
                "tool": "delete_resource",
                "action": "delete"
            }))
            .expect("request")
        };
        for index in 0..MAX_PENDING_APPROVALS {
            assert!(write_approval_request_in(dir.path(), &request(index)).expect("write"));
        }
        let extra = request(MAX_PENDING_APPROVALS);
        assert!(!write_approval_request_in(dir.path(), &extra).expect("queue is full"));
        write_approval_decision_in(dir.path(), "r0", false).expect("decide");
        assert!(write_approval_request_in(dir.path(), &extra).expect("a slot is free again"));
    }

    #[test]
    fn the_oldest_requests_are_listed_when_the_queue_is_full() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = now_unix();
        for index in 0..MAX_PENDING_APPROVALS + 4 {
            let request = serde_json::json!({
                "id": format!("r{index}"),
                "created_at": now - index as i64,
                "expires_at": now + 60,
                "client": "Cursor",
                "context": "prod",
                "tool": "delete_resource",
                "action": "delete"
            });
            let path = request_path(dir.path(), &format!("r{index}"));
            fs::write(path, request.to_string()).expect("write");
        }
        let pending = pending_approvals_in(dir.path(), now).expect("pending");
        assert_eq!(pending.len(), MAX_PENDING_APPROVALS);
        assert_eq!(pending[0].created_at, now - 19);
        assert_eq!(pending[15].created_at, now - 4);
    }

    #[test]
    fn exports_replace_an_existing_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("export.json");
        fs::write(&path, "a longer previous export").expect("write");
        write_private_export(&path, b"[]").expect("export");
        assert_eq!(fs::read(&path).expect("read"), b"[]");
    }

    #[cfg(unix)]
    #[test]
    fn exports_are_private_and_replace_the_previous_content() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("export.json");
        fs::write(&path, "a longer previous export").expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
        write_private_export(&path, b"[]").expect("export");
        assert_eq!(fs::read(&path).expect("read"), b"[]");
        let mode = fs::metadata(&path).expect("meta").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        // A link at the chosen path is replaced; the file it points to is left alone.
        let target = dir.path().join("target");
        fs::write(&target, "keep").expect("write");
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&target, &link).expect("link");
        write_private_export(&link, b"[]").expect("export");
        assert_eq!(fs::read(&target).expect("read"), b"keep");
        assert_eq!(fs::read(&link).expect("read"), b"[]");

        // A failed export leaves the previous content and no temporary file.
        let blocked = dir.path().join("blocked");
        fs::create_dir_all(blocked.join("child")).expect("dir");
        let before = fs::read_dir(dir.path()).expect("dir").count();
        assert!(write_private_export(&blocked, b"[]").is_err());
        assert!(blocked.join("child").exists());
        assert_eq!(fs::read_dir(dir.path()).expect("dir").count(), before);
    }

    #[test]
    fn an_incomplete_journal_tail_does_not_swallow_the_next_entry() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(ACTIVITY_FILE);
        append_activity_in(&path, &entry("first", ActivityOutcome::Allowed)).expect("append");
        let mut file = OpenOptions::new().append(true).open(&path).expect("open");
        file.write_all(b"{\"timestamp\":1").expect("partial");
        append_activity_in(&path, &entry("second", ActivityOutcome::Allowed)).expect("append");
        let tools: Vec<String> = read_journal_in(&path, 10)
            .expect("read")
            .into_iter()
            .map(|entry| entry.tool)
            .collect();
        assert_eq!(tools, ["first", "second"]);
        assert_eq!(fs::read_to_string(&path).expect("read").lines().count(), 2);
    }

    #[test]
    fn journal_reads_and_clears_wait_for_the_append_lock() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(ACTIVITY_FILE);
        assert!(read_journal_in(&path, 10).expect("empty").is_empty());
        append_activity_in(&path, &entry("first", ActivityOutcome::Allowed)).expect("append");
        let lock = acquire_lock(&path.with_extension("lock")).expect("lock");
        assert!(read_journal_in(&path, 10).is_err());
        drop(lock);
        clear_journal_in(&path).expect("clear");
        assert!(read_journal_in(&path, 10).expect("read").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn existing_permissive_paths_are_restricted_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().expect("temp dir");
        let dir = root.path().join("config");
        fs::create_dir(&dir).expect("dir");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).expect("chmod");
        let path = dir.join(ACTIVITY_FILE);
        fs::write(&path, b"").expect("journal");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
        append_activity_in(&path, &entry("first", ActivityOutcome::Allowed)).expect("append");
        let mode = |path: &Path| fs::metadata(path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&path.with_extension("lock")), 0o600);
        assert!(ensure_private_dir(&root.path().join("config/mcp-activity.jsonl")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn linked_approval_paths_are_refused() {
        let root = tempfile::tempdir().expect("temp dir");
        let real = root.path().join("real");
        fs::create_dir(&real).expect("dir");
        let dir = root.path().join("approvals");
        std::os::unix::fs::symlink(&real, &dir).expect("link");
        assert!(read_approval_decision_in(&dir, "a").is_err());
        assert!(write_approval_decision_in(&dir, "a", true).is_err());

        let target = root.path().join("forged");
        fs::write(&target, r#"{"approved":true,"decided_at":0}"#).expect("write");
        std::os::unix::fs::symlink(&target, response_path(&real, "a")).expect("link");
        assert!(read_approval_decision_in(&real, "a").is_err());

        std::os::unix::fs::symlink(&target, request_path(&real, "b")).expect("link");
        assert!(write_approval_decision_in(&real, "b", true).is_err());
        assert!(
            pending_approvals_in(&real, now_unix())
                .expect("pending")
                .is_empty()
        );

        let journal = real.join(ACTIVITY_FILE);
        std::os::unix::fs::symlink(&target, &journal).expect("link");
        assert!(read_journal_in(&journal, 10).is_err());
        assert!(crate::mcp::load_policy_from(&journal).is_err());
    }

    #[test]
    fn in_progress_request_files_are_neither_listed_nor_pruned() {
        let dir = tempfile::tempdir().expect("temp dir");
        let temp = dir.path().join("a.request.json.b.tmp");
        fs::write(&temp, b"{\"id\":").expect("write");
        assert!(
            pending_approvals_in(dir.path(), now_unix())
                .expect("pending")
                .is_empty()
        );
        assert!(temp.exists());
    }

    #[test]
    fn approval_request_round_trips_and_decision_is_read() {
        let dir = tempfile::tempdir().expect("temp dir");
        let now = now_unix();
        let request = ApprovalRequest {
            id: new_approval_id(),
            created_at: now,
            expires_at: now + 60,
            client: "Cursor".to_owned(),
            client_version: "0.4".to_owned(),
            context: "prod".to_owned(),
            namespace: Some("payments".to_owned()),
            tool: "delete_resource".to_owned(),
            resource: Some("pods".to_owned()),
            name: Some("api".to_owned()),
            action: ApprovalAction::Delete,
            replicas: None,
            command: None,
            remote_port: None,
            container: None,
            resolved_pod: None,
            pod_port: None,
            local_port: None,
            diff: None,
            diff_truncated: false,
        };
        write_approval_request_in(dir.path(), &request).expect("write");
        let pending = pending_approvals_in(dir.path(), now).expect("pending");
        assert_eq!(pending, vec![request.clone()]);
        write_approval_decision_in(dir.path(), &request.id, true).expect("decision");
        let decision = read_approval_decision_in(dir.path(), &request.id)
            .expect("read")
            .expect("decision");
        assert!(decision.approved);
        // Once answered, the pending list hides it even before the server cleans up.
        assert!(
            pending_approvals_in(dir.path(), now)
                .expect("pending")
                .is_empty()
        );
        assert!(request_path(dir.path(), &request.id).exists());
        // A crashed server leaves the pair behind; prune after the expiry grace.
        let later = request.expires_at + APPROVAL_PRUNE_GRACE_SECS + 1;
        assert!(
            pending_approvals_in(dir.path(), later)
                .expect("pending")
                .is_empty()
        );
        assert!(!request_path(dir.path(), &request.id).exists());
        assert!(!response_path(dir.path(), &request.id).exists());
    }

    #[test]
    fn expired_approval_requests_are_hidden() {
        let dir = tempfile::tempdir().expect("temp dir");
        let request = ApprovalRequest {
            id: "expired-1".to_owned(),
            created_at: 100,
            expires_at: 160,
            client: "Cursor".to_owned(),
            client_version: String::new(),
            context: "prod".to_owned(),
            namespace: None,
            tool: "scale_resource".to_owned(),
            resource: Some("deployments".to_owned()),
            name: Some("api".to_owned()),
            action: ApprovalAction::Modify,
            replicas: None,
            command: None,
            remote_port: None,
            container: None,
            resolved_pod: None,
            pod_port: None,
            local_port: None,
            diff: None,
            diff_truncated: false,
        };
        write_approval_request_in(dir.path(), &request).expect("write");
        assert!(
            pending_approvals_in(dir.path(), 161)
                .expect("pending")
                .is_empty()
        );
        assert_eq!(
            pending_approvals_in(dir.path(), 100)
                .expect("pending")
                .len(),
            1
        );
        assert!(
            pending_approvals_in(dir.path(), 5_000)
                .expect("pending")
                .is_empty()
        );
        assert!(!request_path(dir.path(), "expired-1").exists());
    }

    #[test]
    fn malformed_and_orphan_approval_files_are_pruned() {
        let dir = tempfile::tempdir().expect("temp dir");
        let malformed = dir.path().join("bad.request.json");
        fs::write(&malformed, b"{not json").expect("write malformed");
        let orphan = dir.path().join("orphan.response.json");
        fs::write(&orphan, b"{}").expect("write orphan");
        assert!(
            pending_approvals_in(dir.path(), now_unix())
                .expect("pending")
                .is_empty()
        );
        assert!(!malformed.exists());
        assert!(!orphan.exists());
    }

    #[test]
    fn pending_approvals_propagate_directory_errors() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("not-a-directory");
        fs::write(&file, b"x").expect("write file");
        assert!(pending_approvals_in(&file, 0).is_err());
    }

    #[test]
    fn invalid_approval_ids_are_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut request = ApprovalRequest {
            id: "../escape".to_owned(),
            created_at: 0,
            expires_at: 100,
            client: "x".to_owned(),
            client_version: String::new(),
            context: "prod".to_owned(),
            namespace: None,
            tool: "t".to_owned(),
            resource: None,
            name: None,
            action: ApprovalAction::Modify,
            replicas: None,
            command: None,
            remote_port: None,
            container: None,
            resolved_pod: None,
            pod_port: None,
            local_port: None,
            diff: None,
            diff_truncated: false,
        };
        assert!(write_approval_request_in(dir.path(), &request).is_err());
        request.id = "ok-1".to_owned();
        assert!(write_approval_request_in(dir.path(), &request).is_ok());
        assert!(write_approval_decision_in(dir.path(), "../escape", true).is_err());
        assert!(write_approval_decision_in(dir.path(), "missing-1", true).is_err());
        request.id = "ok-2".to_owned();
        request.created_at = now_unix();
        request.expires_at = request.created_at + 60;
        assert!(write_approval_request_in(dir.path(), &request).is_ok());
        assert!(write_approval_decision_in(dir.path(), "ok-2", false).is_ok());
        // A second decision for the same id must not overwrite the first.
        assert!(write_approval_decision_in(dir.path(), "ok-2", true).is_err());
    }

    #[test]
    fn expired_approval_decisions_are_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        let request = ApprovalRequest {
            id: "old-1".to_owned(),
            created_at: 1,
            expires_at: 2,
            client: "Cursor".to_owned(),
            client_version: String::new(),
            context: "prod".to_owned(),
            namespace: None,
            tool: "scale_resource".to_owned(),
            resource: Some("deployments".to_owned()),
            name: Some("api".to_owned()),
            action: ApprovalAction::Modify,
            replicas: None,
            command: None,
            remote_port: None,
            container: None,
            resolved_pod: None,
            pod_port: None,
            local_port: None,
            diff: None,
            diff_truncated: false,
        };
        write_approval_request_in(dir.path(), &request).expect("write");
        assert!(write_approval_decision_in(dir.path(), "old-1", true).is_err());
        assert!(!response_path(dir.path(), "old-1").exists());
    }

    #[test]
    fn activity_journal_round_trips_and_limits_entries() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp-activity.jsonl");
        for index in 0..5 {
            let mut item = entry(&format!("tool-{index}"), ActivityOutcome::Allowed);
            item.timestamp = index;
            append_activity_in(&path, &item).expect("append");
        }
        let loaded = read_activity_in(&path, 3).expect("read");
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].tool, "tool-2");
        assert_eq!(loaded[2].tool, "tool-4");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn malformed_activity_lines_are_skipped() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp-activity.jsonl");
        fs::write(
            &path,
            format!(
                "not-json\n{}\n",
                serde_json::to_string(&entry("list_resources", ActivityOutcome::Denied))
                    .expect("json")
            ),
        )
        .expect("write");
        let loaded = read_activity_in(&path, 10).expect("read");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].outcome, ActivityOutcome::Denied);
    }

    #[test]
    fn oversized_approval_request_is_not_written() {
        let dir = tempfile::tempdir().expect("temp dir");
        let request = ApprovalRequest {
            id: "large-1".to_owned(),
            created_at: now_unix(),
            expires_at: now_unix() + 60,
            client: "x".to_owned(),
            client_version: String::new(),
            context: "prod".to_owned(),
            namespace: Some("payments".to_owned()),
            tool: "apply_resource".to_owned(),
            resource: Some("configmaps".to_owned()),
            name: Some("big".to_owned()),
            action: ApprovalAction::Modify,
            replicas: None,
            command: None,
            remote_port: None,
            container: None,
            resolved_pod: None,
            pod_port: None,
            local_port: None,
            diff: Some("x".repeat(MAX_APPROVAL_BYTES as usize)),
            diff_truncated: false,
        };
        assert!(write_approval_request_in(dir.path(), &request).is_err());
        assert!(!request_path(dir.path(), "large-1").exists());
    }

    #[test]
    fn activity_rotation_happens_before_crossing_the_cap() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("mcp-activity.jsonl");
        fs::write(&path, vec![b' '; MAX_ACTIVITY_BYTES as usize - 4]).expect("seed");
        append_activity_in(&path, &entry("get_pod_logs", ActivityOutcome::Allowed))
            .expect("append rotates first");
        let old = dir.path().join(ACTIVITY_OLD_FILE);
        assert_eq!(
            fs::metadata(&old).expect("rotated file").len(),
            MAX_ACTIVITY_BYTES - 4
        );
        assert!(fs::metadata(&path).expect("new file").len() < MAX_ACTIVITY_BYTES);
        let loaded = read_activity_in(&path, 10).expect("read");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].tool, "get_pod_logs");
    }

    #[test]
    fn time_formatting_is_bounded_for_extreme_values() {
        assert_eq!(format_time_hm(-999_999_999_999), "--:--");
        assert_eq!(format_datetime(-999_999_999_999), "--");
        assert_eq!(format_time_hm(now_unix()).len(), 5);
    }
}
