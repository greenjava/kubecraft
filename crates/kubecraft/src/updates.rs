//! Update notice, dialog and background work. `kubecraft_core::update` finds, verifies and
//! installs releases; this module runs it on the Tokio runtime and shows the progress.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use egui::{Align, Frame, Layout, Margin, RichText, Stroke, vec2};
use kubecraft_core::update::{
    InstallTarget, Release, Restart, UpdateSource, current_version, detect_install_target, install,
};
use tokio::runtime::Runtime;

use crate::theme::Palette;
use crate::widgets::{self, ButtonKind, Level, emoji};

const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// What `main` starts after the window has closed and the runtime has stopped.
pub type RestartSlot = Arc<Mutex<Option<Restart>>>;

/// Replaces the pending restart.
pub fn set_restart(slot: &RestartSlot, restart: Option<Restart>) {
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = restart;
}

/// Takes the pending restart, leaving none.
pub fn take_restart(slot: &RestartSlot) -> Option<Restart> {
    slot.lock().unwrap_or_else(PoisonError::into_inner).take()
}

fn t(key: &str) -> String {
    kubecraft_l10n::text(key)
}

fn with_version(key: &str, version: &impl ToString) -> String {
    kubecraft_l10n::text_with_args(key, &[("version", version.to_string())])
}

/// A release and, when this copy can install it, how.
#[derive(Clone)]
struct Found {
    release: Release,
    target: Option<InstallTarget>,
}

enum Phase {
    /// No check has finished yet.
    Idle,
    Checking,
    UpToDate,
    CheckFailed(String),
    /// `found` holds the release.
    Available,
    Downloading {
        done: u64,
        total: u64,
    },
    Installing,
    Ready(Restart),
    Failed(String),
}

enum Event {
    Checked(Result<Option<Found>, String>),
    Progress { done: u64, total: u64 },
    Downloaded(Result<PathBuf, String>),
    Installed(Result<Restart, String>),
}

/// What the application has to do after a click.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateAction {
    /// Remember not to mention this version again.
    Skip(String),
    /// Close the window, then start this.
    Restart(Restart),
}

/// Work that a restart would interrupt.
#[derive(Clone, Copy, Default)]
pub struct OpenSessions {
    pub terminals: usize,
    pub port_forwards: usize,
}

enum Click {
    Install,
    Cancel,
    Page,
    Hide,
    CloseDialog,
    Skip,
    Restart,
}

pub struct Updates {
    tx: Sender<(u64, Event)>,
    rx: Receiver<(u64, Event)>,
    /// Identifies the current task; events of older ones are ignored.
    request: u64,
    task: Option<tokio::task::AbortHandle>,
    phase: Phase,
    found: Option<Found>,
    /// Whether the user asked for the running check.
    manual: bool,
    last_check: Option<Instant>,
    /// The notice was put off until the next check.
    hidden: bool,
    dialog_open: bool,
}

impl Default for Updates {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            request: 0,
            task: None,
            phase: Phase::Idle,
            found: None,
            manual: false,
            last_check: None,
            hidden: false,
            dialog_open: false,
        }
    }
}

impl Updates {
    pub fn dialog_open(&self) -> bool {
        self.dialog_open
    }

    /// Applies finished work and starts the daily check when `automatic` allows it.
    pub fn poll(
        &mut self,
        ctx: &egui::Context,
        runtime: Option<&Runtime>,
        automatic: bool,
        skipped: &str,
    ) {
        while let Ok((request, event)) = self.rx.try_recv() {
            if request == self.request {
                self.apply(ctx, runtime, event, skipped);
            }
        }
        let due = self
            .last_check
            .is_none_or(|last| last.elapsed() >= CHECK_INTERVAL);
        if automatic && due && !self.dialog_open && self.can_check() {
            self.check(ctx, runtime, false);
        }
    }

    fn can_check(&self) -> bool {
        matches!(
            self.phase,
            Phase::Idle
                | Phase::UpToDate
                | Phase::CheckFailed(_)
                | Phase::Available
                | Phase::Failed(_)
        )
    }

    /// Looks for a newer release. A check the user asked for also shows a skipped version.
    pub fn check(&mut self, ctx: &egui::Context, runtime: Option<&Runtime>, manual: bool) {
        self.last_check = Some(Instant::now());
        self.manual = manual;
        self.phase = Phase::Checking;
        self.run(ctx, runtime, |report| async move {
            let result = async {
                let source = UpdateSource::github()?;
                let Some(release) = source.check(&current_version()).await? else {
                    return Ok(None);
                };
                let target = tokio::task::spawn_blocking(detect_install_target)
                    .await
                    .unwrap_or_default()
                    .filter(|target| source.installable(&release, target));
                Ok(Some(Found { release, target }))
            }
            .await;
            report(Event::Checked(
                result.map_err(|error: kubecraft_core::CoreError| error.to_string()),
            ));
        });
    }

    /// Runs one task on the runtime, replacing the previous one.
    fn run<F>(
        &mut self,
        ctx: &egui::Context,
        runtime: Option<&Runtime>,
        work: impl FnOnce(Box<dyn Fn(Event) + Send + Sync>) -> F,
    ) where
        F: Future<Output = ()> + Send + 'static,
    {
        self.stop_task();
        let Some(runtime) = runtime else {
            self.phase = Phase::Idle;
            return;
        };
        let request = self.request;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let report = Box::new(move |event| {
            let _ = tx.send((request, event));
            ctx.request_repaint();
        });
        self.task = Some(runtime.spawn(work(report)).abort_handle());
    }

    fn stop_task(&mut self) {
        self.request = self.request.wrapping_add(1);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    fn apply(
        &mut self,
        ctx: &egui::Context,
        runtime: Option<&Runtime>,
        event: Event,
        skipped: &str,
    ) {
        match event {
            Event::Checked(Ok(Some(found))) => {
                self.hidden = !self.manual && found.release.version.to_string() == skipped;
                self.dialog_open = self.manual;
                self.found = Some(found);
                self.phase = Phase::Available;
            }
            Event::Checked(Ok(None)) => {
                self.found = None;
                self.phase = Phase::UpToDate;
            }
            Event::Checked(Err(error)) => {
                self.found = None;
                self.phase = Phase::CheckFailed(error);
            }
            Event::Progress { done, total } => self.phase = Phase::Downloading { done, total },
            Event::Downloaded(Ok(package)) => self.install(ctx, runtime, package),
            Event::Installed(Ok(restart)) => {
                self.hidden = false;
                self.phase = Phase::Ready(restart);
            }
            Event::Downloaded(Err(error)) | Event::Installed(Err(error)) => {
                self.hidden = false;
                self.phase = Phase::Failed(error);
            }
        }
    }

    fn installable(&self) -> Option<(Release, InstallTarget)> {
        let found = self.found.as_ref()?;
        Some((found.release.clone(), found.target.clone()?))
    }

    fn download(&mut self, ctx: &egui::Context, runtime: Option<&Runtime>) {
        let Some((release, target)) = self.installable() else {
            return;
        };
        self.phase = Phase::Downloading { done: 0, total: 0 };
        self.run(ctx, runtime, |report| async move {
            let shown = AtomicU64::new(u64::MAX);
            let progress = |done: u64, total: u64| {
                let percent = done * 100 / total.max(1);
                if shown.swap(percent, Ordering::Relaxed) != percent {
                    report(Event::Progress { done, total });
                }
            };
            let result = match UpdateSource::github() {
                Ok(source) => source.download(&release, &target, progress).await,
                Err(error) => Err(error),
            };
            report(Event::Downloaded(result.map_err(|error| error.to_string())));
        });
    }

    fn install(&mut self, ctx: &egui::Context, runtime: Option<&Runtime>, package: PathBuf) {
        let Some((_, target)) = self.installable() else {
            return;
        };
        self.phase = Phase::Installing;
        self.run(ctx, runtime, |report| async move {
            let result = install(&target, &package).await;
            report(Event::Installed(result.map_err(|error| error.to_string())));
        });
    }

    fn click(
        &mut self,
        ctx: &egui::Context,
        runtime: Option<&Runtime>,
        click: Click,
    ) -> Option<UpdateAction> {
        match click {
            Click::Install => self.download(ctx, runtime),
            Click::Cancel => {
                self.stop_task();
                self.phase = Phase::Available;
            }
            Click::Page => {
                if let Some(found) = &self.found {
                    ctx.open_url(egui::OpenUrl::new_tab(found.release.page_url()));
                }
            }
            Click::Hide => {
                self.hidden = true;
                self.dialog_open = false;
            }
            Click::CloseDialog => self.dialog_open = false,
            Click::Skip => {
                self.hidden = true;
                self.dialog_open = false;
                return self
                    .found
                    .as_ref()
                    .map(|found| UpdateAction::Skip(found.release.version.to_string()));
            }
            Click::Restart => {
                if let Phase::Ready(restart) = &self.phase {
                    return Some(UpdateAction::Restart(restart.clone()));
                }
            }
        }
        None
    }

    fn headline(&self, found: &Found) -> Option<String> {
        let version = &found.release.version;
        Some(match &self.phase {
            Phase::Available => with_version("update-available", version),
            Phase::Downloading { .. } => with_version("update-downloading", version),
            Phase::Installing => with_version("update-installing", version),
            Phase::Ready(restart) if restart.installs() => {
                with_version("update-ready-to-install", version)
            }
            Phase::Ready(_) => with_version("update-installed", version),
            Phase::Failed(_) => with_version("update-failed", version),
            Phase::Idle | Phase::Checking | Phase::UpToDate | Phase::CheckFailed(_) => return None,
        })
    }

    /// The bar below the top bar that says an update exists.
    pub fn notice(&mut self, ui: &mut egui::Ui, p: &Palette) {
        if self.hidden || self.dialog_open {
            return;
        }
        let Some(headline) = self.found.as_ref().and_then(|found| self.headline(found)) else {
            return;
        };
        let busy = matches!(self.phase, Phase::Downloading { .. } | Phase::Installing);
        egui::Panel::top("update-notice")
            .frame(
                Frame::new()
                    .fill(p.content_bg)
                    .stroke(Stroke::new(1.0, p.border))
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(widgets::with_emoji(emoji::REFRESH, &headline))
                            .color(p.text_accent),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let view = widgets::button(
                            p,
                            ButtonKind::Primary,
                            emoji::DETAILS,
                            &t("update-view"),
                        );
                        if ui.add(view).clicked() {
                            self.dialog_open = true;
                        }
                        if !busy && ui.button(t("update-later")).clicked() {
                            self.hidden = true;
                        }
                    });
                });
            });
    }

    /// The dialog with the release notes, the progress and the choices.
    pub fn dialog(
        &mut self,
        ctx: &egui::Context,
        p: &Palette,
        runtime: Option<&Runtime>,
        sessions: OpenSessions,
    ) -> Option<UpdateAction> {
        if !self.dialog_open {
            return None;
        }
        let headline = self.found.as_ref().and_then(|found| self.headline(found));
        let (Some(found), Some(headline)) = (self.found.as_ref(), headline) else {
            self.dialog_open = false;
            return None;
        };
        let mut click = None;
        let width = 520.0_f32.min(ctx.content_rect().width() - 48.0);
        let escape = widgets::dialog(
            ctx,
            p,
            "update-dialog",
            emoji::REFRESH,
            &headline,
            width,
            |ui| {
                widgets::note(
                    ui,
                    p,
                    &with_version("update-current-version", &current_version()),
                );
                ui.add_space(6.0);
                click = self.dialog_body(ui, p, found, sessions);
            },
        );
        if escape && click.is_none() {
            click = Some(Click::CloseDialog);
        }
        click.and_then(|click| self.click(ctx, runtime, click))
    }

    fn dialog_body(
        &self,
        ui: &mut egui::Ui,
        p: &Palette,
        found: &Found,
        sessions: OpenSessions,
    ) -> Option<Click> {
        let primary =
            |emoji: &str, key: &str| widgets::button(p, ButtonKind::Primary, emoji, &t(key));
        match &self.phase {
            Phase::Downloading { done, total } => {
                let share = *done as f32 / (*total).max(1) as f32;
                ui.scope(|ui| {
                    ui.visuals_mut().extreme_bg_color = p.slider_track;
                    ui.add(
                        egui::ProgressBar::new(share)
                            .desired_height(8.0)
                            .fill(p.primary_fill),
                    );
                });
                ui.label(
                    RichText::new(kubecraft_l10n::text_with_args(
                        "update-progress",
                        &[("done", megabytes(*done)), ("total", megabytes(*total))],
                    ))
                    .color(p.text_primary),
                );
                widgets::note(ui, p, &t("update-verified-help"));
                actions(ui, |ui| {
                    if ui.button(t("cancel")).clicked() {
                        return Some(Click::Cancel);
                    }
                    ui.button(t("update-background"))
                        .clicked()
                        .then_some(Click::CloseDialog)
                })
            }
            Phase::Installing => {
                widgets::loading(ui, p, &t("update-installing-help"));
                actions(ui, |ui| {
                    ui.button(t("update-background"))
                        .clicked()
                        .then_some(Click::CloseDialog)
                })
            }
            Phase::Ready(restart) => {
                let help = if restart.installs() {
                    "update-ready-to-install-help"
                } else {
                    "update-installed-help"
                };
                ui.label(RichText::new(t(help)).color(p.text_primary));
                if sessions.terminals + sessions.port_forwards > 0 {
                    let warning = kubecraft_l10n::text_with_args_and_numbers(
                        "update-open-sessions",
                        &[],
                        &[
                            ("terminals", sessions.terminals as i64),
                            ("forwards", sessions.port_forwards as i64),
                        ],
                    );
                    ui.add_space(6.0);
                    widgets::message(ui, p, Level::Warning, &warning);
                }
                actions(ui, |ui| {
                    if ui.add(primary(emoji::REFRESH, "update-restart")).clicked() {
                        return Some(Click::Restart);
                    }
                    ui.button(t("update-later"))
                        .clicked()
                        .then_some(Click::Hide)
                })
            }
            Phase::Failed(error) => {
                egui::ScrollArea::vertical()
                    .max_height(220.0)
                    .show(ui, |ui| {
                        widgets::message(ui, p, Level::Error, error);
                    });
                widgets::note(ui, p, &t("update-failed-help"));
                actions(ui, |ui| {
                    if ui.add(primary(emoji::REFRESH, "retry")).clicked() {
                        return Some(Click::Install);
                    }
                    if ui.button(t("update-open-page")).clicked() {
                        return Some(Click::Page);
                    }
                    ui.button(t("update-later"))
                        .clicked()
                        .then_some(Click::Hide)
                })
            }
            _ => {
                release_notes(ui, p, &found.release.notes);
                ui.add_space(6.0);
                let help = match &found.target {
                    None => "update-manual-help",
                    Some(target) if target.needs_authorization() => "update-authorization-help",
                    Some(_) => "update-verified-help",
                };
                widgets::note(ui, p, &t(help));
                actions(ui, |ui| {
                    if found.target.is_some() {
                        if ui.add(primary(emoji::SAVE, "update-install")).clicked() {
                            return Some(Click::Install);
                        }
                    } else if ui
                        .add(primary(emoji::OPEN_FILE, "update-open-page"))
                        .clicked()
                    {
                        return Some(Click::Page);
                    }
                    if ui.button(t("update-later")).clicked() {
                        return Some(Click::Hide);
                    }
                    ui.button(t("update-skip")).clicked().then_some(Click::Skip)
                })
            }
        }
    }

    /// The check button of the settings and what the last check found. Returns whether a check
    /// was asked for.
    pub fn settings_ui(&mut self, ui: &mut egui::Ui, p: &Palette) -> bool {
        let mut check = false;
        let status = match &self.phase {
            Phase::Idle => None,
            Phase::Checking => Some(t("update-checking")),
            Phase::UpToDate => Some(with_version("update-up-to-date", &current_version())),
            Phase::CheckFailed(_) => None,
            _ => self.found.as_ref().and_then(|found| self.headline(found)),
        };
        ui.horizontal(|ui| {
            let button = widgets::button(
                p,
                ButtonKind::Default,
                emoji::REFRESH,
                &t("update-check-now"),
            );
            check = ui.add_enabled(self.can_check(), button).clicked();
            if self.headline_visible() && ui.button(t("update-view")).clicked() {
                self.dialog_open = true;
            }
            if let Some(status) = status {
                ui.label(RichText::new(status).color(p.text_primary));
            }
        });
        if let Phase::CheckFailed(error) = &self.phase {
            widgets::message(ui, p, Level::Error, error);
        }
        check
    }

    fn headline_visible(&self) -> bool {
        self.found
            .as_ref()
            .is_some_and(|found| self.headline(found).is_some())
    }
}

/// The buttons that end the dialog, the main one at the far right.
fn actions(
    ui: &mut egui::Ui,
    buttons: impl FnOnce(&mut egui::Ui) -> Option<Click>,
) -> Option<Click> {
    ui.add_space(12.0);
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), widgets::ICON_BUTTON),
        Layout::right_to_left(Align::Center),
        buttons,
    )
    .inner
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / 1_000_000.0)
}

/// Draws the headings and lists that release notes are made of; the rest stays plain text.
fn release_notes(ui: &mut egui::Ui, p: &Palette, notes: &str) {
    egui::ScrollArea::vertical()
        .max_height((ui.ctx().content_rect().height() - 320.0).clamp(80.0, 300.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            for line in notes.lines() {
                let line = line.trim_end();
                if let Some(heading) = line.strip_prefix('#') {
                    let heading = heading.trim_start_matches('#').trim();
                    ui.add_space(4.0);
                    ui.label(RichText::new(heading).strong().color(p.text_accent));
                } else if let Some(item) = line.strip_prefix("- ").or(line.strip_prefix("* ")) {
                    ui.label(RichText::new(format!("•  {item}")).color(p.text_primary));
                } else if !line.is_empty() {
                    ui.label(RichText::new(line).color(p.text_primary));
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(version: &str) -> Found {
        Found {
            release: Release::for_tests(version, "### Added\n- Updates"),
            target: Some(InstallTarget::Deb),
        }
    }

    fn check_result(updates: &mut Updates, version: &str, skipped: &str) {
        updates.apply(
            &egui::Context::default(),
            None,
            Event::Checked(Ok(Some(found(version)))),
            skipped,
        );
    }

    /// Button and label names of one frame.
    fn names(mut draw: impl FnMut(&mut egui::Ui)) -> Vec<String> {
        assert!(kubecraft_l10n::set_language("en"));
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut names = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), &mut draw);
            output.textures_delta.clear();
            names = output
                .platform_output
                .accesskit_update
                .map(|update| {
                    update
                        .nodes
                        .iter()
                        .filter_map(|(_, node)| node.label().or(node.value()).map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
        }
        names
    }

    fn dialog_names(updates: &mut Updates, sessions: OpenSessions) -> Vec<String> {
        names(|ui| {
            let p = Palette::of(true);
            assert_eq!(updates.dialog(ui.ctx(), &p, None, sessions), None);
        })
    }

    #[test]
    fn a_skipped_version_is_only_shown_on_request() {
        let mut updates = Updates::default();
        check_result(&mut updates, "9.8.7", "9.8.7");
        assert!(updates.hidden && !updates.dialog_open);
        check_result(&mut updates, "9.8.8", "9.8.7");
        assert!(!updates.hidden && !updates.dialog_open);
        updates.manual = true;
        check_result(&mut updates, "9.8.7", "9.8.7");
        assert!(!updates.hidden && updates.dialog_open);
    }

    #[test]
    fn results_of_a_cancelled_task_are_ignored() {
        let ctx = egui::Context::default();
        let mut updates = Updates::default();
        check_result(&mut updates, "9.8.7", "");
        updates.phase = Phase::Downloading { done: 1, total: 2 };
        let stale = updates.request;
        updates.click(&ctx, None, Click::Cancel);
        let _ = updates
            .tx
            .send((stale, Event::Downloaded(Ok(PathBuf::from("package")))));
        updates.poll(&ctx, None, false, "");
        assert!(matches!(updates.phase, Phase::Available));
    }

    #[test]
    fn a_failed_update_allows_another_check_but_a_running_one_does_not() {
        let mut updates = Updates::default();
        let restart = Restart::Executable(PathBuf::from("/usr/bin/kubecraft"));
        for (phase, expected) in [
            (Phase::Failed("no space".to_owned()), true),
            (Phase::Downloading { done: 1, total: 2 }, false),
            (Phase::Installing, false),
            (Phase::Ready(restart), false),
        ] {
            updates.phase = phase;
            assert_eq!(updates.can_check(), expected);
        }
    }

    #[test]
    fn the_dialog_offers_to_install_or_opens_the_release_page() {
        let mut updates = Updates {
            manual: true,
            ..Updates::default()
        };
        check_result(&mut updates, "9.8.7", "");
        let shown = dialog_names(&mut updates, OpenSessions::default());
        for expected in ["Install", "Later", "Skip this version", "Updates"] {
            assert!(
                shown.iter().any(|name| name.contains(expected)),
                "{expected} is missing from {shown:?}"
            );
        }
        if let Some(found) = &mut updates.found {
            found.target = None;
        }
        let shown = dialog_names(&mut updates, OpenSessions::default());
        assert!(shown.iter().any(|name| name.contains("Open release page")));
        assert!(!shown.iter().any(|name| name.ends_with("  Install")));
    }

    #[test]
    fn a_restart_warns_about_open_sessions() {
        let mut updates = Updates {
            manual: true,
            ..Updates::default()
        };
        check_result(&mut updates, "9.8.7", "");
        updates.phase = Phase::Ready(Restart::Executable(PathBuf::from("/usr/bin/kubecraft")));
        let warned = |names: Vec<String>| names.iter().any(|name| name.contains("Restarting"));
        assert!(!warned(dialog_names(&mut updates, OpenSessions::default())));
        let sessions = OpenSessions {
            terminals: 2,
            port_forwards: 1,
        };
        assert!(warned(dialog_names(&mut updates, sessions)));
    }
}
