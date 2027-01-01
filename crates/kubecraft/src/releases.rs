//! Details of a Helm release and the dialogs that change it. `kubecraft_core::helm::release`
//! runs Helm; this module calls it on Tokio's blocking pool and draws the results.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use egui::{Align, Frame, Layout, Margin, RichText, vec2};
use egui_phosphor::regular as ph;
use kubecraft_core::helm::release::{
    Change, ChartCandidate, HelmCommand, InputError, ReleaseError, ReleaseTarget, Revision,
    UpgradeBase, UpgradePreview, UpgradeRequest, find_charts, mask_secrets, split_chart,
};
use tokio::runtime::Runtime;

use crate::app::code_editor_ui;
use crate::details::time_text;
use crate::theme::{Palette, text};
use crate::widgets::{self, ButtonKind, Level, emoji, icon_button};

fn t(key: &str) -> String {
    kubecraft_l10n::text(key)
}

fn t_with(key: &str, args: &[(&str, &str)]) -> String {
    let args: Vec<(&str, String)> = args
        .iter()
        .map(|(name, value)| (*name, (*value).to_owned()))
        .collect();
    kubecraft_l10n::text_with_args(key, &args)
}

/// What the drawer can show of a release, each read by its own Helm command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum View {
    Supplied,
    Computed,
    Manifest,
    Notes,
    History,
}

enum Content {
    Text(String),
    Manifest { plain: String, masked: String },
    History(Vec<Revision>),
}

/// The state of something Helm was asked for.
enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

impl<T> From<Result<T, String>> for Load<T> {
    fn from(result: Result<T, String>) -> Self {
        match result {
            Ok(value) => Self::Ready(value),
            Err(message) => Self::Failed(message),
        }
    }
}

struct Preview {
    found: UpgradePreview,
    masked: String,
}

enum Event {
    Read(View, Result<Content, String>),
    Base(Result<UpgradeBase, String>),
    Charts(Result<Vec<ChartCandidate>, String>),
    Previewed(Result<Preview, ReleaseError>),
    Written(Result<String, ReleaseError>),
}

/// A group of commands that is cancelled, and whose results are dropped, as one.
struct Batch {
    id: u64,
    cancel: Arc<AtomicBool>,
}

impl Batch {
    fn new(id: u64) -> Self {
        Self {
            id,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

struct UpgradeForm {
    base: Load<UpgradeBase>,
    charts: Load<Vec<ChartCandidate>>,
    chart: String,
    version: String,
    values: String,
    preview: Option<Preview>,
}

enum Action {
    Upgrade(Box<UpgradeForm>),
    Rollback { revision: u64, latest: u64 },
    Uninstall,
}

impl Action {
    /// The mark and the keys of the title, the button, the progress and the success texts.
    fn wording(&self) -> (&'static str, [&'static str; 4]) {
        match self {
            Self::Upgrade(_) => (
                emoji::EDIT,
                [
                    "release-upgrade-title",
                    "release-upgrade",
                    "release-running-upgrade",
                    "release-done-upgrade",
                ],
            ),
            Self::Rollback { .. } => (
                emoji::UNDO,
                [
                    "release-rollback-title",
                    "release-rollback",
                    "release-running-rollback",
                    "release-done-rollback",
                ],
            ),
            Self::Uninstall => (
                emoji::DELETE,
                [
                    "release-uninstall-title",
                    "release-uninstall",
                    "release-running-uninstall",
                    "release-done-uninstall",
                ],
            ),
        }
    }
}

#[derive(Debug)]
enum Stage {
    /// Waits for the user: a form, a preview or a confirmation.
    Ask(Option<ReleaseError>),
    Previewing,
    Writing,
    Done(Result<String, ReleaseError>),
}

/// The open dialog. It keeps its own target, so that what it names is what it changes.
struct Dialog {
    target: ReleaseTarget,
    /// The chart name of the release, without its version.
    chart: String,
    action: Action,
    stage: Stage,
    batch: Batch,
}

/// What the user clicked in a dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Click {
    Close,
    Back,
    Preview,
    Run,
    Stop,
}

/// The settings of the application this module needs.
pub struct Setup<'a> {
    pub runtime: Option<&'a Runtime>,
    pub binary: &'a str,
    pub timezone: &'a str,
    pub editor_font: f32,
    pub line_numbers: bool,
}

pub struct Releases {
    tx: Sender<(u64, Event)>,
    rx: Receiver<(u64, Event)>,
    next_id: u64,
    target: Option<ReleaseTarget>,
    reads: Batch,
    view: View,
    views: HashMap<View, Load<Content>>,
    show_secrets: bool,
    dialog: Option<Dialog>,
}

impl Default for Releases {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            next_id: 1,
            target: None,
            reads: Batch::new(0),
            view: View::Supplied,
            views: HashMap::new(),
            show_secrets: false,
            dialog: None,
        }
    }
}

impl Releases {
    /// Applies finished work. Returns whether the list of releases has to be read again.
    pub fn poll(&mut self) -> bool {
        let mut reload = false;
        while let Ok((id, event)) = self.rx.try_recv() {
            if id == self.reads.id {
                if let Event::Read(view, result) = event {
                    self.views.insert(view, result.into());
                }
            } else if let Some(dialog) = self.dialog.as_mut().filter(|one| one.batch.id == id) {
                reload |= dialog.apply(event);
            }
        }
        if reload {
            self.forget();
        }
        reload
    }

    /// The drawer is closed: the next one reads the release again.
    pub fn close(&mut self) {
        if self.target.is_some() {
            self.forget();
        }
    }

    /// Drops what was read, which also hides Secrets again.
    fn forget(&mut self) {
        self.reads = self.batch();
        self.views.clear();
        self.show_secrets = false;
        self.target = None;
    }

    fn batch(&mut self) -> Batch {
        let id = self.next_id;
        self.next_id += 1;
        Batch::new(id)
    }

    fn select(&mut self, target: &ReleaseTarget) {
        if self.target.as_ref() != Some(target) {
            self.forget();
            self.target = Some(target.clone());
        }
    }

    /// The drawer of the selected release. Returns whether it was closed.
    pub fn details_ui(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        setup: &Setup<'_>,
        target: &ReleaseTarget,
        chart: &str,
    ) -> bool {
        self.select(target);
        let mut close = false;
        let mut ask = None;
        ui.set_min_size(ui.available_size());
        Frame::new()
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(crate::nav::emoji("nav-releases"))
                            .size(text::TITLE)
                            .color(p.primary),
                    );
                    let name_width = ui.available_width() - widgets::ICON_BUTTON - 8.0;
                    ui.allocate_ui_with_layout(
                        vec2(name_width.max(80.0), 36.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.add(
                                egui::Label::new(
                                    RichText::new(target.name.as_str()).color(p.text_accent),
                                )
                                .truncate(),
                            )
                            .on_hover_text(target.name.as_str());
                            widgets::note(ui, p, &format!("{} · {chart}", target.namespace));
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        close =
                            icon_button(ui, p, ph::X, &t("close-details"), true, false).clicked();
                    });
                });
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    let upgrade =
                        widgets::button(p, ButtonKind::Default, emoji::EDIT, &t("release-upgrade"));
                    if ui.add(upgrade).clicked() {
                        ask = Some(self.upgrade_action(chart));
                    }
                    let uninstall = widgets::button(
                        p,
                        ButtonKind::Default,
                        emoji::DELETE,
                        &t("release-uninstall"),
                    );
                    if ui.add(uninstall).clicked() {
                        ask = Some(Action::Uninstall);
                    }
                });
            });
        Frame::new()
            .fill(p.layout_tabs_bg)
            .inner_margin(Margin::symmetric(16, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    for (view, mark, key) in [
                        (View::Supplied, emoji::EDIT, "release-tab-values"),
                        (View::Manifest, emoji::DETAILS, "release-tab-manifest"),
                        (View::Notes, emoji::LABEL, "release-tab-notes"),
                        (View::History, emoji::UNDO, "release-tab-history"),
                    ] {
                        let active = self.view == view
                            || (view == View::Supplied && self.view == View::Computed);
                        if widgets::segment(ui, p, mark, &t(key), active) && !active {
                            self.view = view;
                        }
                    }
                });
            });
        self.ensure_read(ui.ctx(), setup, target);
        Frame::new().inner_margin(Margin::same(16)).show(ui, |ui| {
            if let Some(rollback) = self.view_ui(ui, p, setup) {
                ask = Some(rollback);
            }
        });
        if let Some(action) = ask {
            self.open(ui.ctx(), setup, target.clone(), chart, action);
        }
        close
    }

    fn upgrade_action(&self, chart: &str) -> Action {
        Action::Upgrade(Box::new(UpgradeForm {
            base: Load::Loading,
            charts: Load::Loading,
            // Never filled in: Helm does not know where the chart came from.
            chart: String::new(),
            version: split_chart(chart)
                .map(|(_, version)| version.to_owned())
                .unwrap_or_default(),
            values: String::new(),
            preview: None,
        }))
    }

    /// Reads the shown view once; a failure waits for the user to retry.
    fn ensure_read(&mut self, ctx: &egui::Context, setup: &Setup<'_>, target: &ReleaseTarget) {
        let view = self.view;
        if self.views.contains_key(&view) || setup.runtime.is_none() {
            return;
        }
        self.views.insert(view, Load::Loading);
        let target = target.clone();
        run(&self.tx, &self.reads, ctx, setup, move |helm| {
            let text = |result: Result<String, _>| result.map(Content::Text);
            let content = match view {
                View::Supplied => text(target.values(helm, false)),
                View::Computed => text(target.values(helm, true)),
                View::Manifest => target.manifest(helm).map(|plain| Content::Manifest {
                    masked: mask_secrets(&plain),
                    plain,
                }),
                View::Notes => text(target.notes(helm)),
                View::History => target.history(helm).map(Content::History),
            };
            Event::Read(view, content.map_err(|error| error.to_string()))
        });
    }

    /// Draws the current view. Returns the rollback that was asked for.
    fn view_ui(&mut self, ui: &mut egui::Ui, p: &Palette, setup: &Setup<'_>) -> Option<Action> {
        if matches!(self.view, View::Supplied | View::Computed) {
            ui.horizontal_wrapped(|ui| {
                for (view, mark, key) in [
                    (View::Supplied, emoji::EDIT, "release-values-supplied"),
                    (View::Computed, emoji::DETAILS, "release-values-computed"),
                ] {
                    if widgets::segment(ui, p, mark, &t(key), self.view == view) {
                        self.view = view;
                    }
                }
            });
            widgets::note(
                ui,
                p,
                &t(if self.view == View::Supplied {
                    "release-values-supplied-help"
                } else {
                    "release-values-computed-help"
                }),
            );
            widgets::note(ui, p, &t("release-values-warning"));
            ui.add_space(6.0);
        }
        let mut retry = false;
        let mut action = None;
        match self.views.get(&self.view) {
            None | Some(Load::Loading) => widgets::loading(ui, p, &t("release-loading")),
            Some(Load::Failed(message)) => {
                retry = widgets::banner(
                    ui,
                    p,
                    Level::Error,
                    &t("release-read-failed"),
                    message,
                    |ui| ui.button(t("release-retry")).clicked(),
                );
            }
            Some(Load::Ready(Content::Text(value))) => text_ui(ui, p, "release-text", value),
            Some(Load::Ready(Content::Manifest { plain, masked })) => {
                let (note, toggle) = if self.show_secrets {
                    (None, "release-secrets-hide")
                } else {
                    (Some("release-secrets-hidden"), "release-secrets-show")
                };
                if let Some(note) = note {
                    widgets::note(ui, p, &t(note));
                }
                if ui
                    .add(widgets::button(
                        p,
                        ButtonKind::Default,
                        emoji::LOCK,
                        &t(toggle),
                    ))
                    .clicked()
                {
                    self.show_secrets = !self.show_secrets;
                }
                ui.add_space(6.0);
                let shown = if self.show_secrets { plain } else { masked };
                text_ui(ui, p, "release-manifest", shown);
            }
            Some(Load::Ready(Content::History(revisions))) => {
                action = history_ui(ui, p, revisions, setup.timezone);
            }
        }
        if retry {
            self.views.remove(&self.view);
            ui.ctx().request_repaint();
        }
        action
    }

    fn open(
        &mut self,
        ctx: &egui::Context,
        setup: &Setup<'_>,
        target: ReleaseTarget,
        chart: &str,
        action: Action,
    ) {
        let chart = split_chart(chart).map_or(chart, |(name, _)| name);
        let batch = self.batch();
        if matches!(action, Action::Upgrade(_)) {
            let base = target.clone();
            run(&self.tx, &batch, ctx, setup, move |helm| {
                Event::Base(base.upgrade_base(helm).map_err(|error| error.to_string()))
            });
            let name = chart.to_owned();
            let kubeconfig = target.kubeconfig.clone();
            run(&self.tx, &batch, ctx, setup, move |helm| {
                Event::Charts(
                    find_charts(kubeconfig.as_deref(), helm, &name)
                        .map_err(|error| error.to_string()),
                )
            });
        }
        self.dialog = Some(Dialog {
            target,
            chart: chart.to_owned(),
            action,
            stage: Stage::Ask(None),
            batch,
        });
    }

    /// The open dialog, if any.
    pub fn dialog_ui(&mut self, ctx: &egui::Context, p: &Palette, setup: &Setup<'_>) {
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        let mut click = None;
        let (mark, [title, ..]) = dialog.action.wording();
        let wide = matches!(dialog.action, Action::Upgrade(_));
        let width = if wide { 720.0_f32 } else { 460.0 }.min(ctx.content_rect().width() - 48.0);
        let escape = widgets::dialog(ctx, p, "release-dialog", mark, &t(title), width, |ui| {
            click = dialog.ui(ui, p, setup);
        });
        if escape && click.is_none() {
            click = dialog.escape();
        }
        if let Some(click) = click {
            self.click(ctx, setup, click);
        }
    }

    fn click(&mut self, ctx: &egui::Context, setup: &Setup<'_>, click: Click) {
        let batch = self.batch();
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        match click {
            Click::Close => self.dialog = None,
            Click::Back => {
                // Also drops a preview that is still running.
                dialog.batch = batch;
                dialog.stage = Stage::Ask(None);
                if let Action::Upgrade(form) = &mut dialog.action {
                    form.preview = None;
                }
            }
            Click::Stop => dialog.batch.cancel.store(true, Ordering::Relaxed),
            Click::Preview => {
                if let Some(request) = dialog.request() {
                    dialog.batch = batch;
                    dialog.stage = Stage::Previewing;
                    let target = dialog.target.clone();
                    run(&self.tx, &dialog.batch, ctx, setup, move |helm| {
                        Event::Previewed(target.preview_upgrade(helm, &request).map(|found| {
                            Preview {
                                masked: mask_secrets(&found.manifest),
                                found,
                            }
                        }))
                    });
                }
            }
            Click::Run => {
                let target = dialog.target.clone();
                let request = dialog.request();
                let rollback = match &dialog.action {
                    Action::Rollback { revision, latest } => Some((*revision, *latest)),
                    Action::Upgrade(_) if request.is_none() => return,
                    _ => None,
                };
                dialog.batch = batch;
                dialog.stage = Stage::Writing;
                run(&self.tx, &dialog.batch, ctx, setup, move |helm| {
                    Event::Written(match (request, rollback) {
                        (Some(request), _) => target.upgrade(helm, &request),
                        (None, Some((revision, latest))) => target.rollback(helm, revision, latest),
                        (None, None) => target.uninstall(helm),
                    })
                });
            }
        }
    }
}

/// Runs `work` on the blocking pool and sends what it returns with the id of its batch.
fn run(
    tx: &Sender<(u64, Event)>,
    batch: &Batch,
    ctx: &egui::Context,
    setup: &Setup<'_>,
    work: impl FnOnce(HelmCommand<'_>) -> Event + Send + 'static,
) {
    let Some(runtime) = setup.runtime else {
        return;
    };
    let (tx, ctx, id) = (tx.clone(), ctx.clone(), batch.id);
    let cancel = Arc::clone(&batch.cancel);
    let binary = setup.binary.to_owned();
    runtime.spawn_blocking(move || {
        let event = work(HelmCommand {
            binary: &binary,
            cancel: &cancel,
        });
        let _ = tx.send((id, event));
        ctx.request_repaint();
    });
}

impl Dialog {
    /// Applies a result. Returns whether the release may have changed.
    fn apply(&mut self, event: Event) -> bool {
        match (event, &mut self.action) {
            (Event::Base(result), Action::Upgrade(form)) => {
                if let Ok(base) = &result {
                    form.values.clone_from(&base.values);
                }
                form.base = result.into();
            }
            (Event::Charts(result), Action::Upgrade(form)) => form.charts = result.into(),
            (Event::Previewed(Ok(preview)), Action::Upgrade(form)) => {
                form.preview = Some(preview);
                self.stage = Stage::Ask(None);
            }
            (Event::Previewed(Err(error)), _) => self.stage = Stage::Ask(Some(error)),
            (Event::Written(result), _) => {
                self.stage = Stage::Done(result);
                return true;
            }
            _ => {}
        }
        false
    }

    /// What the Escape key does. A running change is only left through its Stop button.
    fn escape(&self) -> Option<Click> {
        match (&self.stage, &self.action) {
            (Stage::Writing, _) => None,
            (Stage::Previewing, _) => Some(Click::Back),
            (Stage::Ask(_), Action::Upgrade(form)) if form.preview.is_some() => Some(Click::Back),
            _ => Some(Click::Close),
        }
    }

    /// The upgrade as the form describes it, once the release was read.
    fn request(&self) -> Option<UpgradeRequest> {
        match &self.action {
            Action::Upgrade(form) => match &form.base {
                Load::Ready(base) => Some(UpgradeRequest {
                    base_revision: base.revision,
                    chart: form.chart.clone(),
                    version: form.version.clone(),
                    values: form.values.clone(),
                }),
                _ => None,
            },
            _ => None,
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, p: &Palette, setup: &Setup<'_>) -> Option<Click> {
        let (mark, [_, confirm, running, done]) = self.action.wording();
        target_ui(ui, p, &self.target);
        ui.add_space(8.0);
        match &self.stage {
            Stage::Previewing => {
                widgets::loading(ui, p, &t("release-preview-loading"));
                ui.add_space(12.0);
                return ui
                    .button(t("release-back"))
                    .clicked()
                    .then_some(Click::Back);
            }
            Stage::Writing => {
                let stopping = self.batch.cancel.load(Ordering::Relaxed);
                let label = if stopping {
                    "release-stopping"
                } else {
                    running
                };
                widgets::loading(ui, p, &t(label));
                widgets::note(ui, p, &t("release-running-help"));
                ui.add_space(12.0);
                let stop =
                    widgets::button(p, ButtonKind::Danger, emoji::STOPPED, &t("release-stop"));
                return ui
                    .add_enabled(!stopping, stop)
                    .clicked()
                    .then_some(Click::Stop);
            }
            Stage::Done(result) => {
                match result {
                    Ok(answer) => {
                        ui.label(
                            RichText::new(widgets::with_emoji(emoji::SUCCESS, &t(done)))
                                .color(p.color_success),
                        );
                        if !matches!(self.action, Action::Uninstall) {
                            widgets::note(ui, p, &t("release-done-help"));
                        }
                        if !answer.is_empty() {
                            ui.label(RichText::new(answer).color(p.text_primary));
                        }
                    }
                    Err(error) => error_ui(ui, p, error, true),
                }
                ui.add_space(12.0);
                return ui.button(t("close")).clicked().then_some(Click::Close);
            }
            Stage::Ask(Some(error)) => {
                error_ui(ui, p, error, false);
                ui.add_space(8.0);
            }
            Stage::Ask(None) => {}
        }
        let (kind, prompt) = match &mut self.action {
            Action::Upgrade(form) => return form.ui(ui, p, setup, &self.chart),
            Action::Rollback { revision, .. } => (
                ButtonKind::Caution,
                t_with(
                    "release-rollback-prompt",
                    &[("revision", &revision.to_string())],
                ),
            ),
            Action::Uninstall => (ButtonKind::Danger, t("release-uninstall-prompt")),
        };
        ui.label(RichText::new(prompt).color(p.text_primary));
        let button = widgets::button(p, kind, mark, &t(confirm));
        match widgets::dialog_actions(ui, button, &t("cancel")) {
            (true, _) => Some(Click::Run),
            (_, true) => Some(Click::Close),
            _ => None,
        }
    }
}

impl UpgradeForm {
    fn ui(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        setup: &Setup<'_>,
        chart: &str,
    ) -> Option<Click> {
        if let Some(preview) = &self.preview {
            scroll_ui(ui, |ui| preview_ui(ui, p, preview, chart));
            let button = widgets::button(p, ButtonKind::Caution, emoji::RUN, &t("release-upgrade"));
            return match widgets::dialog_actions(ui, button, &t("release-back")) {
                (true, _) => Some(Click::Run),
                (_, true) => Some(Click::Back),
                _ => None,
            };
        }
        let ready = match &self.base {
            Load::Loading => {
                widgets::loading(ui, p, &t("release-loading"));
                false
            }
            Load::Failed(message) => {
                widgets::banner(
                    ui,
                    p,
                    Level::Error,
                    &t("release-read-failed"),
                    message,
                    |_| (),
                );
                false
            }
            Load::Ready(_) => true,
        };
        if ready {
            scroll_ui(ui, |ui| {
                let source =
                    ui.label(RichText::new(t("release-chart-source")).color(p.text_primary));
                ui.add(
                    egui::TextEdit::singleline(&mut self.chart)
                        .hint_text(t("release-chart-source-hint"))
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(source.id);
                widgets::note(
                    ui,
                    p,
                    &t_with("release-chart-source-help", &[("chart", chart)]),
                );
                self.suggestions_ui(ui, p);
                ui.add_space(6.0);
                let version =
                    ui.label(RichText::new(t("release-chart-version")).color(p.text_primary));
                ui.add(egui::TextEdit::singleline(&mut self.version).desired_width(200.0))
                    .labelled_by(version.id);
                ui.add_space(6.0);
                ui.label(RichText::new(t("release-values-edit")).color(p.text_primary));
                widgets::note(ui, p, &t("release-values-edit-help"));
                code_editor_ui(
                    ui,
                    p,
                    "release-values",
                    &mut self.values,
                    12,
                    setup.editor_font,
                    setup.line_numbers,
                    None,
                );
            });
        }
        let button = widgets::button(p, ButtonKind::Primary, emoji::SEARCH, &t("release-preview"));
        let confirm = |ui: &mut egui::Ui| ui.add_enabled(ready, button);
        match widgets::dialog_actions(ui, confirm, &t("cancel")) {
            (true, _) => Some(Click::Preview),
            (_, true) => Some(Click::Close),
            _ => None,
        }
    }

    fn suggestions_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        match &self.charts {
            Load::Loading => widgets::loading(ui, p, &t("release-loading")),
            Load::Failed(message) => {
                widgets::message(ui, p, Level::Warning, message);
            }
            Load::Ready(found) if found.is_empty() => {
                widgets::note(ui, p, &t("release-chart-none"));
            }
            Load::Ready(found) => {
                ui.menu_button(t("release-chart-suggestions"), |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(260.0)
                        .show(ui, |ui| {
                            for one in found {
                                let current =
                                    one.source == self.chart && one.version == self.version;
                                let label = format!("{} {}", one.source, one.version);
                                if widgets::menu_choice(ui, &label, current) {
                                    self.chart.clone_from(&one.source);
                                    self.version.clone_from(&one.version);
                                }
                            }
                        });
                });
            }
        }
    }
}

/// Scrolls what does not fit, so that the buttons below stay in the window.
fn scroll_ui(ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui)) {
    /// The buttons and the margins of the dialog.
    const RESERVED: f32 = 130.0;
    let height = ui.ctx().content_rect().height() - ui.min_rect().height() - RESERVED;
    egui::ScrollArea::vertical()
        .id_salt("release-body")
        .max_height(height.max(120.0))
        .show(ui, body);
}

/// The release, namespace and context every dialog names.
fn target_ui(ui: &mut egui::Ui, p: &Palette, target: &ReleaseTarget) {
    egui::Grid::new("release-target")
        .num_columns(2)
        .spacing([18.0, 2.0])
        .show(ui, |ui| {
            for (key, value) in [
                ("release-field-name", &target.name),
                ("release-field-namespace", &target.namespace),
                ("release-field-context", &target.context),
            ] {
                ui.label(RichText::new(t(key)).color(p.text_primary));
                ui.label(RichText::new(value).color(p.text_accent));
                ui.end_row();
            }
        });
}

fn preview_ui(ui: &mut egui::Ui, p: &Palette, preview: &Preview, chart: &str) {
    let found = &preview.found;
    ui.label(
        RichText::new(t_with(
            "release-preview-title",
            &[
                ("chart", &found.chart_name),
                ("version", &found.chart_version),
            ],
        ))
        .color(p.text_primary),
    );
    if !found.chart_name.is_empty() && found.chart_name != chart {
        widgets::message(
            ui,
            p,
            Level::Warning,
            &t_with(
                "release-preview-other-chart",
                &[("found", &found.chart_name), ("current", chart)],
            ),
        );
    }
    ui.add_space(6.0);
    widgets::section_title(ui, p, emoji::DETAILS, &t("release-preview-changes"));
    if found.changes.is_empty() {
        widgets::note(ui, p, &t("release-preview-no-changes"));
    }
    egui::ScrollArea::vertical()
        .id_salt("release-changes")
        .max_height(130.0)
        .show(ui, |ui| {
            for one in &found.changes {
                let (mark, key, color) = match one.change {
                    Change::Added => (emoji::ADD, "release-change-added", p.color_success),
                    Change::Changed => (emoji::EDIT, "release-change-changed", p.color_warning),
                    Change::Removed => (emoji::DELETE, "release-change-removed", p.color_error),
                };
                let label = t_with(key, &[("resource", &one.resource)]);
                ui.label(
                    RichText::new(widgets::with_emoji(mark, &label))
                        .size(text::DENSE)
                        .color(color),
                );
            }
        });
    ui.add_space(6.0);
    widgets::section_title(ui, p, emoji::LOCK, &t("release-preview-manifest"));
    widgets::note(ui, p, &t("release-secrets-hidden"));
    ui.allocate_ui(vec2(ui.available_width(), 260.0), |ui| {
        text_ui(ui, p, "release-preview", &preview.masked);
    });
}

/// Text that can only be read and copied. Only the visible lines are laid out.
fn text_ui(ui: &mut egui::Ui, p: &Palette, id: &str, value: &str) {
    if value.trim().is_empty() {
        widgets::empty_state(ui, p, emoji::DETAILS, &t("release-empty"));
        return;
    }
    if ui.button(t("release-copy")).clicked() {
        ui.ctx().copy_text(value.to_owned());
    }
    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
    widgets::field_frame(p).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        egui::ScrollArea::both()
            .id_salt(id)
            .auto_shrink([false, true])
            .show_rows(ui, row_height, value.lines().count(), |ui, range| {
                for line in value.lines().skip(range.start).take(range.len()) {
                    ui.add(
                        egui::Label::new(RichText::new(line).monospace().color(p.text_primary))
                            .extend(),
                    );
                }
            });
    });
}

fn history_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    revisions: &[Revision],
    timezone: &str,
) -> Option<Action> {
    let latest = revisions.first()?.revision;
    let mut action = None;
    egui::ScrollArea::vertical()
        .id_salt("release-history")
        .show(ui, |ui| {
            for one in revisions {
                widgets::inset_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let number = one.revision.to_string();
                        ui.label(
                            RichText::new(t_with("release-revision", &[("revision", &number)]))
                                .color(p.text_accent),
                        );
                        ui.label(RichText::new(&one.status).color(p.text_primary));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if one.revision == latest {
                                widgets::note(ui, p, &t("release-current"));
                                return;
                            }
                            let button = widgets::button(
                                p,
                                ButtonKind::Default,
                                emoji::UNDO,
                                &t("release-rollback"),
                            );
                            if ui.add(button).clicked() {
                                action = Some(Action::Rollback {
                                    revision: one.revision,
                                    latest,
                                });
                            }
                        });
                    });
                    widgets::note(
                        ui,
                        p,
                        &format!("{} · {}", one.chart, time_text(&one.updated, timezone)),
                    );
                    if !one.description.is_empty() {
                        ui.label(
                            RichText::new(&one.description)
                                .size(text::DENSE)
                                .color(p.text_primary),
                        );
                    }
                });
                ui.add_space(6.0);
            }
        });
    action
}

/// `written` tells a change from a preview, which cannot leave anything behind.
fn error_ui(ui: &mut egui::Ui, p: &Palette, error: &ReleaseError, written: bool) {
    let (level, title, help, detail) = match error {
        ReleaseError::Input(error) => (
            Level::Warning,
            "release-error-input",
            input_text(*error),
            None,
        ),
        ReleaseError::Changed { expected, found } => (
            Level::Warning,
            "release-error-changed",
            t_with(
                "release-error-changed-help",
                &[
                    ("expected", &expected.to_string()),
                    ("found", &found.to_string()),
                ],
            ),
            None,
        ),
        ReleaseError::OtherVersion { expected, found } => (
            Level::Warning,
            "release-error-version",
            t_with(
                "release-error-version-help",
                &[("expected", expected), ("found", found)],
            ),
            None,
        ),
        ReleaseError::Failed(message) if written => (
            Level::Error,
            "release-error-failed",
            t("release-error-failed-help"),
            Some(message),
        ),
        ReleaseError::Failed(message) => {
            (Level::Error, "release-error-preview", message.clone(), None)
        }
        ReleaseError::Uncertain(message) => (
            Level::Error,
            "release-error-uncertain",
            t("release-error-uncertain-help"),
            Some(message),
        ),
    };
    egui::ScrollArea::vertical()
        .id_salt("release-error")
        .max_height(220.0)
        .show(ui, |ui| {
            widgets::banner(ui, p, level, &t(title), &help, |ui| {
                if let Some(detail) = detail {
                    ui.label(
                        RichText::new(detail)
                            .size(text::DENSE)
                            .color(p.text_secondary),
                    );
                }
            });
        });
}

fn input_text(error: InputError) -> String {
    t(match error {
        InputError::Context => "release-input-context",
        InputError::Namespace => "release-input-namespace",
        InputError::Release => "release-input-release",
        InputError::Revision => "release-input-revision",
        InputError::ChartMissing => "release-input-chart-missing",
        InputError::Chart => "release-input-chart",
        InputError::ChartCredentials => "release-input-chart-credentials",
        InputError::ChartQuery => "release-input-chart-query",
        InputError::ChartAmbiguous => "release-input-chart-ambiguous",
        InputError::Version => "release-input-version",
        InputError::Values { line: Some(line) } => {
            return t_with("release-input-values-line", &[("line", &line.to_string())]);
        }
        InputError::Values { line: None } => "release-input-values",
        InputError::ValuesTooLarge => "release-input-values-large",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETUP: Setup<'static> = Setup {
        runtime: None,
        binary: "helm",
        timezone: "UTC",
        editor_font: 13.0,
        line_numbers: false,
    };

    fn target() -> ReleaseTarget {
        ReleaseTarget {
            kubeconfig: None,
            context: "staging".to_owned(),
            namespace: "shop".to_owned(),
            name: "api".to_owned(),
        }
    }

    /// Every text of one frame.
    fn names(mut draw: impl FnMut(&mut egui::Ui)) -> String {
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
        names.join("\n")
    }

    fn opened(action: Action) -> Releases {
        let mut releases = Releases::default();
        releases.open(
            &egui::Context::default(),
            &SETUP,
            target(),
            "api-1.1.0",
            action,
        );
        releases
    }

    fn shown(releases: &mut Releases) -> String {
        names(|ui| releases.dialog_ui(ui.ctx(), &Palette::of(true), &SETUP))
    }

    fn send(releases: &mut Releases, event: Event) -> bool {
        let id = releases.dialog.as_ref().map_or(0, |one| one.batch.id);
        let _ = releases.tx.send((id, event));
        releases.poll()
    }

    fn stage(releases: &Releases) -> &Stage {
        &releases.dialog.as_ref().expect("open").stage
    }

    fn upgrade() -> Releases {
        let action = Releases::default().upgrade_action("api-1.1.0");
        let mut releases = opened(action);
        send(
            &mut releases,
            Event::Base(Ok(UpgradeBase {
                revision: 3,
                values: "a: 1\n".to_owned(),
            })),
        );
        releases
    }

    #[test]
    fn confirmations_name_the_release_its_namespace_and_context() {
        for (action, button) in [
            (Action::Uninstall, "Uninstall"),
            (
                Action::Rollback {
                    revision: 2,
                    latest: 3,
                },
                "Roll back",
            ),
        ] {
            let text = shown(&mut opened(action));
            for expected in ["api", "shop", "staging", button, "Cancel"] {
                assert!(text.contains(expected), "{expected} is missing from {text}");
            }
        }
    }

    #[test]
    fn an_upgrade_asks_for_its_source_and_runs_only_after_a_preview() {
        let mut releases = upgrade();
        send(
            &mut releases,
            Event::Charts(Ok(vec![ChartCandidate {
                source: "stable/api".to_owned(),
                version: "1.2.0".to_owned(),
            }])),
        );
        let request = releases.dialog.as_ref().and_then(Dialog::request);
        let request = request.expect("the release was read");
        assert_eq!(
            (request.chart.as_str(), request.version.as_str()),
            ("", "1.1.0")
        );
        assert_eq!(
            (request.base_revision, request.values.as_str()),
            (3, "a: 1\n")
        );
        let text = shown(&mut releases);
        assert!(
            text.contains("Preview") && !text.contains("▶  Upgrade"),
            "{text}"
        );

        releases.click(&egui::Context::default(), &SETUP, Click::Preview);
        assert!(matches!(stage(&releases), Stage::Previewing));
        let manifest = "kind: Secret\ndata: {k: hunter2}\n".to_owned();
        send(
            &mut releases,
            Event::Previewed(Ok(Preview {
                masked: mask_secrets(&manifest),
                found: UpgradePreview {
                    manifest,
                    chart_name: "other".to_owned(),
                    ..UpgradePreview::default()
                },
            })),
        );
        let text = shown(&mut releases);
        assert!(
            text.contains("▶  Upgrade") && text.contains("named other"),
            "{text}"
        );
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[test]
    fn going_back_drops_the_running_preview() {
        let mut releases = upgrade();
        let ctx = egui::Context::default();
        releases.click(&ctx, &SETUP, Click::Preview);
        let batch = &releases.dialog.as_ref().expect("open").batch;
        let (stale, cancel) = (batch.id, Arc::clone(&batch.cancel));
        releases.click(&ctx, &SETUP, Click::Back);
        assert!(cancel.load(Ordering::Relaxed));
        let late = Event::Previewed(Err(ReleaseError::Failed("late".to_owned())));
        let _ = releases.tx.send((stale, late));
        releases.poll();
        assert!(matches!(stage(&releases), Stage::Ask(None)));
    }

    #[test]
    fn a_stopped_change_waits_for_helm_then_says_the_state_is_uncertain() {
        let ctx = egui::Context::default();
        let mut releases = opened(Action::Uninstall);
        releases.click(&ctx, &SETUP, Click::Run);
        releases.click(&ctx, &SETUP, Click::Stop);
        assert!(matches!(stage(&releases), Stage::Writing));
        assert!(shown(&mut releases).contains("Waiting for Helm"));
        let error = ReleaseError::Uncertain("helm command cancelled".to_owned());
        assert!(send(&mut releases, Event::Written(Err(error))));
        assert!(shown(&mut releases).contains("state of the release is uncertain"));
    }

    #[test]
    fn escape_goes_back_to_the_form_but_never_leaves_a_running_change() {
        let mut releases = upgrade();
        let dialog = releases.dialog.as_mut().expect("open");
        assert_eq!(dialog.escape(), Some(Click::Close));
        dialog.stage = Stage::Previewing;
        assert_eq!(dialog.escape(), Some(Click::Back));
        dialog.apply(Event::Previewed(Ok(Preview {
            found: UpgradePreview::default(),
            masked: String::new(),
        })));
        assert_eq!(dialog.escape(), Some(Click::Back));
        dialog.stage = Stage::Writing;
        assert_eq!(dialog.escape(), None);
        dialog.apply(Event::Written(Ok(String::new())));
        assert_eq!(dialog.escape(), Some(Click::Close));
    }

    /// The question of a running drain, asked when the window closes.
    #[test]
    fn a_question_asked_during_a_change_is_on_top() {
        let mut releases = opened(Action::Uninstall);
        releases.dialog.as_mut().expect("dialog").stage = Stage::Writing;
        let ctx = egui::Context::default();
        let p = Palette::of(true);
        let mut top = |asked: bool| {
            for _ in 0..3 {
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    if asked {
                        widgets::dialog(ui.ctx(), &p, "question", "", "", 200.0, |_| ());
                    }
                    releases.dialog_ui(ui.ctx(), &p, &SETUP);
                });
                output.textures_delta.clear();
            }
            ctx.memory(|memory| memory.top_modal_layer())
                .expect("modal")
        };
        let change = top(false);
        let question = top(true);
        assert_ne!(question, change);
        assert_eq!(top(false), change);
        assert_eq!(top(true), question);
    }

    #[test]
    fn another_release_hides_secrets_and_drops_late_results() {
        let mut releases = Releases::default();
        releases.select(&target());
        releases.show_secrets = true;
        let stale = releases.reads.id;
        releases.select(&ReleaseTarget {
            name: "web".to_owned(),
            ..target()
        });
        assert!(!releases.show_secrets);
        let late = Event::Read(View::Notes, Ok(Content::Text("late".to_owned())));
        let _ = releases.tx.send((stale, late));
        releases.poll();
        assert!(releases.views.is_empty());
    }

    #[test]
    fn manifests_hide_secret_data_until_asked() {
        let plain = "kind: Secret\ndata:\n  k: hunter2\n".to_owned();
        let mut releases = Releases {
            view: View::Manifest,
            ..Releases::default()
        };
        releases.select(&target());
        releases.views.insert(
            View::Manifest,
            Load::Ready(Content::Manifest {
                masked: mask_secrets(&plain),
                plain,
            }),
        );
        let p = Palette::of(false);
        let draw = |releases: &mut Releases| {
            names(|ui| {
                releases.details_ui(ui, &p, &SETUP, &target(), "api-1.1.0");
            })
        };
        let text = draw(&mut releases);
        assert!(
            text.contains("Show Secret data") && !text.contains("hunter2"),
            "{text}"
        );
        releases.show_secrets = true;
        assert!(draw(&mut releases).contains("hunter2"));
    }

    #[test]
    fn only_older_revisions_can_be_rolled_back_to() {
        let revision = |revision| Revision {
            revision,
            updated: "2027-01-01T10:00:00Z".to_owned(),
            status: "deployed".to_owned(),
            chart: "api-1.1.0".to_owned(),
            app_version: String::new(),
            description: String::new(),
        };
        let draw = |revisions: &[Revision]| {
            names(|ui| {
                history_ui(ui, &Palette::of(true), revisions, "UTC");
            })
        };
        assert!(!draw(&[revision(1)]).contains("Roll back"));
        let text = draw(&[revision(2), revision(1)]);
        assert_eq!(text.matches("Roll back").count(), 1, "{text}");
    }

    #[test]
    fn every_text_exists_in_every_language() {
        let source = include_str!("releases.rs");
        let keys: Vec<&str> = source
            .split('"')
            .filter(|part| {
                part.starts_with("release-")
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
            })
            // Ids of widgets.
            .filter(|key| {
                !matches!(
                    *key,
                    "release-"
                        | "release-dialog"
                        | "release-text"
                        | "release-manifest"
                        | "release-values"
                        | "release-target"
                        | "release-changes"
                        | "release-history"
                        | "release-error"
                        | "release-body"
                )
            })
            .collect();
        assert!(keys.len() > 60);
        for catalog in [
            include_str!("../../kubecraft-l10n/locales/en/releases.ftl"),
            include_str!("../../kubecraft-l10n/locales/fr/releases.ftl"),
        ] {
            for key in &keys {
                assert!(
                    catalog
                        .lines()
                        .any(|line| line.starts_with(&format!("{key} ="))),
                    "{key} is missing"
                );
            }
        }
    }
}
