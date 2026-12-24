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

Options:
  --kubeconfig <file>    Use this kubeconfig instead of $KUBECONFIG or ~/.kube/config
  --language <code>      Interface language (English: en)
  --page <view>          Start on overview, pods, welcome or add-cluster
  --light                Start with the light theme
  --help, -h             Show this help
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
                    "overview" | "pods" | "welcome" | "add-cluster" | "extensions"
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

fn main() -> eframe::Result {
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
