//! Pod and Service port forwarding over the Kubernetes portforward WebSocket.
//!
//! Each forward binds a local TCP listener on `127.0.0.1` (a chosen port or an
//! OS-assigned free port) and opens a portforward stream to the target pod for every
//! accepted local connection. A Service target resolves its selector and service port
//! (including named `targetPort`s) to a backing pod; the resolution is cached for five
//! seconds and refreshed after expiry so rolling updates can move the forward to the
//! replacement pod without an API lookup per local connection.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use k8s_openapi::api::core::v1::{Pod, Service};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::Client;
use kube::api::{Api, ListParams};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinSet;

use crate::error::CoreError;
use crate::store::config_dir;

const FILE_NAME: &str = "portforwards.json";
const MAX_CONCURRENT_CONNECTIONS: usize = 32;
const CONNECTION_UPDATE_QUEUE: usize = 16;
const BIND_RETRY_ATTEMPTS: usize = 20;
const BIND_RETRY_DELAY: Duration = Duration::from_millis(25);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const SERVICE_RESOLUTION_TTL: Duration = Duration::from_secs(5);
const SERVICE_FAILURE_TTL: Duration = Duration::from_secs(2);

/// Maximum number of saved port forwards kept in the configuration file.
pub const MAX_PORT_FORWARDS: usize = 64;

/// The Kubernetes object a port forward targets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PortForwardTarget {
    /// Forward directly to a pod.
    Pod { name: String },
    /// Forward to a Service, resolved to one of its backing pods.
    Service { name: String },
}

fn default_auto_start() -> bool {
    true
}

/// A persisted port-forwarding rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForwardSpec {
    /// Kubeconfig context name.
    pub context: String,
    /// Explicit kubeconfig file, or `None` for the default kubeconfig inventory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kubeconfig: Option<PathBuf>,
    /// Namespace of the target object.
    pub namespace: String,
    /// Target pod or service.
    pub target: PortForwardTarget,
    /// Port on the pod, or the exposed service port for a Service target.
    pub remote_port: u16,
    /// Requested local port, or `None` to let the OS assign a free port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_port: Option<u16>,
    /// Whether the rule should start automatically when its context opens.
    #[serde(default = "default_auto_start")]
    pub auto_start: bool,
    /// Port whose declared service/container name indicated HTTP, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_port_hint: Option<u16>,
    /// Port whose declared service/container name indicated HTTPS, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https_port_hint: Option<u16>,
}

impl PortForwardSpec {
    /// Validates names and port ranges.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.context.trim().is_empty() {
            return Err(CoreError::Invalid("context is required".to_owned()));
        }
        if self.namespace.trim().is_empty() {
            return Err(CoreError::Invalid("namespace is required".to_owned()));
        }
        let name = match &self.target {
            PortForwardTarget::Pod { name } | PortForwardTarget::Service { name } => name,
        };
        if name.trim().is_empty() {
            return Err(CoreError::Invalid(
                "target pod or service name is required".to_owned(),
            ));
        }
        if self.remote_port == 0 {
            return Err(CoreError::Invalid(
                "remote port must be between 1 and 65535".to_owned(),
            ));
        }
        if self.local_port == Some(0) {
            return Err(CoreError::Invalid(
                "local port must be between 1 and 65535".to_owned(),
            ));
        }
        Ok(())
    }

    /// Whether two specs describe the same forwarding rule (ignoring auto-start state).
    pub fn same_rule(&self, other: &Self) -> bool {
        self.context == other.context
            && self.kubeconfig == other.kubeconfig
            && self.namespace == other.namespace
            && self.target == other.target
            && self.remote_port == other.remote_port
            && self.local_port == other.local_port
    }
}

/// Loads saved port-forward rules.
///
/// A missing file is the normal empty case. Read, parse, validation and capacity errors
/// are returned so callers do not overwrite a corrupt or unreadable store with an empty
/// in-memory list.
pub fn load_port_forwards() -> Result<Vec<PortForwardSpec>, CoreError> {
    let dir = config_dir()?;
    load_port_forwards_from(&dir.join(FILE_NAME))
}

/// Loads saved port-forward rules from an explicit file.
pub fn load_port_forwards_from(path: &Path) -> Result<Vec<PortForwardSpec>, CoreError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if let Some(backup) = find_store_backup(path) {
                return Err(CoreError::Store(format!(
                    "{}: missing port-forward store; an interrupted replacement left a backup at {} — restore that file as {} or remove it",
                    path.display(),
                    backup.display(),
                    path.display()
                )));
            }
            return Ok(Vec::new());
        }
        Err(error) => {
            return Err(CoreError::Store(format!("{}: {error}", path.display())));
        }
    };
    let specs: Vec<PortForwardSpec> = serde_json::from_str(&text)
        .map_err(|error| CoreError::Store(format!("{}: {error}", path.display())))?;
    validate_specs(&specs, path)?;
    Ok(specs)
}

/// Saves port-forward rules to the configuration directory.
pub fn save_port_forwards(specs: &[PortForwardSpec]) -> Result<(), CoreError> {
    let dir = config_dir()?;
    save_port_forwards_to(&dir.join(FILE_NAME), specs)
}

/// Saves port-forward rules to an explicit file atomically.
pub fn save_port_forwards_to(path: &Path, specs: &[PortForwardSpec]) -> Result<(), CoreError> {
    validate_specs(specs, path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| CoreError::Store(format!("{}: {error}", parent.display())))?;
    }
    let text =
        serde_json::to_string_pretty(specs).map_err(|error| CoreError::Store(error.to_string()))?;
    let temp = write_temp_private(path, text.as_bytes())?;
    if let Err(error) = rename_over(&temp, path) {
        return Err(CoreError::Store(format!(
            "{}: {error} (new port forwards left at {})",
            path.display(),
            temp.display()
        )));
    }
    Ok(())
}

fn validate_specs(specs: &[PortForwardSpec], path: &Path) -> Result<(), CoreError> {
    if specs.len() > MAX_PORT_FORWARDS {
        return Err(CoreError::Store(format!(
            "{}: contains {} port forwards, maximum is {MAX_PORT_FORWARDS}",
            path.display(),
            specs.len()
        )));
    }
    for (index, spec) in specs.iter().enumerate() {
        spec.validate().map_err(|error| {
            CoreError::Store(format!(
                "{}: port forward entry {} is invalid: {error}",
                path.display(),
                index + 1
            ))
        })?;
        if let Some(previous) = specs[..index]
            .iter()
            .position(|other| other.same_rule(spec))
        {
            return Err(CoreError::Store(format!(
                "{}: port forward entry {} duplicates entry {}",
                path.display(),
                index + 1,
                previous + 1
            )));
        }
        if let Some(port) = spec.local_port
            && let Some(previous) = specs[..index].iter().position(|other| {
                other.local_port == Some(port)
                    && other.context == spec.context
                    && other.kubeconfig == spec.kubeconfig
            })
        {
            return Err(CoreError::Store(format!(
                "{}: port forward entry {} reuses local port {port} from entry {} in the same context",
                path.display(),
                index + 1,
                previous + 1
            )));
        }
    }
    Ok(())
}

pub(crate) fn rename_over(temp: &Path, path: &Path) -> std::io::Result<()> {
    match fs::rename(temp, path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(error) => {
            if !path.exists() {
                return Err(error);
            }
            let backup = (0..1000_u32)
                .map(|attempt| {
                    path.with_extension(if attempt == 0 {
                        format!("bak-{}", std::process::id())
                    } else {
                        format!("bak-{}-{attempt}", std::process::id())
                    })
                })
                .find(|candidate| !candidate.exists())
                .ok_or_else(|| {
                    std::io::Error::new(
                        ErrorKind::AlreadyExists,
                        "could not choose a port-forward backup path",
                    )
                })?;
            fs::rename(path, &backup)?;
            match fs::rename(temp, path) {
                Ok(()) => {
                    let _ = fs::remove_file(&backup);
                    Ok(())
                }
                Err(error) => {
                    let _ = fs::rename(&backup, path);
                    Err(error)
                }
            }
        }
        #[cfg(not(windows))]
        Err(error) => Err(error),
    }
}

pub(crate) fn write_temp_private(path: &Path, bytes: &[u8]) -> Result<PathBuf, CoreError> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for attempt in 0..1000_u32 {
        let suffix = if attempt == 0 {
            format!("tmp-{}-{stamp}", std::process::id())
        } else {
            format!("tmp-{}-{stamp}-{attempt}", std::process::id())
        };
        let temp = path.with_extension(suffix);
        match write_private_new(&temp, bytes) {
            Ok(()) => return Ok(temp),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(CoreError::Store(format!("{}: {error}", temp.display())));
            }
        }
    }
    Err(CoreError::Store(format!(
        "could not create a temporary port-forward file next to {}",
        path.display()
    )))
}

fn write_private_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// The resolved pod and port of a port-forward target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub pod: String,
    pub port: u16,
    /// The requested service port when the target is a Service.
    pub service_port: Option<u16>,
    /// UID of the directly targeted Pod or Service object when resolved.
    pub target_uid: Option<String>,
    /// UID of the resolved backing Pod when known.
    pub pod_uid: Option<String>,
}

impl ResolvedTarget {
    /// Drops the pod UID, so a Pod forward follows a pod recreated under the same name.
    fn following(self) -> Self {
        Self {
            pod_uid: None,
            ..self
        }
    }
}

/// Events emitted by a running local port-forward listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortForwardEvent {
    /// The local listener is bound and the target was resolved.
    Started {
        local_port: u16,
        pod: String,
        pod_port: u16,
    },
    /// The listener could not start (connection, target resolution or bind failure).
    Failed(String),
    /// A single local connection could not be forwarded; the listener stays active.
    ConnectionFailed(String),
    /// A new connection opened successfully; updates the resolved target and clears a
    /// previous connection error.
    ConnectionSucceeded { pod: String, pod_port: u16 },
    /// The listener stopped unexpectedly; the UI must leave the Active state.
    Stopped(String),
}

enum ConnectionUpdate {
    Opened { pod: String, port: u16 },
    Failed(String),
}

struct ServiceResolution {
    state: std::sync::Mutex<ServiceResolutionState>,
    generation: watch::Sender<u64>,
}

struct ServiceResolutionState {
    target: ResolvedTarget,
    resolved_at: Instant,
    last_error: Option<(CoreError, Instant)>,
    in_flight: bool,
}

impl ServiceResolution {
    fn new(target: ResolvedTarget) -> Self {
        let (generation, _) = watch::channel(0);
        Self {
            state: std::sync::Mutex::new(ServiceResolutionState {
                target,
                resolved_at: Instant::now(),
                last_error: None,
                in_flight: false,
            }),
            generation,
        }
    }
}

/// Clears the in-flight flag if the resolving task is cancelled while awaiting the API.
struct ResolutionFlight<'a> {
    cache: &'a ServiceResolution,
    finished: bool,
}

impl Drop for ResolutionFlight<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut state = self
            .cache
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.in_flight = false;
        self.cache
            .generation
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }
}

struct AbortForwarder(kube::api::Portforwarder);

impl Drop for AbortForwarder {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Binds a local listener on loopback only.
///
/// `None` asks the OS for any free port; otherwise the chosen port is used and a
/// conflict is reported clearly.
async fn bind_local_listener_once(
    requested: Option<u16>,
) -> Result<(TcpListener, u16), (CoreError, bool)> {
    let port = requested.unwrap_or(0);
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = TcpListener::bind(address).await.map_err(|error| {
        let retryable = requested.is_some() && error.kind() == ErrorKind::AddrInUse;
        let message = if requested.is_some() {
            format!("could not bind 127.0.0.1:{port}: {error}")
        } else {
            format!("could not bind an automatic local port on 127.0.0.1: {error}")
        };
        (CoreError::Invalid(message), retryable)
    })?;
    let local_port = listener
        .local_addr()
        .map_err(|error| {
            (
                CoreError::Invalid(format!("local listener address: {error}")),
                false,
            )
        })?
        .port();
    Ok((listener, local_port))
}

/// Binds a local listener, retrying briefly on address-in-use for explicit ports so a
/// just-stopped task has time to release the port before a replacement binds it.
async fn bind_local_listener(requested: Option<u16>) -> Result<(TcpListener, u16), CoreError> {
    let mut last_error = None;
    for attempt in 0..BIND_RETRY_ATTEMPTS {
        match bind_local_listener_once(requested).await {
            Ok(bound) => return Ok(bound),
            Err((error, retryable)) => {
                last_error = Some(error);
                if !retryable || attempt + 1 >= BIND_RETRY_ATTEMPTS {
                    break;
                }
                tokio::time::sleep(BIND_RETRY_DELAY).await;
            }
        }
    }
    Err(last_error
        .unwrap_or_else(|| CoreError::Invalid("could not bind local listener".to_owned())))
}

/// Runs a port-forward listener until `stop` is signalled or the listener fails.
pub async fn run_port_forward(
    spec: PortForwardSpec,
    mut stop: watch::Receiver<bool>,
    notify: impl Fn(PortForwardEvent),
) {
    if let Err(error) = spec.validate() {
        notify(PortForwardEvent::Failed(error.to_string()));
        return;
    }
    let client = match tokio::select! {
        biased;
        _ = wait_stopped(&mut stop) => return,
        client = tokio::time::timeout(STARTUP_TIMEOUT, connect_client(&spec)) => client,
    } {
        Ok(Ok(client)) => client,
        Ok(Err(error)) => {
            notify(PortForwardEvent::Failed(error.to_string()));
            return;
        }
        Err(_) => {
            notify(PortForwardEvent::Failed(
                CoreError::Timeout("timed out connecting to the cluster".to_owned()).to_string(),
            ));
            return;
        }
    };
    run_port_forward_with_client(spec, client, stop, notify).await
}

/// Resolves a port-forward target to the backing pod, pod port and target UIDs.
pub async fn resolve_port_forward_target(
    client: &Client,
    spec: &PortForwardSpec,
) -> Result<ResolvedTarget, CoreError> {
    spec.validate()?;
    resolve_target(client, &spec.namespace, &spec.target, spec.remote_port).await
}

/// Runs a port-forward listener over an already connected (and policy-verified) client.
pub async fn run_port_forward_with_client(
    spec: PortForwardSpec,
    client: Client,
    mut stop: watch::Receiver<bool>,
    notify: impl Fn(PortForwardEvent),
) {
    if let Err(error) = spec.validate() {
        notify(PortForwardEvent::Failed(error.to_string()));
        return;
    }
    let resolved = match tokio::select! {
        biased;
        _ = wait_stopped(&mut stop) => return,
        resolved = tokio::time::timeout(
            STARTUP_TIMEOUT,
            resolve_target(&client, &spec.namespace, &spec.target, spec.remote_port),
        ) => resolved,
    } {
        Ok(Ok(resolved)) => resolved,
        Ok(Err(error)) => {
            notify(PortForwardEvent::Failed(error.to_string()));
            return;
        }
        Err(_) => {
            notify(PortForwardEvent::Failed(
                CoreError::Timeout("timed out resolving port-forward target".to_owned())
                    .to_string(),
            ));
            return;
        }
    };
    run_port_forward_resolved(spec, client, resolved.following(), stop, notify).await;
}

/// Runs a port-forward listener over a verified client and an already approved target.
///
/// This avoids re-resolving a Service to a different pod between approval verification
/// and the initial listener bind; later connections to a Service use the normal refresh.
/// For a Pod target with a known UID, each connection is refused once that pod is gone or
/// replaced under the same name.
pub async fn run_port_forward_with_client_resolved(
    spec: PortForwardSpec,
    client: Client,
    resolved: ResolvedTarget,
    stop: watch::Receiver<bool>,
    notify: impl Fn(PortForwardEvent),
) {
    if let Err(error) = spec.validate() {
        notify(PortForwardEvent::Failed(error.to_string()));
        return;
    }
    run_port_forward_resolved(spec, client, resolved, stop, notify).await;
}

async fn run_port_forward_resolved(
    spec: PortForwardSpec,
    client: Client,
    resolved: ResolvedTarget,
    mut stop: watch::Receiver<bool>,
    notify: impl Fn(PortForwardEvent),
) {
    let (listener, local_port) = match tokio::select! {
        biased;
        _ = wait_stopped(&mut stop) => return,
        bound = bind_local_listener(spec.local_port) => bound,
    } {
        Ok(bound) => bound,
        Err(error) => {
            notify(PortForwardEvent::Failed(error.to_string()));
            return;
        }
    };
    notify(PortForwardEvent::Started {
        local_port,
        pod: resolved.pod.clone(),
        pod_port: resolved.port,
    });

    let spec = Arc::new(spec);
    let service_cache = Arc::new(ServiceResolution::new(resolved.clone()));
    let resolved = Arc::new(resolved);
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let (update_tx, mut update_rx) = mpsc::channel::<ConnectionUpdate>(CONNECTION_UPDATE_QUEUE);
    let mut connections = JoinSet::new();
    let mut last_reported_error: Option<String> = None;
    let mut last_reported_target = Some((resolved.pod.clone(), resolved.port));
    loop {
        tokio::select! {
            biased;
            _ = wait_stopped(&mut stop) => break,
            Some(update) = update_rx.recv() => match update {
                ConnectionUpdate::Opened { pod, port } => {
                    let target_changed = last_reported_target.as_ref() != Some(&(pod.clone(), port));
                    if target_changed {
                        last_reported_target = Some((pod.clone(), port));
                    }
                    if last_reported_error.take().is_some() || target_changed {
                        notify(PortForwardEvent::ConnectionSucceeded {
                            pod,
                            pod_port: port,
                        });
                    }
                }
                ConnectionUpdate::Failed(message) => {
                    if last_reported_error.as_deref() != Some(message.as_str()) {
                        last_reported_error = Some(message.clone());
                        notify(PortForwardEvent::ConnectionFailed(message));
                    }
                }
            },
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        if let Ok(permit) = permits.clone().try_acquire_owned() {
                            let client = client.clone();
                            let spec = Arc::clone(&spec);
                            let resolved = Arc::clone(&resolved);
                            let service_cache = Arc::clone(&service_cache);
                            let stop = stop.clone();
                            let update_tx = update_tx.clone();
                            connections.spawn(async move {
                                let _permit = permit;
                                if let Err(error) = forward_connection(
                                    client,
                                    &spec,
                                    &resolved,
                                    &service_cache,
                                    stream,
                                    stop,
                                    &update_tx,
                                )
                                .await
                                {
                                    let _ = update_tx
                                        .send(ConnectionUpdate::Failed(error.to_string()))
                                        .await;
                                }
                            });
                        } else {
                            let message = format!(
                                "connection limit reached ({MAX_CONCURRENT_CONNECTIONS} concurrent connections)"
                            );
                            if last_reported_error.as_deref() != Some(message.as_str()) {
                                last_reported_error = Some(message.clone());
                                notify(PortForwardEvent::ConnectionFailed(message));
                            }
                            drop(stream);
                        }
                    }
                    Err(error) => {
                        notify(PortForwardEvent::Stopped(format!(
                            "local listener error: {error}"
                        )));
                        break;
                    }
                }
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
        while connections.try_join_next().is_some() {}
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}

fn require_same_pod(current: Option<&Pod>, approved_uid: &str) -> Result<(), CoreError> {
    if current.and_then(|pod| pod.metadata.uid.as_deref()) == Some(approved_uid) {
        return Ok(());
    }
    Err(CoreError::Invalid(
        "the approved pod is gone or was replaced; open a new port-forward".to_owned(),
    ))
}

async fn wait_stopped(stop: &mut watch::Receiver<bool>) {
    if *stop.borrow() {
        return;
    }
    while stop.changed().await.is_ok() {
        if *stop.borrow() {
            return;
        }
    }
}

async fn connect_client(spec: &PortForwardSpec) -> Result<Client, CoreError> {
    match &spec.kubeconfig {
        Some(path) => crate::session::connect_from(path, &spec.context).await,
        None => crate::session::connect(&spec.context).await,
    }
}

async fn cached_service_target(
    client: &Client,
    spec: &PortForwardSpec,
    cache: &ServiceResolution,
) -> Result<ResolvedTarget, CoreError> {
    enum CacheAction {
        Fresh(ResolvedTarget),
        Failed(CoreError),
        Wait,
        Resolve,
    }

    let mut generation = cache.generation.subscribe();
    loop {
        let action = {
            let mut state = cache
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.resolved_at.elapsed() < SERVICE_RESOLUTION_TTL {
                CacheAction::Fresh(state.target.clone())
            } else if let Some((error, failed_at)) = &state.last_error
                && failed_at.elapsed() < SERVICE_FAILURE_TTL
            {
                CacheAction::Failed(error.clone())
            } else if state.in_flight {
                let _ = generation.borrow_and_update();
                CacheAction::Wait
            } else {
                state.in_flight = true;
                CacheAction::Resolve
            }
        };
        match action {
            CacheAction::Fresh(target) => return Ok(target),
            CacheAction::Failed(error) => return Err(error),
            CacheAction::Wait => {
                if generation.changed().await.is_err() {
                    return Err(CoreError::Stream(
                        "service resolution cache closed".to_owned(),
                    ));
                }
                continue;
            }
            CacheAction::Resolve => {
                let mut flight = ResolutionFlight {
                    cache,
                    finished: false,
                };
                let result = tokio::time::timeout(
                    SERVICE_RESOLUTION_TTL,
                    resolve_target(client, &spec.namespace, &spec.target, spec.remote_port),
                )
                .await
                .map_err(|_| CoreError::Timeout("service resolution timed out".to_owned()))
                .and_then(|result| result);

                let mut state = cache
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.in_flight = false;
                match &result {
                    Ok(target) => {
                        state.target = target.clone();
                        state.resolved_at = Instant::now();
                        state.last_error = None;
                    }
                    Err(error) => {
                        state.last_error = Some((error.clone(), Instant::now()));
                    }
                }
                flight.finished = true;
                cache
                    .generation
                    .send_modify(|generation| *generation = generation.wrapping_add(1));
                drop(state);
                return result;
            }
        }
    }
}
async fn forward_connection(
    client: Client,
    spec: &PortForwardSpec,
    resolved: &ResolvedTarget,
    service_cache: &ServiceResolution,
    mut tcp: TcpStream,
    mut stop: watch::Receiver<bool>,
    updates: &mpsc::Sender<ConnectionUpdate>,
) -> Result<(), CoreError> {
    let (pod, port) = match &spec.target {
        // Re-resolve Services on a short cache so rolling updates are picked up without
        // issuing a Service get + Pod list for every local connection.
        PortForwardTarget::Service { .. } => {
            let target = cached_service_target(&client, spec, service_cache).await?;
            (target.pod, target.port)
        }
        PortForwardTarget::Pod { .. } => (resolved.pod.clone(), resolved.port),
    };
    let api: Api<Pod> = Api::namespaced(client, &spec.namespace);
    // Only approved targets keep their UID; other forwards follow a recreated pod.
    if let (PortForwardTarget::Pod { .. }, Some(uid)) = (&spec.target, &resolved.pod_uid) {
        // The stream is opened by name, so this narrows but cannot close the window in
        // which a replacement pod could take the name.
        let current = tokio::time::timeout(STARTUP_TIMEOUT, api.get_opt(&pod))
            .await
            .map_err(|_| CoreError::Timeout("timed out checking the approved pod".to_owned()))?
            .map_err(|error| {
                map_kube_error(error, &spec.namespace, "verb \"get\" on resource \"pods\"")
            })?;
        require_same_pod(current.as_ref(), uid)?;
    }
    let ports = [port];
    let mut forwarder = AbortForwarder(tokio::select! {
        biased;
        _ = wait_stopped(&mut stop) => return Ok(()),
        forwarder = tokio::time::timeout(STARTUP_TIMEOUT, api.portforward(&pod, &ports)) => {
            match forwarder {
                Ok(forwarder) => forwarder.map_err(|error| {
                    map_kube_error(
                        error,
                        &spec.namespace,
                        "verbs \"get\" and \"create\" on resource \"pods/portforward\"",
                    )
                })?,
                Err(_) => {
                    return Err(CoreError::Timeout(
                        "timed out opening port-forward stream".to_owned(),
                    ));
                }
            }
        }
    });
    let mut duplex = forwarder.0.take_stream(port).ok_or_else(|| {
        CoreError::Stream(format!(
            "port-forward stream for {}:{port} was not available",
            spec.namespace
        ))
    })?;
    let error_rx = forwarder.0.take_error(port);
    let _ = updates.send(ConnectionUpdate::Opened { pod, port }).await;
    let copied = {
        let copy = tokio::io::copy_bidirectional(&mut tcp, &mut duplex);
        tokio::pin!(copy);
        let mut error_future = error_rx.map(Box::pin);
        loop {
            let message = if let Some(future) = error_future.as_mut() {
                Some(tokio::select! {
                    biased;
                    _ = wait_stopped(&mut stop) => break Ok((0, 0)),
                    message = future.as_mut() => message,
                    result = copy.as_mut() => {
                        break result.map_err(|error| CoreError::Stream(error.to_string()));
                    }
                })
            } else {
                None
            };
            if let Some(message) = message {
                // The kube-client error sender is dropped on normal forwarder shutdown too;
                // keep polling the copy until EOF so buffered response bytes are not lost.
                error_future = None;
                if let Some(message) = message
                    && !message.trim().is_empty()
                {
                    break Err(CoreError::Stream(format!(
                        "port-forward stream for {}:{port} failed: {message}",
                        spec.namespace
                    )));
                }
            } else {
                tokio::select! {
                    biased;
                    _ = wait_stopped(&mut stop) => break Ok((0, 0)),
                    result = copy.as_mut() => {
                        break result.map_err(|error| CoreError::Stream(error.to_string()));
                    }
                }
            }
        }
    };
    drop(duplex);
    copied.map(|_| ())
}

async fn resolve_target(
    client: &Client,
    namespace: &str,
    target: &PortForwardTarget,
    remote_port: u16,
) -> Result<ResolvedTarget, CoreError> {
    match target {
        PortForwardTarget::Pod { name } => {
            let api: Api<Pod> = Api::namespaced(client.clone(), namespace);
            let pod = api.get(name).await.map_err(|error| {
                map_kube_error(error, namespace, "verb \"get\" on resource \"pods\"")
            })?;
            let uid = pod.metadata.uid;
            Ok(ResolvedTarget {
                pod: name.clone(),
                port: remote_port,
                service_port: None,
                target_uid: uid.clone(),
                pod_uid: uid,
            })
        }
        PortForwardTarget::Service { name } => {
            resolve_service(client, namespace, name, remote_port).await
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ServicePortTarget {
    Number(u16),
    Named(String),
}

fn protocol_is_tcp(protocol: Option<&str>) -> bool {
    protocol.is_none_or(|protocol| protocol.eq_ignore_ascii_case("TCP"))
}

fn service_port_target(service: &Service, remote_port: u16) -> Result<ServicePortTarget, String> {
    let spec = service
        .spec
        .as_ref()
        .ok_or_else(|| "service has no spec".to_owned())?;
    let remote = i32::from(remote_port);
    let port = spec
        .ports
        .as_deref()
        .unwrap_or_default()
        .iter()
        .find(|port| port.port == remote && protocol_is_tcp(port.protocol.as_deref()))
        .ok_or_else(|| format!("service does not expose TCP port {remote_port}"))?;
    match port.target_port.as_ref() {
        None => Ok(ServicePortTarget::Number(remote_port)),
        Some(IntOrString::Int(value)) => u16::try_from(*value)
            .ok()
            .filter(|port| *port > 0)
            .map(ServicePortTarget::Number)
            .ok_or_else(|| format!("service port {remote_port} has an invalid targetPort")),
        Some(IntOrString::String(name)) => {
            if name.is_empty() {
                Err(format!(
                    "service port {remote_port} has an empty targetPort"
                ))
            } else {
                Ok(ServicePortTarget::Named(name.clone()))
            }
        }
    }
}

fn pod_named_port(pod: &Pod, name: &str) -> Option<u16> {
    let spec = pod.spec.as_ref()?;
    let containers = spec.containers.iter().chain(
        spec.init_containers
            .iter()
            .flatten()
            .filter(|container| container.restart_policy.as_deref() == Some("Always")),
    );
    for container in containers {
        for port in container.ports.iter().flatten() {
            if port.name.as_deref() == Some(name)
                && protocol_is_tcp(port.protocol.as_deref())
                && let Ok(value) = u16::try_from(port.container_port)
                && value > 0
            {
                return Some(value);
            }
        }
    }
    None
}

/// Returns whether a pod is an eligible Service target and whether it is Ready.
///
/// Running, non-deleting pods are required; Ready is also required unless the Service
/// opts into `publishNotReadyAddresses`.
fn pod_service_candidate(pod: &Pod, allow_not_ready: bool) -> Option<bool> {
    let status = pod.status.as_ref()?;
    if status.phase.as_deref() != Some("Running") || pod.metadata.deletion_timestamp.is_some() {
        return None;
    }
    let ready = status.conditions.as_deref().is_some_and(|conditions| {
        conditions
            .iter()
            .any(|condition| condition.type_ == "Ready" && condition.status == "True")
    });
    (allow_not_ready || ready).then_some(ready)
}

async fn resolve_service(
    client: &Client,
    namespace: &str,
    name: &str,
    remote_port: u16,
) -> Result<ResolvedTarget, CoreError> {
    let services: Api<Service> = Api::namespaced(client.clone(), namespace);
    let service = services.get(name).await.map_err(|error| {
        map_kube_error(error, namespace, "verb \"get\" on resource \"services\"")
    })?;
    let target_uid = service.metadata.uid.clone();
    let spec = service
        .spec
        .as_ref()
        .ok_or_else(|| CoreError::Invalid(format!("service `{namespace}/{name}` has no spec")))?;
    let selector = spec
        .selector
        .clone()
        .filter(|selector| !selector.is_empty())
        .ok_or_else(|| {
            CoreError::Invalid(format!(
                "service `{namespace}/{name}` has no pod selector, so there is no pod to forward to"
            ))
        })?;
    let port_target = service_port_target(&service, remote_port)
        .map_err(|reason| CoreError::Invalid(format!("service `{namespace}/{name}`: {reason}")))?;
    let label_selector = LabelSelector {
        match_labels: Some(selector),
        match_expressions: None,
    };
    let selector: kube::core::Selector = label_selector.try_into().map_err(|error| {
        CoreError::Invalid(format!(
            "service `{namespace}/{name}` has an invalid selector: {error}"
        ))
    })?;
    let pods: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let list = pods
        .list(&ListParams::default().labels_from(&selector))
        .await
        .map_err(|error| map_kube_error(error, namespace, "verb \"list\" on resource \"pods\""))?;
    let allow_not_ready = spec.publish_not_ready_addresses.unwrap_or(false);
    let mut candidates: Vec<(Pod, bool)> = list
        .items
        .into_iter()
        .filter_map(|pod| pod_service_candidate(&pod, allow_not_ready).map(|ready| (pod, ready)))
        .collect();
    if candidates.is_empty() {
        let readiness = if allow_not_ready { "" } else { " ready" };
        return Err(CoreError::Invalid(format!(
            "service `{namespace}/{name}` has no running{readiness} pods matching the selector"
        )));
    }
    candidates.sort_by(|(left, left_ready), (right, right_ready)| {
        let key = |pod: &Pod, ready: bool| {
            let name = pod.metadata.name.clone().unwrap_or_default();
            (!ready, name)
        };
        key(left, *left_ready).cmp(&key(right, *right_ready))
    });
    for (pod, _) in candidates {
        let Some(pod_name) = pod.metadata.name.clone().filter(|name| !name.is_empty()) else {
            continue;
        };
        let port = match &port_target {
            ServicePortTarget::Number(port) => *port,
            ServicePortTarget::Named(named) => match pod_named_port(&pod, named) {
                Some(port) => port,
                None => continue,
            },
        };
        return Ok(ResolvedTarget {
            pod: pod_name,
            port,
            service_port: Some(remote_port),
            target_uid: target_uid.clone(),
            pod_uid: pod.metadata.uid.clone(),
        });
    }
    Err(CoreError::Invalid(match &port_target {
        ServicePortTarget::Number(port) => {
            format!("service `{namespace}/{name}` has no pods exposing port {port}")
        }
        ServicePortTarget::Named(named) => {
            format!("service `{namespace}/{name}` has no pods with a TCP port named `{named}`")
        }
    }))
}

/// Converts kube errors and turns RBAC denials into an actionable port-forwarding hint.
fn map_kube_error(error: kube::Error, namespace: &str, required_rbac: &str) -> CoreError {
    if let kube::Error::Api(status) = &error
        && status.is_forbidden()
    {
        let hint = format!(
            "port-forward forbidden: Kubernetes RBAC must allow {required_rbac} in namespace \"{namespace}\"."
        );
        let detail = status.message.trim();
        let message = if detail.is_empty() {
            hint
        } else {
            format!("{hint} Server: {detail}")
        };
        return CoreError::from_kube_with(&error, message);
    }
    CoreError::from_kube(error)
}

fn find_store_backup(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let stem = path.file_stem()?.to_str()?;
    let prefix = format!("{stem}.bak-");
    let mut backups: Vec<PathBuf> = fs::read_dir(parent)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|candidate| {
            candidate.is_file()
                && candidate
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| is_store_backup_name(name, &prefix))
        })
        .collect();
    backups.sort();
    backups.into_iter().next()
}

/// Matches the `bak-<pid>` / `bak-<pid>-<attempt>` names produced by [`rename_over`].
fn is_store_backup_name(name: &str, prefix: &str) -> bool {
    let Some(suffix) = name.strip_prefix(prefix) else {
        return false;
    };
    let mut parts = suffix.split('-');
    let Some(pid) = parts.next() else {
        return false;
    };
    if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    match (parts.next(), parts.next()) {
        (None, None) => true,
        (Some(attempt), None) => {
            !attempt.is_empty() && attempt.bytes().all(|byte| byte.is_ascii_digit())
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(value: serde_json::Value) -> Service {
        serde_json::from_value(value).expect("valid service fixture")
    }

    fn pod(value: serde_json::Value) -> Pod {
        serde_json::from_value(value).expect("valid pod fixture")
    }

    #[test]
    fn service_port_uses_numeric_named_or_default_target() {
        let numeric = service(serde_json::json!({
            "spec": {
                "selector": { "app": "web" },
                "ports": [{ "port": 80, "targetPort": 8080 }]
            }
        }));
        assert_eq!(
            service_port_target(&numeric, 80),
            Ok(ServicePortTarget::Number(8080))
        );

        let named = service(serde_json::json!({
            "spec": {
                "selector": { "app": "web" },
                "ports": [{ "port": 80, "targetPort": "http" }]
            }
        }));
        assert_eq!(
            service_port_target(&named, 80),
            Ok(ServicePortTarget::Named("http".to_owned()))
        );

        let default = service(serde_json::json!({
            "spec": { "ports": [{ "port": 443 }] }
        }));
        assert_eq!(
            service_port_target(&default, 443),
            Ok(ServicePortTarget::Number(443))
        );
        assert!(service_port_target(&default, 80).is_err());

        let zero = service(serde_json::json!({
            "spec": { "ports": [{ "port": 80, "targetPort": 0 }] }
        }));
        assert!(service_port_target(&zero, 80).is_err());

        let udp_only = service(serde_json::json!({
            "spec": { "ports": [{ "port": 53, "protocol": "UDP", "targetPort": 5353 }] }
        }));
        assert!(service_port_target(&udp_only, 53).is_err());

        let mixed = service(serde_json::json!({
            "spec": {
                "ports": [
                    { "port": 53, "protocol": "UDP", "targetPort": 5353 },
                    { "port": 53, "protocol": "TCP", "targetPort": 53 }
                ]
            }
        }));
        assert_eq!(
            service_port_target(&mixed, 53),
            Ok(ServicePortTarget::Number(53))
        );
    }

    #[test]
    fn named_target_port_resolves_from_container_ports() {
        let fixture = pod(serde_json::json!({
            "metadata": { "name": "web-1" },
            "spec": {
                "containers": [
                    { "name": "sidecar", "ports": [{ "name": "metrics", "containerPort": 9090 }] },
                    { "name": "web", "ports": [
                        { "name": "http", "containerPort": 8080 },
                        { "name": "dns", "containerPort": 5353, "protocol": "UDP" }
                    ] }
                ],
                "initContainers": [
                    { "name": "setup", "ports": [{ "name": "init-only", "containerPort": 9091 }] },
                    {
                        "name": "init-sidecar",
                        "restartPolicy": "Always",
                        "ports": [{ "name": "init-http", "containerPort": 8081 }]
                    }
                ]
            }
        }));
        assert_eq!(pod_named_port(&fixture, "http"), Some(8080));
        assert_eq!(pod_named_port(&fixture, "metrics"), Some(9090));
        assert_eq!(pod_named_port(&fixture, "init-http"), Some(8081));
        assert_eq!(pod_named_port(&fixture, "init-only"), None);
        assert_eq!(pod_named_port(&fixture, "dns"), None);
        assert_eq!(pod_named_port(&fixture, "missing"), None);
    }

    #[test]
    fn service_candidates_skip_non_running_terminating_and_rank_ready_first() {
        let running_ready = pod(serde_json::json!({
            "metadata": { "name": "ready" },
            "status": {
                "phase": "Running",
                "conditions": [{ "type": "Ready", "status": "True" }]
            }
        }));
        assert_eq!(pod_service_candidate(&running_ready, false), Some(true));

        let running_not_ready = pod(serde_json::json!({
            "metadata": { "name": "not-ready" },
            "status": { "phase": "Running" }
        }));
        assert_eq!(pod_service_candidate(&running_not_ready, false), None);
        assert_eq!(pod_service_candidate(&running_not_ready, true), Some(false));

        let terminating = pod(serde_json::json!({
            "metadata": { "name": "old", "deletionTimestamp": "2026-01-01T00:00:00Z" },
            "status": { "phase": "Running" }
        }));
        assert_eq!(pod_service_candidate(&terminating, false), None);

        let pending = pod(serde_json::json!({
            "metadata": { "name": "pending" },
            "status": { "phase": "Pending" }
        }));
        assert_eq!(pod_service_candidate(&pending, false), None);

        let succeeded = pod(serde_json::json!({
            "metadata": { "name": "done" },
            "status": { "phase": "Succeeded" }
        }));
        assert_eq!(pod_service_candidate(&succeeded, false), None);
    }

    #[test]
    fn spec_validation_rejects_empty_names_and_zero_ports() {
        let mut spec = PortForwardSpec {
            context: "dev".to_owned(),
            kubeconfig: None,
            namespace: "default".to_owned(),
            target: PortForwardTarget::Pod {
                name: "api".to_owned(),
            },
            remote_port: 80,
            local_port: None,
            auto_start: true,
            http_port_hint: None,
            https_port_hint: None,
        };
        assert!(spec.validate().is_ok());
        spec.local_port = Some(0);
        assert!(spec.validate().is_err());
        spec.local_port = None;
        spec.target = PortForwardTarget::Service {
            name: " ".to_owned(),
        };
        assert!(spec.validate().is_err());
        spec.target = PortForwardTarget::Service {
            name: "api".to_owned(),
        };
        spec.remote_port = 0;
        assert!(spec.validate().is_err());
    }

    #[test]
    fn saved_specs_round_trip_and_validation_errors_preserve_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("portforwards.json");
        let valid = PortForwardSpec {
            context: "dev".to_owned(),
            kubeconfig: Some(PathBuf::from("/tmp/kubeconfig.yaml")),
            namespace: "shop".to_owned(),
            target: PortForwardTarget::Service {
                name: "api".to_owned(),
            },
            remote_port: 80,
            local_port: Some(8080),
            auto_start: false,
            http_port_hint: None,
            https_port_hint: None,
        };
        save_port_forwards_to(&path, std::slice::from_ref(&valid)).expect("save");
        assert_eq!(load_port_forwards_from(&path), Ok(vec![valid.clone()]));

        let invalid = PortForwardSpec {
            context: "dev".to_owned(),
            kubeconfig: None,
            namespace: "shop".to_owned(),
            target: PortForwardTarget::Pod {
                name: "api".to_owned(),
            },
            remote_port: 0,
            local_port: None,
            auto_start: true,
            http_port_hint: None,
            https_port_hint: None,
        };
        assert!(save_port_forwards_to(&path, &[invalid]).is_err());
        assert_eq!(load_port_forwards_from(&path), Ok(vec![valid.clone()]));

        let mut duplicate = valid;
        duplicate.local_port = Some(9090);
        let mut duplicate_first = duplicate.clone();
        duplicate_first.local_port = Some(8080);
        let duplicate_second = duplicate_first.clone();
        assert!(save_port_forwards_to(&path, &[duplicate_first, duplicate_second]).is_err());
        assert!(save_port_forwards_to(&path, &[duplicate]).is_ok());

        let conflict_a = PortForwardSpec {
            context: "dev".to_owned(),
            kubeconfig: None,
            namespace: "shop".to_owned(),
            target: PortForwardTarget::Pod {
                name: "a".to_owned(),
            },
            remote_port: 80,
            local_port: Some(8080),
            auto_start: true,
            http_port_hint: None,
            https_port_hint: None,
        };
        let conflict_b = PortForwardSpec {
            target: PortForwardTarget::Pod {
                name: "b".to_owned(),
            },
            ..conflict_a.clone()
        };
        let error = save_port_forwards_to(&path, &[conflict_a, conflict_b])
            .expect_err("same-context local port conflict must be rejected");
        assert!(error.to_string().contains("local port 8080"));
    }

    #[test]
    fn missing_store_is_empty_and_corrupt_store_is_an_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        assert_eq!(
            load_port_forwards_from(&dir.path().join("missing.json")),
            Ok(Vec::new())
        );
        let backup = dir.path().join("missing.bak-1");
        fs::write(&backup, "[]").expect("write backup");
        let error = load_port_forwards_from(&dir.path().join("missing.json"))
            .expect_err("leftover backup must be reported");
        assert!(error.to_string().contains("missing.bak-1"));
        fs::remove_file(&backup).expect("remove backup");
        let unrelated = dir.path().join("missing.bak-notes");
        fs::write(&unrelated, "keep").expect("write unrelated file");
        assert_eq!(
            load_port_forwards_from(&dir.path().join("missing.json")),
            Ok(Vec::new())
        );
        fs::remove_file(&unrelated).expect("remove unrelated file");
        let broken = dir.path().join("broken.json");
        fs::write(&broken, "not json").expect("write");
        assert!(load_port_forwards_from(&broken).is_err());

        let invalid_entry = dir.path().join("invalid.json");
        fs::write(
            &invalid_entry,
            r#"[{"context":"dev","namespace":"shop","target":{"kind":"pod","name":"api"},"remote_port":0}]"#,
        )
        .expect("write");
        assert!(load_port_forwards_from(&invalid_entry).is_err());
    }

    #[test]
    fn legacy_spec_without_auto_start_defaults_to_enabled() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("portforwards.json");
        fs::write(
            &path,
            r#"[{"context":"dev","namespace":"shop","target":{"kind":"pod","name":"api"},"remote_port":80}]"#,
        )
        .expect("write");
        let loaded = load_port_forwards_from(&path).expect("load");
        assert_eq!(loaded.len(), 1);
        assert!(loaded[0].auto_start);
    }

    #[cfg(unix)]
    #[test]
    fn stored_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("portforwards.json");
        let spec = PortForwardSpec {
            context: "dev".to_owned(),
            kubeconfig: None,
            namespace: "shop".to_owned(),
            target: PortForwardTarget::Pod {
                name: "api".to_owned(),
            },
            remote_port: 80,
            local_port: None,
            auto_start: true,
            http_port_hint: None,
            https_port_hint: None,
        };
        save_port_forwards_to(&path, &[spec]).expect("save");
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn local_listener_uses_loopback_and_reports_conflicts() {
        let (listener, port) = bind_local_listener(None).await.expect("bind random");
        let address = listener.local_addr().expect("local address");
        assert!(address.ip().is_loopback());
        assert_ne!(port, 0);
        let (error, _) = bind_local_listener_once(Some(port))
            .await
            .expect_err("conflicting bind should fail");
        assert!(error.to_string().contains("127.0.0.1"));
    }

    #[test]
    fn forbidden_errors_explain_the_required_portforward_rbac() {
        let error = kube::Error::Api(
            kube::core::Status::failure("", "Forbidden")
                .with_code(403)
                .boxed(),
        );
        let error = map_kube_error(
            error,
            "payments",
            "verbs \"get\" and \"create\" on resource \"pods/portforward\"",
        );
        let message = error.to_string();
        assert!(message.contains("pods/portforward"));
        assert!(message.contains("payments"));
        assert!(message.contains("\"get\" and \"create\""));
    }

    #[test]
    fn other_kube_errors_keep_their_message() {
        let error = kube::Error::Api(
            kube::core::Status::failure("pod not found", "NotFound")
                .with_code(404)
                .boxed(),
        );
        let error = map_kube_error(error, "payments", "verb \"get\" on resource \"pods\"");
        assert!(error.to_string().contains("pod not found"));
        assert!(!error.to_string().contains("pods/portforward"));
    }

    #[test]
    fn connections_require_the_approved_pod() {
        let pod = |uid: &str| {
            let mut pod = Pod::default();
            pod.metadata.uid = Some(uid.to_owned());
            pod
        };
        assert!(require_same_pod(Some(&pod("a")), "a").is_ok());
        assert!(require_same_pod(Some(&pod("b")), "a").is_err());
        assert!(require_same_pod(None, "a").is_err());
    }
}
