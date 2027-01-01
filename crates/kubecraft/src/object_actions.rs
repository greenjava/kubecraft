//! The action bar of the details drawer and its dialogs. `kubecraft_core::object_actions`
//! says which actions an object has and performs them; this module words them, asks for
//! confirmation, runs them on the Tokio runtime and shows their progress and result.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use egui::RichText;
use kubecraft_core::object_actions::{
    ActionOutcome, ObjectAction, ObjectRef, RolloutRevision, fetch_revisions, previous_revision,
    run,
};
use kubecraft_core::{ResourceLink, ResourceRow};
use kubecraft_l10n::{text as t, text_with_args};
use tokio::runtime::Runtime;

use crate::drain::{CloseChoice, Drains};
use crate::theme::{Palette, text};
use crate::widgets::{self, ButtonKind, Level, emoji};

/// The context that actions run in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cluster {
    pub context: String,
    pub kubeconfig: Option<PathBuf>,
}

/// An action that ended, for the application to show in its list or as an error.
pub struct Finished {
    pub title_key: &'static str,
    pub result: Result<Option<ResourceRow>, String>,
}

/// How an action is shown.
struct Wording {
    emoji: &'static str,
    label: &'static str,
    running: &'static str,
    done: &'static str,
    /// Asked before running it; `None` runs it at once.
    confirm: Option<&'static str>,
}

fn wording(action: ObjectAction) -> Wording {
    let (emoji, label, running, done, confirm) = match action {
        ObjectAction::Restart => (
            emoji::REFRESH,
            "object-action-restart",
            "object-action-restart-running",
            "object-action-restart-done",
            Some("object-action-restart-confirm"),
        ),
        ObjectAction::Rollback { .. } => (
            emoji::UNDO,
            "object-action-rollback",
            "object-action-rollback-running",
            "object-action-rollback-done",
            Some("object-action-rollback-confirm"),
        ),
        ObjectAction::PauseRollout => (
            emoji::PAUSE,
            "object-action-pause",
            "object-action-pause-running",
            "object-action-pause-done",
            None,
        ),
        ObjectAction::ResumeRollout => (
            emoji::RUN,
            "object-action-resume",
            "object-action-resume-running",
            "object-action-resume-done",
            None,
        ),
        ObjectAction::SuspendCronJob => (
            emoji::PAUSE,
            "object-action-suspend",
            "object-action-suspend-running",
            "object-action-suspend-done",
            None,
        ),
        ObjectAction::ResumeCronJob => (
            emoji::RUN,
            "object-action-unsuspend",
            "object-action-unsuspend-running",
            "object-action-unsuspend-done",
            None,
        ),
        ObjectAction::TriggerCronJob => (
            emoji::TRIGGER,
            "object-action-trigger",
            "object-action-trigger-running",
            "object-action-trigger-done",
            Some("object-action-trigger-confirm"),
        ),
        ObjectAction::Cordon => (
            emoji::CORDON,
            "object-action-cordon",
            "object-action-cordon-running",
            "object-action-cordon-done",
            None,
        ),
        ObjectAction::Uncordon => (
            emoji::SUCCESS,
            "object-action-uncordon",
            "object-action-uncordon-running",
            "object-action-uncordon-done",
            None,
        ),
    };
    Wording {
        emoji,
        label,
        running,
        done,
        confirm,
    }
}

enum RunState {
    Running,
    Done { created: Option<ResourceLink> },
}

struct ActionRun {
    id: u64,
    cluster: Option<Cluster>,
    object: ObjectRef,
    action: ObjectAction,
    state: RunState,
}

enum Revisions {
    Loading,
    Ready(Vec<RolloutRevision>),
    Failed(String),
}

struct Dialog {
    /// Identifies the revisions that were asked for it.
    id: u64,
    object: ObjectRef,
    /// A rollback carries the revision picked so far.
    action: ObjectAction,
    /// Pods of this workload are only replaced once they are deleted by hand.
    on_delete: bool,
    /// Only used by a rollback.
    revisions: Revisions,
}

enum Event {
    Finished(u64, Result<ActionOutcome, String>),
    Revisions(u64, Result<Vec<RolloutRevision>, String>),
}

pub struct ObjectActions {
    tx: Sender<Event>,
    rx: Receiver<Event>,
    last_id: u64,
    cluster: Option<Cluster>,
    runs: Vec<ActionRun>,
    dialog: Option<Dialog>,
    drains: Drains,
}

impl Default for ObjectActions {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            last_id: 0,
            cluster: None,
            runs: Vec::new(),
            dialog: None,
            drains: Drains::default(),
        }
    }
}

impl ObjectActions {
    /// Takes the results that arrived. Those of another context than `cluster` are dropped;
    /// a request already sent is not interrupted, but a drain is stopped.
    pub fn poll(&mut self, cluster: Option<Cluster>) -> Vec<Finished> {
        if self.cluster != cluster {
            self.cluster = cluster;
            // A request that was sent goes on. When the user comes back before it ends, its
            // object has to be busy still: a late uncordon would undo the cordon of a drain.
            self.runs
                .retain(|run| matches!(run.state, RunState::Running));
            self.dialog = None;
            self.drains.leave_context();
        }
        let mut finished = Vec::new();
        if let Some(node) = self.drains.poll(self.cluster.as_ref()) {
            finished.push(Finished {
                title_key: "nav-nodes",
                result: Ok(Some(node)),
            });
        }
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Finished(id, result) => finished.extend(self.finish(id, result)),
                Event::Revisions(id, result) => {
                    if let Some(dialog) = self.dialog.as_mut().filter(|dialog| dialog.id == id) {
                        dialog.revisions = match result {
                            Ok(revisions) => {
                                dialog.action = ObjectAction::Rollback {
                                    revision: previous_revision(&revisions),
                                };
                                Revisions::Ready(revisions)
                            }
                            Err(message) => Revisions::Failed(message),
                        };
                    }
                }
            }
        }
        finished
    }

    fn finish(&mut self, id: u64, result: Result<ActionOutcome, String>) -> Option<Finished> {
        let index = self.runs.iter().position(|run| run.id == id)?;
        if self.runs[index].cluster != self.cluster {
            self.runs.remove(index);
            return None;
        }
        let title_key = self.runs[index].object.title_key;
        let result = match result {
            Ok(outcome) => {
                self.runs[index].state = RunState::Done {
                    created: outcome.created,
                };
                Ok(outcome.row)
            }
            Err(message) => {
                let run = self.runs.remove(index);
                Err(text_with_args(
                    "object-action-failed",
                    &[
                        ("action", t(wording(run.action).label)),
                        ("object", object_name(&run.object)),
                        ("message", message),
                    ],
                ))
            }
        };
        Some(Finished { title_key, result })
    }

    /// Whether the window has to stay open because a drain runs; asks what to do with it.
    pub fn hold_close(&mut self) -> bool {
        self.drains.hold_close()
    }

    /// Draws the running drain, on every page. Returns the answer to
    /// [`ObjectActions::hold_close`] once there is one.
    pub fn drain_ui(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        runtime: Option<&Runtime>,
    ) -> Option<CloseChoice> {
        self.drains.ui(ui, p, runtime, self.cluster.as_ref())
    }

    fn next_id(&mut self) -> u64 {
        self.last_id = self.last_id.wrapping_add(1);
        self.last_id
    }

    /// Opens the confirmation of `action`, or starts it when it needs none.
    fn request(
        &mut self,
        ctx: &egui::Context,
        runtime: Option<&Runtime>,
        object: ObjectRef,
        action: ObjectAction,
        on_delete: bool,
    ) {
        if wording(action).confirm.is_none() {
            self.start(ctx, runtime, object, action);
            return;
        }
        let id = self.next_id();
        if matches!(action, ObjectAction::Rollback { .. })
            && let (Some(runtime), Some(cluster)) = (runtime, self.cluster.clone())
        {
            let object = object.clone();
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            runtime.spawn(async move {
                let result =
                    fetch_revisions(cluster.kubeconfig.as_deref(), &cluster.context, &object)
                        .await
                        .map_err(|error| error.to_string());
                let _ = tx.send(Event::Revisions(id, result));
                ctx.request_repaint();
            });
        }
        self.dialog = Some(Dialog {
            id,
            object,
            action,
            on_delete,
            revisions: Revisions::Loading,
        });
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        runtime: Option<&Runtime>,
        object: ObjectRef,
        action: ObjectAction,
    ) {
        let (Some(runtime), Some(cluster)) = (runtime, self.cluster.clone()) else {
            return;
        };
        let id = self.next_id();
        self.runs
            .retain(|run| matches!(run.state, RunState::Running));
        self.runs.push(ActionRun {
            id,
            cluster: Some(cluster.clone()),
            object: object.clone(),
            action,
            state: RunState::Running,
        });
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        runtime.spawn(async move {
            let result = run(
                cluster.kubeconfig.as_deref(),
                &cluster.context,
                &object,
                action,
            )
            .await
            .map_err(|error| error.to_string());
            let _ = tx.send(Event::Finished(id, result));
            ctx.request_repaint();
        });
    }

    /// The last action on `object` of the open context.
    fn run_of(&self, object: &ObjectRef) -> Option<&ActionRun> {
        self.runs
            .iter()
            .rev()
            .find(|run| run.object == *object && run.cluster == self.cluster)
    }

    /// Draws the actions of an object and the state of the last one. Returns the created
    /// object when its link was clicked.
    pub fn bar_ui(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        runtime: Option<&Runtime>,
        object: &ObjectRef,
        raw: &serde_json::Value,
    ) -> Option<ResourceLink> {
        let offered = ObjectAction::offered(object.title_key, raw);
        if offered.is_empty() {
            return None;
        }
        let busy = self
            .run_of(object)
            .is_some_and(|run| matches!(run.state, RunState::Running))
            || self.drains.is_draining(object);
        let mut clicked = None;
        let mut open_drain = false;
        ui.horizontal_wrapped(|ui| {
            for action in offered {
                let wording = wording(action);
                let blocked = action.blocked_by_pause(raw);
                let button =
                    widgets::button(p, ButtonKind::Default, wording.emoji, &t(wording.label));
                let mut response = ui.add_enabled(!busy && !blocked, button);
                if blocked {
                    response = response.on_disabled_hover_text(t("object-action-paused"));
                }
                if response.clicked() {
                    clicked = Some(action);
                }
            }
            if object.title_key == "nav-nodes" {
                open_drain = self.drains.button_ui(ui, p, !busy);
            }
        });
        if open_drain {
            // A drain cordons the node, so the result of an earlier action no longer holds.
            let cluster = self.cluster.as_ref();
            self.runs
                .retain(|run| run.object != *object || run.cluster.as_ref() != cluster);
            self.drains.open(ui.ctx(), runtime, cluster, object.clone());
        }
        if let Some(action) = clicked {
            let on_delete = raw
                .pointer("/spec/updateStrategy/type")
                .and_then(|kind| kind.as_str())
                == Some("OnDelete");
            self.request(ui.ctx(), runtime, object.clone(), action, on_delete);
        }
        let mut link = None;
        if let Some(run) = self.run_of(object) {
            let wording = wording(run.action);
            match &run.state {
                RunState::Running => widgets::loading(ui, p, &t(wording.running)),
                RunState::Done { created } => {
                    ui.horizontal_wrapped(|ui| {
                        let done = widgets::with_emoji(emoji::SUCCESS, &t(wording.done));
                        ui.label(RichText::new(done).color(p.color_success));
                        if let Some(created) = created
                            && ui.link(created.name.as_str()).clicked()
                        {
                            link = Some(created.clone());
                        }
                    });
                }
            }
        }
        link
    }

    /// Draws the open confirmation and starts the action once confirmed.
    pub fn dialog_ui(&mut self, ctx: &egui::Context, p: &Palette, runtime: Option<&Runtime>) {
        let Some(dialog) = self.dialog.as_mut() else {
            return;
        };
        let wording = wording(dialog.action);
        let rollback = matches!(dialog.action, ObjectAction::Rollback { .. });
        let mut confirm = false;
        let mut cancel = false;
        let escape = widgets::dialog(
            ctx,
            p,
            "object-action-dialog",
            wording.emoji,
            &t(wording.label),
            if rollback { 520.0 } else { 400.0 },
            |ui| {
                ui.label(RichText::new(object_name(&dialog.object)).color(p.text_accent));
                if let Some(prompt) = wording.confirm {
                    ui.label(RichText::new(t(prompt)).color(p.text_primary));
                }
                if dialog.on_delete {
                    widgets::message(ui, p, Level::Warning, &t("object-action-on-delete"));
                }
                if let ObjectAction::Rollback { revision } = &mut dialog.action {
                    ui.add_space(6.0);
                    revisions_ui(ui, p, &dialog.revisions, revision);
                }
                let ready = !matches!(dialog.action, ObjectAction::Rollback { revision: None });
                let button =
                    widgets::button(p, ButtonKind::Primary, wording.emoji, &t(wording.label));
                (confirm, cancel) = widgets::dialog_actions(
                    ui,
                    |ui: &mut egui::Ui| ui.add_enabled(ready, button),
                    &t("cancel"),
                );
            },
        );
        if confirm {
            if let Some(dialog) = self.dialog.take() {
                self.start(ctx, runtime, dialog.object, dialog.action);
            }
        } else if cancel || escape {
            self.dialog = None;
        }
    }
}

fn object_name(object: &ObjectRef) -> String {
    match &object.namespace {
        Some(namespace) => format!("{}: {namespace}/{}", t(object.title_key), object.name),
        None => format!("{}: {}", t(object.title_key), object.name),
    }
}

/// Lists the revisions; the chosen one goes to `picked`.
fn revisions_ui(ui: &mut egui::Ui, p: &Palette, revisions: &Revisions, picked: &mut Option<i64>) {
    let revisions = match revisions {
        Revisions::Loading => {
            widgets::loading(ui, p, &t("rollback-loading"));
            return;
        }
        Revisions::Failed(message) => {
            widgets::message(ui, p, Level::Error, message);
            return;
        }
        Revisions::Ready(revisions) => revisions,
    };
    if picked.is_none() {
        widgets::note(ui, p, &t("rollback-none"));
    }
    egui::ScrollArea::vertical()
        .max_height((ui.ctx().content_rect().height() - 320.0).clamp(80.0, 320.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            for revision in revisions {
                let key = if revision.current {
                    "rollback-revision-current"
                } else {
                    "rollback-revision"
                };
                let label = text_with_args(
                    key,
                    &[
                        ("number", revision.number.to_string()),
                        ("age", revision.age.clone()),
                    ],
                );
                let radio = egui::RadioButton::new(*picked == Some(revision.number), label);
                if ui.add_enabled(!revision.current, radio).clicked() {
                    *picked = Some(revision.number);
                }
                ui.indent(("rollback-revision", revision.number), |ui| {
                    for image in &revision.images {
                        ui.label(
                            RichText::new(image)
                                .monospace()
                                .size(text::SMALL)
                                .color(p.text_primary),
                        );
                    }
                    if let Some(cause) = &revision.change_cause {
                        widgets::note(ui, p, cause);
                    }
                });
                ui.add_space(4.0);
            }
        });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn cluster(context: &str) -> Option<Cluster> {
        Some(Cluster {
            context: context.to_owned(),
            kubeconfig: None,
        })
    }

    fn object(title_key: &'static str) -> ObjectRef {
        ObjectRef {
            title_key,
            namespace: Some("shop".to_owned()),
            name: "web".to_owned(),
            uid: Some("uid".to_owned()),
        }
    }

    fn running(actions: &mut ObjectActions, action: ObjectAction) -> u64 {
        let id = actions.next_id();
        actions.runs.push(ActionRun {
            id,
            cluster: actions.cluster.clone(),
            object: object("nav-deployments"),
            action,
            state: RunState::Running,
        });
        id
    }

    /// Labels of one frame, with whether the widget is disabled.
    pub(crate) fn labels(mut draw: impl FnMut(&mut egui::Ui)) -> Vec<(String, bool)> {
        assert!(kubecraft_l10n::set_language("en"));
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut labels = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), &mut draw);
            output.textures_delta.clear();
            labels = output
                .platform_output
                .accesskit_update
                .map(|update| {
                    update
                        .nodes
                        .iter()
                        .filter_map(|(_, node)| {
                            let label = node.label().or(node.value())?;
                            Some((label.to_owned(), node.is_disabled()))
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
        labels
    }

    fn bar(actions: &mut ObjectActions, raw: &serde_json::Value) -> Vec<(String, bool)> {
        labels(|ui| {
            let p = Palette::of(true);
            actions.bar_ui(ui, &p, None, &object("nav-deployments"), raw);
        })
    }

    fn disabled(labels: &[(String, bool)], name: &str) -> Option<bool> {
        labels
            .iter()
            .find(|(label, _)| label.ends_with(name))
            .map(|(_, disabled)| *disabled)
    }

    #[test]
    fn every_wording_exists_in_every_language() {
        for language in kubecraft_l10n::offered_languages() {
            let catalog = std::fs::read_to_string(format!(
                "{}/../kubecraft-l10n/locales/{language}/actions.ftl",
                env!("CARGO_MANIFEST_DIR")
            ))
            .expect("catalog");
            for action in [
                ObjectAction::Restart,
                ObjectAction::Rollback { revision: None },
                ObjectAction::PauseRollout,
                ObjectAction::ResumeRollout,
                ObjectAction::SuspendCronJob,
                ObjectAction::ResumeCronJob,
                ObjectAction::TriggerCronJob,
                ObjectAction::Cordon,
                ObjectAction::Uncordon,
            ] {
                let wording = wording(action);
                for key in [
                    Some(wording.label),
                    Some(wording.running),
                    Some(wording.done),
                ]
                .into_iter()
                .chain([wording.confirm])
                .flatten()
                {
                    let line = format!("{key} = ");
                    assert!(
                        catalog.lines().any(|text| text.starts_with(&line)),
                        "{key} is missing in {language}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_bar_disables_what_a_pause_or_a_running_action_prevents() {
        let mut actions = ObjectActions::default();
        let active = serde_json::json!({"spec": {}});
        let paused = serde_json::json!({"spec": {"paused": true}});
        let shown = bar(&mut actions, &active);
        assert_eq!(disabled(&shown, "Restart"), Some(false));
        assert_eq!(disabled(&shown, "Pause rollout"), Some(false));
        let shown = bar(&mut actions, &paused);
        assert_eq!(disabled(&shown, "Restart"), Some(true));
        assert_eq!(disabled(&shown, "Roll back"), Some(true));
        assert_eq!(disabled(&shown, "Resume rollout"), Some(false));
        running(&mut actions, ObjectAction::PauseRollout);
        let shown = bar(&mut actions, &active);
        assert_eq!(disabled(&shown, "Pause rollout"), Some(true));
        assert!(disabled(&shown, "Pausing the rollout…").is_some());
    }

    #[test]
    fn a_result_is_shown_and_a_failure_names_the_action_and_object() {
        assert!(kubecraft_l10n::set_language("en"));
        let mut actions = ObjectActions::default();
        actions.poll(cluster("dev"));
        let id = running(&mut actions, ObjectAction::Restart);
        let _ = actions
            .tx
            .send(Event::Finished(id, Ok(ActionOutcome::default())));
        assert!(actions.poll(cluster("dev"))[0].result.is_ok());
        let shown = bar(&mut actions, &serde_json::json!({}));
        assert!(disabled(&shown, "Restart requested.").is_some());

        let id = running(&mut actions, ObjectAction::Restart);
        let _ = actions
            .tx
            .send(Event::Finished(id, Err("no access".to_owned())));
        let finished = actions.poll(cluster("dev"));
        let Err(message) = &finished[0].result else {
            panic!("expected a failure");
        };
        for part in ["Restart", "shop/web", "no access"] {
            assert!(message.contains(part), "{part} is missing from {message}");
        }
    }

    #[test]
    fn results_of_another_context_are_dropped() {
        let mut actions = ObjectActions::default();
        actions.poll(cluster("dev"));
        let id = running(&mut actions, ObjectAction::Restart);
        let ctx = egui::Context::default();
        let target = object("nav-cronjobs");
        actions.request(&ctx, None, target, ObjectAction::TriggerCronJob, false);
        assert!(actions.dialog.is_some());
        let _ = actions
            .tx
            .send(Event::Finished(id, Err("no access".to_owned())));
        assert!(actions.poll(cluster("prod")).is_empty());
        assert!(actions.dialog.is_none() && actions.runs.is_empty());
    }

    #[test]
    fn a_pending_uncordon_still_prevents_a_drain_after_a_context_change() {
        let mut actions = ObjectActions::default();
        actions.poll(cluster("dev"));
        let id = running(&mut actions, ObjectAction::Uncordon);
        let node = object("nav-nodes");
        actions.runs[0].object = node.clone();
        let drain = |actions: &mut ObjectActions| {
            let shown = labels(|ui| {
                let raw = serde_json::json!({"spec": {"unschedulable": true}});
                actions.bar_ui(ui, &Palette::of(true), None, &node, &raw);
            });
            disabled(&shown, "Drain…")
        };
        assert_eq!(drain(&mut actions), Some(true));
        actions.poll(cluster("prod"));
        assert_eq!(drain(&mut actions), Some(false));
        actions.poll(cluster("dev"));
        assert_eq!(drain(&mut actions), Some(true));
        let done = Event::Finished(id, Ok(ActionOutcome::default()));
        let _ = actions.tx.send(done);
        assert_eq!(actions.poll(cluster("dev")).len(), 1);
        assert_eq!(drain(&mut actions), Some(false));
    }

    #[test]
    fn the_rollback_dialog_proposes_the_previous_revision() {
        let mut actions = ObjectActions::default();
        let ctx = egui::Context::default();
        let rollback = ObjectAction::Rollback { revision: None };
        actions.request(&ctx, None, object("nav-deployments"), rollback, false);
        let id = actions.dialog.as_ref().expect("dialog").id;
        let revision = |number: i64, current| RolloutRevision {
            number,
            age: "2d".to_owned(),
            images: vec![format!("web:{number}")],
            change_cause: None,
            current,
        };
        let stale = vec![revision(9, false)];
        let _ = actions.tx.send(Event::Revisions(id - 1, Ok(stale)));
        let found = vec![revision(3, true), revision(2, false), revision(1, false)];
        let _ = actions.tx.send(Event::Revisions(id, Ok(found)));
        actions.poll(None);
        assert_eq!(
            actions.dialog.as_ref().map(|dialog| dialog.action),
            Some(ObjectAction::Rollback { revision: Some(2) })
        );
        let shown = labels(|ui| actions.dialog_ui(ui.ctx(), &Palette::of(true), None));
        let current = "Revision 3 (current), created 2d ago";
        assert_eq!(disabled(&shown, current), Some(true));
        assert_eq!(disabled(&shown, "Revision 2, created 2d ago"), Some(false));
        assert!(disabled(&shown, "web:1").is_some());
    }
}
