//! Kubecraft, a native Kubernetes IDE drawn with egui on top of `kubecraft-core`.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod ansi;
mod app;
mod nav;
mod theme;

use std::path::PathBuf;

use app::{KubecraftApp, StartOptions};

const HELP: &str = "Kubecraft: a native Kubernetes IDE

Usage: kubecraft [options]
       kubecraft mcp --stdio

Options:
  --kubeconfig <file>    Use this kubeconfig instead of $KUBECONFIG or ~/.kube/config
  --language <code>      Interface language (English: en)
  --page <view>          Start on overview, pods, welcome, add-cluster, extensions or mcp
  --light                Start with the light theme
  --help, -h             Show this help

Subcommands:
  mcp --stdio            Run the read-only Model Context Protocol server over stdio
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
            "--light" => options.dark = false,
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
                    "overview" | "pods" | "welcome" | "add-cluster" | "extensions" | "mcp"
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
by default; enable read-only access per context on the MCP page of Kubecraft.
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

fn main() -> eframe::Result {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.first().map(String::as_str) == Some("mcp") {
        let code = run_mcp_command(&raw_args[1..]);
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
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
    let options = args.options;
    if let Some(language) = &options.language
        && !kubecraft_l10n::set_language(language)
    {
        eprintln!("Unknown language {language}. Try --help.");
        std::process::exit(2);
    }
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([900.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Kubecraft",
        native_options,
        Box::new(move |cc| Ok(Box::new(KubecraftApp::new(cc, options)))),
    )
}
