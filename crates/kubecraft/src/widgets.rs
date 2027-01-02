//! The shared component set. Screens compose these instead of painting their own controls,
//! so spacing, states, keyboard focus and accessible names stay the same everywhere.
//! `docs/DESIGN.md` describes when to use which component.

use egui::accesskit::Role;
use egui::{
    Align, Align2, Color32, CursorIcon, FontFamily, FontId, Frame, Layout, Margin, Pos2, Rect,
    RichText, Sense, Stroke, StrokeKind, WidgetInfo, pos2, vec2,
};
use egui_phosphor::regular as ph;

use crate::theme::{Palette, radius, text};

/// Emoji used outside the navigation, which has its own table in `nav.rs`.
///
/// The bundled fonts draw emoji in a single colour, tinted like the text beside them, so they
/// follow the palette's contrast. They cover only part of Unicode: a test checks each of these.
pub mod emoji {
    pub const SUCCESS: &str = "✔";
    pub const WARNING: &str = "⚠";
    pub const ERROR: &str = "❌";
    pub const PENDING: &str = "⏳";
    pub const FINISHED: &str = "🏁";
    pub const UNKNOWN: &str = "❓";
    pub const STOPPED: &str = "⏹";

    pub const ADD: &str = "➕";
    pub const DELETE: &str = "🗑";
    pub const REFRESH: &str = "🔄";
    pub const RUN: &str = "▶";
    pub const PAUSE: &str = "⏸";
    pub const TRIGGER: &str = "⚡";
    pub const CORDON: &str = "⛔";
    pub const DRAIN: &str = "⏬";
    pub const SAVE: &str = "💾";
    pub const OPEN_FILE: &str = "📂";
    pub const UNDO: &str = "↩";
    pub const SCALE: &str = "📏";
    pub const EDIT: &str = "✏";
    pub const LOGS: &str = "📜";
    pub const TERMINAL: &str = "💻";

    pub const FAVORITE_ON: &str = "★";
    pub const FAVORITE_OFF: &str = "☆";
    pub const SEARCH: &str = "🔍";
    pub const WELCOME: &str = "👋";
    pub const CPU: &str = "⚡";
    pub const MEMORY: &str = "💾";
    pub const CHART: &str = "📈";
    pub const DETAILS: &str = "📋";
    pub const LABEL: &str = "🏷";
    pub const NETWORK: &str = "🔌";
    pub const TOOLS: &str = "🔧";
    pub const SECTION_CONTEXTS: &str = "🌍";

    pub const LOCK: &str = "🔒";
    pub const SHIELD: &str = "🛡";

    pub const WINDOW: &str = "🖥";
    pub const APPLICATION: &str = "🏠";
    pub const APPEARANCE: &str = "🎨";
    pub const KUBERNETES: &str = "⎈";
    pub const THEME_SYSTEM: &str = "💻";
    pub const THEME_DARK: &str = "🌙";
    pub const THEME_LIGHT: &str = "☀";

    #[cfg(test)]
    pub const ALL: &[&str] = &[
        SUCCESS,
        WARNING,
        ERROR,
        PENDING,
        FINISHED,
        UNKNOWN,
        STOPPED,
        ADD,
        DELETE,
        REFRESH,
        RUN,
        PAUSE,
        TRIGGER,
        CORDON,
        DRAIN,
        SAVE,
        OPEN_FILE,
        UNDO,
        SCALE,
        EDIT,
        LOGS,
        TERMINAL,
        FAVORITE_ON,
        FAVORITE_OFF,
        SEARCH,
        WELCOME,
        CPU,
        MEMORY,
        CHART,
        DETAILS,
        LABEL,
        NETWORK,
        TOOLS,
        SECTION_CONTEXTS,
        LOCK,
        SHIELD,
        WINDOW,
        APPLICATION,
        APPEARANCE,
        KUBERNETES,
        THEME_SYSTEM,
        THEME_DARK,
        THEME_LIGHT,
    ];
}

/// Side of a square icon button.
pub const ICON_BUTTON: f32 = 28.0;
/// Height of a table row and of its header.
pub const TABLE_ROW: f32 = 32.0;

pub fn font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

/// Joins a leading emoji and a label with the spacing every component uses.
pub fn with_emoji(emoji: &str, label: &str) -> String {
    format!("{emoji}  {label}")
}

/// Mark for a pod phase, so the state never depends on colour alone.
pub fn phase_emoji(phase: &str) -> &'static str {
    match phase {
        "Running" => emoji::SUCCESS,
        "Pending" => emoji::PENDING,
        "Failed" => emoji::ERROR,
        "Succeeded" => emoji::FINISHED,
        _ => emoji::UNKNOWN,
    }
}

// ----------------------------------------------------------------- foundations

/// Outlines `rect` while `response` has the keyboard focus.
pub fn focus_ring(ui: &egui::Ui, p: &Palette, response: &egui::Response, rect: Rect) {
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            radius::CONTROL,
            Stroke::new(2.0, p.focus_ring),
            StrokeKind::Inside,
        );
    }
}

/// Gives a hand-painted control its role and name for assistive technology.
fn describe(response: &egui::Response, role: Role, selected: Option<bool>, label: &str) {
    response.widget_info(|| match selected {
        Some(selected) => WidgetInfo::selected(role, response.enabled(), selected, label),
        None => WidgetInfo::labeled(role, response.enabled(), label),
    });
}

/// Background of a page, around its cards.
pub fn page_frame(p: &Palette) -> Frame {
    Frame::new().fill(p.main_bg).inner_margin(Margin::same(16))
}

/// A content card without inner margin, for full-width tables.
pub fn panel_frame(p: &Palette) -> Frame {
    Frame::new()
        .fill(p.content_bg)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(radius::CARD)
}

/// A content card.
pub fn card_frame(p: &Palette) -> Frame {
    panel_frame(p).inner_margin(Margin::same(16))
}

/// A row of its own inside a card, such as one extension command.
pub fn inset_frame(p: &Palette) -> Frame {
    Frame::new()
        .fill(p.layout_bg)
        .corner_radius(radius::CONTROL)
        .inner_margin(Margin::same(10))
}

/// The box around a multi-line editor.
pub fn field_frame(p: &Palette) -> Frame {
    Frame::new()
        .fill(p.input_bg)
        .stroke(Stroke::new(1.0, p.input_border))
        .corner_radius(radius::CONTROL)
        .inner_margin(Margin::symmetric(8, 6))
}

/// The toolbar of a list page: title and item count, then `controls` laid out from the right.
/// On a narrow page the controls get a line of their own.
pub fn page_toolbar(
    ui: &mut egui::Ui,
    p: &Palette,
    emoji: &str,
    title: &str,
    count: &str,
    controls: impl FnOnce(&mut egui::Ui),
) {
    const ONE_LINE: f32 = 640.0;
    let heading = |ui: &mut egui::Ui| {
        let galley =
            ui.painter()
                .layout_no_wrap(count.to_owned(), font(text::SMALL), p.text_secondary);
        let title_width = (ui.available_width() - galley.size().x - 12.0).max(60.0);
        ui.scope(|ui| {
            ui.set_max_width(title_width);
            page_title(ui, p, emoji, title);
        });
        note(ui, p, count);
    };
    Frame::new()
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            let one_line = ui.available_width() >= ONE_LINE;
            if !one_line {
                ui.horizontal(heading);
            }
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    controls(ui);
                    if one_line {
                        ui.with_layout(Layout::left_to_right(Align::Center), heading);
                    }
                });
            });
        });
}

// ------------------------------------------------------------------------ text

pub fn page_title(ui: &mut egui::Ui, p: &Palette, emoji: &str, label: &str) -> egui::Response {
    let response = ui.add(
        egui::Label::new(
            RichText::new(with_emoji(emoji, label))
                .size(text::TITLE)
                .color(p.text_accent),
        )
        .truncate(),
    );
    describe(&response, Role::Heading, None, label);
    response
}

pub fn section_title(ui: &mut egui::Ui, p: &Palette, emoji: &str, label: &str) {
    let response = ui.label(
        RichText::new(with_emoji(emoji, label))
            .size(text::HEADING)
            .color(p.text_accent),
    );
    describe(&response, Role::Heading, None, label);
}

/// Quiet text: help below a field, a subtitle, a caption.
pub fn note(ui: &mut egui::Ui, p: &Palette, label: &str) -> egui::Response {
    ui.label(
        RichText::new(label)
            .size(text::SMALL)
            .color(p.text_secondary),
    )
}

// --------------------------------------------------------------------- buttons

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Default,
    /// The one action a screen or dialog is about.
    Primary,
    /// Grants or approves something that can change a cluster.
    Caution,
    /// Deletes something.
    Danger,
}

/// A text button; pass it to `ui.add` or `ui.add_enabled`.
pub fn button(p: &Palette, kind: ButtonKind, emoji: &str, label: &str) -> egui::Button<'static> {
    let caption = with_emoji(emoji, label);
    match kind {
        ButtonKind::Default => egui::Button::new(caption),
        ButtonKind::Primary => {
            egui::Button::new(RichText::new(caption).color(p.text_on_primary)).fill(p.primary_fill)
        }
        ButtonKind::Caution => {
            egui::Button::new(RichText::new(caption).color(p.text_on_primary)).fill(p.warning_fill)
        }
        ButtonKind::Danger => egui::Button::new(RichText::new(caption).color(p.text_on_primary))
            .fill(p.color_error_bg),
    }
}

/// A square icon-only button. The tooltip is also its accessible name.
pub fn icon_button(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: &str,
    tooltip: &str,
    enabled: bool,
    active: bool,
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(ICON_BUTTON, ICON_BUTTON), sense);
    let hovered = enabled && response.hovered();
    if active || hovered {
        ui.painter()
            .rect_filled(rect, radius::CONTROL, p.sidebar_item_hover);
    }
    let color = if !enabled {
        p.text_disabled
    } else if active || hovered {
        p.text_accent
    } else {
        p.text_primary
    };
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        icon,
        font(text::HEADING),
        color,
    );
    focus_ring(ui, p, &response, rect);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, tooltip));
    let response = if enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    };
    response.on_hover_text(tooltip)
}

/// One choice of a small exclusive set: a tab, a view or a mode.
pub fn segment(ui: &mut egui::Ui, p: &Palette, emoji: &str, label: &str, active: bool) -> bool {
    segment_filled(ui, p, emoji, label, active, p.primary_fill)
}

/// A `segment` whose active state has its own fill, which must carry white text.
pub fn segment_filled(
    ui: &mut egui::Ui,
    p: &Palette,
    emoji: &str,
    label: &str,
    active: bool,
    active_fill: Color32,
) -> bool {
    let (color, fill) = if active {
        (p.text_on_primary, active_fill)
    } else {
        (p.text_accent, p.layout_bg)
    };
    let response = ui.add(
        egui::Button::new(
            RichText::new(with_emoji(emoji, label))
                .size(text::DENSE)
                .color(color),
        )
        .fill(fill),
    );
    describe(&response, Role::RadioButton, Some(active), label);
    response.clicked()
}

/// One row of a menu that picks a value; the current one is highlighted.
pub fn menu_choice(ui: &mut egui::Ui, label: &str, current: bool) -> bool {
    let clicked = ui.selectable_label(current, label).clicked();
    if clicked {
        ui.close();
    }
    clicked
}

// ---------------------------------------------------------------------- fields

/// The search field: a magnifier, the text and an optional shortcut hint. The whole field
/// is `width` wide.
pub fn search_field(
    ui: &mut egui::Ui,
    p: &Palette,
    id: egui::Id,
    query: &mut String,
    hint: &str,
    shortcut: Option<&str>,
    width: f32,
) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 30.0), Sense::hover());
    let focused = ui.memory(|memory| memory.has_focus(id));
    let stroke = if focused {
        Stroke::new(2.0, p.primary)
    } else {
        Stroke::new(1.0, p.input_border)
    };
    ui.painter().rect(
        rect,
        radius::CONTROL,
        p.input_bg,
        stroke,
        StrokeKind::Inside,
    );
    ui.painter().text(
        pos2(rect.left() + 16.0, rect.center().y),
        Align2::CENTER_CENTER,
        emoji::SEARCH,
        font(text::BODY),
        p.text_secondary,
    );
    let mut right = rect.right() - 8.0;
    if let Some(shortcut) = shortcut.filter(|_| query.is_empty() && !focused) {
        let galley =
            ui.painter()
                .layout_no_wrap(shortcut.to_owned(), font(text::SMALL), p.text_secondary);
        right -= galley.size().x;
        let top = rect.center().y - galley.size().y * 0.5;
        ui.painter()
            .galley(pos2(right, top), galley, p.text_secondary);
        right -= 6.0;
    }
    let text_rect = Rect::from_min_max(
        pos2(rect.left() + 28.0, rect.top()),
        pos2(right.max(rect.left() + 40.0), rect.bottom()),
    );
    // A child of its own, so the field takes exactly `rect` from the caller's layout.
    let mut inner = ui.new_child(egui::UiBuilder::new().max_rect(text_rect));
    let response = inner.add(
        egui::TextEdit::singleline(query)
            .id(id)
            .frame(Frame::NONE)
            .align(egui::Align2::LEFT_CENTER)
            .min_size(text_rect.size())
            .desired_width(text_rect.width())
            .hint_text(hint.to_owned()),
    );
    response.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::TextInput, true, hint);
        info.current_text_value = Some(query.clone());
        info
    });
    response
}

// -------------------------------------------------------------------- messages

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Success,
    Info,
    Warning,
    Error,
}

impl Level {
    fn mark(self, p: &Palette) -> (&'static str, Color32) {
        match self {
            Level::Success => (emoji::SUCCESS, p.color_success),
            Level::Info => (emoji::DETAILS, p.color_info),
            Level::Warning => (emoji::WARNING, p.color_warning),
            Level::Error => (emoji::ERROR, p.color_error),
        }
    }
}

/// A one-line message inside a form or a list.
pub fn message(ui: &mut egui::Ui, p: &Palette, level: Level, label: &str) -> egui::Response {
    let (mark, color) = level.mark(p);
    ui.label(
        RichText::new(with_emoji(mark, label))
            .size(text::SMALL)
            .color(color),
    )
}

/// A framed message with a title, details and whatever `actions` adds below, such as Retry.
pub fn banner<R>(
    ui: &mut egui::Ui,
    p: &Palette,
    level: Level,
    title: &str,
    detail: &str,
    actions: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let (mark, color) = level.mark(p);
    Frame::new()
        .fill(p.main_bg)
        .stroke(Stroke::new(1.0, color))
        .corner_radius(radius::CONTROL)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new(with_emoji(mark, title)).color(color));
            if !detail.is_empty() {
                ui.label(RichText::new(detail).color(p.text_primary));
            }
            actions(ui)
        })
        .inner
}

/// A spinner with the text that says what is loading.
pub fn loading(ui: &mut egui::Ui, p: &Palette, label: &str) {
    ui.horizontal(|ui| {
        ui.add(egui::Spinner::new().size(text::HEADING).color(p.primary));
        ui.label(RichText::new(label).color(p.text_primary));
    });
}

/// What a list or a pane shows while it has nothing to show.
pub fn empty_state(ui: &mut egui::Ui, p: &Palette, emoji: &str, label: &str) {
    ui.add_space(32.0);
    ui.vertical_centered(|ui| {
        ui.label(
            RichText::new(emoji)
                .size(text::DISPLAY)
                .color(p.text_secondary),
        );
        ui.add_space(4.0);
        ui.label(RichText::new(label).color(p.text_primary));
    });
    ui.add_space(16.0);
}

// --------------------------------------------------------------------- dialogs

/// A modal dialog over a dimmed window. Escape asks to close it; a click outside does not,
/// so half-filled forms are not lost. Returns whether Escape was pressed.
pub fn dialog(
    ctx: &egui::Context,
    p: &Palette,
    id: &'static str,
    emoji: &str,
    title: &str,
    width: f32,
    body: impl FnOnce(&mut egui::Ui),
) -> bool {
    let modal = egui::Modal::new(egui::Id::unique(id))
        .frame(card_frame(p).shadow(ctx.global_style().visuals.window_shadow))
        .show(ctx, |ui| {
            ui.set_width(width);
            section_title(ui, p, emoji, title);
            ui.add_space(6.0);
            body(ui);
        });
    let outside = modal.backdrop_response.clicked();
    modal.should_close() && !outside
}

/// The button line that ends a dialog: Cancel, then the main action at the far right.
/// Returns `(confirmed, cancelled)`.
pub fn dialog_actions(ui: &mut egui::Ui, confirm: impl egui::Widget, cancel: &str) -> (bool, bool) {
    ui.add_space(12.0);
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), ICON_BUTTON),
        Layout::right_to_left(Align::Center),
        |ui| {
            let confirmed = ui.add(confirm).clicked();
            (confirmed, ui.button(cancel).clicked())
        },
    )
    .inner
}

// ------------------------------------------------------------------------ rows

/// A row of the sidebar or of the favourites list.
pub struct NavRow<'a> {
    pub emoji: &'a str,
    pub label: &'a str,
    pub active: bool,
    /// Child of an expandable section.
    pub child: bool,
    /// Whether the section is open; `None` for a page.
    pub expanded: Option<bool>,
    /// Whether the page is pinned, with the name of the pin button; `None` hides the pin.
    pub favorite: Option<(bool, &'a str)>,
}

/// Draws a navigation row. Returns its response and whether its pin was clicked. The pin of
/// an unpinned page shows up while the row is hovered or focused.
pub fn nav_row(ui: &mut egui::Ui, p: &Palette, row: NavRow<'_>) -> (egui::Response, bool) {
    let height = if row.child { 28.0 } else { 32.0 };
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let row_hovered = ui.rect_contains_pointer(rect);
    let color = if row.active {
        p.sidebar_active_text
    } else if row_hovered {
        p.text_accent
    } else {
        p.text_primary
    };
    if row.active {
        ui.painter().rect_filled(rect, 0, p.primary_fill);
        ui.painter().rect_filled(
            Rect::from_min_size(rect.left_top(), vec2(3.0, rect.height())),
            0,
            p.text_accent,
        );
    } else if row_hovered {
        ui.painter().rect_filled(rect, 0, p.sidebar_item_hover);
    }
    let left = rect.left() + if row.child { 28.0 } else { 10.0 };
    ui.painter().text(
        pos2(left + 9.0, rect.center().y),
        Align2::CENTER_CENTER,
        row.emoji,
        font(if row.child {
            text::DENSE
        } else {
            text::HEADING
        }),
        color,
    );
    let clip = Rect::from_min_max(rect.min, pos2(rect.right() - 30.0, rect.bottom()));
    ui.painter()
        .with_clip_rect(clip.intersect(ui.clip_rect()))
        .text(
            pos2(left + 28.0, rect.center().y),
            Align2::LEFT_CENTER,
            row.label,
            font(text::BODY),
            color,
        );
    let mark_at = pos2(rect.right() - 16.0, rect.center().y);
    if let Some(expanded) = row.expanded {
        let caret = if expanded {
            ph::CARET_UP
        } else {
            ph::CARET_DOWN
        };
        ui.painter().text(
            mark_at,
            Align2::CENTER_CENTER,
            caret,
            font(text::DENSE),
            color,
        );
    }
    let role = if row.expanded.is_some() {
        Role::Button
    } else {
        Role::Link
    };
    describe(
        &response,
        role,
        Some(row.expanded.unwrap_or(row.active)),
        row.label,
    );
    focus_ring(ui, p, &response, rect);

    let mut pin_clicked = false;
    if let Some((pinned, pin_label)) = row.favorite {
        let pin_rect = Rect::from_center_size(mark_at, vec2(26.0, rect.height()));
        let pin = ui.interact(pin_rect, response.id.with("pin"), Sense::click());
        if pinned || row_hovered || pin.has_focus() || response.has_focus() {
            let (mark, mark_color) = if pinned && !row.active {
                (emoji::FAVORITE_ON, p.color_warning)
            } else if pinned {
                (emoji::FAVORITE_ON, color)
            } else {
                (emoji::FAVORITE_OFF, color)
            };
            ui.painter().text(
                mark_at,
                Align2::CENTER_CENTER,
                mark,
                font(text::BODY),
                mark_color,
            );
        }
        describe(&pin, Role::Button, Some(pinned), pin_label);
        focus_ring(ui, p, &pin, pin_rect);
        pin_clicked = pin
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(pin_label)
            .clicked();
    }
    (
        response.on_hover_cursor(CursorIcon::PointingHand),
        pin_clicked,
    )
}

/// A rounded row with an emoji, a label and an optional subtitle, for menus, side tabs and
/// the context list.
pub fn list_row(
    ui: &mut egui::Ui,
    p: &Palette,
    emoji: &str,
    label: &str,
    subtitle: Option<&str>,
    active: bool,
    resting_fill: Color32,
) -> egui::Response {
    let height = if subtitle.is_some() { 46.0 } else { 32.0 };
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let (fill, color, quiet) = if active {
        (p.primary_fill, p.text_on_primary, p.text_on_primary)
    } else if response.hovered() {
        (p.table_hover, p.text_accent, p.text_primary)
    } else {
        (resting_fill, p.text_accent, p.text_secondary)
    };
    ui.painter().rect_filled(rect, radius::CONTROL, fill);
    if resting_fill != Color32::TRANSPARENT {
        let edge = if response.hovered() {
            p.primary
        } else {
            p.border
        };
        ui.painter().rect_stroke(
            rect,
            radius::CONTROL,
            Stroke::new(1.0, edge),
            StrokeKind::Inside,
        );
    }
    ui.painter().text(
        pos2(rect.left() + 18.0, rect.center().y),
        Align2::CENTER_CENTER,
        emoji,
        font(text::HEADING),
        color,
    );
    let clip = Rect::from_min_max(
        pos2(rect.left() + 36.0, rect.top()),
        pos2(rect.right() - 8.0, rect.bottom()),
    );
    let painter = ui.painter().with_clip_rect(clip.intersect(ui.clip_rect()));
    let line = |y: f32, value: &str, size: f32, color: Color32| {
        painter.text(
            pos2(clip.left(), y),
            Align2::LEFT_CENTER,
            value,
            font(size),
            color,
        );
    };
    match subtitle {
        Some(subtitle) => {
            line(rect.top() + 15.0, label, text::BODY, color);
            line(rect.top() + 33.0, subtitle, text::SMALL, quiet);
        }
        None => line(rect.center().y, label, text::BODY, color),
    }
    focus_ring(ui, p, &response, rect);
    describe(&response, Role::Button, Some(active), label);
    response.on_hover_cursor(CursorIcon::PointingHand)
}

// ---------------------------------------------------------------------- tables

/// Draws one clipped, left-aligned table cell.
pub fn cell(ui: &egui::Ui, row: Rect, cell: Rect, value: &str, color: Color32) {
    let clip = cell.intersect(row).intersect(ui.clip_rect());
    if clip.width() <= 0.0 {
        return;
    }
    ui.painter().with_clip_rect(clip).text(
        pos2(cell.left(), cell.center().y),
        Align2::LEFT_CENTER,
        value,
        font(text::DENSE),
        color,
    );
}

/// Allocates the header line of a table and paints its background.
pub fn table_header(ui: &mut egui::Ui, p: &Palette, width: f32) -> Rect {
    ui.spacing_mut().item_spacing.y = 0.0;
    let (rect, _) = ui.allocate_exact_size(vec2(width, TABLE_ROW), Sense::hover());
    ui.painter().rect_filled(rect, 0, p.table_header_bg);
    ui.painter()
        .hline(rect.x_range(), rect.bottom(), Stroke::new(1.0, p.border));
    rect
}

/// Allocates a table row and paints its background; `label` names it for screen readers.
pub fn table_row(
    ui: &mut egui::Ui,
    p: &Palette,
    width: f32,
    index: usize,
    selected: bool,
    label: &str,
) -> (Rect, egui::Response) {
    let (rect, response) = ui.allocate_exact_size(vec2(width, TABLE_ROW), Sense::click());
    let fill = if selected {
        p.table_selected
    } else if response.hovered() {
        p.table_hover
    } else if index % 2 == 1 {
        p.table_stripe
    } else {
        p.content_bg
    };
    ui.painter().rect_filled(rect, 0, fill);
    if selected {
        ui.painter().rect_filled(
            Rect::from_min_size(rect.left_top(), vec2(4.0, rect.height())),
            0,
            p.primary,
        );
    }
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    focus_ring(ui, p, &response, rect);
    describe(&response, Role::Row, Some(selected), label);
    (rect, response)
}

/// A dock tab with its close button. Returns the tab's response and whether it was closed.
pub fn dock_tab(
    ui: &mut egui::Ui,
    p: &Palette,
    emoji: &str,
    label: &str,
    close_label: &str,
    active: bool,
) -> (egui::Response, bool) {
    let (rect, response) = ui.allocate_exact_size(vec2(170.0, ICON_BUTTON), Sense::click());
    let hovered = ui.rect_contains_pointer(rect);
    if active || hovered {
        let fill = if active { p.content_bg } else { p.table_hover };
        ui.painter().rect_filled(rect, radius::CONTROL, fill);
    }
    if active {
        ui.painter().hline(
            rect.shrink(4.0).x_range(),
            rect.bottom() - 1.0,
            Stroke::new(2.0, p.primary),
        );
    }
    let color = if active || hovered {
        p.text_accent
    } else {
        p.text_primary
    };
    let glyph = |at: Pos2, value: &str| {
        ui.painter()
            .text(at, Align2::CENTER_CENTER, value, font(text::DENSE), color);
    };
    glyph(pos2(rect.left() + 14.0, rect.center().y), emoji);
    let close_rect =
        Rect::from_center_size(pos2(rect.right() - 14.0, rect.center().y), vec2(22.0, 22.0));
    let clip = Rect::from_min_max(
        pos2(rect.left() + 28.0, rect.top()),
        pos2(close_rect.left() - 2.0, rect.bottom()),
    );
    ui.painter()
        .with_clip_rect(clip.intersect(ui.clip_rect()))
        .text(
            pos2(clip.left(), rect.center().y),
            Align2::LEFT_CENTER,
            label,
            font(text::DENSE),
            color,
        );
    focus_ring(ui, p, &response, rect);
    describe(&response, Role::Tab, Some(active), label);

    let close = ui.interact(close_rect, response.id.with("close"), Sense::click());
    if close.hovered() {
        ui.painter()
            .rect_filled(close_rect, radius::CONTROL, p.layout_bg);
    }
    ui.painter().text(
        close_rect.center(),
        Align2::CENTER_CENTER,
        ph::X,
        font(text::SMALL),
        color,
    );
    focus_ring(ui, p, &close, close_rect);
    describe(&close, Role::Button, None, close_label);
    let closed = close
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(close_label)
        .clicked();
    (response.on_hover_cursor(CursorIcon::PointingHand), closed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_emoji_has_a_glyph_in_the_bundled_fonts() {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
        ctx.set_fonts(fonts);
        let mut navigation = Vec::new();
        for section in crate::nav::sections() {
            navigation.push((section.title_key, section.emoji));
            for item in &section.children {
                navigation.push((item.title_key, crate::nav::emoji(item.title_key)));
            }
        }
        let custom = "crd/example.test/widgets";
        navigation.push((custom, crate::nav::emoji(custom)));
        let shared = emoji::ALL.iter().map(|value| ("shared", *value));
        let mut missing = Vec::new();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            for (name, value) in shared.clone().chain(navigation.iter().copied()) {
                if !ui.fonts_mut(|fonts| fonts.has_glyphs(&font(text::BODY), value)) {
                    missing.push((name, value));
                }
            }
        });
        output.textures_delta.clear();
        missing.dedup();
        assert!(missing.is_empty(), "no glyph for {missing:?}");
    }

    #[test]
    fn pod_phases_have_distinct_marks() {
        let marks: std::collections::HashSet<_> =
            ["Running", "Pending", "Failed", "Succeeded", "Unknown"]
                .map(phase_emoji)
                .into_iter()
                .collect();
        assert_eq!(marks.len(), 5);
    }

    #[test]
    fn hand_painted_controls_expose_names_and_keyboard_activation() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let p = Palette::of(true);
        let mut clicks = 0;
        let mut names = Vec::new();
        let mut id = None;
        for pressed in [false, false, true] {
            let mut input = egui::RawInput::default();
            if pressed {
                input.events.push(egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let mut output = ctx.run_ui(input, |ui| {
                let response = icon_button(ui, &p, ph::GEAR, "Settings", true, false);
                clicks += usize::from(response.clicked());
                id = Some(response.id);
                nav_row(
                    ui,
                    &p,
                    NavRow {
                        emoji: "📦",
                        label: "Pods",
                        active: false,
                        child: true,
                        expanded: None,
                        favorite: Some((false, "Pin Pods")),
                    },
                );
            });
            output.textures_delta.clear();
            if let Some(id) = id {
                ctx.memory_mut(|memory| memory.request_focus(id));
            }
            if let Some(update) = output.platform_output.accesskit_update {
                names = update
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| node.label().map(str::to_owned))
                    .collect();
            }
        }
        assert_eq!(clicks, 1, "Enter activates the focused icon button");
        for expected in ["Settings", "Pods", "Pin Pods"] {
            assert!(
                names.iter().any(|name| name == expected),
                "{expected} is missing from {names:?}"
            );
        }
    }
}
