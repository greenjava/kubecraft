//! The drain of a node: its preview with the choices, the notice and dialog that follow it,
//! and what ends it. `kubecraft_core::drain` does the work on the Tokio runtime.
//!
//! One drain runs at a time. It ends when its [`Run`] is dropped or its context is left, and
//! closing the window asks first, so none goes on without being shown.

use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use egui::{Align, Frame, Layout, Margin, RichText, Stroke, vec2};
use kubecraft_core::ResourceRow;
use kubecraft_core::drain::{
    DrainEnd, DrainEvent, DrainOptions, DrainPlan, PodId, PodProgress, SkipReason, drain, plan,
};
use kubecraft_core::object_actions::ObjectRef;
use kubecraft_l10n::{text as t, text_with_args, text_with_args_and_numbers};
use tokio::runtime::Runtime;
use tokio::sync::oneshot;

use crate::object_actions::Cluster;
use crate::theme::{Palette, text};
use crate::widgets::{self, ButtonKind, Level, emoji};

const DIALOG_WIDTH: f32 = 560.0;

enum Planning {
    Loading,
    Ready(DrainPlan),
    Failed(String),
}

/// What is asked before a drain starts.
struct Preview {
    id: u64,
    node: ObjectRef,
    plan: Planning,
    options: DrainOptions,
    /// Whether `grace_seconds` replaces the grace period of the pods.
    own_grace: bool,
    grace_seconds: u32,
    timeout_minutes: u64,
}

impl Preview {
    fn new(id: u64, node: ObjectRef) -> Self {
        let options = DrainOptions::default();
        Self {
            id,
            node,
            plan: Planning::Loading,
            timeout_minutes: options.timeout.as_secs() / 60,
            options,
            own_grace: false,
            grace_seconds: 30,
        }
    }

    fn options(&self) -> DrainOptions {
        DrainOptions {
            grace_period: self.own_grace.then_some(self.grace_seconds),
            timeout: Duration::from_secs(self.timeout_minutes * 60),
            ..self.options.clone()
        }
    }

    fn ready(&self) -> bool {
        match &self.plan {
            Planning::Ready(plan) => plan.blockers(&self.options).next().is_none(),
            Planning::Loading | Planning::Failed(_) => false,
        }
    }
}

/// A drain that runs, or ended and was not dismissed yet.
struct Run {
    id: u64,
    cluster: Cluster,
    node: ObjectRef,
    /// Dropping it stops the drain; `None` once that was done.
    stop: Option<oneshot::Sender<()>>,
    /// Whether the node is known to be cordoned.
    cordoned: bool,
    /// Pods to evict, with `None` until the first request.
    pods: Vec<(PodId, Option<PodProgress>)>,
    /// Why the last look at the pods failed.
    unchecked: Option<String>,
    end: Option<Result<DrainEnd, String>>,
    left_context: bool,
    open: bool,
}

impl Run {
    fn running(&self) -> bool {
        self.end.is_none()
    }

    fn gone(&self) -> usize {
        let gone = |(_, progress): &&(PodId, Option<PodProgress>)| {
            matches!(progress, Some(PodProgress::Gone))
        };
        self.pods.iter().filter(gone).count()
    }

    fn apply(&mut self, event: DrainEvent) -> Option<ResourceRow> {
        match event {
            DrainEvent::Cordoned(row) => {
                self.cordoned = true;
                return Some(*row);
            }
            DrainEvent::Planned(plan) => {
                self.pods = plan.evict.into_iter().map(|pod| (pod.id, None)).collect();
            }
            DrainEvent::Pod(id, progress) => {
                self.unchecked = None;
                if let Some(pod) = self.pods.iter_mut().find(|(pod, _)| *pod == id) {
                    pod.1 = Some(progress);
                }
            }
            DrainEvent::Unchecked(message) => self.unchecked = Some(message),
        }
        None
    }

    fn headline(&self) -> String {
        let names = [
            ("node", self.node.name.clone()),
            ("context", self.cluster.context.clone()),
        ];
        let key = match &self.end {
            None if self.stop.is_none() => "drain-stopping",
            None => {
                let numbers = [
                    ("gone", self.gone() as i64),
                    ("total", self.pods.len() as i64),
                ];
                return text_with_args_and_numbers("drain-running", &names, &numbers);
            }
            Some(Ok(DrainEnd::Drained)) => "drain-ended-drained",
            Some(Ok(DrainEnd::Blocked)) => "drain-ended-blocked",
            Some(Ok(DrainEnd::Incomplete)) => "drain-ended-incomplete",
            Some(Ok(DrainEnd::TimedOut)) => "drain-ended-timeout",
            Some(Ok(DrainEnd::Stopped)) if self.left_context => "drain-ended-context",
            Some(Ok(DrainEnd::Stopped)) => "drain-ended-stopped",
            Some(Ok(DrainEnd::Uncordoned)) => "drain-ended-uncordoned",
            Some(Ok(DrainEnd::NodeGone)) => "drain-ended-node-gone",
            Some(Err(_)) => "drain-ended-failed",
        };
        text_with_args(key, &names)
    }

    fn mark(&self) -> &'static str {
        match &self.end {
            None => emoji::PENDING,
            Some(Ok(DrainEnd::Drained)) => emoji::SUCCESS,
            Some(Ok(DrainEnd::Stopped)) => emoji::STOPPED,
            Some(Ok(DrainEnd::Uncordoned | DrainEnd::NodeGone) | Err(_)) => emoji::ERROR,
            Some(Ok(_)) => emoji::WARNING,
        }
    }
}

enum Event {
    Planned(Result<DrainPlan, String>),
    Progress(DrainEvent),
    Ended(Result<DrainEnd, String>),
}

/// The answer to closing the window during a drain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseChoice {
    Close,
    Stay,
}

enum Click {
    Stop,
    Hide,
    Dismiss,
}

pub struct Drains {
    tx: Sender<(u64, Event)>,
    rx: Receiver<(u64, Event)>,
    last_id: u64,
    preview: Option<Preview>,
    run: Option<Run>,
    close_asked: bool,
}

impl Default for Drains {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            last_id: 0,
            preview: None,
            run: None,
            close_asked: false,
        }
    }
}

impl Drains {
    fn running(&self) -> bool {
        self.run.as_ref().is_some_and(Run::running)
    }

    /// Whether `node` of the open context is being drained.
    pub fn is_draining(&self, node: &ObjectRef) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| run.running() && run.node == *node)
    }

    /// Ends what belongs to a context that is no longer open, and says so.
    pub fn leave_context(&mut self) {
        self.preview = None;
        if let Some(run) = self.run.as_mut().filter(|run| run.running()) {
            run.stop = None;
            run.left_context = true;
            run.open = true;
        }
    }

    /// Takes the events that arrived. Returns the cordoned node when it is one of `cluster`.
    pub fn poll(&mut self, cluster: Option<&Cluster>) -> Option<ResourceRow> {
        let mut cordoned = None;
        while let Ok((id, event)) = self.rx.try_recv() {
            match event {
                Event::Planned(result) => {
                    if let Some(preview) = self.preview.as_mut().filter(|open| open.id == id) {
                        preview.plan = match result {
                            Ok(plan) => Planning::Ready(plan),
                            Err(message) => Planning::Failed(message),
                        };
                    }
                }
                Event::Progress(event) => {
                    if let Some(run) = self.run.as_mut().filter(|run| run.id == id)
                        && let Some(row) = run.apply(event)
                        && cluster == Some(&run.cluster)
                    {
                        cordoned = Some(row);
                    }
                }
                Event::Ended(result) => {
                    if let Some(run) = self.run.as_mut().filter(|run| run.id == id) {
                        run.stop = None;
                        run.unchecked = None;
                        run.end = Some(result);
                    }
                }
            }
        }
        cordoned
    }

    /// Whether the window has to stay open because a drain runs; asks what to do with it.
    pub fn hold_close(&mut self) -> bool {
        // A drain that is already being stopped ends with the application.
        let hold = self.run.as_ref().is_some_and(|run| run.stop.is_some());
        self.close_asked = hold;
        hold
    }

    fn next_id(&mut self) -> u64 {
        self.last_id = self.last_id.wrapping_add(1);
        self.last_id
    }

    /// The button of the action bar that opens the preview. Returns whether it was clicked.
    pub fn button_ui(&self, ui: &mut egui::Ui, p: &Palette, enabled: bool) -> bool {
        let button = widgets::button(p, ButtonKind::Default, emoji::DRAIN, &t("drain-open"));
        let running = self.running();
        let mut response = ui.add_enabled(enabled && !running, button);
        if running {
            response = response.on_disabled_hover_text(t("drain-already-running"));
        }
        response.clicked()
    }

    /// Opens the preview of a drain of `node`.
    pub fn open(
        &mut self,
        ctx: &egui::Context,
        runtime: Option<&Runtime>,
        cluster: Option<&Cluster>,
        node: ObjectRef,
    ) {
        let id = self.next_id();
        if let (Some(runtime), Some(cluster)) = (runtime, cluster.cloned()) {
            let node = node.clone();
            let tx = self.tx.clone();
            let ctx = ctx.clone();
            runtime.spawn(async move {
                let result = plan(cluster.kubeconfig.as_deref(), &cluster.context, &node)
                    .await
                    .map_err(|error| error.to_string());
                let _ = tx.send((id, Event::Planned(result)));
                ctx.request_repaint();
            });
        }
        self.preview = Some(Preview::new(id, node));
    }

    fn start(
        &mut self,
        ctx: &egui::Context,
        runtime: Option<&Runtime>,
        cluster: Option<&Cluster>,
        node: ObjectRef,
        options: DrainOptions,
    ) {
        let (Some(runtime), Some(cluster)) = (runtime, cluster.cloned()) else {
            return;
        };
        let id = self.next_id();
        let (stop, stopped) = oneshot::channel();
        self.run = Some(Run {
            id,
            cluster: cluster.clone(),
            node: node.clone(),
            stop: Some(stop),
            cordoned: false,
            pods: Vec::new(),
            unchecked: None,
            end: None,
            left_context: false,
            open: true,
        });
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        runtime.spawn(async move {
            let report = |event| {
                let _ = tx.send((id, Event::Progress(event)));
                ctx.request_repaint();
            };
            let result = drain(
                cluster.kubeconfig.as_deref(),
                &cluster.context,
                &node,
                &options,
                stopped,
                report,
            )
            .await
            .map_err(|error| error.to_string());
            let _ = tx.send((id, Event::Ended(result)));
            ctx.request_repaint();
        });
    }

    /// Draws the notice of a drain whose dialog is hidden, and the open dialog. Returns the
    /// answer to [`Drains::hold_close`] once there is one.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        runtime: Option<&Runtime>,
        cluster: Option<&Cluster>,
    ) -> Option<CloseChoice> {
        self.notice(ui, p);
        let ctx = ui.ctx().clone();
        if self.close_asked {
            return self.close_dialog(&ctx, p);
        }
        self.run_dialog(&ctx, p);
        self.preview_dialog(&ctx, p, runtime, cluster);
        None
    }

    fn notice(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let Some(run) = self.run.as_mut().filter(|run| !run.open) else {
            return;
        };
        let mut dismiss = false;
        egui::Panel::top("drain-notice")
            .frame(
                Frame::new()
                    .fill(p.content_bg)
                    .stroke(Stroke::new(1.0, p.border))
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let headline = widgets::with_emoji(run.mark(), &run.headline());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let view = widgets::button(
                            p,
                            ButtonKind::Primary,
                            emoji::DETAILS,
                            &t("drain-view"),
                        );
                        if ui.add(view).clicked() {
                            run.open = true;
                        }
                        if !run.running() && ui.button(t("drain-dismiss")).clicked() {
                            dismiss = true;
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let label = RichText::new(headline).color(p.text_accent);
                            ui.add(egui::Label::new(label).truncate());
                        });
                    });
                });
            });
        if dismiss {
            self.run = None;
        }
    }

    fn close_dialog(&mut self, ctx: &egui::Context, p: &Palette) -> Option<CloseChoice> {
        let Some(run) = self.run.as_mut().filter(|run| run.running()) else {
            // It ended meanwhile: show how before the window goes.
            self.close_asked = false;
            return Some(CloseChoice::Stay);
        };
        let mut close = false;
        let mut stay = false;
        let escape = widgets::dialog(
            ctx,
            p,
            "drain-close-dialog",
            emoji::WARNING,
            &t("drain-close-title"),
            440.0,
            |ui| {
                ui.label(RichText::new(run.headline()).color(p.text_accent));
                ui.label(RichText::new(t("drain-close-prompt")).color(p.text_primary));
                let stop = widgets::button(
                    p,
                    ButtonKind::Caution,
                    emoji::STOPPED,
                    &t("drain-close-confirm"),
                );
                (close, stay) = widgets::dialog_actions(ui, stop, &t("drain-close-cancel"));
            },
        );
        let choice = if close {
            run.stop = None;
            CloseChoice::Close
        } else if stay || escape {
            CloseChoice::Stay
        } else {
            return None;
        };
        self.close_asked = false;
        Some(choice)
    }

    fn run_dialog(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(run) = self.run.as_mut().filter(|run| run.open) else {
            return;
        };
        let mut click = None;
        let escape = widgets::dialog(
            ctx,
            p,
            "drain-dialog",
            emoji::DRAIN,
            &t("drain-title"),
            dialog_width(ctx),
            |ui| click = run_ui(ui, p, run),
        );
        if escape && click.is_none() {
            click = Some(if run.running() {
                Click::Hide
            } else {
                Click::Dismiss
            });
        }
        match click {
            Some(Click::Stop) => run.stop = None,
            Some(Click::Hide) => run.open = false,
            Some(Click::Dismiss) => self.run = None,
            None => {}
        }
    }

    fn preview_dialog(
        &mut self,
        ctx: &egui::Context,
        p: &Palette,
        runtime: Option<&Runtime>,
        cluster: Option<&Cluster>,
    ) {
        let Some(preview) = self.preview.as_mut() else {
            return;
        };
        let mut confirm = false;
        let mut cancel = false;
        let escape = widgets::dialog(
            ctx,
            p,
            "drain-preview-dialog",
            emoji::DRAIN,
            &t("drain-title"),
            dialog_width(ctx),
            |ui| {
                let context = cluster.map_or("", |cluster| cluster.context.as_str());
                ui.label(names(&preview.node, context).color(p.text_accent));
                ui.label(RichText::new(t("drain-intro")).color(p.text_primary));
                ui.add_space(6.0);
                preview_ui(ui, p, preview);
                let start =
                    widgets::button(p, ButtonKind::Caution, emoji::DRAIN, &t("drain-start"));
                let ready = preview.ready();
                (confirm, cancel) = widgets::dialog_actions(
                    ui,
                    |ui: &mut egui::Ui| ui.add_enabled(ready, start),
                    &t("cancel"),
                );
            },
        );
        if confirm {
            if let Some(preview) = self.preview.take() {
                let options = preview.options();
                self.start(ctx, runtime, cluster, preview.node, options);
            }
        } else if cancel || escape {
            self.preview = None;
        }
    }
}

fn dialog_width(ctx: &egui::Context) -> f32 {
    DIALOG_WIDTH.min(ctx.content_rect().width() - 48.0)
}

fn names(node: &ObjectRef, context: &str) -> RichText {
    RichText::new(text_with_args(
        "drain-node",
        &[("node", node.name.clone()), ("context", context.to_owned())],
    ))
}

fn pod_name(pod: &PodId) -> String {
    format!("{}/{}", pod.namespace, pod.name)
}

fn counted(key: &str, count: usize) -> String {
    text_with_args_and_numbers(key, &[], &[("count", count as i64)])
}

/// A scrolling list that leaves `reserved` points of the window to the rest of the dialog.
fn pod_list(ui: &mut egui::Ui, reserved: f32, rows: impl FnOnce(&mut egui::Ui)) {
    egui::ScrollArea::vertical()
        .max_height((ui.ctx().content_rect().height() - reserved).clamp(80.0, 320.0))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            rows(ui);
        });
}

fn preview_ui(ui: &mut egui::Ui, p: &Palette, preview: &mut Preview) {
    let plan = match &preview.plan {
        Planning::Loading => {
            widgets::loading(ui, p, &t("drain-loading"));
            return;
        }
        Planning::Failed(message) => {
            widgets::message(ui, p, Level::Error, message);
            return;
        }
        Planning::Ready(plan) => plan,
    };
    pod_list(ui, 440.0, |ui| {
        let heading = |ui: &mut egui::Ui, key: &str, count: usize| {
            ui.label(
                RichText::new(counted(key, count))
                    .strong()
                    .color(p.text_accent),
            );
        };
        heading(ui, "drain-evict", plan.evict.len());
        for pod in &plan.evict {
            ui.label(RichText::new(pod_name(&pod.id)).color(p.text_primary));
            if !pod.unmanaged && !pod.empty_dir {
                continue;
            }
            ui.indent(("drain-blocker", &pod.id.uid), |ui| {
                if pod.unmanaged {
                    widgets::message(ui, p, Level::Warning, &t("drain-pod-unmanaged"));
                }
                if pod.empty_dir {
                    widgets::message(ui, p, Level::Warning, &t("drain-pod-empty-dir"));
                }
            });
        }
        if !plan.skip.is_empty() {
            ui.add_space(8.0);
            heading(ui, "drain-skip", plan.skip.len());
            for (pod, reason) in &plan.skip {
                ui.label(RichText::new(pod_name(pod)).color(p.text_primary));
                ui.indent(("drain-skip", &pod.uid), |ui| {
                    widgets::note(
                        ui,
                        p,
                        &t(match reason {
                            SkipReason::Mirror => "drain-skip-mirror",
                            SkipReason::DaemonSet => "drain-skip-daemonset",
                        }),
                    );
                });
            }
        }
    });
    ui.add_space(8.0);
    let unmanaged = plan.evict.iter().filter(|pod| pod.unmanaged).count();
    let empty_dir = plan.evict.iter().filter(|pod| pod.empty_dir).count();
    if unmanaged > 0 {
        ui.checkbox(
            &mut preview.options.evict_unmanaged,
            counted("drain-allow-unmanaged", unmanaged),
        );
    }
    if empty_dir > 0 {
        ui.checkbox(
            &mut preview.options.delete_empty_dir,
            counted("drain-allow-empty-dir", empty_dir),
        );
    }
    if plan.blockers(&preview.options).next().is_some() {
        widgets::message(ui, p, Level::Warning, &t("drain-needs-choice"));
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.checkbox(&mut preview.own_grace, t("drain-grace"));
        ui.add_enabled(
            preview.own_grace,
            // 0 would remove pods without waiting for their containers to end.
            egui::DragValue::new(&mut preview.grace_seconds)
                .range(1..=3600)
                .suffix(" s"),
        );
    });
    ui.horizontal(|ui| {
        let label = ui.label(t("drain-timeout"));
        ui.add(
            egui::DragValue::new(&mut preview.timeout_minutes)
                .range(1..=1440)
                .suffix(" min"),
        )
        .labelled_by(label.id);
    });
}

fn run_ui(ui: &mut egui::Ui, p: &Palette, run: &Run) -> Option<Click> {
    ui.label(names(&run.node, &run.cluster.context).color(p.text_accent));
    let headline = run.headline();
    if run.running() {
        widgets::loading(ui, p, &headline);
        ui.scope(|ui| {
            ui.visuals_mut().extreme_bg_color = p.slider_track;
            ui.add(
                egui::ProgressBar::new(run.gone() as f32 / run.pods.len().max(1) as f32)
                    .desired_height(8.0)
                    .fill(p.primary_fill),
            );
        });
    } else {
        let color = match &run.end {
            Some(Ok(DrainEnd::Drained)) => p.color_success,
            Some(Ok(DrainEnd::Uncordoned | DrainEnd::NodeGone) | Err(_)) => p.color_error,
            _ => p.color_warning,
        };
        ui.label(RichText::new(widgets::with_emoji(run.mark(), &headline)).color(color));
    }
    if let Some(Err(message)) = &run.end {
        widgets::message(ui, p, Level::Error, message);
    }
    if let Some(message) = &run.unchecked {
        let message = text_with_args("drain-unchecked", &[("message", message.clone())]);
        widgets::message(ui, p, Level::Warning, &message);
    }
    ui.add_space(6.0);
    pod_list(ui, 320.0, |ui| {
        let mut pods: Vec<_> = run.pods.iter().collect();
        // What failed comes first, what is done last. A refused pod keeps its place, as each
        // new request would move it.
        pods.sort_by_key(|(_, progress)| match progress {
            Some(PodProgress::Failed(_)) => 0,
            Some(PodProgress::Gone) => 2,
            _ => 1,
        });
        for (pod, progress) in pods {
            pod_ui(ui, p, pod, progress.as_ref(), run.running());
        }
    });
    ui.add_space(6.0);
    let after = match &run.end {
        None => "drain-stop-help",
        Some(Ok(DrainEnd::Uncordoned | DrainEnd::NodeGone)) => "drain-after-lost",
        Some(_) if run.cordoned => "drain-after",
        Some(_) => "drain-after-uncertain",
    };
    ui.label(RichText::new(t(after)).color(p.text_primary));
    ui.add_space(12.0);
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), widgets::ICON_BUTTON),
        Layout::right_to_left(Align::Center),
        |ui| {
            if !run.running() {
                return ui
                    .button(t("drain-close"))
                    .clicked()
                    .then_some(Click::Dismiss);
            }
            let stop = widgets::button(p, ButtonKind::Caution, emoji::STOPPED, &t("drain-stop"));
            if ui.add_enabled(run.stop.is_some(), stop).clicked() {
                return Some(Click::Stop);
            }
            ui.button(t("drain-hide")).clicked().then_some(Click::Hide)
        },
    )
    .inner
}

fn pod_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    pod: &PodId,
    progress: Option<&PodProgress>,
    running: bool,
) {
    let (mark, color, key) = match (progress, running) {
        (None, true) => (emoji::PENDING, p.text_primary, "drain-pod-waiting"),
        (None, false) => (emoji::STOPPED, p.text_primary, "drain-pod-untouched"),
        (Some(PodProgress::Requesting), true) => {
            (emoji::PENDING, p.text_primary, "drain-pod-requesting")
        }
        (Some(PodProgress::Requesting), false) => {
            (emoji::UNKNOWN, p.color_warning, "drain-pod-unknown")
        }
        (Some(PodProgress::Refused(_)), true) => {
            (emoji::PENDING, p.color_warning, "drain-pod-refused")
        }
        (Some(PodProgress::Refused(_)), false) => {
            (emoji::WARNING, p.color_warning, "drain-pod-not-evicted")
        }
        (Some(PodProgress::Terminating), true) => {
            (emoji::PENDING, p.text_primary, "drain-pod-terminating")
        }
        (Some(PodProgress::Terminating), false) => (
            emoji::WARNING,
            p.color_warning,
            "drain-pod-still-terminating",
        ),
        (Some(PodProgress::Gone), _) => (emoji::SUCCESS, p.color_success, "drain-pod-gone"),
        (Some(PodProgress::Failed(_)), _) => (emoji::ERROR, p.color_error, "drain-pod-failed"),
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(pod_name(pod)).color(p.text_primary));
        ui.label(
            RichText::new(widgets::with_emoji(mark, &t(key)))
                .size(text::SMALL)
                .color(color),
        );
    });
    if let Some(PodProgress::Refused(message) | PodProgress::Failed(message)) = progress {
        ui.indent(("drain-pod", &pod.uid), |ui| widgets::note(ui, p, message));
    }
}

#[cfg(test)]
mod tests {
    use kubecraft_core::drain::EvictedPod;

    use super::*;
    use crate::object_actions::tests::labels;

    fn cluster(context: &str) -> Cluster {
        Cluster {
            context: context.to_owned(),
            kubeconfig: None,
        }
    }

    fn node() -> ObjectRef {
        ObjectRef {
            title_key: "nav-nodes",
            namespace: None,
            name: "worker-1".to_owned(),
            uid: Some("node-uid".to_owned()),
        }
    }

    fn pod(name: &str) -> PodId {
        PodId {
            namespace: "shop".to_owned(),
            name: name.to_owned(),
            uid: format!("{name}-uid"),
        }
    }

    fn blocked_plan() -> DrainPlan {
        let evicted = |name: &str, unmanaged, empty_dir| EvictedPod {
            id: pod(name),
            unmanaged,
            empty_dir,
        };
        DrainPlan {
            evict: vec![
                evicted("alone", true, false),
                evicted("cache", false, true),
                evicted("web", false, false),
            ],
            skip: vec![(pod("agent"), SkipReason::DaemonSet)],
        }
    }

    fn previewed(result: Result<DrainPlan, String>) -> Drains {
        let mut drains = Drains::default();
        drains.open(&egui::Context::default(), None, None, node());
        let id = drains.preview.as_ref().expect("preview").id;
        drains.tx.send((id, Event::Planned(result))).expect("send");
        drains.poll(None);
        drains
    }

    /// A drain in `dev` and the signal that its task waits for.
    fn running() -> (Drains, oneshot::Receiver<()>) {
        let (stop, stopped) = oneshot::channel();
        let drains = Drains {
            run: Some(Run {
                id: 1,
                cluster: cluster("dev"),
                node: node(),
                stop: Some(stop),
                cordoned: true,
                pods: ["a", "b", "c"].map(|name| (pod(name), None)).into(),
                unchecked: None,
                end: None,
                left_context: false,
                open: true,
            }),
            ..Drains::default()
        };
        (drains, stopped)
    }

    fn send(drains: &mut Drains, event: Event) {
        drains.tx.send((1, event)).expect("send");
        drains.poll(Some(&cluster("dev")));
    }

    fn shown(drains: &mut Drains) -> Vec<(String, bool)> {
        labels(|ui| {
            drains.ui(ui, &Palette::of(true), None, Some(&cluster("dev")));
        })
    }

    fn disabled(shown: &[(String, bool)], text: &str) -> Option<bool> {
        let found = shown.iter().find(|(label, _)| label.contains(text));
        found.map(|(_, disabled)| *disabled)
    }

    /// Whether the button that starts the drain is disabled; the title begins like it.
    fn start_disabled(shown: &[(String, bool)]) -> Option<bool> {
        let button = widgets::with_emoji(emoji::DRAIN, "Drain");
        let found = shown.iter().find(|(label, _)| *label == button);
        found.map(|(_, disabled)| *disabled)
    }

    #[track_caller]
    fn assert_shows(shown: &[(String, bool)], texts: &[&str]) {
        for text in texts {
            assert!(
                disabled(shown, text).is_some(),
                "{text} is not in {shown:?}"
            );
        }
    }

    #[test]
    fn every_text_exists_in_every_language() {
        let source = include_str!("drain.rs");
        let keys: std::collections::BTreeSet<&str> = source
            .split('"')
            .filter(|part| part.starts_with("drain-") && !part.contains([' ', '\n']))
            // Identifiers of widgets.
            .filter(|key| !key.ends_with("-dialog"))
            .filter(|key| !["drain-", "drain-notice", "drain-pod", "drain-blocker"].contains(key))
            .collect();
        assert!(keys.len() > 40);
        for language in kubecraft_l10n::offered_languages() {
            let catalog = std::fs::read_to_string(format!(
                "{}/../kubecraft-l10n/locales/{language}/drain.ftl",
                env!("CARGO_MANIFEST_DIR")
            ))
            .expect("catalog");
            for key in &keys {
                let line = format!("{key} = ");
                assert!(
                    catalog.lines().any(|text| text.starts_with(&line)),
                    "{key} is missing in {language}"
                );
            }
        }
    }

    #[test]
    fn the_preview_waits_for_a_choice_about_each_blocker() {
        let mut drains = previewed(Ok(blocked_plan()));
        let labels = shown(&mut drains);
        assert_shows(
            &labels,
            &[
                "3 pods to evict",
                "shop/alone",
                "1 pod stays",
                "shop/agent",
                "Managed by a Daemon Set",
                "Evict the pod that no controller",
                "Delete the emptyDir data of 1 pod",
                "Tick the choices",
            ],
        );
        assert_eq!(start_disabled(&labels), Some(true));
        let options = &mut drains.preview.as_mut().expect("preview").options;
        assert!(!options.evict_unmanaged && !options.delete_empty_dir);
        options.evict_unmanaged = true;
        assert_eq!(start_disabled(&shown(&mut drains)), Some(true));
        let preview = drains.preview.as_mut().expect("preview");
        preview.options.delete_empty_dir = true;
        assert_eq!(start_disabled(&shown(&mut drains)), Some(false));
    }

    #[test]
    fn a_failed_preview_shows_the_error_and_cannot_start() {
        let mut drains = previewed(Err("the verb \"list\" is required".to_owned()));
        let labels = shown(&mut drains);
        assert_shows(&labels, &["the verb \"list\" is required"]);
        assert_eq!(start_disabled(&labels), Some(true));
    }

    #[test]
    fn the_settings_reach_the_drain() {
        let mut preview = Preview::new(1, node());
        assert_eq!(preview.options(), DrainOptions::default());
        preview.own_grace = true;
        preview.grace_seconds = 5;
        preview.timeout_minutes = 3;
        let options = preview.options();
        assert_eq!(options.grace_period, Some(5));
        assert_eq!(options.timeout, Duration::from_secs(180));
    }

    #[test]
    fn progress_and_errors_are_shown_per_pod() {
        let (mut drains, _stopped) = running();
        for (name, progress) in [
            ("a", PodProgress::Gone),
            ("b", PodProgress::Refused("the budget web".to_owned())),
            ("c", PodProgress::Failed("no access".to_owned())),
        ] {
            let event = DrainEvent::Pod(pod(name), progress);
            send(&mut drains, Event::Progress(event));
        }
        let labels = shown(&mut drains);
        assert_shows(
            &labels,
            &[
                "1 of 3 pods gone",
                "Refused for now",
                "the budget web",
                "no access",
                "the node stays cordoned",
            ],
        );
        send(&mut drains, Event::Ended(Ok(DrainEnd::Incomplete)));
        let labels = shown(&mut drains);
        assert_shows(
            &labels,
            &[
                "some pods could not be evicted",
                "Not evicted",
                "stays cordoned until you uncordon it",
            ],
        );
        assert_eq!(disabled(&labels, "Stop"), None);
    }

    #[test]
    fn a_lost_node_is_not_said_to_stay_cordoned() {
        for (end, text) in [
            (DrainEnd::Uncordoned, "the node is not cordoned"),
            (DrainEnd::NodeGone, "the node was deleted"),
        ] {
            let (mut drains, _stopped) = running();
            send(&mut drains, Event::Ended(Ok(end)));
            let labels = shown(&mut drains);
            assert_shows(&labels, &[text, "Evicted pods are not restored."]);
            assert_eq!(disabled(&labels, "stays cordoned"), None);
        }
    }

    #[test]
    fn a_hidden_drain_stays_visible_as_a_notice() {
        let (mut drains, _stopped) = running();
        drains.run.as_mut().expect("run").open = false;
        let labels = shown(&mut drains);
        assert_shows(&labels, &["Draining worker-1: 0 of 3 pods gone", "View"]);
        assert_eq!(disabled(&labels, "Dismiss"), None);
        send(&mut drains, Event::Ended(Ok(DrainEnd::Drained)));
        let labels = shown(&mut drains);
        assert_shows(&labels, &["worker-1 is drained", "Dismiss"]);
    }

    #[test]
    fn leaving_the_context_stops_the_drain_and_says_so() {
        let (mut drains, mut stopped) = running();
        drains.run.as_mut().expect("run").open = false;
        assert_eq!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        drains.leave_context();
        assert_eq!(
            stopped.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        assert_shows(&shown(&mut drains), &["Stopping the drain"]);
        send(&mut drains, Event::Ended(Ok(DrainEnd::Stopped)));
        assert_shows(
            &shown(&mut drains),
            &["you left the context dev", "stays cordoned"],
        );
    }

    #[test]
    fn a_node_of_another_context_is_not_put_in_the_list() {
        let row = || {
            Event::Progress(DrainEvent::Cordoned(Box::new(ResourceRow {
                name: "worker-1".to_owned(),
                namespace: None,
                age: String::new(),
                cells: Vec::new(),
                raw: serde_json::json!({}),
            })))
        };
        let (mut drains, _stopped) = running();
        drains.tx.send((1, row())).expect("send");
        assert!(drains.poll(Some(&cluster("prod"))).is_none());
        drains.tx.send((1, row())).expect("send");
        assert!(drains.poll(Some(&cluster("dev"))).is_some());
    }

    #[test]
    fn closing_the_window_asks_while_a_drain_runs() {
        assert!(!Drains::default().hold_close());
        let (mut drains, mut stopped) = running();
        assert!(drains.hold_close());
        assert_shows(
            &shown(&mut drains),
            &["A drain is running", "Stop and quit", "Keep draining"],
        );
        assert_eq!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        // Once it is being stopped, nothing holds the window any more.
        drains.run.as_mut().expect("run").stop = None;
        assert!(!drains.hold_close());

        let (mut drains, _stopped) = running();
        assert!(drains.hold_close());
        send(&mut drains, Event::Ended(Ok(DrainEnd::Drained)));
        let choice = drains.close_dialog(&egui::Context::default(), &Palette::of(true));
        assert_eq!(choice, Some(CloseChoice::Stay));
        assert!(!drains.hold_close());
    }

    #[test]
    fn dropping_the_application_state_stops_the_drain() {
        let (drains, mut stopped) = running();
        drop(drains);
        assert_eq!(
            stopped.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
    }

    #[test]
    fn only_one_drain_runs_at_a_time() {
        let (drains, _stopped) = running();
        let button = |drains: &Drains| {
            let labels = labels(|ui| {
                drains.button_ui(ui, &Palette::of(true), true);
            });
            disabled(&labels, "Drain")
        };
        assert_eq!(button(&drains), Some(true));
        assert!(drains.is_draining(&node()));
        assert_eq!(button(&Drains::default()), Some(false));
    }
}
