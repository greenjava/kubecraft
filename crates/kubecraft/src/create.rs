//! Create dialog: a YAML editor, the review of every object, then one result per object.
//! `kubecraft_core::create` resolves, checks and creates; this module runs it on the Tokio
//! runtime and drops answers to requests that no longer matter.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use egui::{Align, Frame, Layout, Margin, RichText, ScrollArea, vec2};
use kubecraft_core::create::{
    self, Check, Failure, Item, MAX_TEXT_BYTES, Need, Outcome, Plan, TEMPLATES,
};
use kubecraft_core::diff::{ObjectDiff, diff_objects};
use tokio::runtime::Runtime;

use crate::review;
use crate::theme::{Palette, text};
use crate::widgets::{self, ButtonKind, Level, emoji};
use crate::yaml_edit;

const EDITOR_ROWS: usize = 18;
/// Share of the window height the list of objects can take above the reviewed object.
const LIST_SHARE: f32 = 0.2;
/// Height of the rest of the review: title, target, summaries, buttons and margins.
const REVIEW_CHROME: f32 = 240.0;

fn t(key: &str) -> String {
    kubecraft_l10n::text(key)
}

fn t_with(key: &str, args: &[(&str, &str)]) -> String {
    let args: Vec<_> = args
        .iter()
        .map(|(name, value)| (*name, (*value).to_owned()))
        .collect();
    kubecraft_l10n::text_with_args(key, &args)
}

fn t_count(key: &str, count: usize) -> String {
    kubecraft_l10n::text_with_args_and_numbers(key, &[], &[("count", count as i64)])
}

/// Where the objects go. It is fixed when the dialog opens.
#[derive(Clone)]
pub struct Target {
    pub context: String,
    /// `None` for the default kubeconfig.
    pub kubeconfig: Option<PathBuf>,
    /// Namespace of the objects that set none.
    pub namespace: String,
    /// Namespaces to choose from.
    pub known_namespaces: Vec<String>,
}

enum Event {
    /// The content of the file to open.
    Read(Result<String, String>),
    Prepared(Result<Plan, String>),
    Progress(usize, Outcome),
    Finished(Vec<Outcome>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Review,
    Creating,
    Done,
}

struct Objects {
    plan: Arc<Plan>,
    outcomes: Vec<Outcome>,
    phase: Phase,
    selected: usize,
    /// Scroll to the selected object in the next frame.
    reveal: bool,
    /// What the object at this position looks like.
    shown: Option<(usize, ObjectDiff)>,
}

impl Objects {
    fn new(plan: Plan) -> Self {
        let outcomes = plan.items.iter().map(Item::initial_outcome).collect();
        let selected = plan.items.iter().position(|item| item.check.blocks());
        Self {
            plan: Arc::new(plan),
            outcomes,
            phase: Phase::Review,
            selected: selected.unwrap_or(0),
            reveal: true,
            shown: None,
        }
    }

    /// How many objects would be sent.
    fn remaining(&self) -> usize {
        self.plan
            .items
            .iter()
            .zip(&self.outcomes)
            .filter(|(item, outcome)| item.can_try(outcome))
            .count()
    }

    fn created(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|outcome| matches!(outcome, Outcome::Created(_)))
            .count()
    }

    fn all_created(&self) -> bool {
        self.created() == self.outcomes.len()
    }
}

#[derive(Default)]
enum Stage {
    #[default]
    Editing,
    /// A file is being read.
    Reading,
    Checking,
    Objects(Objects),
}

struct Session {
    target: Target,
    text: String,
    /// Text that can be dropped without asking: a template, a file or what was created.
    clean: String,
    error: Option<String>,
    added: bool,
    asks_to_close: bool,
    stage: Stage,
}

impl Session {
    fn creating(&self) -> bool {
        matches!(&self.stage, Stage::Objects(objects) if objects.phase == Phase::Creating)
    }

    fn dirty(&self) -> bool {
        self.creating() || (!self.text.trim().is_empty() && self.text != self.clean)
    }

    /// Puts a template or a file into the editor: after the user's own text, or instead of a
    /// text that is not theirs.
    fn insert(&mut self, text: &str) {
        self.error = None;
        self.added = self.dirty();
        if self.added {
            if self.text.len() + text.len() > MAX_TEXT_BYTES {
                self.added = false;
                self.error = Some(too_large());
                return;
            }
            if !self.text.ends_with('\n') {
                self.text.push('\n');
            }
            self.text.push_str("---\n");
            self.text.push_str(text);
        } else {
            self.text = text.to_owned();
            self.clean = text.to_owned();
        }
    }
}

fn too_large() -> String {
    t_with(
        "create-too-large",
        &[("size", &(MAX_TEXT_BYTES / 1024).to_string())],
    )
}

/// Reads a manifest without trusting its announced size.
fn read_manifest(path: &Path) -> Result<String, String> {
    let failed =
        |error: std::io::Error| t_with("create-file-error", &[("error", &error.to_string())]);
    // Opening a pipe would wait for someone to write to it.
    if !std::fs::metadata(path).map_err(failed)?.is_file() {
        return Err(t("create-file-irregular"));
    }
    let mut text = String::new();
    let file = std::fs::File::open(path).map_err(failed)?;
    // It may have been replaced in between.
    if !file.metadata().map_err(failed)?.is_file() {
        return Err(t("create-file-irregular"));
    }
    file.take(MAX_TEXT_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(failed)?;
    if text.len() > MAX_TEXT_BYTES {
        return Err(too_large());
    }
    Ok(text)
}

/// What the user asked for in this frame.
enum Click {
    Open(PathBuf),
    Review,
    Create,
    Back,
    Close,
}

pub struct Creator {
    session: Option<Session>,
    tx: Sender<(u64, Event)>,
    rx: Receiver<(u64, Event)>,
    /// Identifies the current task; events of older ones are ignored.
    request: u64,
    task: Option<tokio::task::AbortHandle>,
}

impl Default for Creator {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            session: None,
            tx,
            rx,
            request: 0,
            task: None,
        }
    }
}

impl Creator {
    pub fn open(&mut self, target: Target) {
        self.close();
        self.session = Some(Session {
            target,
            text: String::new(),
            clean: String::new(),
            error: None,
            added: false,
            asks_to_close: false,
            stage: Stage::Editing,
        });
    }

    /// Closes the dialog and drops its text.
    pub fn close(&mut self) {
        self.cancel();
        self.session = None;
    }

    pub fn is_open(&self) -> bool {
        self.session.is_some()
    }

    /// Whether closing would lose text or interrupt a creation.
    pub fn dirty(&self) -> bool {
        self.session.as_ref().is_some_and(Session::dirty)
    }

    /// What closing would lose: the text, and whether objects are being created.
    pub fn unsaved(&self) -> Option<(String, bool)> {
        let session = self.session.as_ref().filter(|session| session.dirty())?;
        Some((session.text.clone(), session.creating()))
    }

    #[cfg(test)]
    pub fn type_text(&mut self, text: &str) {
        self.session.as_mut().expect("open").text.push_str(text);
    }

    /// Asks before losing the text or interrupting a creation, like
    /// [`yaml_edit::leave_dialog`].
    pub fn leave_dialog(&self, ctx: &egui::Context, p: &Palette) -> Option<bool> {
        if self.session.as_ref().is_some_and(Session::creating) {
            let texts = [
                "create-leave-title",
                "create-leave-prompt",
                "create-leave-stop",
                "create-leave-stay",
            ];
            yaml_edit::question_dialog(ctx, p, texts.map(t))
        } else {
            yaml_edit::leave_dialog(ctx, p)
        }
    }

    /// Drops the question asked before closing, because the app is about to ask its own.
    pub fn stop_asking(&mut self) {
        if let Some(session) = &mut self.session {
            session.asks_to_close = false;
        }
    }

    fn cancel(&mut self) {
        self.request = self.request.wrapping_add(1);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    fn handle(&mut self, request: u64, event: Event) {
        if request != self.request {
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        match (event, &mut session.stage) {
            (Event::Read(content), Stage::Reading) => {
                session.stage = Stage::Editing;
                match content {
                    Ok(text) => session.insert(&text),
                    Err(error) => session.error = Some(error),
                }
            }
            (Event::Prepared(Ok(plan)), Stage::Checking) => {
                session.stage = Stage::Objects(Objects::new(plan));
            }
            (Event::Prepared(Err(error)), Stage::Checking) => {
                session.stage = Stage::Editing;
                session.error = Some(error);
            }
            (Event::Progress(index, outcome), Stage::Objects(objects)) => {
                if let Some(known) = objects.outcomes.get_mut(index) {
                    *known = outcome;
                }
            }
            (Event::Finished(outcomes), Stage::Objects(objects)) => {
                objects.outcomes = outcomes;
                objects.phase = Phase::Done;
                let in_cluster = |outcome: &Outcome| {
                    matches!(
                        outcome,
                        Outcome::Created(_) | Outcome::Failed(Failure::Exists)
                    )
                };
                if objects.outcomes.iter().all(in_cluster) {
                    session.clean.clone_from(&session.text);
                }
            }
            _ => {}
        }
    }

    fn start_reading(&mut self, ctx: &egui::Context, runtime: &Runtime, path: PathBuf) {
        self.cancel();
        let Some(session) = &mut self.session else {
            return;
        };
        session.stage = Stage::Reading;
        let (tx, request, repaint) = (self.tx.clone(), self.request, ctx.clone());
        let task = runtime.spawn_blocking(move || {
            let _ = tx.send((request, Event::Read(read_manifest(&path))));
            repaint.request_repaint();
        });
        self.task = Some(task.abort_handle());
    }

    fn start_review(&mut self, ctx: &egui::Context, runtime: &Runtime) {
        self.cancel();
        let Some(session) = &mut self.session else {
            return;
        };
        session.error = None;
        session.added = false;
        if !create::is_namespace_name(session.target.namespace.trim()) {
            session.error = Some(t("create-namespace-invalid"));
            return;
        }
        let items = match create::parse_objects(&session.text) {
            Ok(items) => items,
            Err(error) => {
                session.error = Some(error.to_string());
                return;
            }
        };
        session.stage = Stage::Checking;
        let target = session.target.clone();
        let (tx, request, repaint) = (self.tx.clone(), self.request, ctx.clone());
        let task = runtime.spawn(async move {
            let plan = create::prepare(
                target.kubeconfig.as_deref(),
                &target.context,
                items,
                target.namespace.trim(),
            )
            .await;
            let plan = plan.map_err(|error| error.to_string());
            let _ = tx.send((request, Event::Prepared(plan)));
            repaint.request_repaint();
        });
        self.task = Some(task.abort_handle());
    }

    fn start_creation(&mut self, ctx: &egui::Context, runtime: &Runtime) {
        let Some(Stage::Objects(objects)) = self.session.as_mut().map(|session| &mut session.stage)
        else {
            return;
        };
        let allowed = match objects.phase {
            Phase::Review => objects.plan.can_create(),
            Phase::Creating => false,
            Phase::Done => objects.remaining() > 0,
        };
        if !allowed {
            return;
        }
        objects.phase = Phase::Creating;
        let (plan, outcomes) = (objects.plan.clone(), objects.outcomes.clone());
        // A running creation was ruled out above, so this never interrupts one.
        self.cancel();
        let (tx, request, repaint) = (self.tx.clone(), self.request, ctx.clone());
        let task = runtime.spawn(async move {
            let outcomes = create::create(&plan, outcomes, |index, outcome| {
                let _ = tx.send((request, Event::Progress(index, outcome.clone())));
                repaint.request_repaint();
            })
            .await;
            let _ = tx.send((request, Event::Finished(outcomes)));
            repaint.request_repaint();
        });
        self.task = Some(task.abort_handle());
    }

    /// Applies finished work and draws the dialog.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        p: &Palette,
        runtime: Option<&Runtime>,
        font_pt: f32,
        line_numbers: bool,
    ) {
        while let Ok((request, event)) = self.rx.try_recv() {
            self.handle(request, event);
        }
        let Some(session) = &mut self.session else {
            return;
        };
        let click = match &mut session.stage {
            Stage::Editing | Stage::Reading | Stage::Checking => {
                editor_ui(ctx, p, session, font_pt, line_numbers)
            }
            Stage::Objects(objects) => objects_ui(ctx, p, &session.target, objects),
        };
        match (click, runtime) {
            (Some(Click::Open(path)), Some(runtime)) => self.start_reading(ctx, runtime, path),
            (Some(Click::Review), Some(runtime)) => self.start_review(ctx, runtime),
            (Some(Click::Create), Some(runtime)) => self.start_creation(ctx, runtime),
            (Some(Click::Back), _) => {
                self.cancel();
                if let Some(session) = &mut self.session {
                    session.stage = Stage::Editing;
                }
            }
            (Some(Click::Close), _) => {
                if self.dirty() {
                    if let Some(session) = &mut self.session {
                        session.asks_to_close = true;
                    }
                } else {
                    self.close();
                }
            }
            _ => {}
        }
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.asks_to_close)
        {
            match self.leave_dialog(ctx, p) {
                Some(true) => self.close(),
                Some(false) => self.stop_asking(),
                None => {}
            }
        }
    }
}

/// The line that says which cluster is about to change.
fn target_ui(ui: &mut egui::Ui, p: &Palette, target: &Target) {
    ui.label(
        RichText::new(t_with("create-target", &[("context", &target.context)]))
            .color(p.text_accent),
    );
}

fn editor_ui(
    ctx: &egui::Context,
    p: &Palette,
    session: &mut Session,
    font_pt: f32,
    line_numbers: bool,
) -> Option<Click> {
    let waiting = match session.stage {
        Stage::Reading => Some("create-reading"),
        Stage::Checking => Some("create-checking"),
        _ => None,
    };
    let mut click = None;
    let mut inserted = None;
    let escape = widgets::dialog(
        ctx,
        p,
        "create-dialog",
        emoji::ADD,
        &t("create-title"),
        review::dialog_width(ctx),
        |ui| {
            target_ui(ui, p, &session.target);
            ui.add_space(6.0);
            ui.add_enabled_ui(waiting.is_none(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    let label =
                        ui.label(RichText::new(t("create-namespace")).color(p.text_primary));
                    ui.add(
                        egui::TextEdit::singleline(&mut session.target.namespace)
                            .desired_width(160.0),
                    )
                    .labelled_by(label.id)
                    .on_hover_text(t("create-namespace-hint"));
                    if !session.target.known_namespaces.is_empty() {
                        ui.menu_button(t("create-namespace-pick"), |ui| {
                            ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                                for namespace in &session.target.known_namespaces {
                                    let picked = session.target.namespace == *namespace;
                                    if widgets::menu_choice(ui, namespace, picked) {
                                        session.target.namespace.clone_from(namespace);
                                    }
                                }
                            });
                        });
                    }
                    ui.add_space(8.0);
                    ui.menu_button(
                        widgets::with_emoji(emoji::DETAILS, &t("create-template")),
                        |ui| {
                            for (kind, template) in TEMPLATES {
                                if widgets::menu_choice(ui, kind, false) {
                                    inserted = Some(*template);
                                }
                            }
                        },
                    );
                    let open = widgets::with_emoji(emoji::OPEN_FILE, &t("create-open-file"));
                    if ui.button(open).clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .set_title(t("create-open-file"))
                            .add_filter("YAML / JSON", &["yaml", "yml", "json"])
                            .pick_file()
                    {
                        click = Some(Click::Open(path));
                    }
                });
                ui.add_space(6.0);
                let hint = t("create-hint");
                crate::app::code_editor_ui(
                    ui,
                    p,
                    "create-editor",
                    &mut session.text,
                    EDITOR_ROWS,
                    font_pt,
                    line_numbers,
                    Some(&hint),
                );
            });
            if let Some(key) = waiting {
                widgets::loading(ui, p, &t(key));
            } else if let Some(error) = &session.error {
                widgets::message(ui, p, Level::Error, error);
            } else if session.added {
                widgets::message(ui, p, Level::Info, &t("create-added"));
            } else {
                widgets::note(ui, p, &t("create-note"));
            }
            buttons(ui, |ui| {
                let ready = waiting.is_none() && !session.text.trim().is_empty();
                let label = t("create-review");
                let review = widgets::button(p, ButtonKind::Primary, emoji::SEARCH, &label);
                if ui.add_enabled(ready, review).clicked() {
                    click = Some(Click::Review);
                }
                let (label, leave) = if waiting.is_some() {
                    ("review-back", Click::Back)
                } else {
                    ("cancel", Click::Close)
                };
                if ui.button(t(label)).clicked() {
                    click = Some(leave);
                }
            });
        },
    );
    if let Some(template) = inserted {
        session.insert(template);
    }
    if escape && click.is_none() {
        click = Some(if waiting.is_some() {
            Click::Back
        } else {
            Click::Close
        });
    }
    click
}

fn buttons(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(12.0);
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), widgets::ICON_BUTTON),
        Layout::right_to_left(Align::Center),
        content,
    );
}

fn objects_ui(
    ctx: &egui::Context,
    p: &Palette,
    target: &Target,
    objects: &mut Objects,
) -> Option<Click> {
    let mut click = None;
    let phase = objects.phase;
    let (id, title) = match phase {
        Phase::Review => ("create-review-dialog", "create-review-title"),
        Phase::Creating | Phase::Done => ("create-result-dialog", "create-result-title"),
    };
    let escape = widgets::dialog(
        ctx,
        p,
        id,
        emoji::DETAILS,
        &t(title),
        review::dialog_width(ctx),
        |ui| {
            target_ui(ui, p, target);
            ui.add_space(6.0);
            list_ui(ui, p, objects);
            ui.add_space(6.0);
            let selected = objects.selected;
            if phase == Phase::Review
                && let Some(item) = objects.plan.items.get(selected)
            {
                let (_, diff) = match objects.shown.take() {
                    Some(shown) if shown.0 == selected => objects.shown.insert(shown),
                    _ => objects.shown.insert((
                        selected,
                        diff_objects(None, &item.object, &review::secret_labels()),
                    )),
                };
                let height = ui.ctx().content_rect().height();
                let max_height = (height * (1.0 - LIST_SHARE) - REVIEW_CHROME).min(height * 0.5);
                ui.push_id(selected, |ui| {
                    review::diff_ui_within(ui, p, diff, max_height);
                });
                ui.add_space(6.0);
            }
            let (level, summary) = summary(objects);
            if phase == Phase::Creating {
                widgets::loading(ui, p, &summary);
            } else {
                widgets::message(ui, p, level, &summary);
            }
            buttons(ui, |ui| actions_ui(ui, p, objects, &mut click));
        },
    );
    if escape && click.is_none() {
        click = match phase {
            Phase::Review => Some(Click::Back),
            Phase::Creating => None,
            Phase::Done => Some(Click::Close),
        };
    }
    click
}

fn actions_ui(ui: &mut egui::Ui, p: &Palette, objects: &Objects, click: &mut Option<Click>) {
    let remaining = objects.remaining();
    match objects.phase {
        Phase::Review => {
            let unchecked = objects
                .plan
                .items
                .iter()
                .any(|item| matches!(item.check, Check::Failed(Failure::Unavailable(_))));
            let key = if unchecked {
                "create-confirm-unchecked"
            } else {
                "create-confirm"
            };
            let label = t_count(key, remaining);
            let confirm = widgets::button(p, ButtonKind::Primary, emoji::ADD, &label);
            if ui.add_enabled(objects.plan.can_create(), confirm).clicked() {
                *click = Some(Click::Create);
            }
            if ui.button(t("review-back")).clicked() {
                *click = Some(Click::Back);
            }
        }
        Phase::Creating => {
            ui.add_enabled(false, egui::Button::new(t("close")));
        }
        Phase::Done => {
            if remaining > 0 {
                let label = t_count("create-retry", remaining);
                let retry = widgets::button(p, ButtonKind::Primary, emoji::REFRESH, &label);
                if ui.add(retry).clicked() {
                    *click = Some(Click::Create);
                }
            }
            if ui.button(t("close")).clicked() {
                *click = Some(Click::Close);
            }
            if !objects.all_created() && ui.button(t("review-back")).clicked() {
                *click = Some(Click::Back);
            }
        }
    }
}

/// The objects in creation order, each with what is known about it.
fn list_ui(ui: &mut egui::Ui, p: &Palette, objects: &mut Objects) {
    let share = if objects.phase == Phase::Review {
        LIST_SHARE
    } else {
        0.55
    };
    let max_height = (ui.ctx().content_rect().height() * share).max(90.0);
    widgets::field_frame(p).show(ui, |ui| {
        ScrollArea::vertical()
            .id_salt("create-objects")
            .max_height(max_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                for (index, (item, outcome)) in
                    objects.plan.items.iter().zip(&objects.outcomes).enumerate()
                {
                    let (mark, color, state) = match objects.phase {
                        Phase::Review => check_text(p, item),
                        Phase::Creating | Phase::Done => outcome_text(p, item, outcome),
                    };
                    let label =
                        RichText::new(widgets::with_emoji(mark, &item_label(item, outcome)))
                            .size(text::DENSE);
                    if objects.phase == Phase::Review {
                        let selected = objects.selected == index;
                        let color = if selected { p.text_on_primary } else { color };
                        let row = ui.selectable_label(selected, label.color(color));
                        if row.clicked() {
                            objects.selected = index;
                        }
                        if selected && std::mem::take(&mut objects.reveal) {
                            row.scroll_to_me(Some(Align::Min));
                        }
                    } else {
                        ui.label(label.color(color));
                    }
                    Frame::new()
                        .inner_margin(Margin {
                            left: 28,
                            right: 0,
                            top: 0,
                            bottom: 5,
                        })
                        .show(ui, |ui| {
                            ui.label(RichText::new(state).size(text::SMALL).color(p.text_primary));
                        });
                }
            });
    });
}

fn item_label(item: &Item, outcome: &Outcome) -> String {
    let name = match outcome {
        Outcome::Created(name) => name.clone(),
        _ if item.generated_name => format!("{}…", item.name),
        _ => item.name.clone(),
    };
    match &item.namespace {
        Some(namespace) => format!("{}: {namespace}/{name}", item.kind),
        None => format!("{}: {name}", item.kind),
    }
}

fn check_text(p: &Palette, item: &Item) -> (&'static str, egui::Color32, String) {
    match &item.check {
        Check::Accepted => (emoji::SUCCESS, p.color_success, t("create-check-accepted")),
        Check::Waits(need) => (
            emoji::PENDING,
            p.color_info,
            need_text("create-waits", need),
        ),
        Check::Failed(failure) if item.check.blocks() => {
            (emoji::ERROR, p.color_error, failure_text(item, failure))
        }
        Check::Failed(failure) => (emoji::WARNING, p.color_warning, failure_text(item, failure)),
    }
}

fn outcome_text(
    p: &Palette,
    item: &Item,
    outcome: &Outcome,
) -> (&'static str, egui::Color32, String) {
    match outcome {
        Outcome::Created(_) => (emoji::SUCCESS, p.color_success, t("create-created")),
        Outcome::Failed(Failure::Exists) => (
            emoji::WARNING,
            p.color_warning,
            failure_text(item, &Failure::Exists),
        ),
        Outcome::Failed(failure) => (emoji::ERROR, p.color_error, failure_text(item, failure)),
        Outcome::Unknown(message) => {
            let key = if item.generated_name {
                "create-unknown-generated"
            } else {
                "create-unknown"
            };
            (
                emoji::UNKNOWN,
                p.color_warning,
                t_with(key, &[("message", message)]),
            )
        }
        Outcome::NotTried(Some(need)) => (
            emoji::STOPPED,
            p.color_warning,
            need_text("create-not-tried", need),
        ),
        Outcome::NotTried(None) => (emoji::PENDING, p.text_secondary, t("create-not-tried")),
    }
}

fn need_text(key: &str, need: &Need) -> String {
    match need {
        Need::Namespace(name) => t_with(&format!("{key}-namespace"), &[("name", name)]),
        Need::Definition(name) => t_with(&format!("{key}-definition"), &[("name", name)]),
    }
}

fn failure_text(item: &Item, failure: &Failure) -> String {
    match failure {
        Failure::Exists => t("create-failure-exists"),
        Failure::Duplicate => t("create-failure-duplicate"),
        Failure::UnknownKind => {
            let api = item.object.get("apiVersion").and_then(|api| api.as_str());
            t_with(
                "create-failure-unknown-kind",
                &[("kind", &item.kind), ("api", api.unwrap_or_default())],
            )
        }
        Failure::Discovery(message) => t_with("create-failure-discovery", &[("message", message)]),
        Failure::NotCreatable => t("create-failure-not-creatable"),
        Failure::MissingNamespace(name) => {
            t_with("create-failure-missing-namespace", &[("name", name)])
        }
        Failure::Forbidden(message) => {
            let resource = item.permission();
            match &item.namespace {
                Some(namespace) => t_with(
                    "create-failure-forbidden",
                    &[
                        ("resource", &resource),
                        ("namespace", namespace),
                        ("message", message),
                    ],
                ),
                None => t_with(
                    "create-failure-forbidden-cluster",
                    &[("resource", &resource), ("message", message)],
                ),
            }
        }
        Failure::Refused(message) => t_with("create-failure-refused", &[("message", message)]),
        Failure::Unavailable(message) => {
            t_with("create-failure-unavailable", &[("message", message)])
        }
    }
}

fn summary(objects: &Objects) -> (Level, String) {
    let total = objects.outcomes.len();
    let created = objects.created();
    let progress = |key| {
        kubecraft_l10n::text_with_args_and_numbers(
            key,
            &[],
            &[("created", created as i64), ("total", total as i64)],
        )
    };
    match objects.phase {
        Phase::Creating => (Level::Info, progress("create-running")),
        Phase::Done if objects.all_created() => (Level::Success, t_count("create-done", total)),
        Phase::Done => (Level::Warning, progress("create-partial")),
        Phase::Review => {
            let items = &objects.plan.items;
            let blocked = items.iter().filter(|item| item.check.blocks()).count();
            let is_waiting = |item: &Item| matches!(item.check, Check::Waits(_));
            if blocked > 0 {
                (Level::Error, t_count("create-blocked", blocked))
            } else if objects.remaining() == 0 {
                (Level::Warning, t("create-nothing"))
            } else if objects.remaining() < total {
                let existing = total - objects.remaining();
                (Level::Warning, t_count("create-existing", existing))
            } else if items
                .iter()
                .any(|item| matches!(item.check, Check::Failed(_)))
            {
                (Level::Warning, t("create-unchecked"))
            } else if items.iter().any(is_waiting) {
                (Level::Info, t("create-waiting"))
            } else {
                (Level::Success, t("create-ready"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: cfg\n";

    fn opened() -> Creator {
        let mut creator = Creator::default();
        creator.open(Target {
            context: "demo".to_owned(),
            kubeconfig: None,
            namespace: "app".to_owned(),
            known_namespaces: Vec::new(),
        });
        creator
    }

    fn session(creator: &mut Creator) -> &mut Session {
        creator.session.as_mut().expect("open")
    }

    #[test]
    fn only_the_users_own_text_is_worth_a_question() {
        let mut creator = opened();
        assert!(!creator.dirty());
        session(&mut creator).insert("a: 1\n");
        assert!(!creator.dirty());
        session(&mut creator).insert("b: 1\n");
        assert_eq!(session(&mut creator).text, "b: 1\n");
        session(&mut creator).text.push_str("c: 2");
        assert!(creator.dirty());
        session(&mut creator).insert("d: 1\n");
        assert_eq!(session(&mut creator).text, "b: 1\nc: 2\n---\nd: 1\n");
        assert!(creator.dirty());
        session(&mut creator).insert(&"x".repeat(MAX_TEXT_BYTES));
        assert!(session(&mut creator).error.is_some());
        assert!(session(&mut creator).text.ends_with("d: 1\n"));
        creator.close();
        assert!(!creator.dirty());
    }

    #[test]
    fn answers_to_an_older_request_are_ignored() {
        let mut creator = opened();
        session(&mut creator).stage = Stage::Checking;
        let old = creator.request;
        creator.cancel();
        creator.handle(old, Event::Prepared(Err("late".to_owned())));
        assert!(session(&mut creator).error.is_none());
        creator.handle(creator.request, Event::Prepared(Err("now".to_owned())));
        assert_eq!(session(&mut creator).error.as_deref(), Some("now"));
        assert!(matches!(session(&mut creator).stage, Stage::Editing));
    }

    #[test]
    fn a_file_is_read_in_the_background() {
        let runtime = Runtime::new().expect("runtime");
        let ctx = egui::Context::default();
        let file = tempfile();
        std::fs::write(&file, CONFIG).expect("write");
        let mut creator = opened();
        creator.start_reading(&ctx, &runtime, file.clone());
        assert!(matches!(session(&mut creator).stage, Stage::Reading));
        let (request, event) = creator.rx.recv().expect("answer");
        creator.handle(request, event);
        assert_eq!(session(&mut creator).text, CONFIG);
        assert!(matches!(session(&mut creator).stage, Stage::Editing));

        // A file that arrives after the user gave up is dropped.
        creator.start_reading(&ctx, &runtime, file.clone());
        let (request, event) = creator.rx.recv().expect("answer");
        creator.open(creator.session.as_ref().expect("open").target.clone());
        creator.handle(request, event);
        assert_eq!(session(&mut creator).text, "");
        std::fs::remove_file(&file).expect("clean up");
    }

    #[test]
    fn a_running_creation_is_neither_restarted_nor_interrupted() {
        let runtime = Runtime::new().expect("runtime");
        let ctx = egui::Context::default();
        let kubeconfig = tempfile();
        let text = "apiVersion: v1\nkind: Config\nclusters:\n- {name: t, cluster: {server: 'http://127.0.0.1:1'}}\nusers:\n- {name: t, user: {}}\ncontexts:\n- {name: t, context: {cluster: t, user: t}}\n";
        std::fs::write(&kubeconfig, text).expect("write");
        let items = create::parse_objects(CONFIG).expect("objects");
        let plan = runtime.block_on(create::prepare(Some(&kubeconfig), "t", items, "app"));
        let mut plan = plan.unwrap_or_else(|error| panic!("{error}"));
        plan.items[0].check = Check::Accepted;
        let mut creator = opened();
        let mut objects = Objects::new(plan);
        objects.phase = Phase::Creating;
        session(&mut creator).stage = Stage::Objects(objects);
        let request = creator.request;
        creator.start_creation(&ctx, &runtime);
        assert_eq!(creator.request, request, "its answers are still awaited");
        assert!(creator.task.is_none());
        assert_eq!(creator.unsaved(), Some((String::new(), true)));
        std::fs::remove_file(&kubeconfig).expect("clean up");
    }

    fn tempfile() -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("kubecraft-create-{}-{number}", std::process::id()))
    }

    #[test]
    fn files_are_read_within_the_limit() {
        let dir = std::env::temp_dir().join(format!("kubecraft-create-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("directory");
        let file = dir.join("manifest.yaml");
        std::fs::write(&file, CONFIG).expect("write");
        assert_eq!(read_manifest(&file).as_deref(), Ok(CONFIG));
        std::fs::write(&file, "x".repeat(MAX_TEXT_BYTES + 1)).expect("write");
        assert_eq!(read_manifest(&file), Err(too_large()));
        assert!(read_manifest(&dir).is_err());
        assert!(read_manifest(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn every_state_has_a_text_in_both_languages() {
        let p = Palette::of(true);
        let mut item = create::parse_objects(CONFIG).expect("objects").remove(0);
        let message = || "reason".to_owned();
        let failures = [
            Failure::Exists,
            Failure::Duplicate,
            Failure::UnknownKind,
            Failure::Discovery(message()),
            Failure::NotCreatable,
            Failure::MissingNamespace(message()),
            Failure::Forbidden(message()),
            Failure::Refused(message()),
            Failure::Unavailable(message()),
        ];
        let needs = [Need::Namespace(message()), Need::Definition(message())];
        let mut texts = Vec::new();
        for namespace in [None, Some("app".to_owned())] {
            item.namespace = namespace;
            texts.extend(failures.iter().map(|failure| failure_text(&item, failure)));
        }
        for need in needs {
            texts.push(need_text("create-waits", &need));
            texts.push(outcome_text(&p, &item, &Outcome::NotTried(Some(need))).2);
        }
        for outcome in [
            Outcome::NotTried(None),
            Outcome::Created(message()),
            Outcome::Unknown(message()),
        ] {
            texts.push(outcome_text(&p, &item, &outcome).2);
        }
        for text in texts {
            assert!(!text.starts_with("create-"), "{text} has no message");
        }
    }
}
