//! Interactive pod terminal sessions over the Kubernetes exec WebSocket.

use std::path::PathBuf;

use futures_util::SinkExt;

use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, AttachParams, TerminalSize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedReceiver;

/// A pod shell session request.
#[derive(Clone, Debug)]
pub struct TerminalRequest {
    pub kubeconfig: Option<PathBuf>,
    pub context: String,
    pub namespace: String,
    pub pod: String,
    /// `None` uses the default container of the pod.
    pub container: Option<String>,
    /// Shell executable to run inside the container; empty uses `/bin/sh`.
    pub shell: String,
}

#[derive(Debug)]
pub enum TerminalInput {
    Data(Vec<u8>),
    Resize(u16, u16),
    Close,
}

#[derive(Debug)]
pub enum TerminalEvent {
    Output(Vec<u8>),
    Closed(Option<String>),
}

fn requested_shell(shell: &str) -> &str {
    let trimmed = shell.trim();
    if trimmed.is_empty() {
        crate::preferences::DEFAULT_TERMINAL_SHELL
    } else {
        trimmed
    }
}

/// Runs an interactive shell exec session until it ends or input closes.
pub async fn run_terminal(
    request: TerminalRequest,
    mut input: UnboundedReceiver<TerminalInput>,
    output: impl Fn(TerminalEvent) + Send,
) {
    let client = match &request.kubeconfig {
        Some(path) => crate::session::connect_from(path, &request.context).await,
        None => crate::session::connect(&request.context).await,
    };
    let client = match client {
        Ok(client) => client,
        Err(error) => {
            output(TerminalEvent::Closed(Some(error.to_string())));
            return;
        }
    };
    let api: Api<Pod> = Api::namespaced(client, &request.namespace);
    let mut params = AttachParams::interactive_tty()
        .stdin(true)
        .stdout(true)
        .stderr(false)
        .tty(true);
    let container = match request.container.clone() {
        Some(container) => Some(container),
        None => match crate::containers::read_pod(&api, &request.pod).await {
            Ok(pod) => pod.as_ref().and_then(crate::containers::default_container),
            Err(error) => {
                output(TerminalEvent::Closed(Some(error.to_string())));
                return;
            }
        },
    };
    if let Some(container) = container {
        params = params.container(container);
    }
    let shell = requested_shell(&request.shell);
    let mut process = match api.exec(&request.pod, [shell], &params).await {
        Ok(process) => process,
        Err(error) => {
            output(TerminalEvent::Closed(Some(
                crate::exec::exec_error_message(&error, &request.namespace),
            )));
            return;
        }
    };
    let mut terminal_size = process.terminal_size();
    let mut stdin = process.stdin();
    let mut stdout = process.stdout();
    let mut buffer = [0_u8; 4096];
    loop {
        tokio::select! {
            message = input.recv() => {
                match message {
                    Some(TerminalInput::Data(bytes)) => {
                        let Some(writer) = stdin.as_mut() else {
                            output(TerminalEvent::Closed(Some("stdin is closed".to_owned())));
                            return;
                        };
                        if let Err(error) = writer.write_all(&bytes).await {
                            output(TerminalEvent::Closed(Some(error.to_string())));
                            return;
                        }
                        let _ = writer.flush().await;
                    }
                    Some(TerminalInput::Resize(cols, rows)) => {
                        if let Some(sender) = terminal_size.as_mut() {
                            let _ = sender
                                .send(TerminalSize {
                                    width: cols,
                                    height: rows,
                                })
                                .await;
                        }
                    }
                    Some(TerminalInput::Close) | None => {
                        output(TerminalEvent::Closed(None));
                        return;
                    }
                }
            }
            read = async {
                match stdout.as_mut() {
                    Some(reader) => reader.read(&mut buffer).await,
                    None => Ok(0),
                }
            } => {
                match read {
                    Ok(0) => {
                        output(TerminalEvent::Closed(None));
                        return;
                    }
                    Ok(count) => {
                        output(TerminalEvent::Output(buffer[..count].to_vec()));
                    }
                    Err(error) => {
                        output(TerminalEvent::Closed(Some(error.to_string())));
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_defaults_when_empty_and_keeps_custom_paths() {
        assert_eq!(requested_shell(""), "/bin/sh");
        assert_eq!(requested_shell("   "), "/bin/sh");
        assert_eq!(requested_shell(" /bin/bash "), "/bin/bash");
    }
}
