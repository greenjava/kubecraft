//! Client sessions built from kubeconfig contexts.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;

use kube::Client;
use kube::config::{Config, Kubeconfig};
use tokio::sync::Semaphore;

use crate::error::CoreError;
use crate::pods::{PodRow, list_pods};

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

fn build_client(mut kubeconfig: Kubeconfig, context: &str) -> Result<Client, CoreError> {
    kubeconfig.current_context = Some(context.to_owned());
    bound_exec_auth(&mut kubeconfig, context);
    let config =
        Config::try_from(kubeconfig).map_err(|error| CoreError::Connect(error.to_string()))?;
    Client::try_from(config).map_err(|error| CoreError::Connect(error.to_string()))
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
    let executable = match std::env::current_exe() {
        Ok(executable) => executable,
        Err(error) => {
            warn_wrapper_unavailable(format_args!("cannot resolve current executable: {error}"));
            return;
        }
    };
    if !executable
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("kubecraft"))
    {
        warn_wrapper_unavailable(format_args!(
            "current binary `{}` is not named kubecraft",
            executable.display()
        ));
        return;
    }
    let Some(wrapper) = executable.to_str() else {
        warn_wrapper_unavailable(format_args!("executable path is not valid UTF-8"));
        return;
    };
    wrap_exec_auth_with(
        kubeconfig,
        context,
        wrapper,
        EXEC_AUTH_TIMEOUT_SECS,
        runtime_warning_path().map(PathBuf::as_path),
    );
}

fn warn_wrapper_unavailable(reason: std::fmt::Arguments<'_>) {
    record_runtime_warning(format!(
        "Exec-auth timeout wrapper disabled ({reason}); plugins run without a timeout"
    ));
}

fn runtime_warning_state() -> &'static std::sync::Mutex<Option<String>> {
    static WARNING: OnceLock<std::sync::Mutex<Option<String>>> = OnceLock::new();
    WARNING.get_or_init(|| std::sync::Mutex::new(None))
}

fn runtime_warning_path() -> Option<&'static PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        crate::store::config_dir()
            .ok()
            .map(|dir| dir.join(format!("runtime-warning-{}.txt", std::process::id())))
    })
    .as_ref()
}

/// Records an in-process runtime warning for the UI status bar.
pub fn record_runtime_warning(message: String) {
    if let Ok(mut warning) = runtime_warning_state().lock() {
        *warning = Some(message);
    }
}

/// Records a warning from the exec-auth wrapper subprocess using an atomic file publish.
pub fn record_wrapper_warning(path: &Path, message: String) {
    if path.as_os_str().is_empty() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    if std::fs::write(&temp, message.as_bytes()).is_ok() {
        let _ = std::fs::rename(temp, path);
    }
}

/// Takes the latest pending runtime warning, if any, for display in the UI.
pub fn take_runtime_warning() -> Option<String> {
    let mut latest = runtime_warning_state()
        .lock()
        .ok()
        .and_then(|mut warning| warning.take());
    if let Some(path) = runtime_warning_path() {
        let claimed = path.with_extension(format!("claim-{}", std::process::id()));
        if std::fs::rename(path, &claimed).is_ok() {
            if let Ok(message) = std::fs::read_to_string(&claimed)
                && !message.is_empty()
            {
                latest = Some(message);
            }
            let _ = std::fs::remove_file(claimed);
        }
    }
    latest
}

/// Clears pending runtime warnings, for example when switching cluster contexts.
pub fn clear_runtime_warnings() {
    if let Ok(mut warning) = runtime_warning_state().lock() {
        *warning = None;
    }
    if let Some(path) = runtime_warning_path() {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(path.with_extension(format!("claim-{}", std::process::id())));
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
        warning_path
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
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

/// Connects to `context` and lists pods in every namespace.
pub async fn fetch_pods(context: &str) -> Result<Vec<PodRow>, CoreError> {
    let client = connect(context).await?;
    list_pods(client).await
}

/// Connects to `context` using an explicit kubeconfig path and lists pods in every namespace.
pub async fn fetch_pods_from(path: &Path, context: &str) -> Result<Vec<PodRow>, CoreError> {
    let client = connect_from(path, context).await?;
    list_pods(client).await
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
