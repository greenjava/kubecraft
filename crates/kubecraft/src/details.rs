//! Draws the sections of the details drawer described by `kubecraft_core::details`.

use egui::{Color32, Frame, Label, Margin, RichText, Sense, TextWrapMode, vec2};
use kubecraft_core::{
    ContainerState, DetailEvent, DetailLabel, DetailSection, DetailSnapshot, DetailTable,
    DetailValue, ResourceCell, ResourceLink, Tone,
};
use kubecraft_l10n::{text as t, text_with_args, text_with_args_and_numbers};

use crate::app::{tone_color, tone_text};
use crate::theme::{Palette, radius, text};
use crate::widgets::{self, Level, emoji};

/// Longer texts start folded, so that one of them does not push the rest away.
const OPEN_BLOCK_LINES: usize = 4;
const OPEN_BLOCK_CHARS: usize = 240;

/// Draws `sections` and returns the link that was clicked.
pub fn sections_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    sections: &[DetailSection],
    timezone: &str,
) -> Option<ResourceLink> {
    let mut clicked = None;
    let mut group = None;
    for (index, section) in sections.iter().enumerate() {
        let title = label_text(&section.title);
        ui.push_id(("detail-section", index), |ui| {
            match section.group {
                Some(key) => {
                    if group != Some(key) {
                        widgets::section_title(ui, p, section_emoji(key), &t(key));
                        ui.add_space(6.0);
                    }
                    let color = match section.tone {
                        Tone::Normal => p.text_accent,
                        tone => tone_color(p, tone),
                    };
                    ui.label(
                        RichText::new(tone_text(&title, section.tone))
                            .size(text::BODY)
                            .strong()
                            .color(color),
                    );
                }
                None => {
                    let mark = match section.title {
                        DetailLabel::Key(key) => section_emoji(key),
                        DetailLabel::Name(_) => emoji::LABEL,
                    };
                    widgets::section_title(ui, p, mark, &title);
                }
            }
            ui.add_space(4.0);
            for (row, field) in section.fields.iter().enumerate() {
                ui.push_id(row, |ui| {
                    field_row(ui, p, &label_text(&field.label), |ui| {
                        value_ui(ui, p, &field.value, timezone, &mut clicked);
                    });
                });
            }
            if let Some(table) = section
                .table
                .as_ref()
                .filter(|table| !table.rows.is_empty())
            {
                table_ui(ui, p, table, timezone, &mut clicked);
            }
        });
        group = section.group;
        ui.add_space(14.0);
    }
    clicked
}

/// Draws the related resources and events, or what prevents showing them.
pub fn extras_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    snapshot: Option<&DetailSnapshot>,
    error: Option<&str>,
    timezone: &str,
    show_events: bool,
) -> Option<ResourceLink> {
    let mut clicked = None;
    if let Some(error) = error {
        widgets::banner(ui, p, Level::Error, &t("detail-load-failed"), error, |_| {});
        ui.add_space(14.0);
    }
    let Some(snapshot) = snapshot else {
        if error.is_none() {
            widgets::loading(ui, p, &t("detail-loading"));
        }
        return None;
    };
    for (index, related) in snapshot.related.iter().enumerate() {
        ui.push_id(("detail-related", index), |ui| {
            widgets::section_title(ui, p, section_emoji(related.title), &t(related.title));
            ui.add_space(4.0);
            match &related.table {
                Ok(table) if table.rows.is_empty() => {
                    let key = if related.truncated {
                        "detail-incomplete"
                    } else {
                        "detail-none"
                    };
                    widgets::note(ui, p, &t(key));
                }
                Ok(table) => {
                    table_ui(ui, p, table, timezone, &mut clicked);
                    if related.truncated {
                        widgets::note(
                            ui,
                            p,
                            &text_with_args(
                                "detail-truncated",
                                &[("count", table.rows.len().to_string())],
                            ),
                        );
                    }
                }
                Err(message) => {
                    widgets::message(ui, p, Level::Error, message);
                }
            }
        });
        ui.add_space(14.0);
    }
    if show_events {
        widgets::section_title(ui, p, section_emoji("nav-events"), &t("nav-events"));
        ui.add_space(4.0);
        match &snapshot.events {
            Ok(events) if events.is_empty() => {
                widgets::note(ui, p, &t("detail-no-events"));
            }
            Ok(events) => {
                for event in events {
                    event_ui(ui, p, event, timezone);
                }
            }
            Err(message) => {
                widgets::message(ui, p, Level::Error, message);
            }
        }
    }
    clicked
}

fn section_emoji(key: &str) -> &'static str {
    match key {
        "detail-status" => emoji::CHART,
        "detail-containers" | "detail-init-containers" | "detail-ephemeral-containers" => {
            crate::nav::emoji("nav-pods")
        }
        "detail-volumes" => crate::nav::emoji("nav-persistentvolumes"),
        "detail-connection" | "col-addresses" | "detail-ingress" | "detail-egress" => {
            emoji::NETWORK
        }
        "detail-system" => emoji::WINDOW,
        "detail-configuration" | "detail-scheduling" => emoji::TOOLS,
        "col-data" => emoji::DETAILS,
        key if key.starts_with("nav-") => crate::nav::emoji(key),
        _ => emoji::LABEL,
    }
}

pub fn label_text(label: &DetailLabel) -> String {
    match label {
        DetailLabel::Key(key) => t(key),
        DetailLabel::Name(name) => name.clone(),
    }
}

fn line(value: &str, color: Color32) -> Label {
    Label::new(RichText::new(value).size(text::DENSE).color(color)).wrap()
}

/// A label on the left, its value on the right and a thin line below.
fn field_row(ui: &mut egui::Ui, p: &Palette, label: &str, value: impl FnOnce(&mut egui::Ui)) {
    let width = ui.available_width();
    let label_width = (width * 0.32).clamp(96.0, 180.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.vertical(|ui| {
            ui.set_width(label_width);
            ui.add(line(label, p.text_primary));
        });
        ui.add_space(12.0);
        ui.vertical(|ui| {
            ui.set_width((width - label_width - 12.0).max(40.0));
            ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
            // Rows as high as their text, so that boxes line up with the label.
            ui.spacing_mut().interact_size.y = 0.0;
            value(ui);
        });
    });
    row_line(ui, p);
}

fn row_line(ui: &mut egui::Ui, p: &Palette) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 7.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, (1.0, p.border));
}

fn value_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    value: &DetailValue,
    timezone: &str,
    clicked: &mut Option<ResourceLink>,
) {
    match value {
        DetailValue::Text(cell) => {
            ui.add(line(
                &tone_text(&cell.text, cell.tone),
                tone_color(p, cell.tone),
            ));
        }
        DetailValue::State(state) => {
            ui.add(line(
                &tone_text(&state_text(state), state.tone),
                tone_color(p, state.tone),
            ));
        }
        DetailValue::Time(time) => {
            ui.add(line(&time_text(time, timezone), p.text_accent));
        }
        DetailValue::Word(key) => {
            ui.add(line(&t(key), p.text_accent));
        }
        DetailValue::Chips(chips) => {
            ui.horizontal_wrapped(|ui| {
                for cell in chips {
                    chip(ui, p, cell);
                }
            });
        }
        DetailValue::Items(items) => {
            let title =
                text_with_args_and_numbers("detail-items", &[], &[("count", items.len() as i64)]);
            fold(ui, p, &title, items.len() == 1, |ui| {
                for item in items {
                    ui.add(line(item, p.text_accent));
                }
            });
        }
        DetailValue::Block(block) => {
            let lines = block.lines().count();
            if lines <= OPEN_BLOCK_LINES && block.chars().count() <= OPEN_BLOCK_CHARS {
                block_ui(ui, p, block);
            } else {
                let title =
                    text_with_args_and_numbers("detail-lines", &[], &[("count", lines as i64)]);
                fold(ui, p, &title, false, |ui| block_ui(ui, p, block));
            }
        }
        DetailValue::Link { text: label, link } => {
            let response = ui.add(
                Label::new(
                    RichText::new(label)
                        .size(text::DENSE)
                        .underline()
                        .color(p.color_info),
                )
                .wrap()
                .selectable(false)
                .sense(Sense::click()),
            );
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Link, ui.is_enabled(), label)
            });
            widgets::focus_ring(ui, p, &response, response.rect.expand(2.0));
            if response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                *clicked = Some(link.clone());
            }
        }
    }
}

fn fold(ui: &mut egui::Ui, p: &Palette, title: &str, open: bool, body: impl FnOnce(&mut egui::Ui)) {
    egui::CollapsingHeader::new(RichText::new(title).size(text::DENSE).color(p.text_accent))
        .id_salt("fold")
        .default_open(open)
        .show_unindented(ui, body);
}

fn block_ui(ui: &mut egui::Ui, p: &Palette, block: &str) {
    Frame::new()
        .fill(p.layout_bg)
        .corner_radius(radius::CONTROL)
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.add(
                Label::new(
                    RichText::new(block)
                        .monospace()
                        .size(text::SMALL)
                        .color(p.text_accent),
                )
                .wrap(),
            );
        });
}

/// A short value in a box. One that is wider than the drawer is cut; hovering shows it all.
fn chip(ui: &mut egui::Ui, p: &Palette, cell: &ResourceCell) {
    const PADDING: egui::Vec2 = vec2(8.0, 3.0);
    let shown = tone_text(&cell.text, cell.tone);
    let color = tone_color(p, cell.tone);
    let max_width = (ui.max_rect().width() - 2.0 * PADDING.x).max(24.0);
    let galley = egui::WidgetText::from(RichText::new(shown).size(text::DENSE).color(color))
        .into_galley(
            ui,
            Some(TextWrapMode::Truncate),
            max_width,
            egui::TextStyle::Body,
        );
    let cut = galley.elided;
    let (rect, response) = ui.allocate_exact_size(galley.size() + 2.0 * PADDING, Sense::hover());
    ui.painter().rect_filled(rect, radius::CONTROL, p.layout_bg);
    ui.painter().galley(rect.min + PADDING, galley, color);
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), &cell.text));
    if cut {
        response.on_hover_text(&cell.text);
    }
}

fn state_text(state: &ContainerState) -> String {
    let shown = match &state.reason {
        Some(reason) => format!("{}: {reason}", state.state),
        None => state.state.clone(),
    };
    if let Some(code) = state.exit_code {
        text_with_args(
            "detail-state-exit",
            &[("state", shown), ("code", code.to_string())],
        )
    } else if state.ready {
        text_with_args("detail-state-ready", &[("state", shown)])
    } else {
        shown
    }
}

pub fn time_text(time: &str, timezone: &str) -> String {
    match kubecraft_core::preferences::age_and_clock(timezone, time) {
        Some((age, date)) => text_with_args("detail-time", &[("age", age), ("date", date)]),
        None => time.to_owned(),
    }
}

/// A table that wraps its cells instead of scrolling sideways.
fn table_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    table: &DetailTable,
    timezone: &str,
    clicked: &mut Option<ResourceLink>,
) {
    const GAP: f32 = 10.0;
    let count = table.columns.len().max(1);
    // Names and rules, which come first, are the longest values.
    let unit = (ui.available_width() - GAP * (count - 1) as f32).max(40.0) / (count as f32 + 1.0);
    let width = |column: usize| if column == 0 { 2.0 * unit } else { unit };
    let row = |ui: &mut egui::Ui, cell: &mut dyn FnMut(&mut egui::Ui, usize)| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            for column in 0..count {
                ui.vertical(|ui| {
                    ui.set_width(width(column));
                    cell(ui, column);
                });
            }
        });
        row_line(ui, p);
    };
    row(ui, &mut |ui, column| {
        if let Some(key) = table.columns.get(column) {
            ui.add(line(&t(key), p.text_secondary));
        }
    });
    for (index, values) in table.rows.iter().enumerate() {
        ui.push_id(index, |ui| {
            row(ui, &mut |ui, column| {
                if let Some(value) = values.get(column) {
                    value_ui(ui, p, value, timezone, clicked);
                }
            });
        });
    }
}

fn event_ui(ui: &mut egui::Ui, p: &Palette, event: &DetailEvent, timezone: &str) {
    let tone = if event.warning {
        Tone::Warning
    } else {
        Tone::Normal
    };
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(tone_text(&event.reason, tone))
                .size(text::DENSE)
                .strong()
                .color(tone_color(p, tone)),
        );
        if event.count > 1 {
            widgets::note(ui, p, &format!("×{}", event.count));
        }
        if let Some(time) = &event.last_seen {
            widgets::note(ui, p, &time_text(time, timezone));
        }
    });
    if !event.message.is_empty() {
        ui.add(line(&event.message, p.text_primary));
    }
    if !event.source.is_empty() {
        widgets::note(ui, p, &event.source);
    }
    row_line(ui, p);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    /// The core names labels by key without depending on the catalogs, so check them here.
    #[test]
    fn every_label_of_the_core_is_in_both_catalogs() {
        let catalogs = [
            [
                include_str!("../../kubecraft-l10n/locales/en/details.ftl"),
                include_str!("../../kubecraft-l10n/locales/en/columns.ftl"),
                include_str!("../../kubecraft-l10n/locales/en/app.ftl"),
                include_str!("../../kubecraft-l10n/locales/en/cluster.ftl"),
                include_str!("../../kubecraft-l10n/locales/en/nav.ftl"),
            ],
            [
                include_str!("../../kubecraft-l10n/locales/fr/details.ftl"),
                include_str!("../../kubecraft-l10n/locales/fr/columns.ftl"),
                include_str!("../../kubecraft-l10n/locales/fr/app.ftl"),
                include_str!("../../kubecraft-l10n/locales/fr/cluster.ftl"),
                include_str!("../../kubecraft-l10n/locales/fr/nav.ftl"),
            ],
        ];
        let core = include_str!("../../kubecraft-core/src/details.rs");
        let custom = include_str!("../../kubecraft-core/src/details/custom.rs");
        let code = |file: &'static str| file.split("#[cfg(test)]").next().unwrap_or(file);
        let used: BTreeSet<&str> = code(core)
            .split('"')
            .chain(code(custom).split('"'))
            .chain(include_str!("details.rs").split('"'))
            .filter(|word| {
                ["detail-", "col-", "graph-", "pod-", "nav-"]
                    .iter()
                    .any(|prefix| word.len() > prefix.len() && word.starts_with(prefix))
                    && word.chars().all(|c| c.is_ascii_lowercase() || c == '-')
            })
            // Ids of the interface, not messages.
            .filter(|word| !matches!(*word, "detail-section" | "detail-related"))
            .collect();
        assert!(used.len() > 100);
        for catalog in catalogs {
            let keys: BTreeSet<&str> = catalog
                .iter()
                .flat_map(|file| file.lines())
                .filter_map(|line| line.split_once(" =").map(|(key, _)| key))
                .collect();
            let missing: Vec<_> = used.difference(&keys).collect();
            assert!(missing.is_empty(), "missing messages: {missing:?}");
        }
    }
}
