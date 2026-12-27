//! One-shot non-interactive command execution in a pod.

use std::path::Path;
use std::time::Duration;

use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, AttachParams};
use tokio::io::AsyncReadExt;

use crate::error::CoreError;

const MAX_STDOUT: usize = 512 * 1024;
const MAX_STDERR: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);

/// Formats exec failures, explaining the RBAC verbs required by Kubernetes WebSocket exec.
pub(crate) fn exec_error_message(error: &kube::Error, namespace: &str) -> String {
    if let kube::Error::Api(status) = error
        && status.is_forbidden()
    {
        let hint = format!(
            "exec forbidden: Kubernetes RBAC must allow verbs \"get\" and \"create\" on resource \"pods/exec\" in namespace \"{namespace}\" (WebSocket exec uses HTTP GET; Kubernetes 1.35+ also checks create)."
        );
        let detail = status.message.trim();
        if detail.is_empty() {
            return hint;
        }
        return format!("{hint} Server: {detail}");
    }
    error.to_string()
}

/// Runs `command` in a pod container and returns stdout plus stderr as text.
///
/// The overall deadline covers both client construction and command execution. Client
/// construction runs on a blocking thread because Kubernetes exec auth plugins are
/// synchronous; the kubecraft binary bounds those plugins with its wrapper timeout.
pub async fn exec_once(
    kubeconfig: Option<&Path>,
    context: &str,
    namespace: &str,
    pod: &str,
    container: Option<&str>,
    command: Vec<String>,
) -> Result<String, CoreError> {
    if command.is_empty() {
        return Err(CoreError::Invalid(
            "exec command must not be empty".to_owned(),
        ));
    }
    let run = async {
        let client = match kubeconfig {
            Some(path) => crate::session::connect_from(path, context).await?,
            None => crate::session::connect(context).await?,
        };
        exec_once_with_client(client, namespace, pod, container, command).await
    };
    tokio::time::timeout(TIMEOUT, run)
        .await
        .map_err(|_| CoreError::Timeout(format!("exec timed out after {}s", TIMEOUT.as_secs())))?
}

/// Runs `command` in a pod container with an already connected (and policy-verified)
/// client and returns stdout plus stderr as text.
pub async fn exec_once_with_client(
    client: Client,
    namespace: &str,
    pod: &str,
    container: Option<&str>,
    command: Vec<String>,
) -> Result<String, CoreError> {
    if command.is_empty() {
        return Err(CoreError::Invalid(
            "exec command must not be empty".to_owned(),
        ));
    }
    let namespace = namespace.to_owned();
    let pod = pod.to_owned();
    let container = container.map(str::to_owned);
    let run = async move {
        let api: Api<Pod> = Api::namespaced(client, &namespace);
        let mut params = AttachParams::default()
            .stdin(false)
            .stdout(true)
            .stderr(true)
            .tty(false)
            .max_stdout_buf_size(64 * 1024)
            .max_stderr_buf_size(16 * 1024);
        if let Some(container) = container {
            params = params.container(container);
        }
        let mut process = api.exec(&pod, command, &params).await.map_err(|error| {
            let message = exec_error_message(&error, &namespace);
            CoreError::from_kube_with(&error, message)
        })?;
        let mut stdout = process.stdout();
        let mut stderr = process.stderr();
        let status = process.take_status();
        let out = async {
            let mut buffer = Vec::new();
            if let Some(reader) = stdout.as_mut() {
                let mut chunk = [0_u8; 4096];
                loop {
                    let read = reader
                        .read(&mut chunk)
                        .await
                        .map_err(|error| CoreError::Stream(error.to_string()))?;
                    if read == 0 {
                        break;
                    }
                    let take = read.min(MAX_STDOUT.saturating_sub(buffer.len()));
                    buffer.extend_from_slice(&chunk[..take]);
                }
            }
            Ok::<Vec<u8>, CoreError>(buffer)
        };
        let err = async {
            let mut buffer = Vec::new();
            if let Some(reader) = stderr.as_mut() {
                let mut chunk = [0_u8; 4096];
                loop {
                    let read = reader
                        .read(&mut chunk)
                        .await
                        .map_err(|error| CoreError::Stream(error.to_string()))?;
                    if read == 0 {
                        break;
                    }
                    let take = read.min(MAX_STDERR.saturating_sub(buffer.len()));
                    buffer.extend_from_slice(&chunk[..take]);
                }
            }
            Ok::<Vec<u8>, CoreError>(buffer)
        };
        let status = async {
            match status {
                Some(status) => status.await,
                None => None,
            }
        };
        let (stdout, stderr, joined, status) = tokio::join!(out, err, process.join(), status);
        let stdout = stdout?;
        let stderr = stderr?;
        joined.map_err(|error| CoreError::Stream(error.to_string()))?;
        if let Some(status) = status
            && status.status.as_deref() != Some("Success")
        {
            let message = status
                .message
                .filter(|message| !message.trim().is_empty())
                .or(status.reason)
                .unwrap_or_else(|| "command failed".to_owned());
            return Err(CoreError::Invalid(format!("exec failed: {message}")));
        }
        let mut text = String::from_utf8_lossy(&stdout).into_owned();
        let stderr = String::from_utf8_lossy(&stderr);
        if !stderr.trim().is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(stderr.trim_end());
        }
        Ok(text)
    };
    tokio::time::timeout(TIMEOUT, run)
        .await
        .map_err(|_| CoreError::Timeout(format!("exec timed out after {}s", TIMEOUT.as_secs())))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_exec_error_explains_required_rbac_verbs() {
        let error = kube::Error::Api(
            kube::core::Status::failure("", "Forbidden")
                .with_code(403)
                .boxed(),
        );
        let message = exec_error_message(&error, "payments");
        assert!(message.contains("\"get\" and \"create\""));
        assert!(message.contains("pods/exec"));
        assert!(message.contains("payments"));
    }

    #[test]
    fn other_exec_errors_keep_the_kube_message() {
        let error = kube::Error::Api(
            kube::core::Status::failure("container not found", "BadRequest")
                .with_code(400)
                .boxed(),
        );
        let message = exec_error_message(&error, "payments");
        assert!(message.contains("container not found"));
        assert!(!message.contains("pods/exec"));
    }
}
