//! State of the YAML tab: the edited text, the object it started from and the review that
//! leads to saving it. It holds no cluster connection; the app runs the [`Command`]s.

use eframe::egui::{self, RichText};
use kubecraft_core::custom::ResourceKind;
use kubecraft_core::diff::{ObjectDiff, diff_objects, diff_versions};
use kubecraft_core::edit::{
    DryRunOutcome, EditTarget, ReplaceOutcome, api_version, editable_object, is_newer,
    prepare_replacement, reapply_edits, uid,
};
use kubecraft_l10n::text_with_args;
use serde_json::Value;

use crate::review::{self, Check, Choice, Review};
use crate::theme::Palette;
use crate::widgets::{self, ButtonKind, Level, emoji};

fn t(key: &str) -> String {
    kubecraft_l10n::text(key)
}

/// Request the app has to send to the cluster. Its answer comes back with the same number.
#[derive(Clone, Debug, PartialEq)]
pub struct Command {
    pub request: u64,
    pub target: EditTarget,
    pub object: Value,
    /// Whether to store the object rather than only check it.
    pub save: bool,
}

#[derive(Debug)]
pub enum Answer {
    Checked(DryRunOutcome),
    Saved(ReplaceOutcome),
}

#[derive(Debug, Default)]
enum Stage {
    #[default]
    Editing,
    Review {
        /// What was checked, in the version it was checked in.
        target: EditTarget,
        object: Value,
        diff: ObjectDiff,
        check: Check,
        failure: Option<String>,
        saving: bool,
    },
    /// The object changed on the server since the edit started.
    Conflict {
        object: Value,
        live: Value,
        diff: ObjectDiff,
        /// Whether it is another object, created under the same name.
        recreated: bool,
    },
}

/// What is known about the edited object in the cluster.
pub enum Live<'a> {
    /// The list is being loaded or could not be.
    Unknown,
    Missing,
    Present(&'a Value),
}

#[derive(Default)]
pub struct YamlEditor {
    target: Option<EditTarget>,
    base: Value,
    base_text: String,
    pub buffer: String,
    stage: Stage,
    request: u64,
    error: Option<String>,
    /// Text key that tells where the last edits went, while there are no new ones.
    saved: Option<&'static str>,
    /// The object to start over from once the user agrees to lose the edits.
    reload: Option<Value>,
    /// Fields changed both here and on the server when the edits were reapplied.
    overlaps: Vec<String>,
    outdated: bool,
    missing: bool,
}

impl YamlEditor {
    /// Forgets the object and its edits. Answers still on their way are ignored.
    pub fn reset(&mut self) {
        *self = Self {
            request: self.request.wrapping_add(1),
            ..Self::default()
        };
    }

    /// Whether the text differs from the object it started from.
    pub fn dirty(&self) -> bool {
        self.buffer != self.base_text
    }

    /// Whether there is something to lose or to answer: unsaved text, a review or a conflict.
    pub fn busy(&self) -> bool {
        self.dirty() || !matches!(self.stage, Stage::Editing)
    }

    /// Whether a confirmed write is on its way. It cannot be taken back, so its result has to
    /// be awaited.
    pub fn saving(&self) -> bool {
        matches!(self.stage, Stage::Review { saving: true, .. })
    }

    /// Whether the editor is open on this object of a page.
    pub fn shows(&self, page: &str, namespace: Option<&str>, name: &str) -> bool {
        self.target.as_ref().is_some_and(|target| {
            target.kind.page() == page
                && target.namespace.as_deref() == namespace
                && target.name == name
        })
    }

    /// Follows the watched object and the version its kind is read in. Unsaved edits are never
    /// replaced, only flagged as outdated. Returns whether another object was opened.
    pub fn sync(&mut self, target: EditTarget, live: Live<'_>) -> bool {
        let opened = !self
            .target
            .as_ref()
            .is_some_and(|open| open.same_object(&target));
        if opened {
            self.reset();
        }
        match live {
            Live::Unknown => {}
            Live::Missing => self.missing = true,
            Live::Present(raw) => {
                self.missing = false;
                let newer = is_newer(raw, &self.base);
                let busy = self.busy();
                self.outdated = newer && busy;
                if !busy && (newer || self.read_version(raw).is_some()) {
                    self.load(editable_object(&target.kind, raw));
                }
            }
        }
        // The object was checked for the other version, and can only be saved there. The text
        // stays, and `version_ui` explains what changed.
        if let Stage::Review {
            target: checked,
            saving: false,
            ..
        } = &self.stage
            && checked.kind.type_meta().ok() != target.kind.type_meta().ok()
        {
            self.back_to_editing();
        }
        self.target = Some(target);
        opened
    }

    /// The API version of `raw`, if the edit started from another one.
    fn read_version<'a>(&self, raw: &'a Value) -> Option<&'a str> {
        // Lists of built-in kinds, which have one version, leave it out.
        let version = api_version(raw);
        (!version.is_empty() && version != api_version(&self.base)).then_some(version)
    }

    fn load(&mut self, object: Value) {
        self.base_text = kubecraft_core::yaml_for_raw(&object);
        self.buffer.clone_from(&self.base_text);
        self.base = object;
        self.stage = Stage::Editing;
        self.error = None;
        self.reload = None;
        self.overlaps.clear();
        self.outdated = false;
    }

    /// Validates the text, then opens the review and asks for a server-side check.
    pub fn start_review(&mut self) -> Option<Command> {
        let target = self.target.clone()?;
        self.saved = None;
        self.error = None;
        let object = match prepare_replacement(&target, &self.base, &self.buffer) {
            Ok(object) => object,
            Err(error) => {
                self.error = Some(error.to_string());
                return None;
            }
        };
        let diff = diff_objects(Some(&self.base), &object, &review::secret_labels());
        let unchanged = diff.is_empty();
        self.stage = Stage::Review {
            target: target.clone(),
            object: object.clone(),
            diff,
            check: Check::Running,
            failure: None,
            saving: false,
        };
        (!unchanged).then(|| self.command(target, object, false))
    }

    fn command(&mut self, target: EditTarget, object: Value, save: bool) -> Command {
        self.request = self.request.wrapping_add(1);
        Command {
            request: self.request,
            target,
            object,
            save,
        }
    }

    fn confirm(&mut self) -> Option<Command> {
        let Stage::Review {
            target,
            object,
            diff,
            check,
            failure,
            saving,
        } = &mut self.stage
        else {
            return None;
        };
        if !review::can_confirm(diff, check, *saving) {
            return None;
        }
        *saving = true;
        *failure = None;
        let (target, object) = (target.clone(), object.clone());
        Some(self.command(target, object, true))
    }

    fn back_to_editing(&mut self) {
        // A check still running no longer matters.
        self.request = self.request.wrapping_add(1);
        self.stage = Stage::Editing;
    }

    /// Asks to start over from the live object.
    fn ask_reload(&mut self) {
        if let Stage::Conflict { live, .. } = &self.stage {
            self.reload = Some(live.clone());
        }
    }

    fn answer_reload(&mut self, discard: bool) {
        if let Some(object) = self.reload.take()
            && discard
        {
            self.load(object);
        }
    }

    /// Puts the edits on top of the live object and reviews the result.
    fn reapply(&mut self) -> Option<Command> {
        // The edits were made for an object that is gone, not for its successor.
        if !matches!(
            self.stage,
            Stage::Conflict {
                recreated: false,
                ..
            }
        ) {
            return None;
        }
        let Stage::Conflict { object, live, .. } = std::mem::take(&mut self.stage) else {
            return None;
        };
        let (merged, overlaps) = reapply_edits(&self.base, &object, &live);
        self.load(live);
        self.buffer = kubecraft_core::yaml_for_raw(&merged);
        self.overlaps = overlaps;
        self.start_review()
    }

    /// Takes the answer to the latest command; older ones are ignored. Returns whether the
    /// object was saved.
    pub fn answer(&mut self, request: u64, answer: Answer) -> bool {
        let saved = matches!(&answer, Answer::Saved(ReplaceOutcome::Saved(_)));
        request == self.request && self.take_answer(answer) && saved
    }

    /// Returns whether the answer was expected.
    fn take_answer(&mut self, answer: Answer) -> bool {
        let Some(kind) = self.target.as_ref().map(|target| target.kind.clone()) else {
            return false;
        };
        let Stage::Review {
            object,
            check,
            failure,
            saving,
            ..
        } = &mut self.stage
        else {
            return false;
        };
        let live = match answer {
            Answer::Checked(DryRunOutcome::Accepted) => {
                *check = Check::Accepted;
                return true;
            }
            Answer::Checked(DryRunOutcome::Rejected(message)) => {
                *check = Check::Rejected(message);
                return true;
            }
            Answer::Checked(DryRunOutcome::Unavailable(message)) => {
                *check = Check::Unavailable(message);
                return true;
            }
            Answer::Saved(ReplaceOutcome::Failed(message)) => {
                *saving = false;
                *failure = Some(message);
                return true;
            }
            Answer::Saved(ReplaceOutcome::Saved(stored)) => {
                self.load(editable_object(&kind, &stored));
                self.saved = Some("yaml-saved");
                return true;
            }
            Answer::Checked(DryRunOutcome::Missing) | Answer::Saved(ReplaceOutcome::Missing) => {
                self.missing = true;
                self.stage = Stage::Editing;
                return true;
            }
            Answer::Checked(DryRunOutcome::Conflict(live))
            | Answer::Saved(ReplaceOutcome::Conflict(live)) => live,
        };
        let live = editable_object(&kind, &live);
        let recreated = uid(&live) != uid(&self.base);
        // A write whose answer got lost, or someone else, may have made the same change.
        if !recreated && reapply_edits(&self.base, object, &live).0 == live {
            self.load(live);
            self.saved = Some("yaml-already-saved");
            return true;
        }
        let diff = diff_versions(&self.base, &live, &review::secret_labels());
        self.stage = Stage::Conflict {
            object: std::mem::take(object),
            live,
            diff,
            recreated,
        };
        true
    }

    /// Says that the edits were made for another version of the API than `raw` is read in.
    pub fn version_ui(&mut self, ui: &mut egui::Ui, p: &Palette, raw: &Value) {
        let Some(version) = self.read_version(raw).filter(|_| self.dirty()) else {
            return;
        };
        let args = [
            ("edited", api_version(&self.base).to_owned()),
            ("current", version.to_owned()),
        ];
        let reload = widgets::banner(
            ui,
            p,
            Level::Warning,
            &text_with_args("custom-version-title", &args),
            &text_with_args("custom-version-body", &args),
            |ui| {
                ui.add_space(8.0);
                ui.add(widgets::button(
                    p,
                    ButtonKind::Default,
                    emoji::REFRESH,
                    &t("custom-version-reload"),
                ))
                .clicked()
            },
        );
        ui.add_space(8.0);
        if reload {
            self.reload = Some(raw.clone());
        }
    }

    /// Save button and state of the edit, below the text. Returns whether to open the review.
    pub fn footer_ui(&mut self, ui: &mut egui::Ui, p: &Palette) -> bool {
        let dirty = self.dirty();
        if dirty {
            self.saved = None;
        }
        let mut save = false;
        ui.horizontal_wrapped(|ui| {
            save = ui
                .add_enabled(
                    dirty && !self.missing,
                    widgets::button(p, ButtonKind::Primary, emoji::SAVE, &t("save-yaml")),
                )
                .on_disabled_hover_text(t("yaml-nothing-to-save"))
                .clicked();
            if dirty {
                widgets::note(ui, p, &t("yaml-unsaved"));
            }
        });
        if let Some(key) = self.saved {
            widgets::message(ui, p, Level::Success, &t(key));
        }
        if self.missing {
            widgets::message(ui, p, Level::Warning, &t("yaml-missing"));
        } else if self.outdated {
            widgets::message(ui, p, Level::Info, &t("yaml-outdated"));
        }
        if let Some(error) = &self.error {
            widgets::message(ui, p, Level::Error, error);
        }
        save
    }

    /// Shows the review or the conflict, if any.
    pub fn dialogs(&mut self, ctx: &egui::Context, p: &Palette) -> Option<Command> {
        let target = self.target.as_ref()?;
        if self.reload.is_some() {
            if let Some(discard) = discard_dialog(ctx, p, "yaml-reload-prompt") {
                self.answer_reload(discard);
            }
            return None;
        }
        let kind = match &target.kind {
            ResourceKind::BuiltIn(title_key) => t(title_key),
            ResourceKind::Custom(kind) => kind.kind.clone(),
        };
        let subject = match &target.namespace {
            Some(namespace) => format!("{kind}: {namespace}/{}", target.name),
            None => format!("{kind}: {}", target.name),
        };
        match &self.stage {
            Stage::Editing => None,
            Stage::Review {
                diff,
                check,
                failure,
                saving,
                ..
            } => {
                let warning = (!self.overlaps.is_empty()).then(|| {
                    text_with_args("yaml-overlaps", &[("fields", self.overlaps.join(", "))])
                });
                let choice = review::dialog(
                    ctx,
                    p,
                    &Review {
                        id: "yaml-review-dialog",
                        title: &t("review-title"),
                        subject: &subject,
                        confirm: &t("review-confirm"),
                        confirm_unchecked: &t("review-confirm-unchecked"),
                        diff,
                        check,
                        warning: warning.as_deref(),
                        failure: failure.as_deref(),
                        writing: *saving,
                    },
                );
                match choice {
                    Some(Choice::Confirm) => self.confirm(),
                    Some(Choice::Back) => {
                        self.back_to_editing();
                        None
                    }
                    None => None,
                }
            }
            Stage::Conflict {
                diff, recreated, ..
            } => {
                let mut reload = false;
                let mut reapply = false;
                let mut back = false;
                let escape = widgets::dialog(
                    ctx,
                    p,
                    "yaml-conflict-dialog",
                    emoji::WARNING,
                    &t("conflict-title"),
                    review::dialog_width(ctx),
                    |ui| {
                        ui.label(RichText::new(subject.as_str()).color(p.text_accent));
                        let explain = if *recreated {
                            "conflict-recreated"
                        } else {
                            "conflict-explain"
                        };
                        ui.label(RichText::new(t(explain)).color(p.text_primary));
                        ui.add_space(6.0);
                        if diff.is_empty() {
                            widgets::note(ui, p, &t("conflict-no-visible-change"));
                        } else {
                            review::diff_ui(ui, p, diff);
                        }
                        ui.add_space(12.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(ui.available_width(), widgets::ICON_BUTTON),
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                reapply = !recreated
                                    && ui
                                        .add(widgets::button(
                                            p,
                                            ButtonKind::Primary,
                                            emoji::EDIT,
                                            &t("conflict-reapply"),
                                        ))
                                        .clicked();
                                reload = ui
                                    .add(widgets::button(
                                        p,
                                        ButtonKind::Danger,
                                        emoji::REFRESH,
                                        &t("conflict-reload"),
                                    ))
                                    .clicked();
                                back = ui.button(t("review-back")).clicked();
                            },
                        );
                    },
                );
                if reapply {
                    return self.reapply();
                }
                if reload {
                    self.ask_reload();
                } else if back || escape {
                    self.back_to_editing();
                }
                None
            }
        }
    }
}

/// Asks before leaving unsaved edits. Returns `Some(true)` to drop them, `Some(false)` to stay.
pub fn leave_dialog(ctx: &egui::Context, p: &Palette) -> Option<bool> {
    discard_dialog(ctx, p, "yaml-leave-prompt")
}

fn discard_dialog(ctx: &egui::Context, p: &Palette, prompt: &str) -> Option<bool> {
    let texts = [
        "yaml-leave-title",
        prompt,
        "yaml-leave-discard",
        "yaml-leave-stay",
    ];
    question_dialog(ctx, p, texts.map(t))
}

/// Asks whether to go on and lose something. The texts are the title, the question and the
/// labels to go on and to stay.
pub fn question_dialog(
    ctx: &egui::Context,
    p: &Palette,
    [title, prompt, go_on, keep]: [String; 4],
) -> Option<bool> {
    let mut discard = false;
    let mut stay = false;
    let escape = widgets::dialog(
        ctx,
        p,
        "yaml-leave-dialog",
        emoji::WARNING,
        &title,
        420.0,
        |ui| {
            ui.label(RichText::new(prompt).color(p.text_primary));
            (discard, stay) = widgets::dialog_actions(
                ui,
                widgets::button(p, ButtonKind::Danger, emoji::DELETE, &go_on),
                &keep,
            );
        },
    );
    if discard {
        Some(true)
    } else if stay || escape {
        Some(false)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target(name: &str) -> EditTarget {
        EditTarget {
            kind: "nav-configmaps".into(),
            namespace: Some("app".to_owned()),
            name: name.to_owned(),
        }
    }

    fn object(version: &str, value: &str) -> Value {
        json!({
            "metadata": {"name": "cfg", "namespace": "app", "uid": "uid-1", "resourceVersion": version},
            "data": {"key": value, "other": "x"}
        })
    }

    fn opened() -> YamlEditor {
        let mut editor = YamlEditor::default();
        assert!(editor.sync(target("cfg"), Live::Present(&object("7", "old"))));
        assert!(!editor.dirty());
        editor
    }

    fn edited() -> YamlEditor {
        let mut editor = opened();
        editor.buffer = editor.buffer.replace("key: old", "key: mine");
        assert!(editor.dirty());
        editor
    }

    #[test]
    fn watch_updates_refresh_untouched_text_only() {
        let mut editor = opened();
        assert!(!editor.sync(target("cfg"), Live::Present(&object("8", "theirs"))));
        assert!(editor.buffer.contains("key: theirs"));
        assert!(!editor.dirty());

        let mut editor = edited();
        let text = editor.buffer.clone();
        editor.sync(target("cfg"), Live::Present(&object("8", "theirs")));
        assert_eq!(editor.buffer, text);
        assert!(editor.outdated);
        editor.sync(target("cfg"), Live::Missing);
        editor.sync(target("cfg"), Live::Unknown);
        assert_eq!(editor.buffer, text);
        assert!(editor.missing);
    }

    #[test]
    fn an_older_list_does_not_bring_back_the_text_before_a_save() {
        let mut editor = edited();
        let check = editor.start_review().expect("check");
        assert!(!check.save);
        editor.answer(check.request, Answer::Checked(DryRunOutcome::Accepted));
        let save = editor.confirm().expect("save");
        assert!(save.save);
        assert_eq!(save.object, check.object);
        let stored = Box::new(object("9", "mine"));
        assert!(editor.answer(save.request, Answer::Saved(ReplaceOutcome::Saved(stored))));
        assert!(!editor.dirty());
        assert_eq!(editor.saved, Some("yaml-saved"));
        editor.sync(target("cfg"), Live::Present(&object("7", "old")));
        assert!(editor.buffer.contains("key: mine"));
    }

    #[test]
    fn nothing_is_sent_for_invalid_or_equivalent_text() {
        let mut editor = opened();
        editor.buffer.push_str("  broken: [");
        assert!(editor.start_review().is_none());
        assert!(editor.error.is_some());
        assert!(matches!(editor.stage, Stage::Editing));

        let mut editor = opened();
        editor.buffer.push_str("# a comment\n");
        assert!(editor.start_review().is_none());
        assert!(matches!(editor.stage, Stage::Review { .. }));
        assert!(editor.confirm().is_none());
    }

    #[test]
    fn a_refused_object_cannot_be_saved_but_an_unchecked_one_can() {
        let mut editor = edited();
        let check = editor.start_review().expect("check");
        assert!(editor.confirm().is_none(), "the check is still running");
        let refused = DryRunOutcome::Rejected("no".to_owned());
        editor.answer(check.request, Answer::Checked(refused));
        assert!(editor.confirm().is_none());

        editor.back_to_editing();
        let check = editor.start_review().expect("check");
        let unknown = DryRunOutcome::Unavailable("denied".to_owned());
        editor.answer(check.request, Answer::Checked(unknown));
        let save = editor.confirm().expect("save");
        assert!(editor.confirm().is_none(), "one save at a time");
        let failed = ReplaceOutcome::Failed("down".to_owned());
        editor.answer(save.request, Answer::Saved(failed));
        assert!(editor.dirty());
        assert!(editor.confirm().is_some(), "a failed save can be retried");
    }

    #[test]
    fn answers_to_an_abandoned_review_are_ignored() {
        let mut editor = edited();
        let check = editor.start_review().expect("check");
        editor.back_to_editing();
        editor.start_review().expect("second check");
        editor.answer(check.request, Answer::Checked(DryRunOutcome::Accepted));
        assert!(editor.confirm().is_none());

        let old = editor.request;
        editor.reset();
        editor.sync(target("other"), Live::Unknown);
        let live = Box::new(object("9", "theirs"));
        editor.answer(old, Answer::Checked(DryRunOutcome::Conflict(live)));
        assert!(matches!(editor.stage, Stage::Editing));
    }

    fn conflicted() -> YamlEditor {
        let mut editor = edited();
        let check = editor.start_review().expect("check");
        let mut live = object("9", "old");
        live["data"]["other"] = json!("theirs");
        editor.answer(
            check.request,
            Answer::Checked(DryRunOutcome::Conflict(Box::new(live))),
        );
        let Stage::Conflict { diff, .. } = &editor.stage else {
            panic!("expected a conflict");
        };
        assert_eq!((diff.added, diff.removed), (1, 1));
        assert!(editor.buffer.contains("key: mine"), "edits are kept");
        editor
    }

    #[test]
    fn a_conflict_keeps_the_edits_until_the_user_reloads() {
        let mut editor = conflicted();
        editor.back_to_editing();
        assert!(editor.dirty());
        assert!(editor.buffer.contains("key: mine"));

        let mut editor = conflicted();
        editor.ask_reload();
        editor.answer_reload(false);
        assert!(matches!(editor.stage, Stage::Conflict { .. }));
        assert!(editor.dirty());
        editor.ask_reload();
        editor.answer_reload(true);
        assert!(!editor.dirty());
        assert!(editor.buffer.contains("key: old"));
        assert!(editor.buffer.contains("other: theirs"));
    }

    #[test]
    fn reapplied_edits_are_reviewed_again_on_the_live_version() {
        let mut editor = conflicted();
        let check = editor.reapply().expect("check");
        assert!(!check.save);
        assert_eq!(check.object["metadata"]["resourceVersion"], "9");
        assert_eq!(check.object["data"]["key"], "mine");
        assert_eq!(check.object["data"]["other"], "theirs");
        assert!(editor.overlaps.is_empty());
        assert!(editor.dirty());
    }

    #[test]
    fn a_deleted_object_keeps_its_edits() {
        let mut editor = edited();
        let check = editor.start_review().expect("check");
        editor.answer(check.request, Answer::Checked(DryRunOutcome::Missing));
        assert!(editor.missing);
        assert!(editor.buffer.contains("key: mine"));
    }

    #[test]
    fn a_review_or_a_running_save_keeps_the_editor_busy() {
        let mut editor = opened();
        assert!(!editor.busy());
        // The same object in other words leaves nothing to save, but the review is open.
        editor.buffer.push_str("# a comment\n");
        editor.start_review();
        editor.buffer.clone_from(&editor.base_text);
        assert!(!editor.dirty() && editor.busy() && !editor.saving());

        let mut editor = edited();
        let check = editor.start_review().expect("check");
        editor.answer(check.request, Answer::Checked(DryRunOutcome::Accepted));
        assert!(!editor.saving());
        let save = editor.confirm().expect("save");
        assert!(editor.saving() && editor.busy());
        let stored = Box::new(object("9", "mine"));
        editor.answer(save.request, Answer::Saved(ReplaceOutcome::Saved(stored)));
        assert!(!editor.busy());
    }

    #[test]
    fn a_save_whose_answer_got_lost_is_recognised() {
        let mut editor = edited();
        let check = editor.start_review().expect("check");
        editor.answer(check.request, Answer::Checked(DryRunOutcome::Accepted));
        let save = editor.confirm().expect("save");
        let failed = ReplaceOutcome::Failed("no answer".to_owned());
        assert!(!editor.answer(save.request, Answer::Saved(failed)));
        let retry = editor.confirm().expect("retry");
        // It was stored, and the server changed its status since.
        let mut live = object("9", "mine");
        live["status"] = json!({"ready": true});
        let conflict = ReplaceOutcome::Conflict(Box::new(live));
        editor.answer(retry.request, Answer::Saved(conflict));
        assert!(!editor.busy());
        assert_eq!(editor.saved, Some("yaml-already-saved"));
        assert!(editor.buffer.contains("ready: true"));
    }

    #[test]
    fn edits_are_not_reapplied_to_an_object_created_again() {
        let mut editor = edited();
        let check = editor.start_review().expect("check");
        let mut live = object("9", "mine");
        live["metadata"]["uid"] = json!("uid-2");
        editor.answer(
            check.request,
            Answer::Checked(DryRunOutcome::Conflict(Box::new(live))),
        );
        assert!(matches!(
            editor.stage,
            Stage::Conflict {
                recreated: true,
                ..
            }
        ));
        assert!(editor.reapply().is_none());
        assert!(editor.buffer.contains("key: mine"));
        editor.ask_reload();
        editor.answer_reload(true);
        assert!(!editor.busy());
        assert_eq!(uid(&editor.base), Some("uid-2"));
    }

    #[test]
    fn the_editor_follows_the_version_of_a_custom_kind_but_keeps_edits() {
        let target = |version: &str| {
            let definition = json!({
                "metadata": {"name": "widgets.a.test"},
                "spec": {
                    "group": "a.test", "scope": "Cluster",
                    "names": {"kind": "Widget", "plural": "widgets"},
                    "versions": [{"name": version, "served": true, "storage": true}]
                }
            });
            let kind = kubecraft_core::custom::CustomKind::from_definition(&definition);
            EditTarget {
                kind: ResourceKind::Custom(std::sync::Arc::new(kind.expect("served"))),
                namespace: None,
                name: "web".to_owned(),
            }
        };
        // Reading it in another version does not change its resourceVersion.
        let object = |version: &str| {
            json!({ "apiVersion": format!("a.test/{version}"), "kind": "Widget",
                    "metadata": {"name": "web", "uid": "uid-1", "resourceVersion": "7"},
                    "spec": {version: 1} })
        };
        let mut editor = YamlEditor::default();
        assert!(editor.sync(target("v1"), Live::Present(&object("v1"))));
        assert!(!editor.sync(target("v2"), Live::Present(&object("v2"))));
        assert!(editor.buffer.contains("a.test/v2") && editor.buffer.contains("v2: 1"));

        editor.buffer = editor.buffer.replace("v2: 1", "v2: 5");
        assert!(editor.read_version(&object("v2")).is_none());
        assert!(!editor.sync(target("v3"), Live::Present(&object("v3"))));
        assert!(editor.buffer.contains("a.test/v2") && editor.buffer.contains("v2: 5"));
        assert_eq!(editor.read_version(&object("v3")), Some("a.test/v3"));
        assert!(editor.start_review().is_none());
        assert!(
            editor
                .error
                .as_ref()
                .is_some_and(|error| error.contains("a.test/v3"))
        );

        // Adapted to the new version, the edits can be saved.
        editor.buffer = editor.buffer.replace("a.test/v2", "a.test/v3");
        let check = editor.start_review().expect("check");
        editor.answer(check.request, Answer::Checked(DryRunOutcome::Accepted));

        // Another version before the confirmation closes the review and keeps the text.
        editor.sync(target("v4"), Live::Present(&object("v4")));
        assert!(matches!(editor.stage, Stage::Editing));
        assert!(editor.confirm().is_none());
        assert!(editor.buffer.contains("a.test/v3") && editor.buffer.contains("v2: 5"));

        // A save on its way keeps the version that was checked, and its answer is awaited.
        editor.sync(target("v3"), Live::Unknown);
        let check = editor.start_review().expect("check");
        editor.answer(check.request, Answer::Checked(DryRunOutcome::Accepted));
        let save = editor.confirm().expect("save");
        assert_eq!(save.target, target("v3"));
        editor.sync(target("v4"), Live::Unknown);
        assert!(editor.saving());
        let failed = Answer::Saved(ReplaceOutcome::Failed("no".to_owned()));
        editor.answer(save.request, failed);
        editor.sync(target("v4"), Live::Unknown);
        assert!(editor.confirm().is_none(), "needs a new check");
        editor.sync(target("v3"), Live::Unknown);

        editor.reload = Some(object("v3"));
        editor.answer_reload(true);
        assert!(!editor.dirty() && editor.buffer.contains("v3: 1"));
    }
}
