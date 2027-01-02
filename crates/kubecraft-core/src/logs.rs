//! Pod log retrieval: one-shot tails and the live stream of the logs panel.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use futures_util::io::AsyncReadExt;
use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, LogParams};

use crate::containers::{PodContainer, default_container, pod_containers, read_pod};
use crate::error::CoreError;

/// Upper bound on log bytes kept in memory per fetch.
pub const MAX_LOG_BYTES: usize = 512 * 1024;
/// Lines requested when a log stream opens.
pub const STREAM_TAIL_LINES: i64 = 1000;
/// Most lines a [`LogBuffer`] keeps.
pub const MAX_BUFFER_LINES: usize = 10_000;
/// Most text bytes a [`LogBuffer`] keeps.
pub const MAX_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// A longer line is split, so that output without line breaks stays bounded too.
pub const MAX_LINE_BYTES: usize = 64 * 1024;

/// Fetches the last `tail_lines` lines of a pod's log from the default kubeconfig.
pub async fn fetch_pod_logs_tail(
    context: &str,
    namespace: &str,
    name: &str,
    container: Option<&str>,
    tail_lines: Option<i64>,
) -> Result<String, CoreError> {
    let client = crate::session::connect(context).await?;
    pod_logs(client, namespace, name, container, tail_lines).await
}

/// Fetches the last `tail_lines` lines of a pod's log from an explicit kubeconfig path.
pub async fn fetch_pod_logs_from_tail(
    path: &Path,
    context: &str,
    namespace: &str,
    name: &str,
    container: Option<&str>,
    tail_lines: Option<i64>,
) -> Result<String, CoreError> {
    let client = crate::session::connect_from(path, context).await?;
    pod_logs(client, namespace, name, container, tail_lines).await
}

/// Fetches pod logs using an already-built client.
pub async fn fetch_pod_logs_with_client(
    client: Client,
    namespace: &str,
    name: &str,
    container: Option<&str>,
    tail_lines: Option<i64>,
) -> Result<String, CoreError> {
    pod_logs(client, namespace, name, container, tail_lines).await
}

async fn pod_logs(
    client: Client,
    namespace: &str,
    name: &str,
    container: Option<&str>,
    tail_lines: Option<i64>,
) -> Result<String, CoreError> {
    let api: Api<Pod> = Api::namespaced(client, namespace);
    let params = LogParams {
        container: container.map(str::to_owned),
        tail_lines: tail_lines.or(Some(1000)),
        ..LogParams::default()
    };
    let mut stream = api
        .log_stream(name, &params)
        .await
        .map_err(CoreError::from_kube)?;
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|error| CoreError::Stream(error.to_string()))?;
        if read == 0 {
            break;
        }
        let take = read.min(MAX_LOG_BYTES.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&chunk[..take]);
        if bytes.len() >= MAX_LOG_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Which log to stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogStreamRequest {
    pub kubeconfig: Option<PathBuf>,
    pub context: String,
    pub namespace: String,
    pub pod: String,
    /// `None` uses the default container of the pod.
    pub container: Option<String>,
    /// Read the log of the terminated instance before the current one instead of following.
    pub previous: bool,
}

#[derive(Debug)]
pub enum LogStreamEvent {
    /// The containers of the pod and the one whose log is read. Not sent when the pod itself
    /// cannot be read.
    Containers {
        containers: Vec<PodContainer>,
        selected: Option<String>,
    },
    /// Raw log bytes, every line starting with its timestamp.
    Data(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogStreamError {
    /// The container has not been restarted, or its previous log is gone.
    NoPrevious,
    Core(CoreError),
}

impl From<CoreError> for LogStreamError {
    fn from(error: CoreError) -> Self {
        Self::Core(error)
    }
}

/// Streams a container log until it ends. Dropping the future closes the connection.
pub async fn stream_pod_logs(
    request: LogStreamRequest,
    on_event: impl FnMut(LogStreamEvent) + Send,
) -> Result<(), LogStreamError> {
    let client = match &request.kubeconfig {
        Some(path) => crate::session::connect_from(path, &request.context).await?,
        None => crate::session::connect(&request.context).await?,
    };
    stream_with_client(client, &request, on_event).await
}

async fn stream_with_client(
    client: Client,
    request: &LogStreamRequest,
    mut on_event: impl FnMut(LogStreamEvent) + Send,
) -> Result<(), LogStreamError> {
    let api: Api<Pod> = Api::namespaced(client, &request.namespace);
    let mut container = request.container.clone();
    if let Some(pod) = read_pod(&api, &request.pod).await? {
        container = container.or_else(|| default_container(&pod));
        on_event(LogStreamEvent::Containers {
            containers: pod_containers(&pod),
            selected: container.clone(),
        });
    }
    let params = LogParams {
        container,
        follow: !request.previous,
        previous: request.previous,
        timestamps: true,
        tail_lines: Some(STREAM_TAIL_LINES),
        ..LogParams::default()
    };
    let mut stream = api
        .log_stream(&request.pod, &params)
        .await
        .map_err(|error| {
            if request.previous && is_missing_previous(&error) {
                LogStreamError::NoPrevious
            } else {
                LogStreamError::Core(CoreError::from_kube(error))
            }
        })?;
    let mut chunk = [0_u8; 16 * 1024];
    loop {
        let read = stream
            .read(&mut chunk)
            .await
            .map_err(|error| CoreError::Stream(error.to_string()))?;
        if read == 0 {
            return Ok(());
        }
        on_event(LogStreamEvent::Data(chunk[..read].to_vec()));
    }
}

/// The kubelet reports this case only through its message.
fn is_missing_previous(error: &kube::Error) -> bool {
    matches!(error, kube::Error::Api(status)
        if status.message.contains("previous terminated container")
            && status.message.contains("not found"))
}

/// One log line without its line break.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogLine {
    pub timestamp: Option<String>,
    pub text: String,
}

impl LogLine {
    fn parse(bytes: &[u8]) -> Self {
        let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        let line = String::from_utf8_lossy(bytes);
        match line.split_once(' ') {
            Some((first, text)) if is_timestamp(first) => Self {
                timestamp: Some(first.to_owned()),
                text: text.to_owned(),
            },
            None if is_timestamp(&line) => Self {
                timestamp: Some(line.into_owned()),
                text: String::new(),
            },
            _ => Self {
                timestamp: None,
                text: line.into_owned(),
            },
        }
    }

    /// Text bytes held by this line.
    pub fn size(&self) -> usize {
        self.text.len() + self.timestamp.as_ref().map_or(0, String::len)
    }
}

fn is_timestamp(value: &str) -> bool {
    value.len() >= "2000-01-01T00:00:00Z".len()
        && value.as_bytes()[0].is_ascii_digit()
        && value.parse::<jiff::Timestamp>().is_ok()
}

/// Splits log bytes into lines and keeps the most recent ones within fixed limits.
#[derive(Debug, Default)]
pub struct LogBuffer {
    lines: VecDeque<LogLine>,
    bytes: usize,
    partial: Vec<u8>,
}

impl LogBuffer {
    pub fn push(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let room = MAX_LINE_BYTES - self.partial.len();
            let window = &data[..data.len().min(room)];
            if let Some(end) = window.iter().position(|byte| *byte == b'\n') {
                self.partial.extend_from_slice(&window[..end]);
                data = &data[end + 1..];
                self.finish_line(self.partial.len());
            } else {
                self.partial.extend_from_slice(window);
                data = &data[window.len()..];
                if self.partial.len() == MAX_LINE_BYTES {
                    self.finish_line(split_point(&self.partial));
                }
            }
        }
    }

    /// Ends the stream: the last line may have no line break.
    pub fn finish(&mut self) {
        if !self.partial.is_empty() {
            self.finish_line(self.partial.len());
        }
    }

    /// Removes and returns the complete lines.
    pub fn take(&mut self) -> VecDeque<LogLine> {
        self.bytes = 0;
        std::mem::take(&mut self.lines)
    }

    fn finish_line(&mut self, end: usize) {
        let rest = self.partial.split_off(end);
        let line = LogLine::parse(&std::mem::replace(&mut self.partial, rest));
        self.bytes += line.size();
        self.lines.push_back(line);
        while self.lines.len() > MAX_BUFFER_LINES || self.bytes > MAX_BUFFER_BYTES {
            let Some(line) = self.lines.pop_front() else {
                break;
            };
            self.bytes -= line.size();
        }
    }
}

/// Where to cut `bytes` without splitting a character or a colour sequence at their end.
fn split_point(bytes: &[u8]) -> usize {
    /// Longer than any sensible colour sequence.
    const MAX_ESCAPE: usize = 64;
    let end = char_boundary(bytes);
    let from = end.saturating_sub(MAX_ESCAPE);
    match bytes[from..end].iter().rposition(|byte| *byte == 0x1b) {
        Some(index) if from + index > 0 && is_open_escape(&bytes[from + index..end]) => {
            from + index
        }
        _ => end,
    }
}

/// Whether `bytes`, which start with ESC, end before their control sequence does.
fn is_open_escape(bytes: &[u8]) -> bool {
    match bytes.get(1) {
        None => true,
        Some(b'[') => !bytes[2..].iter().any(|byte| (0x40..=0x7e).contains(byte)),
        Some(_) => false,
    }
}

/// Where to cut `bytes` without splitting a UTF-8 character at their end.
fn char_boundary(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() && error.valid_up_to() > 0 => error.valid_up_to(),
        _ => bytes.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn texts(buffer: &mut LogBuffer) -> Vec<String> {
        buffer.take().into_iter().map(|line| line.text).collect()
    }

    #[test]
    fn lines_are_assembled_across_chunks() {
        let mut buffer = LogBuffer::default();
        buffer.push(b"2026-01-02T03:04:05.123456789Z first\r\n2026-01-02T03:04:06Z caf\xc3");
        buffer.push(b"\xa9\n\nno newline");
        let lines = buffer.take();
        assert_eq!(
            lines[0].timestamp.as_deref(),
            Some("2026-01-02T03:04:05.123456789Z")
        );
        assert_eq!(lines[0].text, "first");
        assert_eq!(lines[1].text, "caf\u{e9}");
        assert_eq!(lines[2].text, "");
        assert_eq!(lines.len(), 3);
        buffer.finish();
        assert_eq!(texts(&mut buffer), ["no newline"]);
        buffer.finish();
        assert!(buffer.take().is_empty());
    }

    #[test]
    fn only_a_leading_timestamp_is_split_off() {
        let line = LogLine::parse(b"2026-01-02T03:04:05Z 2025-01-01T00:00:00Z started");
        assert_eq!(line.text, "2025-01-01T00:00:00Z started");
        let empty = LogLine::parse(b"2026-01-02T03:04:05+02:00");
        assert!(empty.timestamp.is_some() && empty.text.is_empty());
        let plain = LogLine::parse(b"12345678901234567890 items");
        assert_eq!(plain.timestamp, None);
        assert_eq!(plain.text, "12345678901234567890 items");
    }

    #[test]
    fn buffer_keeps_the_newest_lines_within_its_limits() {
        let mut buffer = LogBuffer::default();
        for index in 0..MAX_BUFFER_LINES + 5 {
            buffer.push(format!("line {index}\n").as_bytes());
        }
        let lines = buffer.take();
        assert_eq!(lines.len(), MAX_BUFFER_LINES);
        assert_eq!(lines[0].text, "line 5");

        let long = vec![b'x'; MAX_LINE_BYTES - 1];
        for _ in 0..MAX_BUFFER_BYTES / MAX_LINE_BYTES + 10 {
            buffer.push(&long);
            buffer.push(b"\n");
        }
        assert!(buffer.bytes <= MAX_BUFFER_BYTES);
        let kept: usize = buffer.take().iter().map(LogLine::size).sum();
        assert!(kept <= MAX_BUFFER_BYTES && kept > MAX_BUFFER_BYTES / 2);
    }

    #[test]
    fn endless_lines_are_split_between_characters() {
        let mut buffer = LogBuffer::default();
        let text = format!("x{}", "\u{e9}".repeat(MAX_LINE_BYTES));
        buffer.push(text.as_bytes());
        assert!(buffer.partial.len() < MAX_LINE_BYTES);
        buffer.finish();
        let lines = texts(&mut buffer);
        assert!(lines.iter().all(|line| line.len() <= MAX_LINE_BYTES));
        assert_eq!(lines.concat(), text);

        buffer.push(&vec![0xff; 3 * MAX_LINE_BYTES]);
        buffer.finish();
        assert_eq!(buffer.take().len(), 3);
    }

    #[test]
    fn endless_lines_are_not_split_inside_a_colour_sequence() {
        let sequence = "\u{1b}[1;31m";
        for cut in 0..=sequence.len() {
            let mut buffer = LogBuffer::default();
            let text = format!("{}{sequence}red", "x".repeat(MAX_LINE_BYTES - cut));
            buffer.push(text.as_bytes());
            buffer.finish();
            let lines = texts(&mut buffer);
            assert_eq!(lines.concat(), text);
            assert_eq!(lines.len(), 2, "cut {cut}");
            assert!(
                lines.iter().any(|line| line.contains(sequence)),
                "cut {cut}"
            );
        }
        // A sequence that never ends does not stop the buffer.
        let mut buffer = LogBuffer::default();
        buffer.push(&vec![0x1b; 3 * MAX_LINE_BYTES]);
        buffer.push(format!("\u{1b}[{}", "1;".repeat(MAX_LINE_BYTES)).as_bytes());
        buffer.finish();
        assert!(buffer.partial.is_empty() && buffer.take().len() >= 5);
    }

    /// Answers one request per connection with the matching response and records the targets.
    async fn serve(
        responses: Vec<(u16, String)>,
    ) -> (Client, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let uri = format!("http://{}", listener.local_addr().expect("address"));
        let server = tokio::spawn(async move {
            let mut targets = Vec::new();
            for (code, body) in responses {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(socket.read_u8().await.expect("request"));
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                targets.push(
                    request
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_owned(),
                );
                let head = format!(
                    "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(head.as_bytes()).await.expect("head");
                socket.write_all(body.as_bytes()).await.expect("body");
            }
            targets
        });
        let config = kube::Config::new(uri.parse().expect("uri"));
        (Client::try_from(config).expect("client"), server)
    }

    fn request(container: Option<&str>, previous: bool) -> LogStreamRequest {
        LogStreamRequest {
            kubeconfig: None,
            context: "test".to_owned(),
            namespace: "shop".to_owned(),
            pod: "web".to_owned(),
            container: container.map(str::to_owned),
            previous,
        }
    }

    fn api_error(code: u16, message: &str) -> (u16, String) {
        let body = serde_json::json!({
            "kind": "Status", "apiVersion": "v1", "status": "Failure",
            "message": message, "reason": "BadRequest", "code": code
        });
        (code, body.to_string())
    }

    #[tokio::test]
    async fn stream_names_the_default_container_and_follows() {
        let pod = serde_json::json!({
            "apiVersion": "v1", "kind": "Pod", "metadata": { "name": "web" },
            "spec": { "containers": [{ "name": "app" }, { "name": "proxy" }] }
        });
        let (client, server) =
            serve(vec![(200, pod.to_string()), (200, "hello\n".to_owned())]).await;
        let mut selected = None;
        let mut buffer = LogBuffer::default();
        stream_with_client(client, &request(None, false), |event| match event {
            LogStreamEvent::Containers { selected: name, .. } => selected = name,
            LogStreamEvent::Data(data) => buffer.push(&data),
        })
        .await
        .expect("stream");
        assert_eq!(selected.as_deref(), Some("app"));
        assert_eq!(texts(&mut buffer), ["hello"]);
        let targets = server.await.expect("server");
        assert!(targets[1].contains("container=app"), "{}", targets[1]);
        assert!(targets[1].contains("follow=true"), "{}", targets[1]);
        assert!(!targets[1].contains("previous=true"), "{}", targets[1]);
    }

    #[tokio::test]
    async fn previous_logs_work_without_pod_access_and_report_when_missing() {
        let message = "previous terminated container \"app\" in pod \"web\" not found";
        let (client, server) = serve(vec![
            api_error(403, "pods is forbidden"),
            api_error(400, message),
        ])
        .await;
        let result = stream_with_client(client, &request(Some("app"), true), |event| {
            panic!("unexpected {event:?}")
        })
        .await;
        assert_eq!(result, Err(LogStreamError::NoPrevious));
        let targets = server.await.expect("server");
        assert!(targets[1].contains("previous=true"), "{}", targets[1]);
        assert!(!targets[1].contains("follow=true"), "{}", targets[1]);
    }

    #[tokio::test]
    async fn other_refusals_keep_the_server_message() {
        let waiting = "container \"app\" in pod \"web\" is waiting to start";
        let (client, _server) = serve(vec![
            api_error(403, "pods is forbidden"),
            api_error(400, waiting),
        ])
        .await;
        let result = stream_with_client(client, &request(Some("app"), true), |_| {}).await;
        assert!(
            matches!(&result, Err(LogStreamError::Core(CoreError::Api(message))) if message.contains(waiting)),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn forbidden_logs_are_reported_as_forbidden() {
        let (client, _server) = serve(vec![
            api_error(403, "pods is forbidden"),
            api_error(403, "pods/log is forbidden"),
        ])
        .await;
        let result = stream_with_client(client, &request(Some("app"), false), |_| {}).await;
        assert_eq!(
            result,
            Err(LogStreamError::Core(CoreError::Forbidden(
                "pods/log is forbidden".to_owned()
            )))
        );
    }

    #[tokio::test]
    async fn a_missing_pod_or_login_stops_before_the_log_request() {
        for (code, message) in [(404, "pods \"web\" not found"), (401, "Unauthorized")] {
            let (client, server) = serve(vec![api_error(code, message)]).await;
            let result = stream_with_client(client, &request(None, false), |event| {
                panic!("unexpected {event:?}")
            })
            .await;
            assert!(
                matches!(&result, Err(LogStreamError::Core(CoreError::Api(text))) if text.contains(message)),
                "{result:?}"
            );
            assert_eq!(server.await.expect("server").len(), 1);
        }
    }
}
