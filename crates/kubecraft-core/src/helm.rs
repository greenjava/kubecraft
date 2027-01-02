//! Helm CLI integration for Releases and Charts pages.

pub mod release;

use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::details::DetailLabel;
use crate::error::CoreError;
use crate::resources::{ResourceCell, ResourceList, ResourceRow, Tone};
use crate::scope::{ListScope, ScopeRequest, Scoped, ScopedError};

const HELM_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HELM_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

/// Lists Helm releases in every namespace using the configured `helm` binary.
pub fn releases(
    kubeconfig: Option<&Path>,
    context: &str,
    binary: &str,
) -> Result<ResourceList, CoreError> {
    releases_impl(kubeconfig, context, binary, &ListScope::Cluster, None)
}

/// Lists Helm releases of the requested scope, falling back to one namespace when reading
/// release Secrets in all of them is forbidden. Terminates the child when `cancel` is set.
pub fn scoped_releases_with_cancel(
    kubeconfig: Option<&Path>,
    context: &str,
    binary: &str,
    request: &ScopeRequest,
    cancel: &AtomicBool,
) -> Result<Scoped<ResourceList>, ScopedError> {
    let list = |scope: &ListScope| releases_impl(kubeconfig, context, binary, scope, Some(cancel));
    let first = request.first(true);
    let (scope, result, fell_back) = match list(&first) {
        Err(error) => match request.after_error(true, &first, &error) {
            Some(next) => {
                let result = list(&next);
                (next, result, true)
            }
            None => (first, Err(error), false),
        },
        result => (first, result, false),
    };
    match result {
        Ok(value) => Ok(Scoped {
            value,
            scope,
            fell_back,
        }),
        Err(error) => Err(ScopedError {
            error,
            scope,
            fell_back,
        }),
    }
}

/// Lists Helm releases, terminating the child promptly when `cancel` becomes true.
pub fn releases_with_cancel(
    kubeconfig: Option<&Path>,
    context: &str,
    binary: &str,
    cancel: &AtomicBool,
) -> Result<ResourceList, CoreError> {
    releases_impl(
        kubeconfig,
        context,
        binary,
        &ListScope::Cluster,
        Some(cancel),
    )
}

fn releases_impl(
    kubeconfig: Option<&Path>,
    context: &str,
    binary: &str,
    scope: &ListScope,
    cancel: Option<&AtomicBool>,
) -> Result<ResourceList, CoreError> {
    let list = |every_state: &[&str]| {
        let mut args = vec!["list"];
        match scope.namespace() {
            Some(namespace) => args.extend(["--namespace", namespace]),
            None => args.push("--all-namespaces"),
        }
        args.extend(["--output", "json", "--kube-context", context]);
        args.extend_from_slice(every_state);
        run_helm_with_cancel(&args, kubeconfig, binary, cancel)
    };
    // Helm 3 needs `--all` to list every state; Helm 4 always does and rejects the flag.
    let output = match list(&["--all"]) {
        Err(error) if error.message.contains("unknown flag: --all") => list(&[])?,
        result => result?,
    };
    parse_releases_json(&String::from_utf8_lossy(&output))
}

/// Lists configured Helm repositories for the Charts page.
pub fn charts(kubeconfig: Option<&Path>, binary: &str) -> Result<ResourceList, CoreError> {
    charts_impl(kubeconfig, binary, None)
}

/// Lists configured Helm repositories, terminating the child promptly when `cancel` becomes true.
pub fn charts_with_cancel(
    kubeconfig: Option<&Path>,
    binary: &str,
    cancel: &AtomicBool,
) -> Result<ResourceList, CoreError> {
    charts_impl(kubeconfig, binary, Some(cancel))
}

fn charts_impl(
    kubeconfig: Option<&Path>,
    binary: &str,
    cancel: Option<&AtomicBool>,
) -> Result<ResourceList, CoreError> {
    let output = run_helm_with_cancel(
        &["repo", "list", "--output", "json"],
        kubeconfig,
        binary,
        cancel,
    )
    .or_else(HelmFailure::no_repositories_as_empty)?;
    let text = String::from_utf8_lossy(&output);
    if text.trim().is_empty() {
        return Ok(charts_list(Vec::new()));
    }
    parse_charts_json(&text)
}

fn run_helm_with_cancel(
    args: &[&str],
    kubeconfig: Option<&Path>,
    binary: &str,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>, HelmFailure> {
    run_helm_with_timeout_and_cancel(args, kubeconfig, binary, HELM_TIMEOUT, cancel)
}

/// Why a Helm command gave no usable output.
#[derive(Debug)]
struct HelmFailure {
    message: String,
    /// Helm was started and then stopped by Kubecraft, so what it did is unknown.
    interrupted: bool,
}

impl HelmFailure {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            interrupted: false,
        }
    }

    fn interrupted(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            interrupted: true,
        }
    }

    /// Helm fails when no repository is configured; for a listing that is an empty answer.
    fn no_repositories_as_empty(self) -> Result<Vec<u8>, Self> {
        if !self.interrupted && self.message.contains("no repositories") {
            Ok(Vec::new())
        } else {
            Err(self)
        }
    }
}

impl From<HelmFailure> for CoreError {
    fn from(failure: HelmFailure) -> Self {
        Self::Helm(failure.message)
    }
}

/// The bounds of one Helm process.
struct HelmLimits {
    timeout: Duration,
    /// Most bytes kept of each output stream.
    output: usize,
    /// How long Helm may take to record a failure after being asked to stop (Unix only).
    grace: Duration,
}

/// Connection settings Helm reads from the environment. They would override the selected
/// kubeconfig, context and namespace.
const HELM_CONNECTION_ENV: &[&str] = &[
    "HELM_KUBECONTEXT",
    "HELM_NAMESPACE",
    "HELM_KUBEAPISERVER",
    "HELM_KUBEASUSER",
    "HELM_KUBEASGROUPS",
    "HELM_KUBECAFILE",
    "HELM_KUBEINSECURE_SKIP_TLS_VERIFY",
    "HELM_KUBETLS_SERVER_NAME",
    "HELM_KUBETOKEN",
    "HELM_DEBUG",
];

#[cfg(windows)]
struct HelmJob {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl HelmJob {
    fn create() -> Option<Self> {
        use windows_sys::Win32::System::JobObjects::CreateJobObjectW;
        // SAFETY: null attributes/name create an anonymous job object.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return None;
        }
        Some(Self { handle })
    }

    fn assign(&self, child: &Child) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        // SAFETY: both handles remain valid during the call.
        unsafe { AssignProcessToJobObject(self.handle, child.as_raw_handle() as _) != 0 }
    }

    fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: handle is a live job object created by this type.
        unsafe {
            TerminateJobObject(self.handle, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for HelmJob {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        // SAFETY: handle is owned by this type and closed once.
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

#[cfg(not(windows))]
struct HelmJob;

#[cfg(not(windows))]
impl HelmJob {
    fn create() -> Option<Self> {
        None
    }

    fn assign(&self, _child: &Child) -> bool {
        true
    }
}

enum HelmPipe {
    Stdout(ChildStdout),
    Stderr(ChildStderr),
}

impl HelmPipe {
    fn stdout(pipe: ChildStdout) -> Self {
        Self::Stdout(pipe)
    }

    fn stderr(pipe: ChildStderr) -> Self {
        Self::Stderr(pipe)
    }

    fn set_nonblocking(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let fd = match self {
                Self::Stdout(pipe) => pipe.as_raw_fd(),
                Self::Stderr(pipe) => pipe.as_raw_fd(),
            };
            // SAFETY: fcntl on a valid owned pipe descriptor.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fcntl on a valid owned pipe descriptor.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn read_available(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        #[cfg(unix)]
        {
            loop {
                let result = match self {
                    Self::Stdout(pipe) => pipe.read(buffer),
                    Self::Stderr(pipe) => pipe.read(buffer),
                };
                match result {
                    Ok(count) => return Ok(Some(count)),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                    Err(error) => return Err(error),
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::System::Pipes::PeekNamedPipe;
            let handle = match self {
                Self::Stdout(pipe) => pipe.as_raw_handle(),
                Self::Stderr(pipe) => pipe.as_raw_handle(),
            };
            let mut available = 0_u32;
            // SAFETY: querying the owned pipe handle for available bytes.
            let ok = unsafe {
                PeekNamedPipe(
                    handle as _,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    &mut available,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let error = io::Error::last_os_error();
                if matches!(error.raw_os_error(), Some(109 | 232)) {
                    return Ok(Some(0));
                }
                return Err(error);
            }
            if available == 0 {
                return Ok(None);
            }
            let limit = usize::try_from(available)
                .unwrap_or(buffer.len())
                .min(buffer.len());
            let count = match self {
                Self::Stdout(pipe) => pipe.read(&mut buffer[..limit]),
                Self::Stderr(pipe) => pipe.read(&mut buffer[..limit]),
            }?;
            Ok(Some(count))
        }
    }
}

#[cfg(windows)]
fn kill_windows_process_tree(pid: u32) {
    let Ok(mut taskkill) = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(300);
    loop {
        match taskkill.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) if Instant::now() >= deadline => {
                let _ = taskkill.kill();
                let _ = taskkill.wait();
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

fn terminate_helm_child(child: &mut Child, _job: Option<&HelmJob>) {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        if pid > 1 {
            // SAFETY: kill(2) with a negative pid signals our dedicated process group.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(job) = _job {
            job.terminate();
        }
        kill_windows_process_tree(child.id());
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Asks Helm to stop on its own, which lets it mark the release as failed instead of leaving
/// it pending. Returns whether the request could be sent.
fn ask_helm_to_stop(child: &Child) -> bool {
    #[cfg(unix)]
    {
        let pid = child.id() as i32;
        // SAFETY: kill(2) with a negative pid signals our dedicated process group.
        pid > 1 && unsafe { libc::kill(-pid, libc::SIGTERM) } == 0
    }
    #[cfg(not(unix))]
    {
        let _ = child;
        false
    }
}

fn append_helm_output(
    output: &mut Vec<u8>,
    bytes: &[u8],
    label: &str,
    limit: usize,
) -> Result<(), HelmFailure> {
    if output.len().saturating_add(bytes.len()) > limit {
        return Err(HelmFailure::interrupted(format!(
            "helm {label} exceeded {limit} bytes"
        )));
    }
    output.extend_from_slice(bytes);
    Ok(())
}

fn run_helm_with_timeout_and_cancel(
    args: &[&str],
    kubeconfig: Option<&Path>,
    binary: &str,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>, HelmFailure> {
    let limits = HelmLimits {
        timeout,
        output: MAX_HELM_OUTPUT_BYTES,
        grace: Duration::ZERO,
    };
    run_helm(args, kubeconfig, binary, &limits, cancel)
}

/// Runs Helm without a shell. Output goes back to the caller and is never logged: values and
/// manifests can hold secrets.
fn run_helm<S: AsRef<OsStr>>(
    args: &[S],
    kubeconfig: Option<&Path>,
    binary: &str,
    limits: &HelmLimits,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>, HelmFailure> {
    let cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
    if cancelled() {
        return Err(HelmFailure::new("helm command cancelled".to_owned()));
    }
    let binary = binary.trim();
    let binary = if binary.is_empty() { "helm" } else { binary };
    let mut command = Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in HELM_CONNECTION_ENV {
        command.env_remove(name);
    }
    if let Some(path) = kubeconfig {
        command.env("KUBECONFIG", path);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|error| HelmFailure::new(format!("could not run helm: {error}")))?;
    let job = HelmJob::create().filter(|job| job.assign(&child));
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        terminate_helm_child(&mut child, job.as_ref());
        return Err(HelmFailure::interrupted(
            "helm output pipes were not captured".to_owned(),
        ));
    };
    let mut stdout = HelmPipe::stdout(stdout);
    let mut stderr = HelmPipe::stderr(stderr);
    if let Err(error) = stdout
        .set_nonblocking()
        .and_then(|()| stderr.set_nonblocking())
    {
        terminate_helm_child(&mut child, job.as_ref());
        return Err(HelmFailure::interrupted(format!(
            "could not configure helm output pipes: {error}"
        )));
    }
    let mut stdout_output = Vec::new();
    let mut stderr_output = Vec::new();
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut status = None;
    let mut buffer = [0_u8; 8192];
    let mut deadline = Instant::now() + limits.timeout;
    let mut stopping: Option<String> = None;
    while status.is_none() || !stdout_eof || !stderr_eof {
        let expired = Instant::now() >= deadline;
        if stopping.is_none() && (expired || cancelled()) {
            let reason = if expired {
                format!(
                    "helm command timed out after {:.1}s",
                    limits.timeout.as_secs_f32()
                )
            } else {
                "helm command cancelled".to_owned()
            };
            if !limits.grace.is_zero() && status.is_none() && ask_helm_to_stop(&child) {
                deadline = Instant::now() + limits.grace;
                stopping = Some(reason);
            } else {
                terminate_helm_child(&mut child, job.as_ref());
                return Err(HelmFailure::interrupted(reason));
            }
        } else if expired {
            terminate_helm_child(&mut child, job.as_ref());
            return Err(HelmFailure::interrupted(stopping.unwrap_or_default()));
        }
        let mut progressed = false;
        if !stdout_eof {
            match stdout.read_available(&mut buffer) {
                Ok(Some(0)) => {
                    stdout_eof = true;
                    progressed = true;
                }
                Ok(Some(count)) => {
                    if let Err(error) = append_helm_output(
                        &mut stdout_output,
                        &buffer[..count],
                        "stdout",
                        limits.output,
                    ) {
                        terminate_helm_child(&mut child, job.as_ref());
                        return Err(error);
                    }
                    progressed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    terminate_helm_child(&mut child, job.as_ref());
                    return Err(HelmFailure::interrupted(format!(
                        "could not read helm stdout: {error}"
                    )));
                }
            }
        }
        if !stderr_eof {
            match stderr.read_available(&mut buffer) {
                Ok(Some(0)) => {
                    stderr_eof = true;
                    progressed = true;
                }
                Ok(Some(count)) => {
                    if let Err(error) = append_helm_output(
                        &mut stderr_output,
                        &buffer[..count],
                        "stderr",
                        limits.output,
                    ) {
                        terminate_helm_child(&mut child, job.as_ref());
                        return Err(error);
                    }
                    progressed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    terminate_helm_child(&mut child, job.as_ref());
                    return Err(HelmFailure::interrupted(format!(
                        "could not read helm stderr: {error}"
                    )));
                }
            }
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(Some(exit)) => {
                    status = Some(exit);
                    progressed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    terminate_helm_child(&mut child, job.as_ref());
                    return Err(HelmFailure::interrupted(format!(
                        "could not wait for helm: {error}"
                    )));
                }
            }
        }
        if !progressed {
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    }
    let Some(status) = status else {
        terminate_helm_child(&mut child, job.as_ref());
        return Err(HelmFailure::interrupted(
            "helm process status was not captured".to_owned(),
        ));
    };
    if !status.success() {
        if let Some(reason) = stopping {
            return Err(HelmFailure::interrupted(reason));
        }
        let stderr = String::from_utf8_lossy(&stderr_output).trim().to_owned();
        return Err(HelmFailure::new(if stderr.is_empty() {
            "helm command failed".to_owned()
        } else {
            stderr
        }));
    }
    Ok(stdout_output)
}

fn parse_releases_json(text: &str) -> Result<ResourceList, CoreError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| CoreError::Helm(format!("invalid helm list output: {error}")))?;
    let items = value.as_array().cloned().unwrap_or_default();
    let mut rows: Vec<ResourceRow> = items
        .iter()
        .map(|item| {
            let name = string_field(item, "name");
            let namespace = string_field(item, "namespace");
            let revision = item
                .get("revision")
                .and_then(|value| {
                    value
                        .as_u64()
                        .map(|number| number.to_string())
                        .or_else(|| value.as_str().map(str::to_owned))
                })
                .unwrap_or_else(|| "—".to_owned());
            let updated = string_field(item, "updated");
            let status = string_field(item, "status");
            let chart = string_field(item, "chart");
            let app_version = string_field(item, "app_version");
            ResourceRow {
                name,
                namespace: Some(namespace),
                age: String::new(),
                cells: vec![
                    cell(revision, Tone::Normal),
                    cell(updated, Tone::Normal),
                    cell(status.clone(), helm_status_tone(&status)),
                    cell(chart, Tone::Normal),
                    cell(app_version, Tone::Normal),
                ],
                raw: item.clone(),
            }
        })
        .collect();
    rows.sort_by(|a, b| (&a.namespace, &a.name).cmp(&(&b.namespace, &b.name)));
    Ok(ResourceList {
        columns: [
            "col-revision",
            "col-updated",
            "col-status",
            "col-chart",
            "col-app-version",
        ]
        .map(DetailLabel::Key)
        .to_vec(),
        namespaced: true,
        has_age: false,
        rows,
    })
}

fn parse_charts_json(text: &str) -> Result<ResourceList, CoreError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| CoreError::Helm(format!("invalid helm repo output: {error}")))?;
    let items = value.as_array().cloned().unwrap_or_default();
    let rows = items
        .iter()
        .map(|item| ResourceRow {
            name: string_field(item, "name"),
            namespace: None,
            age: String::new(),
            cells: vec![cell(string_field(item, "url"), Tone::Normal)],
            raw: item.clone(),
        })
        .collect();
    Ok(charts_list(rows))
}

fn charts_list(mut rows: Vec<ResourceRow>) -> ResourceList {
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    ResourceList {
        columns: vec![DetailLabel::Key("col-url")],
        namespaced: false,
        has_age: false,
        rows,
    }
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("—")
        .to_owned()
}

fn cell(text: String, tone: Tone) -> ResourceCell {
    ResourceCell { text, tone }
}

fn helm_status_tone(status: &str) -> Tone {
    match status {
        "deployed" => Tone::Success,
        "failed" => Tone::Error,
        "pending-install" | "pending-upgrade" | "pending-rollback" => Tone::Warning,
        "superseded" | "uninstalled" => Tone::Muted,
        _ => Tone::Normal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_json_parses_rows_and_tones() {
        let data = r#"[
            {"name":"api","namespace":"payments","revision":"3","updated":"2026-12-20 10:00:00.000000 +0000 UTC","status":"deployed","chart":"api-1.2.0","app_version":"1.2.0"},
            {"name":"broken","namespace":"batch","revision":"1","updated":"2026-12-19 09:00:00.000000 +0000 UTC","status":"failed","chart":"job-0.1.0","app_version":"0.1.0"}
        ]"#;
        let list = parse_releases_json(data).expect("parses");
        assert!(list.namespaced);
        assert!(!list.has_age);
        assert_eq!(list.rows.len(), 2);
        assert_eq!(list.rows[0].name, "broken");
        assert_eq!(list.rows[0].namespace.as_deref(), Some("batch"));
        assert_eq!(list.rows[0].cells[2].tone, Tone::Error);
        assert_eq!(list.rows[1].cells[0].text, "3");
        assert_eq!(list.rows[1].cells[3].text, "api-1.2.0");
    }

    #[cfg(unix)]
    #[test]
    fn hanging_helm_binary_is_terminated_at_deadline() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let error = run_helm_with_timeout_and_cancel(
            &["-c", "sleep 30"],
            None,
            "sh",
            Duration::from_millis(150),
            None,
        )
        .expect_err("slow helm should time out");
        assert!(error.interrupted);
        assert!(
            error.message.contains("timed out"),
            "unexpected error: {error:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn helm_descendant_holding_pipes_is_terminated_at_deadline() {
        use std::time::{Duration, Instant};

        let started = Instant::now();
        let error = run_helm_with_timeout_and_cancel(
            &["-c", "sleep 30 & exit 0"],
            None,
            "sh",
            Duration::from_millis(150),
            None,
        )
        .expect_err("descendant holding stdout should hit the deadline");
        assert!(error.interrupted);
        assert!(
            error.message.contains("timed out"),
            "unexpected error: {error:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_helm_command_is_terminated_promptly() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let started = Instant::now();
        let worker = std::thread::spawn(move || {
            run_helm_with_timeout_and_cancel(
                &["-c", "sleep 30"],
                None,
                "sh",
                Duration::from_secs(30),
                Some(worker_cancel.as_ref()),
            )
        });
        std::thread::sleep(Duration::from_millis(80));
        cancel.store(true, Ordering::Relaxed);
        let error = worker
            .join()
            .expect("worker thread should not panic")
            .expect_err("cancelled helm should fail");
        assert!(
            error.message.contains("cancelled"),
            "unexpected error: {error:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn pre_cancelled_releases_fails_before_spawning() {
        let cancel = AtomicBool::new(true);
        let error = releases_with_cancel(None, "dev", "kubecraft-no-such-helm-binary", &cancel)
            .expect_err("cancelled helm should fail");
        assert!(
            error.to_string().contains("cancelled"),
            "unexpected error: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refused_releases_fall_back_to_one_namespace() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("temp dir");
        let helm = dir.path().join("helm");
        std::fs::write(
            &helm,
            r#"#!/bin/sh
case "$*" in
  *--all-namespaces*) echo 'Error: secrets is forbidden: User "dev" cannot list' >&2; exit 1 ;;
  *"--namespace shop"*) echo '[{"name":"api","namespace":"shop","revision":"1","status":"deployed"}]' ;;
  *) echo 'Error: secrets is forbidden: User "dev" cannot list' >&2; exit 1 ;;
esac
"#,
        )
        .expect("write script");
        std::fs::set_permissions(&helm, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let binary = helm.to_string_lossy();
        let cancel = AtomicBool::new(false);
        let list = |request: &ScopeRequest| {
            scoped_releases_with_cancel(None, "dev", &binary, request, &cancel)
        };
        let shop = list(&ScopeRequest::new(None, Some("shop"))).expect("fallback");
        assert!(shop.fell_back);
        assert_eq!(shop.scope, ListScope::Namespace("shop".to_owned()));
        assert_eq!(shop.value.rows.len(), 1);
        let picked = list(&ScopeRequest::new(Some("batch".to_owned()), Some("shop")));
        let failure = picked.expect_err("a picked namespace is not replaced");
        assert!(!failure.fell_back);
        assert!(failure.error.is_forbidden());
    }

    #[test]
    fn missing_helm_binary_reports_helm_error() {
        let error = releases(None, "dev", "kubecraft-no-such-helm-binary")
            .expect_err("missing helm binary should fail");
        assert!(matches!(error, CoreError::Helm(_)));
        assert!(error.to_string().starts_with("Helm:"));
    }

    #[test]
    fn charts_json_parses_repos() {
        let list =
            parse_charts_json(r#"[{"name":"bitnami","url":"https://charts.bitnami.com/bitnami"}]"#)
                .expect("parses");
        assert!(!list.namespaced);
        assert_eq!(list.rows.len(), 1);
        assert_eq!(list.columns, vec![DetailLabel::Key("col-url")]);
    }
}
