//! Actions on the selected rows of a table: the bar below the table, and the dialog that lists
//! the objects, runs the action and shows what became of each. `kubecraft_core::bulk` sends the
//! requests.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use egui::{
    Align, Color32, Frame, Label, Layout, Margin, RichText, ScrollArea, TextWrapMode, vec2,
};
use kubecraft_core::bulk::{self, BulkAction, BulkOutcome, ObjectId};
use kubecraft_core::{ResourceKind, ResourceRow};
use kubecraft_l10n::{text as t, text_with_args, text_with_args_and_numbers};
use tokio::runtime::Runtime;

use crate::table::{Identified, Tables};
use crate::theme::{Palette, text};
use crate::widgets::{self, ButtonKind, Level, emoji};

const WIDTH: f32 = 560.0;
/// Height of an object in the dialog, and of their list.
const ROW: f32 = 22.0;
const LIST_HEIGHT: f32 = 240.0;
/// Most namespaces named in the summary; the list shows them all.
const MAX_NAMESPACES: usize = 8;

/// How an action is worded. Values are message ids.
struct Wording {
    emoji: &'static str,
    button: &'static str,
    kind: ButtonKind,
    /// These take the number of objects.
    title: &'static str,
    confirm: &'static str,
    done: &'static str,
}

fn wording(action: BulkAction) -> Wording {
    match action {
        BulkAction::Delete => Wording {
            emoji: emoji::DELETE,
            button: "bulk-delete",
            kind: ButtonKind::Danger,
            title: "bulk-delete-title",
            confirm: "bulk-delete-confirm",
            done: "bulk-deleted",
        },
        BulkAction::Scale(_) => Wording {
            emoji: emoji::SCALE,
            button: "bulk-scale",
            kind: ButtonKind::Primary,
            title: "bulk-scale-title",
            confirm: "bulk-scale-confirm",
            done: "bulk-scaled",
        },
    }
}

fn counted(id: &str, count: usize) -> String {
    text_with_args_and_numbers(id, &[], &[("count", count as i64)])
}

// ------------------------------------------------------------------------- bar

/// The bar below a table with selected rows. Returns the action that was picked.
pub fn bar(
    ui: &mut egui::Ui,
    p: &Palette,
    tables: &mut Tables,
    kind: &ResourceKind,
) -> Option<BulkAction> {
    if tables.selected_count() == 0 {
        return None;
    }
    let mut picked = None;
    egui::Panel::bottom("selection-bar")
        .frame(
            Frame::new()
                .fill(p.layout_bg)
                .inner_margin(Margin::symmetric(16, 6)),
        )
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                let selected = counted("bulk-selected", tables.selected_count());
                ui.label(RichText::new(selected).color(p.text_accent));
                let hidden = tables.hidden_count();
                if hidden > 0 {
                    widgets::message(ui, p, Level::Warning, &counted("bulk-hidden", hidden));
                }
                ui.add_space(8.0);
                for action in BulkAction::offered(kind) {
                    let wording = wording(action);
                    let button =
                        widgets::button(p, wording.kind, wording.emoji, &t(wording.button));
                    if ui.add(button).clicked() {
                        picked = Some(action);
                    }
                }
                if ui.button(t("bulk-clear")).clicked() {
                    tables.clear_selection();
                }
            });
        });
    picked
}

// ---------------------------------------------------------------------- dialog

/// An object to act on.
#[derive(Clone, Debug)]
pub struct Item {
    pub id: ObjectId,
    /// The replicas it asks for now, if its kind has any.
    pub replicas: Option<i64>,
    /// The filter of the table hides it.
    pub hidden: bool,
}

impl Item {
    fn label(&self) -> String {
        match &self.id.namespace {
            Some(namespace) => format!("{namespace}/{}", self.id.name),
            None => self.id.name.clone(),
        }
    }
}

/// The selected objects of `rows`.
pub fn items<R: Identified>(
    tables: &Tables,
    rows: &[R],
    replicas: impl Fn(&R) -> Option<i64>,
) -> Vec<Item> {
    tables
        .selection(rows)
        .into_iter()
        .map(|selected| {
            let row = &rows[selected.row];
            Item {
                id: row.id(),
                replicas: replicas(row),
                hidden: selected.hidden,
            }
        })
        .collect()
}

/// The replicas that an object asks for.
pub fn replicas(row: &ResourceRow) -> Option<i64> {
    row.raw.pointer("/spec/replicas")?.as_i64()
}

/// What a dialog is about.
pub struct Target {
    pub kind: ResourceKind,
    pub page: &'static str,
    /// The title of the page.
    pub title: String,
    pub context: String,
    pub kubeconfig: Option<PathBuf>,
    pub items: Vec<Item>,
}

/// What a finished run changed.
pub struct Finished {
    pub page: &'static str,
    /// The objects that need nothing more.
    pub done: Vec<ObjectId>,
}

enum Phase {
    Confirm,
    /// Dropping the sender stops the run. `None` once the user asked for that.
    Running(Option<tokio::sync::watch::Sender<bool>>),
    Finished,
}

struct Job {
    target: Target,
    action: BulkAction,
    phase: Phase,
    /// By position in `target.items`; `None` until there is a result.
    results: Vec<Option<BulkOutcome>>,
}

struct Event {
    run: u64,
    index: usize,
    outcome: BulkOutcome,
}

pub struct Bulk {
    tx: Sender<Event>,
    rx: Receiver<Event>,
    /// Identifies the current run; results of older ones are ignored.
    run: u64,
    job: Option<Job>,
}

impl Default for Bulk {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            run: 0,
            job: None,
        }
    }
}

/// How many objects ended which way.
#[derive(Debug, Default, PartialEq, Eq)]
struct Tally {
    done: usize,
    failed: usize,
    replaced: usize,
    skipped: usize,
    waiting: usize,
}

/// Whether trying again can help.
fn retryable(outcome: Option<&BulkOutcome>) -> bool {
    matches!(outcome, Some(BulkOutcome::Failed(_) | BulkOutcome::Skipped))
}

impl Job {
    fn new(action: BulkAction, target: Target) -> Self {
        let action = match action {
            // Starts from what the objects have, if that is the same for all.
            BulkAction::Scale(default) => {
                let mut replicas = target.items.iter().map(|item| item.replicas);
                let first = replicas.next().flatten();
                let common = first.filter(|first| replicas.all(|other| other == Some(*first)));
                BulkAction::Scale(
                    common
                        .and_then(|replicas| i32::try_from(replicas).ok())
                        .unwrap_or(default),
                )
            }
            action => action,
        };
        Self {
            results: vec![None; target.items.len()],
            target,
            action,
            phase: Phase::Confirm,
        }
    }

    fn tally(&self) -> Tally {
        let mut tally = Tally::default();
        for result in &self.results {
            *match result {
                Some(BulkOutcome::Done | BulkOutcome::AlreadyGone) => &mut tally.done,
                Some(BulkOutcome::Failed(_)) => &mut tally.failed,
                Some(BulkOutcome::Replaced) => &mut tally.replaced,
                Some(BulkOutcome::Skipped) => &mut tally.skipped,
                None => &mut tally.waiting,
            } += 1;
        }
        tally
    }

    /// Records a result. Returns whether it was the last one.
    fn finish(&mut self, index: usize, outcome: BulkOutcome) -> bool {
        if let Some(result) = self.results.get_mut(index) {
            *result = Some(outcome);
        }
        let finished =
            matches!(self.phase, Phase::Running(_)) && self.results.iter().all(Option::is_some);
        if finished {
            self.phase = Phase::Finished;
        }
        finished
    }

    /// The positions of the objects to send: all at first, then those worth trying again.
    fn take_pending(&mut self) -> Vec<usize> {
        let first = matches!(self.phase, Phase::Confirm);
        let mut pending = Vec::new();
        for (index, result) in self.results.iter_mut().enumerate() {
            if first || retryable(result.as_ref()) {
                *result = None;
                pending.push(index);
            }
        }
        pending
    }

    /// The positions of the objects as they are listed: at the end, what needs attention first.
    fn list_order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.results.len()).collect();
        if matches!(self.phase, Phase::Finished) {
            order.sort_by_key(|index| match &self.results[*index] {
                Some(BulkOutcome::Failed(_)) => 0,
                Some(BulkOutcome::Replaced) => 1,
                Some(BulkOutcome::Skipped) => 2,
                _ => 3,
            });
        }
        order
    }

    /// Only before the run, whose results are kept by position.
    fn leave_out_hidden(&mut self) {
        if !matches!(self.phase, Phase::Confirm) {
            return;
        }
        self.target.items.retain(|item| !item.hidden);
        self.results = vec![None; self.target.items.len()];
    }

    /// The namespaces with how many of the objects are in each.
    fn namespaces(&self) -> Option<String> {
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for item in &self.target.items {
            *counts.entry(item.id.namespace.as_deref()?).or_default() += 1;
        }
        let mut shown: Vec<String> = counts
            .iter()
            .take(MAX_NAMESPACES)
            .map(|(namespace, count)| format!("{namespace} ({count})"))
            .collect();
        if counts.len() > MAX_NAMESPACES {
            shown.push(counted(
                "bulk-more-namespaces",
                counts.len() - MAX_NAMESPACES,
            ));
        }
        Some(shown.join(", "))
    }
}

enum Click {
    Start,
    Stop,
    Close,
}

impl Bulk {
    /// Asks to confirm `action` on the objects of `target`.
    pub fn open(&mut self, action: BulkAction, target: Target) {
        if !target.items.is_empty() {
            self.reset();
            self.job = Some(Job::new(action, target));
        }
    }

    /// Closes the dialog and stops its run, as when another context opens. Requests already
    /// sent are not taken back.
    pub fn reset(&mut self) {
        self.run = self.run.wrapping_add(1);
        self.job = None;
    }

    /// Takes the results that arrived. Returns what a run changed once it ends.
    pub fn poll(&mut self) -> Option<Finished> {
        let mut ended = false;
        while let Ok(event) = self.rx.try_recv() {
            if event.run == self.run
                && let Some(job) = &mut self.job
            {
                ended |= job.finish(event.index, event.outcome);
            }
        }
        let job = self.job.as_ref().filter(|_| ended)?;
        Some(Finished {
            page: job.target.page,
            done: job
                .target
                .items
                .iter()
                .zip(&job.results)
                .filter(|(_, result)| {
                    matches!(result, Some(BulkOutcome::Done | BulkOutcome::AlreadyGone))
                })
                .map(|(item, _)| item.id.clone())
                .collect(),
        })
    }

    fn start(&mut self, ctx: &egui::Context, runtime: &Runtime) {
        let Some(job) = &mut self.job else {
            return;
        };
        let pending = job.take_pending();
        if pending.is_empty() {
            return;
        }
        let objects: Vec<ObjectId> = pending
            .iter()
            .map(|index| job.target.items[*index].id.clone())
            .collect();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        job.phase = Phase::Running(Some(stop));
        self.run = self.run.wrapping_add(1);
        let run = self.run;
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let (kind, action) = (job.target.kind.clone(), job.action);
        let (context, kubeconfig) = (job.target.context.clone(), job.target.kubeconfig.clone());
        runtime.spawn(async move {
            bulk::run(
                kubeconfig.as_deref(),
                &context,
                &kind,
                action,
                &objects,
                stopped,
                |position, outcome| {
                    let _ = tx.send(Event {
                        run,
                        index: pending[position],
                        outcome,
                    });
                    repaint.request_repaint();
                },
            )
            .await;
        });
    }

    pub fn show(&mut self, ctx: &egui::Context, p: &Palette, runtime: Option<&Runtime>) {
        let Some(job) = &mut self.job else {
            return;
        };
        let wording = wording(job.action);
        let mut click = None;
        let escape = widgets::dialog(
            ctx,
            p,
            "bulk-dialog",
            wording.emoji,
            &counted(wording.title, job.target.items.len()),
            WIDTH,
            |ui| click = job.ui(ui, p, &wording),
        );
        // A run goes on until it is stopped, so Escape does not hide it.
        if escape && !matches!(job.phase, Phase::Running(_)) {
            click = Some(Click::Close);
        }
        match click {
            Some(Click::Start) => {
                if let Some(runtime) = runtime {
                    self.start(ctx, runtime);
                }
            }
            Some(Click::Stop) => job.phase = Phase::Running(None),
            Some(Click::Close) => self.reset(),
            None => {}
        }
    }
}

impl Job {
    fn ui(&mut self, ui: &mut egui::Ui, p: &Palette, wording: &Wording) -> Option<Click> {
        self.summary_ui(ui, p);
        let mut click = None;
        match &self.phase {
            Phase::Confirm => {
                self.options_ui(ui, p);
                self.list_ui(ui, p);
                let button = widgets::button(
                    p,
                    wording.kind,
                    wording.emoji,
                    &counted(wording.confirm, self.target.items.len()),
                );
                let (start, cancel) = widgets::dialog_actions(ui, button, &t("cancel"));
                if start {
                    click = Some(Click::Start);
                } else if cancel {
                    click = Some(Click::Close);
                }
            }
            Phase::Running(stop) => {
                let total = self.results.len();
                let finished = total - self.tally().waiting;
                let progress = if stop.is_some() {
                    "bulk-progress"
                } else {
                    "bulk-stopping"
                };
                let progress = text_with_args_and_numbers(
                    progress,
                    &[],
                    &[("done", finished as i64), ("total", total as i64)],
                );
                widgets::loading(ui, p, &progress);
                ui.add_space(6.0);
                self.list_ui(ui, p);
                ui.add_space(12.0);
                ui.add_enabled_ui(stop.is_some(), |ui| {
                    let button =
                        widgets::button(p, ButtonKind::Default, emoji::STOPPED, &t("bulk-stop"));
                    if ui.add(button).clicked() {
                        click = Some(Click::Stop);
                    }
                });
            }
            Phase::Finished => {
                self.outcome_ui(ui, p, wording);
                self.list_ui(ui, p);
                let again = self
                    .results
                    .iter()
                    .filter(|result| retryable(result.as_ref()))
                    .count();
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if again > 0 {
                        let button = widgets::button(
                            p,
                            wording.kind,
                            emoji::REFRESH,
                            &counted("bulk-retry", again),
                        );
                        if ui.add(button).clicked() {
                            click = Some(Click::Start);
                        }
                    }
                    if ui.button(t("close")).clicked() {
                        click = Some(Click::Close);
                    }
                });
            }
        }
        click
    }

    fn summary_ui(&self, ui: &mut egui::Ui, p: &Palette) {
        egui::Grid::new("bulk-summary")
            .num_columns(2)
            .spacing([18.0, 4.0])
            .show(ui, |ui| {
                let mut line = |label: &str, value: &str| {
                    ui.label(RichText::new(t(label)).color(p.text_primary));
                    ui.add(
                        Label::new(RichText::new(value).color(p.text_accent))
                            .wrap_mode(TextWrapMode::Wrap),
                    );
                    ui.end_row();
                };
                line("bulk-kind", &self.target.title);
                line("bulk-context", &self.target.context);
                if let Some(namespaces) = self.namespaces() {
                    line("bulk-namespaces", &namespaces);
                }
            });
        ui.add_space(8.0);
    }

    fn options_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        if let BulkAction::Scale(replicas) = &mut self.action {
            ui.horizontal(|ui| {
                let label = ui.label(RichText::new(t("scale-replicas")).color(p.text_primary));
                ui.add(egui::DragValue::new(replicas).range(0..=i32::MAX))
                    .labelled_by(label.id);
            });
            ui.add_space(6.0);
        }
        let warning = match (self.action, self.target.page) {
            (BulkAction::Delete, "nav-namespaces") => Some("bulk-warn-namespaces"),
            (BulkAction::Delete, "nav-crd-definitions") => Some("bulk-warn-definitions"),
            _ => None,
        };
        if let Some(warning) = warning {
            widgets::message(ui, p, Level::Warning, &t(warning));
            ui.add_space(6.0);
        }
        let hidden = self.target.items.iter().filter(|item| item.hidden).count();
        if hidden > 0 {
            ui.horizontal(|ui| {
                widgets::message(
                    ui,
                    p,
                    Level::Warning,
                    &counted("bulk-includes-hidden", hidden),
                );
                if hidden < self.target.items.len() && ui.button(t("bulk-leave-out")).clicked() {
                    self.leave_out_hidden();
                }
            });
            ui.add_space(6.0);
        }
    }

    /// Says how the run ended, with the first error in full.
    fn outcome_ui(&self, ui: &mut egui::Ui, p: &Palette, wording: &Wording) {
        let tally = self.tally();
        if tally.done > 0 {
            ui.label(
                RichText::new(widgets::with_emoji(
                    emoji::SUCCESS,
                    &counted(wording.done, tally.done),
                ))
                .color(p.color_success),
            );
        }
        for (count, level, id) in [
            (tally.failed, Level::Error, "bulk-failed"),
            (tally.replaced, Level::Warning, "bulk-replaced-count"),
            (tally.skipped, Level::Warning, "bulk-skipped-count"),
        ] {
            if count > 0 {
                widgets::message(ui, p, level, &counted(id, count));
            }
        }
        let error = self.results.iter().find_map(|result| match result {
            Some(BulkOutcome::Failed(error)) => Some(error.to_string()),
            _ => None,
        });
        if let Some(error) = error {
            ui.label(
                RichText::new(text_with_args("bulk-first-error", &[("error", error)]))
                    .size(text::SMALL)
                    .color(p.text_primary),
            );
        }
        ui.add_space(6.0);
    }

    fn list_ui(&self, ui: &mut egui::Ui, p: &Palette) {
        let order = self.list_order();
        widgets::inset_frame(p).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ScrollArea::vertical()
                .max_height(LIST_HEIGHT)
                .auto_shrink([false, true])
                .show_rows(ui, ROW, self.target.items.len(), |ui, rows| {
                    for index in order.get(rows).unwrap_or_default() {
                        let (value, color) = self.line(p, *index);
                        let size = vec2(ui.available_width(), ROW);
                        ui.allocate_ui_with_layout(
                            size,
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.set_min_size(size);
                                // Shows the whole text on hover when it is cut.
                                let text = RichText::new(value).size(text::DENSE).color(color);
                                ui.add(Label::new(text).truncate());
                            },
                        );
                    }
                });
        });
    }

    /// An object with what happens, or happened, to it.
    fn line(&self, p: &Palette, index: usize) -> (String, Color32) {
        let item = &self.target.items[index];
        let args = |extra: Option<(&'static str, String)>| {
            let mut args = vec![("name", item.label())];
            args.extend(extra);
            args
        };
        let result = self.results.get(index).and_then(Option::as_ref);
        let (mark, id, extra, color) = match result {
            None if matches!(self.phase, Phase::Confirm) => {
                let scale = match (self.action, item.replicas) {
                    (BulkAction::Scale(to), Some(from)) => Some((from, to)),
                    _ => None,
                };
                let name = match scale {
                    Some((from, to)) => text_with_args_and_numbers(
                        "bulk-item-scale",
                        &args(None),
                        &[("from", from), ("to", i64::from(to))],
                    ),
                    None => item.label(),
                };
                return if item.hidden {
                    let hidden = text_with_args("bulk-item-hidden", &[("name", name)]);
                    (
                        widgets::with_emoji(emoji::WARNING, &hidden),
                        p.color_warning,
                    )
                } else {
                    (name, p.text_accent)
                };
            }
            None => (emoji::PENDING, "bulk-item-waiting", None, p.text_primary),
            Some(BulkOutcome::Done) => (emoji::SUCCESS, "bulk-item-done", None, p.color_success),
            Some(BulkOutcome::AlreadyGone) => {
                (emoji::SUCCESS, "bulk-item-gone", None, p.color_success)
            }
            Some(BulkOutcome::Replaced) => {
                (emoji::WARNING, "bulk-item-replaced", None, p.color_warning)
            }
            Some(BulkOutcome::Skipped) => {
                (emoji::STOPPED, "bulk-item-skipped", None, p.color_warning)
            }
            Some(BulkOutcome::Failed(error)) => (
                emoji::ERROR,
                "bulk-item-failed",
                Some(("error", error.to_string())),
                p.color_error,
            ),
        };
        (
            widgets::with_emoji(mark, &text_with_args(id, &args(extra))),
            color,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubecraft_core::CoreError;

    fn item(namespace: &str, name: &str, replicas: Option<i64>) -> Item {
        Item {
            id: ObjectId {
                namespace: Some(namespace.to_owned()),
                name: name.to_owned(),
                uid: Some(name.to_owned()),
            },
            replicas,
            hidden: false,
        }
    }

    fn job(action: BulkAction, items: Vec<Item>) -> Job {
        Job::new(
            action,
            Target {
                kind: ResourceKind::BuiltIn("nav-deployments"),
                page: "nav-deployments",
                title: "Deployments".to_owned(),
                context: "test".to_owned(),
                kubeconfig: None,
                items,
            },
        )
    }

    fn failed() -> BulkOutcome {
        BulkOutcome::Failed(CoreError::Forbidden("no rights".to_owned()))
    }

    /// Runs the dialog once and returns every text in it.
    fn texts(bulk: &mut Bulk) -> String {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut all = String::new();
        // A modal is measured before it is drawn.
        for _ in 0..3 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                bulk.show(ui.ctx(), &Palette::of(true), None);
            });
            output.textures_delta.clear();
            if let Some(update) = output.platform_output.accesskit_update {
                all = update
                    .nodes
                    .iter()
                    .flat_map(|(_, node)| [node.label(), node.value()])
                    .flatten()
                    .map(|text| format!("{text}\n"))
                    .collect();
            }
        }
        all
    }

    #[test]
    fn only_what_failed_or_did_not_run_is_tried_again() {
        let items = ["a", "b", "c", "d"].map(|name| item("shop", name, None));
        let mut job = job(BulkAction::Delete, items.to_vec());
        assert_eq!(job.take_pending(), [0, 1, 2, 3]);
        job.phase = Phase::Running(None);
        assert!(!job.finish(0, BulkOutcome::Done));
        assert!(!job.finish(1, failed()));
        assert!(!job.finish(2, BulkOutcome::Replaced));
        assert!(job.finish(3, BulkOutcome::Skipped));
        assert_eq!(job.list_order(), [1, 2, 3, 0]);
        assert_eq!(
            job.tally(),
            Tally {
                done: 1,
                failed: 1,
                replaced: 1,
                skipped: 1,
                waiting: 0
            }
        );
        assert_eq!(job.take_pending(), [1, 3]);
        job.phase = Phase::Running(None);
        assert_eq!(job.tally().waiting, 2);
        assert!(!job.finish(3, BulkOutcome::Done));
        assert!(job.finish(1, BulkOutcome::AlreadyGone));
        assert_eq!(job.tally().done, 3);
    }

    #[test]
    fn results_of_an_earlier_run_or_context_are_ignored() {
        let mut bulk = Bulk {
            job: Some(job(
                BulkAction::Delete,
                vec![item("shop", "a", None), item("shop", "b", None)],
            )),
            ..Bulk::default()
        };
        if let Some(job) = &mut bulk.job {
            job.phase = Phase::Running(None);
        }
        let send = |bulk: &Bulk, run, index, outcome| {
            bulk.tx
                .send(Event {
                    run,
                    index,
                    outcome,
                })
                .expect("open channel");
        };
        send(&bulk, bulk.run.wrapping_sub(1), 0, BulkOutcome::Done);
        send(&bulk, bulk.run, 0, failed());
        assert!(bulk.poll().is_none());
        send(&bulk, bulk.run, 1, BulkOutcome::Done);
        let finished = bulk.poll().expect("the last result ends the run");
        // The one that failed stays selected.
        let done: Vec<&str> = finished.done.iter().map(|id| id.name.as_str()).collect();
        assert_eq!(done, ["b"]);
        assert!(bulk.poll().is_none(), "a run ends once");

        let run = bulk.run;
        bulk.reset();
        send(&bulk, run, 0, BulkOutcome::Done);
        assert!(bulk.poll().is_none());
    }

    #[test]
    fn scaling_starts_from_the_replicas_that_all_objects_have() {
        let scale = |replicas: [Option<i64>; 2]| {
            let items = replicas.map(|replicas| item("shop", "a", replicas));
            job(BulkAction::Scale(1), items.to_vec()).action
        };
        assert_eq!(scale([Some(3), Some(3)]), BulkAction::Scale(3));
        assert_eq!(scale([Some(3), Some(2)]), BulkAction::Scale(1));
        assert_eq!(scale([None, None]), BulkAction::Scale(1));
    }

    #[test]
    fn the_confirmation_names_every_object_the_context_and_the_namespaces() {
        let mut hidden = item("batch", "worker", Some(2));
        hidden.hidden = true;
        let mut bulk = Bulk::default();
        bulk.open(
            BulkAction::Scale(1),
            job(
                BulkAction::Scale(1),
                vec![
                    item("shop", "api", Some(4)),
                    item("shop", "web", Some(4)),
                    hidden,
                ],
            )
            .target,
        );
        let shown = texts(&mut bulk);
        for expected in [
            "test",
            "batch (1), shop (2)",
            "shop/api",
            "shop/web",
            "batch/worker",
        ] {
            assert!(shown.contains(expected), "{expected} is not in {shown}");
        }
        assert!(shown.contains(&counted("bulk-includes-hidden", 1)));
        assert!(shown.contains(&counted("bulk-scale-confirm", 3)));

        let job = bulk.job.as_mut().expect("open");
        job.leave_out_hidden();
        assert_eq!(job.namespaces().as_deref(), Some("shop (2)"));
        assert_eq!(job.results.len(), 2);

        // Later on, results would land on other objects.
        job.target.items[0].hidden = true;
        job.phase = Phase::Running(None);
        job.leave_out_hidden();
        assert_eq!(job.target.items.len(), 2);
    }

    #[test]
    fn a_retry_ignores_late_results_of_the_run_before() {
        let runtime = Runtime::new().expect("runtime");
        let ctx = egui::Context::default();
        let mut target = job(BulkAction::Delete, vec![item("shop", "a", None)]).target;
        // Every run fails, as there is nothing to connect to.
        target.kubeconfig = Some(PathBuf::from("/nonexistent/kubeconfig"));
        let mut bulk = Bulk::default();
        bulk.open(BulkAction::Delete, target);
        let end = |bulk: &mut Bulk| {
            let start = std::time::Instant::now();
            loop {
                if let Some(finished) = bulk.poll() {
                    return finished.done;
                }
                assert!(start.elapsed().as_secs() < 20, "the run did not end");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        bulk.start(&ctx, &runtime);
        let first = bulk.run;
        assert!(end(&mut bulk).is_empty());
        bulk.tx
            .send(Event {
                run: first,
                index: 0,
                outcome: BulkOutcome::Done,
            })
            .expect("open channel");
        bulk.start(&ctx, &runtime);
        assert_ne!(bulk.run, first);
        assert!(end(&mut bulk).is_empty(), "the late result was taken");
    }

    #[test]
    fn a_partial_failure_shows_each_result_and_offers_a_retry() {
        let mut job = job(
            BulkAction::Delete,
            vec![item("shop", "api", None), item("shop", "web", None)],
        );
        job.phase = Phase::Running(None);
        job.finish(0, BulkOutcome::Done);
        job.finish(1, failed());
        let mut bulk = Bulk {
            job: Some(job),
            ..Bulk::default()
        };
        let shown = texts(&mut bulk);
        for expected in [
            counted("bulk-deleted", 1),
            counted("bulk-failed", 1),
            counted("bulk-retry", 1),
            text_with_args("bulk-item-done", &[("name", "shop/api".to_owned())]),
            "no rights".to_owned(),
        ] {
            assert!(shown.contains(&expected), "{expected} is not in {shown}");
        }
    }

    #[test]
    fn every_message_exists_in_every_language() {
        let source = include_str!("bulk.rs");
        let table = include_str!("table.rs");
        let ids: std::collections::BTreeSet<&str> = source
            .split('"')
            .chain(table.split('"'))
            .filter(|text| text.starts_with("bulk-") || text.starts_with("table-"))
            .filter(|text| !matches!(*text, "bulk-" | "table-" | "bulk-dialog" | "bulk-summary"))
            .collect();
        assert!(ids.len() > 30, "{ids:?}");
        for catalog in [
            include_str!("../../kubecraft-l10n/locales/en/bulk.ftl"),
            include_str!("../../kubecraft-l10n/locales/fr/bulk.ftl"),
        ] {
            for id in &ids {
                assert!(
                    catalog
                        .lines()
                        .any(|line| line.split_once(" =").is_some_and(|(key, _)| key == *id)),
                    "{id} is missing"
                );
            }
        }
    }
}
