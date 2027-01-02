//! Kubecraft, a native Kubernetes IDE drawn with egui on top of `kubecraft-core`.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod ansi;
mod app;
mod bulk;
mod charts;
mod create;
mod custom;
mod details;
mod drain;
mod history;
mod namespaces;
mod nav;
mod object_actions;
mod pod_logs;
mod releases;
mod review;
mod search;
mod table;
mod theme;
mod updates;
mod widgets;
mod yaml_edit;
mod yaml_syntax;

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use app::{KubecraftApp, StartOptions};

const HELP: &str = "Kubecraft: a native Kubernetes IDE

Usage: kubecraft [options]
       kubecraft mcp --stdio

Options:
  --kubeconfig <file>    Use this kubeconfig instead of $KUBECONFIG or ~/.kube/config
  --language <code>      Interface language (en, fr)
  --page <view>          Start on overview, pods, welcome, add-cluster, extensions, mcp or portforwarding
  --light                Start with the light theme
  --help, -h             Show this help

Subcommands:
  mcp --stdio            Run the Model Context Protocol server over stdio
";

struct Args {
    options: StartOptions,
    help: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut options = StartOptions::default();
    let mut help = false;
    let mut args = std::env::args().skip(1);
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--help" | "-h" => help = true,
            "--light" => {
                options.theme_override = Some(kubecraft_core::preferences::ThemeMode::Light)
            }
            "--kubeconfig" => {
                let path = args
                    .next()
                    .ok_or_else(|| String::from("--kubeconfig needs a file path"))?;
                options.kubeconfig_path = Some(PathBuf::from(path));
            }
            "--language" => {
                let code = args
                    .next()
                    .ok_or_else(|| String::from("--language needs a language code"))?;
                options.language = Some(code);
            }
            "--page" => {
                let page = args
                    .next()
                    .ok_or_else(|| String::from("--page needs a view name"))?;
                if !matches!(
                    page.as_str(),
                    "overview"
                        | "pods"
                        | "welcome"
                        | "add-cluster"
                        | "extensions"
                        | "mcp"
                        | "portforwarding"
                ) {
                    return Err(format!("Unknown page {page}. Try --help."));
                }
                options.page = Some(page);
            }
            other => return Err(format!("Unknown option {other}. Try --help.")),
        }
    }
    Ok(Args { options, help })
}

const MCP_HELP: &str = "Usage: kubecraft mcp --stdio [--kubeconfig <file>]

Runs the Kubecraft Model Context Protocol server over stdio. Contexts are denied
by default; configure per-context and per-namespace access (Disabled, Read-only,
Modify or Full), profiles, safeguards and approvals on the MCP page of Kubecraft.
Pass --kubeconfig with the same file used by the app when it was launched with a
custom kubeconfig (otherwise $KUBECONFIG or ~/.kube/config is used).
";

fn run_mcp_command(args: &[String]) -> i32 {
    let mut kubeconfig: Option<PathBuf> = None;
    let mut stdio = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--help" | "-h" => {
                print!("{MCP_HELP}");
                return 0;
            }
            "--stdio" => stdio = true,
            "--kubeconfig" => {
                index += 1;
                let Some(path) = args.get(index) else {
                    eprintln!("--kubeconfig needs a file path");
                    return 2;
                };
                kubeconfig = Some(PathBuf::from(path));
            }
            other => {
                eprintln!("Unknown mcp option {other}. Try `kubecraft mcp --help`.");
                return 2;
            }
        }
        index += 1;
    }
    if !stdio {
        eprintln!("kubecraft mcp requires --stdio. Try `kubecraft mcp --help`.");
        return 2;
    }
    match kubecraft_mcp::run_stdio(kubeconfig) {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("kubecraft mcp: {message}");
            1
        }
    }
}

const MAX_PS_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DESCENDANTS: usize = 4096;

#[cfg(unix)]
fn kill_and_reap_ps(child: &mut std::process::Child) {
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) if Instant::now() >= deadline => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[cfg(unix)]
fn ps_snapshot() -> Result<String, String> {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;

    let mut child = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not run ps: {error}"))?;
    let mut stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            kill_and_reap_ps(&mut child);
            return Err("ps stdout was not captured".to_owned());
        }
    };
    let fd = stdout.as_raw_fd();
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut output = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            kill_and_reap_ps(&mut child);
            return Err("ps timed out".to_owned());
        }
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll on a single valid pipe fd with a stack pollfd.
        let ready = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            kill_and_reap_ps(&mut child);
            return Err(format!("could not poll ps output: {error}"));
        }
        if ready == 0 {
            continue;
        }
        let mut buffer = [0u8; 8192];
        match stdout.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                output.extend_from_slice(&buffer[..count]);
                if output.len() as u64 > MAX_PS_OUTPUT_BYTES {
                    kill_and_reap_ps(&mut child);
                    return Err(format!("ps output exceeded {MAX_PS_OUTPUT_BYTES} bytes"));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                kill_and_reap_ps(&mut child);
                return Err(format!("could not read ps output: {error}"));
            }
        }
    }
    // EOF proves ps finished writing; give status collection a fresh bounded window so a
    // slow read cannot discard an already complete snapshot.
    let wait_deadline = Instant::now() + Duration::from_millis(500);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= wait_deadline => {
                kill_and_reap_ps(&mut child);
                return Err("ps did not exit after closing stdout".to_owned());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                kill_and_reap_ps(&mut child);
                return Err(format!("could not wait for ps: {error}"));
            }
        }
    };
    if !status.success() {
        return Err(format!("ps exited with {status}"));
    }
    Ok(String::from_utf8_lossy(&output).into_owned())
}

#[cfg(unix)]
fn parse_descendant_pids(root: u32, text: &str) -> Result<Vec<u32>, (Vec<u32>, String)> {
    let mut children: std::collections::HashMap<u32, Vec<u32>> = std::collections::HashMap::new();
    let mut parsed = 0usize;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(pid) = parts.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = parts.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        parsed += 1;
        children.entry(ppid).or_default().push(pid);
    }
    if parsed == 0 && !text.trim().is_empty() {
        return Err((
            Vec::new(),
            "ps output did not contain pid/ppid pairs".to_owned(),
        ));
    }
    let mut descendants = Vec::new();
    let mut visited = std::collections::HashSet::from([root]);
    let mut stack = vec![root];
    while let Some(parent) = stack.pop() {
        if let Some(kids) = children.get(&parent) {
            for kid in kids {
                if !visited.insert(*kid) {
                    continue;
                }
                if descendants.len() >= MAX_DESCENDANTS {
                    return Err((
                        descendants,
                        format!("ps reported more than {MAX_DESCENDANTS} descendants"),
                    ));
                }
                descendants.push(*kid);
                stack.push(*kid);
            }
        }
    }
    Ok(descendants)
}

#[cfg(unix)]
fn descendant_pids(root: u32) -> Result<Vec<u32>, (Vec<u32>, String)> {
    let text = ps_snapshot().map_err(|error| (Vec::new(), error))?;
    parse_descendant_pids(root, &text)
}

fn record_tree_cleanup_warning(warning_path: &str, detail: String) {
    kubecraft_core::session::record_wrapper_warning(
        std::path::Path::new(warning_path),
        &kubecraft_core::session::RuntimeWarning {
            kind: kubecraft_core::session::RuntimeWarningKind::TreeCleanupDegraded,
            detail,
        },
    );
}

#[cfg(unix)]
fn signal_process(pid: u32, signal: libc::c_int, role: &str, cleanup_warning: &mut Option<String>) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    // SAFETY: plain libc::kill syscall with a positive pid and a known Unix signal.
    let result = unsafe { libc::kill(pid as i32, signal) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) && cleanup_warning.is_none() {
            *cleanup_warning = Some(format!("could not signal {role} pid {pid}: {error}"));
        }
    }
}

fn terminate_process_tree(child: &mut std::process::Child, warning_path: &str) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let pid = child.id();
    let mut cleanup_warning = None;
    #[cfg(unix)]
    {
        // Keep the plugin in the foreground terminal process group so interactive
        // exec-auth prompts and SIGINT still work, and terminate descendants explicitly.
        // Stop the root first so it cannot fork while the snapshot is taken.
        signal_process(pid, libc::SIGSTOP, "root", &mut cleanup_warning);
        match descendant_pids(pid) {
            Ok(descendants) => {
                // Snapshot order is parent-before-child. Killing parents first prevents a
                // surviving parent from reacting to child death and forking new children.
                for descendant in descendants {
                    signal_process(
                        descendant,
                        libc::SIGKILL,
                        "descendant",
                        &mut cleanup_warning,
                    );
                }
            }
            Err((partial, error)) => {
                for descendant in partial {
                    signal_process(
                        descendant,
                        libc::SIGKILL,
                        "descendant",
                        &mut cleanup_warning,
                    );
                }
                if cleanup_warning.is_none() {
                    cleanup_warning = Some(error);
                }
            }
        }
        // SIGCONT makes sure a stopped process wakes up to process SIGKILL on every Unix
        // implementation.
        signal_process(pid, libc::SIGKILL, "root", &mut cleanup_warning);
        signal_process(pid, libc::SIGCONT, "root", &mut cleanup_warning);
    }
    #[cfg(windows)]
    {
        match std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut taskkill) => {
                let deadline = Instant::now() + Duration::from_millis(300);
                let outcome = loop {
                    match taskkill.try_wait() {
                        Ok(Some(status)) => break Some(status),
                        Ok(None) if Instant::now() >= deadline => {
                            let _ = taskkill.kill();
                            let _ = taskkill.wait();
                            cleanup_warning = Some("taskkill timed out".to_owned());
                            break None;
                        }
                        Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                        Err(error) => {
                            cleanup_warning = Some(format!("taskkill wait failed: {error}"));
                            break None;
                        }
                    }
                };
                if let Some(status) = outcome
                    && !status.success()
                {
                    cleanup_warning = Some(format!("taskkill exited with {status}"));
                }
            }
            Err(error) => {
                cleanup_warning = Some(format!("could not start taskkill: {error}"));
            }
        }
    }
    let _ = child.kill();
    let reap_deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) if Instant::now() >= reap_deadline => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    if let Some(detail) = cleanup_warning {
        record_tree_cleanup_warning(warning_path, detail);
    }
}

fn run_exec_auth_wrapper(args: &[String]) -> i32 {
    let Some(timeout_secs) = args.first().and_then(|value| value.parse::<u64>().ok()) else {
        eprintln!("invalid internal exec-auth wrapper arguments");
        return 2;
    };
    let warning_path = args.get(1).map(String::as_str).unwrap_or("");
    let Some(program) = args.get(2) else {
        eprintln!("missing exec-auth plugin command");
        return 2;
    };
    let mut command = std::process::Command::new(program);
    command.args(&args[3..]);
    command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!("could not start exec-auth plugin `{program}`: {error}");
            return 1;
        }
    };
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code().unwrap_or(1),
            Ok(None) => {}
            Err(error) => {
                eprintln!("failed to wait for exec-auth plugin `{program}`: {error}");
                terminate_process_tree(&mut child, warning_path);
                return 1;
            }
        }
        if Instant::now() >= deadline {
            terminate_process_tree(&mut child, warning_path);
            eprintln!("exec-auth plugin `{program}` timed out after {timeout_secs}s");
            return 1;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn main() -> eframe::Result {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.first().map(String::as_str) == Some("mcp") {
        let code = run_mcp_command(&raw_args[1..]);
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("--internal-exec-auth-wrapper") {
        let args: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(run_exec_auth_wrapper(&args));
    }
    let args = match parse_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    if args.help {
        print!("{HELP}");
        return Ok(());
    }
    let (preferences, preferences_error) = match kubecraft_core::preferences::load_preferences() {
        Ok(preferences) => (preferences, None),
        Err(error) => (
            kubecraft_core::preferences::Preferences::default(),
            Some(error.to_string()),
        ),
    };
    let mut options = args.options;
    options.preferences = preferences;
    options.preferences_error = preferences_error;
    if let Some(language) = &options.language {
        if !kubecraft_l10n::set_language(language) {
            eprintln!("Unknown language {language}. Try --help.");
            std::process::exit(2);
        }
    } else if !kubecraft_l10n::set_language(&options.preferences.language) {
        let _ = kubecraft_l10n::set_language("en");
    }
    let restart = options.restart.clone();
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([900.0, 560.0]),
        ..Default::default()
    };
    let result = eframe::run_native(
        "Kubecraft",
        native_options,
        Box::new(move |cc| Ok(Box::new(KubecraftApp::new(cc, options)))),
    );
    // Only now are the port forwards closed, so the new process can listen on the same ports.
    if let Some(restart) = updates::take_restart(&restart)
        && let Err(error) = restart.launch(std::env::args_os().skip(1))
    {
        eprintln!("could not start the updated Kubecraft: {error}");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_auth_wrapper_propagates_exit_status() {
        #[cfg(unix)]
        {
            let status = run_exec_auth_wrapper(&[
                "5".to_owned(),
                String::new(),
                "sh".to_owned(),
                "-c".to_owned(),
                "exit 7".to_owned(),
            ]);
            assert_eq!(status, 7);
        }
        #[cfg(windows)]
        {
            let status = run_exec_auth_wrapper(&[
                "5".to_owned(),
                String::new(),
                "cmd".to_owned(),
                "/C".to_owned(),
                "exit 7".to_owned(),
            ]);
            assert_eq!(status, 7);
        }
    }

    #[test]
    fn exec_auth_wrapper_stops_hung_plugin_process_tree() {
        #[cfg(unix)]
        {
            if descendant_pids(std::process::id()).is_err() {
                eprintln!("ps unavailable; verifying wrapper timeout without tree assertion");
                let started = Instant::now();
                let status = run_exec_auth_wrapper(&[
                    "1".to_owned(),
                    String::new(),
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "sleep 5".to_owned(),
                ]);
                assert_ne!(status, 0);
                assert!(started.elapsed() < Duration::from_secs(4));
                return;
            }
            let marker = std::env::temp_dir()
                .join(format!("kubecraft-exec-auth-tree-{}", std::process::id()));
            let _ = std::fs::remove_file(&marker);
            let started = Instant::now();
            let status = run_exec_auth_wrapper(&[
                "1".to_owned(),
                String::new(),
                "sh".to_owned(),
                "-c".to_owned(),
                "(sleep 2; touch \"$1\") >/dev/null 2>&1 & wait".to_owned(),
                "sh".to_owned(),
                marker.to_string_lossy().into_owned(),
            ]);
            assert_ne!(status, 0);
            assert!(started.elapsed() < Duration::from_secs(4));
            let deadline = Instant::now() + Duration::from_millis(2600);
            while Instant::now() < deadline {
                assert!(
                    !marker.exists(),
                    "a descendant survived the exec-auth timeout"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = std::fs::remove_file(&marker);
        }
    }

    #[cfg(unix)]
    #[test]
    fn descendant_parser_walks_tree_in_parent_before_child_order() {
        let snapshot = "1 0\n10 1\n11 10\n12 11\n13 11\n14 12\n20 1\n";
        let descendants = parse_descendant_pids(10, snapshot).expect("valid tree");
        assert_eq!(descendants, vec![11, 12, 13, 14]);
        let position = |pid: u32| descendants.iter().position(|entry| *entry == pid).unwrap();
        assert!(position(11) < position(12));
        assert!(position(11) < position(13));
        assert!(position(12) < position(14));
    }

    #[cfg(unix)]
    #[test]
    fn descendant_parser_ignores_cycles_and_returns_partial_cap_results() {
        let cyclic = "10 11\n11 10\n12 10\n";
        assert_eq!(
            parse_descendant_pids(10, cyclic).expect("cycle skipped"),
            vec![11, 12]
        );
        let mut large = String::from("10 1\n");
        for pid in 11..=11 + MAX_DESCENDANTS {
            large.push_str(&format!("{pid} 10\n"));
        }
        let (partial, error) = parse_descendant_pids(10, &large).expect_err("cap exceeded");
        assert_eq!(partial.len(), MAX_DESCENDANTS);
        assert!(error.contains("more than"));
    }
}
