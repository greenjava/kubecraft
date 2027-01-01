//! State of the YAML tab: the edited text, the object it started from and the review that
//! leads to saving it. It holds no cluster connection; the app runs the [`Command`]s.

use eframe::egui::{self, RichText};
use kubecraft_core::diff::{ObjectDiff, diff_objects, diff_versions};
use kubecraft_core::edit::{
    DryRunOutcome, EditTarget, ReplaceOutcome, editable_object, is_newer, prepare_replacement,
    reapply_edits,
};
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
    saved: bool,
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

    pub fn holds(&self, target: &EditTarget) -> bool {
        self.target.as_ref() == Some(target)
    }

    /// Follows the watched object. Unsaved edits are never replaced, only flagged as
    /// outdated. Returns whether another object was opened.
    pub fn sync(&mut self, target: &EditTarget, live: Live<'_>) -> bool {
        let opened = !self.holds(target);
        if opened {
            self.reset();
            self.target = Some(target.clone());
        }
        match live {
            Live::Unknown => {}
            Live::Missing => self.missing = true,
            Live::Present(raw) => {
                self.missing = false;
                let newer = is_newer(raw, &self.base);
                let busy = self.dirty() || !matches!(self.stage, Stage::Editing);
                self.outdated = newer && busy;
                if newer && !busy {
                    self.load(editable_object(target.title_key, raw));
                }
            }
        }
        opened
    }

    fn load(&mut self, object: Value) {
        self.base_text = kubecraft_core::yaml_for_raw(&object);
        self.buffer.clone_from(&self.base_text);
        self.base = object;
        self.stage = Stage::Editing;
        self.error = None;
        self.overlaps.clear();
        self.outdated = false;
    }

    /// Validates the text, then opens the review and asks for a server-side check.
    pub fn start_review(&mut self) -> Option<Command> {
        let target = self.target.clone()?;
        self.saved = false;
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
        let target = self.target.clone()?;
        let Stage::Review {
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
        let object = object.clone();
        Some(self.command(target, object, true))
    }

    fn back_to_editing(&mut self) {
        // A check still running no longer matters.
        self.request = self.request.wrapping_add(1);
        self.stage = Stage::Editing;
    }

    /// Starts over from the live object, dropping the edits.
    fn reload_live(&mut self) {
        if let Stage::Conflict { live, .. } = std::mem::take(&mut self.stage) {
            self.load(live);
        }
    }

    /// Puts the edits on top of the live object and reviews the result.
    fn reapply(&mut self) -> Option<Command> {
        let Stage::Conflict { object, live, .. } = std::mem::take(&mut self.stage) else {
            return None;
        };
        let (merged, overlaps) = reapply_edits(&self.base, &object, &live);
        self.load(live);
        self.buffer = kubecraft_core::yaml_for_raw(&merged);
        self.overlaps = overlaps;
        self.start_review()
    }

    /// Takes the answer to the latest command; older ones are ignored.
    pub fn answer(&mut self, request: u64, answer: Answer) {
        if request != self.request {
            return;
        }
        let Stage::Review {
            object,
            check,
            failure,
            saving,
            ..
        } = &mut self.stage
        else {
            return;
        };
        let live = match answer {
            Answer::Checked(DryRunOutcome::Accepted) => {
                *check = Check::Accepted;
                return;
            }
            Answer::Checked(DryRunOutcome::Rejected(message)) => {
                *check = Check::Rejected(message);
                return;
            }
            Answer::Checked(DryRunOutcome::Unavailable(message)) => {
                *check = Check::Unavailable(message);
                return;
            }
            Answer::Saved(ReplaceOutcome::Failed(message)) => {
                *saving = false;
                *failure = Some(message);
                return;
            }
            Answer::Saved(ReplaceOutcome::Saved(stored)) => {
                let title_key = self.target.as_ref().map_or("", |target| target.title_key);
                self.load(editable_object(title_key, &stored));
                self.saved = true;
                return;
            }
            Answer::Checked(DryRunOutcome::Missing) | Answer::Saved(ReplaceOutcome::Missing) => {
                self.missing = true;
                self.stage = Stage::Editing;
                return;
            }
            Answer::Checked(DryRunOutcome::Conflict(live))
            | Answer::Saved(ReplaceOutcome::Conflict(live)) => live,
        };
        let title_key = self.target.as_ref().map_or("", |target| target.title_key);
        let live = editable_object(title_key, &live);
        let diff = diff_versions(&self.base, &live, &review::secret_labels());
        self.stage = Stage::Conflict {
            object: std::mem::take(object),
            live,
            diff,
        };
    }

    /// Save button and state of the edit, below the text. Returns whether to open the review.
    pub fn footer_ui(&mut self, ui: &mut egui::Ui, p: &Palette) -> bool {
        let dirty = self.dirty();
        self.saved &= !dirty;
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
        if self.saved {
            widgets::message(ui, p, Level::Success, &t("yaml-saved"));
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
        let kind = t(target.title_key);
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
                    kubecraft_l10n::text_with_args(
                        "yaml-overlaps",
                        &[("fields", self.overlaps.join(", "))],
                    )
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
            Stage::Conflict { diff, .. } => {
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
                        ui.label(RichText::new(t("conflict-explain")).color(p.text_primary));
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
                                reapply = ui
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
                    self.reload_live();
                } else if back || escape {
                    self.back_to_editing();
                }
                None
            }
        }
    }
}

/// Asks before dropping unsaved edits. Returns `Some(true)` to drop them, `Some(false)` to
/// stay.
pub fn leave_dialog(ctx: &egui::Context, p: &Palette) -> Option<bool> {
    let mut discard = false;
    let mut stay = false;
    let escape = widgets::dialog(
        ctx,
        p,
        "yaml-leave-dialog",
        emoji::WARNING,
        &t("yaml-leave-title"),
        420.0,
        |ui| {
            ui.label(RichText::new(t("yaml-leave-prompt")).color(p.text_primary));
            (discard, stay) = widgets::dialog_actions(
                ui,
                widgets::button(
                    p,
                    ButtonKind::Danger,
                    emoji::DELETE,
                    &t("yaml-leave-discard"),
                ),
                &t("yaml-leave-stay"),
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
            title_key: "nav-configmaps",
            namespace: Some("app".to_owned()),
            name: name.to_owned(),
        }
    }

    fn object(version: &str, value: &str) -> Value {
        json!({
            "metadata": {"name": "cfg", "namespace": "app", "resourceVersion": version},
            "data": {"key": value, "other": "x"}
        })
    }

    fn opened() -> YamlEditor {
        let mut editor = YamlEditor::default();
        assert!(editor.sync(&target("cfg"), Live::Present(&object("7", "old"))));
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
        assert!(!editor.sync(&target("cfg"), Live::Present(&object("8", "theirs"))));
        assert!(editor.buffer.contains("key: theirs"));
        assert!(!editor.dirty());

        let mut editor = edited();
        let text = editor.buffer.clone();
        editor.sync(&target("cfg"), Live::Present(&object("8", "theirs")));
        assert_eq!(editor.buffer, text);
        assert!(editor.outdated);
        editor.sync(&target("cfg"), Live::Missing);
        editor.sync(&target("cfg"), Live::Unknown);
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
        editor.answer(save.request, Answer::Saved(ReplaceOutcome::Saved(stored)));
        assert!(!editor.dirty());
        assert!(editor.saved);
        editor.sync(&target("cfg"), Live::Present(&object("7", "old")));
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
        editor.sync(&target("other"), Live::Unknown);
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
        editor.reload_live();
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
}
