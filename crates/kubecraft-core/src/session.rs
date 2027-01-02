//! Client sessions built from kubeconfig contexts.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use kube::Client;
use kube::config::{Config, Kubeconfig};
use tokio::sync::Semaphore;

use crate::error::CoreError;
use crate::pods::{PodRow, list_pods};
use crate::scope::{ScopeRequest, Scoped, ScopedError, with_fallback};

const MAX_BLOCKING_CLIENT_TASKS: usize = 4;
const CLIENT_TASK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);
const EXEC_AUTH_TIMEOUT_SECS: u64 = 10;
static CLIENT_TASKS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_BLOCKING_CLIENT_TASKS)));

async fn run_client_task(
    task: impl FnOnce() -> Result<Client, CoreError> + Send + 'static,
) -> Result<Client, CoreError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        let permit = match tokio::time::timeout(
            CLIENT_TASK_ACQUIRE_TIMEOUT,
            CLIENT_TASKS.clone().acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => {
                return Err(CoreError::Connect(
                    "client connection tasks are unavailable".to_owned(),
                ));
            }
            Err(_) => {
                return Err(CoreError::Timeout(format!(
                    "timed out waiting for a client connection slot after {}s",
                    CLIENT_TASK_ACQUIRE_TIMEOUT.as_secs()
                )));
            }
        };
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            task()
        })
        .await
        .map_err(|error| CoreError::Connect(format!("client task failed: {error}")))?
    } else {
        task()
    }
}

/// Builds a client for `context` from `KUBECONFIG` (or the default kubeconfig).
///
/// Client construction runs on a blocking thread because exec auth plugins are synchronous.
pub async fn connect(context: &str) -> Result<Client, CoreError> {
    let context = context.to_owned();
    run_client_task(move || connect_blocking(&context)).await
}

/// Builds a client for `context` from an explicit kubeconfig path.
pub async fn connect_from(path: &Path, context: &str) -> Result<Client, CoreError> {
    let path = path.to_path_buf();
    let context = context.to_owned();
    run_client_task(move || connect_blocking_from(&path, &context)).await
}

/// Builds a client that reports the answers 429, 503 and 504 instead of repeating the request
/// on its own, for callers that show a refusal and choose when to try again.
///
/// Creations need it too: the server may have stored an object before it answered 503 or 504,
/// so a repeated creation could store a second one or report the first as already existing.
pub(crate) async fn connect_without_retry(
    path: Option<&Path>,
    context: &str,
) -> Result<Client, CoreError> {
    let path = path.map(Path::to_path_buf);
    let context = context.to_owned();
    run_client_task(move || {
        let kubeconfig = match &path {
            Some(path) => Kubeconfig::read_from(path),
            None => Kubeconfig::read(),
        }
        .map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
        let mut config = client_config(kubeconfig, &context)?;
        config.default_retry = false;
        Client::try_from(config).map_err(|error| CoreError::Connect(error.to_string()))
    })
    .await
}

fn client_config(mut kubeconfig: Kubeconfig, context: &str) -> Result<Config, CoreError> {
    kubeconfig.current_context = Some(context.to_owned());
    bound_exec_auth(&mut kubeconfig, context);
    Config::try_from(kubeconfig).map_err(|error| CoreError::Connect(error.to_string()))
}

fn build_client(kubeconfig: Kubeconfig, context: &str) -> Result<Client, CoreError> {
    Client::try_from(client_config(kubeconfig, context)?)
        .map_err(|error| CoreError::Connect(error.to_string()))
}

/// Wraps an exec auth plugin command with kubecraft's bounded-timeout helper mode so a hung
/// plugin cannot hold a blocking client-construction slot indefinitely.
fn bound_exec_auth(kubeconfig: &mut Kubeconfig, context: &str) {
    let has_exec_plugin = kubeconfig
        .contexts
        .iter()
        .find(|entry| entry.name == context)
        .and_then(|entry| entry.context.as_ref())
        .and_then(|context_entry| context_entry.user.as_deref())
        .and_then(|user| {
            kubeconfig
                .auth_infos
                .iter()
                .find(|entry| entry.name == user)
        })
        .and_then(|entry| entry.auth_info.as_ref())
        .and_then(|auth_info| auth_info.exec.as_ref())
        .is_some();
    if !has_exec_plugin {
        return;
    }
    let epoch = runtime_warning_epoch();
    let executable = match std::env::current_exe() {
        Ok(executable) => executable,
        Err(error) => {
            warn_wrapper_unavailable(
                context,
                epoch,
                format_args!("cannot resolve current executable: {error}"),
            );
            return;
        }
    };
    if !executable
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("kubecraft"))
    {
        warn_wrapper_unavailable(
            context,
            epoch,
            format_args!(
                "current binary `{}` is not named kubecraft",
                executable.display()
            ),
        );
        return;
    }
    let Some(wrapper) = executable.to_str() else {
        warn_wrapper_unavailable(
            context,
            epoch,
            format_args!("executable path is not valid UTF-8"),
        );
        return;
    };
    wrap_exec_auth_with(
        kubeconfig,
        context,
        wrapper,
        EXEC_AUTH_TIMEOUT_SECS,
        runtime_warning_path(context, epoch).as_deref(),
    );
}

/// Structured runtime warning kinds surfaced by the app status bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeWarningKind {
    WrapperDisabled,
    TreeCleanupDegraded,
}

impl RuntimeWarningKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::WrapperDisabled => "wrapper-disabled",
            Self::TreeCleanupDegraded => "tree-cleanup-degraded",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "wrapper-disabled" => Some(Self::WrapperDisabled),
            "tree-cleanup-degraded" => Some(Self::TreeCleanupDegraded),
            _ => None,
        }
    }
}

/// A runtime warning with a raw technical detail string for localized UI formatting.
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeWarning {
    pub kind: RuntimeWarningKind,
    pub detail: String,
}

static WARNING_EPOCH: AtomicU64 = AtomicU64::new(1);

fn runtime_warning_epoch() -> u64 {
    WARNING_EPOCH.load(Ordering::SeqCst)
}

fn advance_runtime_warning_epoch() {
    WARNING_EPOCH.fetch_add(1, Ordering::SeqCst);
}

fn warn_wrapper_unavailable(context: &str, epoch: u64, reason: std::fmt::Arguments<'_>) {
    record_runtime_warning(
        context,
        epoch,
        RuntimeWarning {
            kind: RuntimeWarningKind::WrapperDisabled,
            detail: reason.to_string(),
        },
    );
}

type WarningKey = (u64, String);

fn runtime_warnings() -> &'static Mutex<HashMap<WarningKey, RuntimeWarning>> {
    static WARNINGS: OnceLock<Mutex<HashMap<WarningKey, RuntimeWarning>>> = OnceLock::new();
    WARNINGS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn runtime_warning_nonce() -> &'static str {
    static NONCE: OnceLock<String> = OnceLock::new();
    NONCE.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        format!("{}-{nanos}", std::process::id())
    })
}

fn context_hash(context: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    context.hash(&mut hasher);
    hasher.finish()
}

fn runtime_warning_path(context: &str, epoch: u64) -> Option<PathBuf> {
    crate::store::config_dir().ok().map(|dir| {
        dir.join(format!(
            "runtime-warning-{}-{epoch}-{:016x}.txt",
            runtime_warning_nonce(),
            context_hash(context)
        ))
    })
}

/// Records an in-process runtime warning for one context and connection generation.
fn record_runtime_warning(context: &str, epoch: u64, warning: RuntimeWarning) {
    if let Ok(mut warnings) = runtime_warnings().lock() {
        warnings.insert((epoch, context.to_owned()), warning);
    }
}

/// Records a warning from the exec-auth wrapper subprocess with owner-only atomic write.
pub fn record_wrapper_warning(path: &Path, warning: &RuntimeWarning) {
    if path.as_os_str().is_empty() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let temp = path.with_extension(format!("tmp-{}-{nanos}", std::process::id()));
    let payload = format!("{}\n{}", warning.kind.as_str(), warning.detail);
    let written = {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&temp)
            .and_then(|mut file| file.write_all(payload.as_bytes()))
    };
    if written.is_ok() && std::fs::rename(&temp, path).is_ok() {
        return;
    }
    let _ = std::fs::remove_file(temp);
}

fn parse_warning_file(contents: &str) -> Option<RuntimeWarning> {
    let (kind, detail) = contents.split_once('\n')?;
    Some(RuntimeWarning {
        kind: RuntimeWarningKind::parse(kind)?,
        detail: detail.to_owned(),
    })
}

/// Takes the latest pending runtime warning for `context` in the current generation, if any.
pub fn take_runtime_warning(context: Option<&str>) -> Option<RuntimeWarning> {
    let context = context?;
    let epoch = runtime_warning_epoch();
    let mut latest = runtime_warnings()
        .lock()
        .ok()
        .and_then(|mut warnings| warnings.remove(&(epoch, context.to_owned())));
    if let Some(path) = runtime_warning_path(context, epoch) {
        let claimed = path.with_extension(format!("claim-{}", std::process::id()));
        if std::fs::rename(&path, &claimed).is_ok() {
            if let Ok(contents) = std::fs::read_to_string(&claimed)
                && let Some(warning) = parse_warning_file(&contents)
            {
                latest = Some(warning);
            }
            let _ = std::fs::remove_file(claimed);
        }
    }
    latest
}

/// Clears pending runtime warnings and starts a new connection generation.
pub fn clear_runtime_warnings() {
    if let Ok(mut warnings) = runtime_warnings().lock() {
        warnings.clear();
    }
    // Advance before scanning files so a stale in-flight wrapper can never publish into
    // the new generation, and old-generation files are ignored by `take_runtime_warning`.
    advance_runtime_warning_epoch();
    if let Ok(dir) = crate::store::config_dir()
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        let prefix = format!("runtime-warning-{}-", runtime_warning_nonce());
        let max_age = Duration::from_secs(24 * 60 * 60);
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("runtime-warning-") {
                continue;
            }
            let owned_by_this_process = name.starts_with(&prefix);
            let stale = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > max_age);
            if owned_by_this_process || stale {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn wrap_exec_auth_with(
    kubeconfig: &mut Kubeconfig,
    context: &str,
    wrapper: &str,
    timeout_secs: u64,
    warning_path: Option<&Path>,
) {
    let Some(context_entry) = kubeconfig
        .contexts
        .iter()
        .find(|entry| entry.name == context)
        .and_then(|entry| entry.context.as_ref())
    else {
        return;
    };
    let Some(user) = context_entry.user.as_deref() else {
        return;
    };
    let Some(exec) = kubeconfig
        .auth_infos
        .iter_mut()
        .find(|entry| entry.name == user)
        .and_then(|entry| entry.auth_info.as_mut())
        .and_then(|auth_info| auth_info.exec.as_mut())
    else {
        return;
    };
    let Some(command) = exec.command.take() else {
        return;
    };
    let mut args = vec![
        "--internal-exec-auth-wrapper".to_owned(),
        timeout_secs.to_string(),
        // Non-UTF-8 paths cannot be passed safely through command arguments; skip publishing
        // warnings rather than writing to a lossy, unreadable path.
        warning_path
            .and_then(|path| path.to_str())
            .unwrap_or_default()
            .to_owned(),
        command,
    ];
    if let Some(original_args) = exec.args.take() {
        args.extend(original_args);
    }
    exec.command = Some(wrapper.to_owned());
    exec.args = Some(args);
}

/// Builds a client synchronously so callers can run exec auth plugins off the async worker.
pub(crate) fn connect_blocking(context: &str) -> Result<Client, CoreError> {
    let kubeconfig =
        Kubeconfig::read().map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
    build_client(kubeconfig, context)
}

/// Builds a client synchronously from an explicit kubeconfig path.
pub(crate) fn connect_blocking_from(path: &Path, context: &str) -> Result<Client, CoreError> {
    let kubeconfig =
        Kubeconfig::read_from(path).map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
    build_client(kubeconfig, context)
}

/// Connects to `context` after verifying that the same kubeconfig snapshot still binds
/// `expected_server` to it, preventing a file replacement race between discovery and connect.
pub async fn connect_verified(
    context: &str,
    kubeconfig_path: Option<&Path>,
    expected_server: Option<&str>,
) -> Result<Client, CoreError> {
    let path = kubeconfig_path.map(Path::to_path_buf);
    let context_name = context.to_owned();
    let expected = expected_server.map(str::to_owned);
    run_client_task(move || {
        let kubeconfig = match &path {
            Some(path) => Kubeconfig::read_from(path),
            None => Kubeconfig::read(),
        }
        .map_err(|error| CoreError::Kubeconfig(error.to_string()))?;
        let server = crate::config::context_server(&kubeconfig, &context_name)?;
        if server.as_deref() != expected.as_deref() {
            return Err(CoreError::Connect(format!(
                "context `{context_name}` server changed between discovery and connect; refusing access"
            )));
        }
        build_client(kubeconfig, &context_name)
    })
    .await
}

/// Connects to `context` and lists the pods of the requested scope, falling back to one
/// namespace when listing all of them is forbidden. `kubeconfig` is `None` for the default one.
pub async fn fetch_pods(
    kubeconfig: Option<&Path>,
    context: &str,
    request: &ScopeRequest,
) -> Result<Scoped<Vec<PodRow>>, ScopedError> {
    let client = connect_scoped(kubeconfig, context, request, true).await?;
    with_fallback(request, true, |scope| {
        let client = client.clone();
        async move { list_pods(client, &scope).await }
    })
    .await
}

/// Connects to `context` for a scoped request.
pub(crate) async fn connect_scoped(
    kubeconfig: Option<&Path>,
    context: &str,
    request: &ScopeRequest,
    namespaced: bool,
) -> Result<Client, ScopedError> {
    match kubeconfig {
        Some(path) => connect_from(path, context).await,
        None => connect(context).await,
    }
    .map_err(|error| ScopedError {
        error,
        scope: request.first(namespaced),
        fell_back: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_auth_plugin_commands_are_wrapped_with_timeout() {
        let mut kubeconfig: Kubeconfig = serde_json::from_value(serde_json::json!({
            "contexts": [{
                "name": "ctx",
                "context": { "cluster": "cluster", "user": "user" }
            }],
            "clusters": [{ "name": "cluster", "cluster": { "server": "https://example" } }],
            "users": [{
                "name": "user",
                "user": {
                    "exec": {
                        "apiVersion": "client.authentication.k8s.io/v1",
                        "command": "aws",
                        "args": ["eks", "get-token"]
                    }
                }
            }],
            "current-context": "ctx"
        }))
        .expect("valid kubeconfig");
        wrap_exec_auth_with(
            &mut kubeconfig,
            "ctx",
            "/usr/bin/kubecraft",
            10,
            Some(Path::new("/tmp/runtime-warning.txt")),
        );
        let exec = kubeconfig.auth_infos[0]
            .auth_info
            .as_ref()
            .and_then(|auth| auth.exec.as_ref())
            .expect("exec config");
        assert_eq!(exec.command.as_deref(), Some("/usr/bin/kubecraft"));
        assert_eq!(
            exec.args.as_deref(),
            Some(
                [
                    "--internal-exec-auth-wrapper",
                    "10",
                    "/tmp/runtime-warning.txt",
                    "aws",
                    "eks",
                    "get-token"
                ]
                .map(str::to_owned)
                .as_slice()
            )
        );
    }
}
