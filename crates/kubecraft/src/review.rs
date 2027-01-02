//! Review step shown before an object is written to the cluster: what changes, what the API
//! server thinks of it, then confirm or go back. It knows nothing about the write itself.

use eframe::egui::{self, Color32, Frame, Margin, RichText, vec2};
use kubecraft_core::diff::{DiffRow, LineKind, ObjectDiff, SecretLabels};

use crate::theme::{Palette, text};
use crate::widgets::{self, ButtonKind, Level, emoji};

const DIALOG_WIDTH: f32 = 860.0;

fn t(key: &str) -> String {
    kubecraft_l10n::text(key)
}

/// Result of the server-side check of the reviewed object.
#[derive(Clone, Debug, PartialEq)]
pub enum Check {
    Running,
    Accepted,
    /// The server refuses the object; it cannot be confirmed.
    Rejected(String),
    /// The server could not check it; the user decides.
    Unavailable(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Confirm,
    Back,
}

/// Everything the review dialog shows.
pub struct Review<'a> {
    pub id: &'static str,
    pub title: &'a str,
    /// The object being written.
    pub subject: &'a str,
    /// Label of the confirm button.
    pub confirm: &'a str,
    /// Label of the confirm button when the server could not check the object.
    pub confirm_unchecked: &'a str,
    pub diff: &'a ObjectDiff,
    pub check: &'a Check,
    /// Something to weigh before confirming.
    pub warning: Option<&'a str>,
    /// Why the last confirmed write failed.
    pub failure: Option<&'a str>,
    /// Whether the confirmed write is running.
    pub writing: bool,
}

/// Placeholders of Secret values in the current language.
pub fn secret_labels() -> SecretLabels {
    SecretLabels {
        unchanged: t("review-secret-unchanged"),
        previous: t("review-secret-previous"),
        changed: t("review-secret-changed"),
        hidden: t("review-secret-hidden"),
    }
}

/// Whether the reviewed object may be written.
pub fn can_confirm(diff: &ObjectDiff, check: &Check, writing: bool) -> bool {
    !writing && !diff.is_empty() && matches!(check, Check::Accepted | Check::Unavailable(_))
}

/// Width of a dialog that holds a diff.
pub fn dialog_width(ctx: &egui::Context) -> f32 {
    DIALOG_WIDTH
        .min(ctx.content_rect().width() - 80.0)
        .max(280.0)
}

/// Shows the review and returns what the user chose.
pub fn dialog(ctx: &egui::Context, p: &Palette, review: &Review<'_>) -> Option<Choice> {
    let mut confirm = false;
    let mut back = false;
    let escape = widgets::dialog(
        ctx,
        p,
        review.id,
        emoji::DETAILS,
        review.title,
        dialog_width(ctx),
        |ui| {
            ui.label(RichText::new(review.subject).color(p.text_accent));
            ui.add_space(6.0);
            if review.diff.is_empty() {
                widgets::message(ui, p, Level::Info, &t("review-no-changes"));
            } else {
                diff_ui(ui, p, review.diff);
                ui.add_space(8.0);
                check_ui(ui, p, review.check);
            }
            if let Some(warning) = review.warning {
                widgets::message(ui, p, Level::Warning, warning);
            }
            if let Some(failure) = review.failure {
                widgets::message(ui, p, Level::Error, failure);
            }
            if review.writing {
                widgets::loading(ui, p, &t("review-saving"));
            }
            let label = match review.check {
                Check::Unavailable(_) => review.confirm_unchecked,
                _ => review.confirm,
            };
            ui.add_space(12.0);
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), widgets::ICON_BUTTON),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    confirm = ui
                        .add_enabled(
                            can_confirm(review.diff, review.check, review.writing),
                            widgets::button(p, ButtonKind::Primary, emoji::SAVE, label),
                        )
                        .clicked();
                    back = ui
                        .add_enabled(!review.writing, egui::Button::new(t("review-back")))
                        .clicked();
                },
            );
        },
    );
    if confirm {
        Some(Choice::Confirm)
    } else if (back || escape) && !review.writing {
        Some(Choice::Back)
    } else {
        None
    }
}

fn check_ui(ui: &mut egui::Ui, p: &Palette, check: &Check) {
    match check {
        Check::Running => widgets::loading(ui, p, &t("review-check-running")),
        Check::Accepted => {
            widgets::message(ui, p, Level::Success, &t("review-check-accepted"));
        }
        Check::Rejected(message) => {
            widgets::message(ui, p, Level::Error, &t("review-check-rejected"));
            ui.label(RichText::new(message).color(p.text_primary));
        }
        Check::Unavailable(message) => {
            widgets::message(ui, p, Level::Warning, &t("review-check-unavailable"));
            ui.label(RichText::new(message).color(p.text_primary));
        }
    }
}

/// Draws a diff with a summary, line numbers and `+`/`-` markers.
pub fn diff_ui(ui: &mut egui::Ui, p: &Palette, diff: &ObjectDiff) {
    let half = ui.ctx().content_rect().height() * 0.5;
    diff_ui_within(ui, p, diff, half);
}

/// [`diff_ui`] for a dialog that shows more than the diff.
pub fn diff_ui_within(ui: &mut egui::Ui, p: &Palette, diff: &ObjectDiff, max_height: f32) {
    widgets::note(
        ui,
        p,
        &kubecraft_l10n::text_with_args_and_numbers(
            "review-summary",
            &[],
            &[
                ("added", diff.added as i64),
                ("removed", diff.removed as i64),
            ],
        ),
    );
    ui.add_space(4.0);
    let font = egui::FontId::monospace(text::DENSE);
    let row_height = ui.fonts_mut(|fonts| fonts.row_height(&font)) + 2.0;
    let digits = diff
        .rows
        .iter()
        .filter_map(|row| match row {
            DiffRow::Line { old, new, .. } => (*old).max(*new),
            DiffRow::Skipped(_) => None,
        })
        .max()
        .unwrap_or(0)
        .to_string()
        .len();
    let max_height = max_height.max(120.0);
    widgets::field_frame(p).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::both()
            .id_salt("object-diff")
            .max_height(max_height)
            .auto_shrink([false, true])
            .show_rows(ui, row_height, diff.rows.len(), |ui, range| {
                ui.set_min_width(ui.available_width());
                for row in diff.rows.get(range).unwrap_or_default() {
                    row_ui(ui, p, row, digits, row_height);
                }
            });
    });
    if diff.clipped {
        ui.add_space(4.0);
        widgets::message(ui, p, Level::Warning, &t("review-clipped"));
    }
}

fn row_ui(ui: &mut egui::Ui, p: &Palette, row: &DiffRow, digits: usize, height: f32) {
    let (line, color, fill) = match row {
        DiffRow::Line {
            kind,
            old,
            new,
            text,
        } => {
            let (color, fill) = match kind {
                LineKind::Unchanged => (p.text_primary, Color32::TRANSPARENT),
                LineKind::Added => (p.color_success, p.color_success.gamma_multiply(0.12)),
                LineKind::Removed => (p.color_error, p.color_error.gamma_multiply(0.12)),
            };
            let number =
                |line: &Option<usize>| line.map(|line| line.to_string()).unwrap_or_default();
            (
                format!(
                    "{:>digits$} {:>digits$} {} {text}",
                    number(old),
                    number(new),
                    kind.marker()
                ),
                color,
                fill,
            )
        }
        DiffRow::Skipped(count) => (
            kubecraft_l10n::text_with_args_and_numbers(
                "review-skipped",
                &[],
                &[("count", *count as i64)],
            ),
            p.text_secondary,
            Color32::TRANSPARENT,
        ),
    };
    Frame::new()
        .fill(fill)
        .inner_margin(Margin::symmetric(4, 0))
        .show(ui, |ui| {
            ui.set_min_size(vec2(ui.available_width(), height));
            ui.add(
                egui::Label::new(
                    RichText::new(line)
                        .monospace()
                        .size(text::DENSE)
                        .color(color),
                )
                .extend(),
            );
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubecraft_core::diff::diff_lines;

    #[test]
    fn only_a_checked_or_uncheckable_change_can_be_confirmed() {
        let changed = diff_lines("a\n", "b\n");
        let message = || "reason".to_owned();
        assert!(can_confirm(&changed, &Check::Accepted, false));
        assert!(can_confirm(&changed, &Check::Unavailable(message()), false));
        assert!(!can_confirm(&changed, &Check::Running, false));
        assert!(!can_confirm(&changed, &Check::Rejected(message()), false));
        assert!(!can_confirm(&changed, &Check::Accepted, true));
        assert!(!can_confirm(
            &diff_lines("a\n", "a\n"),
            &Check::Accepted,
            false
        ));
    }

    #[test]
    fn secret_placeholders_tell_a_changed_value_from_the_previous_one() {
        let labels = secret_labels();
        assert_ne!(labels.previous, labels.changed);
        assert_ne!(labels.unchanged, labels.changed);
    }
}
