//! Freelens-inspired visual theme for Kubecraft.
//!
//! Colours mirror the Freelens default theme tokens (dark and light) so the native UI
//! reads like the reference interface: slate-grey chrome, teal primary accent, content
//! panels and a status bar in the primary colour.

use egui::{Color32, Context, FontFamily, FontId, Stroke, TextStyle, Visuals};

/// The type scale, in points. Use these instead of literal sizes so every screen shares
/// the same steps; nothing is smaller than [`text::SMALL`].
pub mod text {
    /// Captions, help texts, subtitles, chart labels and the status bar.
    pub const SMALL: f32 = 12.0;
    /// Dense rows: tables, tabs, detail grids and the dock.
    pub const DENSE: f32 = 13.0;
    /// Default text, buttons and navigation rows.
    pub const BODY: f32 = 14.0;
    /// Section headings and dialog titles.
    pub const HEADING: f32 = 16.0;
    /// Page titles.
    pub const TITLE: f32 = 20.0;
    /// Headline figures and the welcome title.
    pub const DISPLAY: f32 = 28.0;
}

/// Corner radii. Full-width rows and window chrome stay square.
pub mod radius {
    /// Buttons, fields, tabs and highlighted rows.
    pub const CONTROL: u8 = 5;
    /// Cards, panels, menus and dialogs.
    pub const CARD: u8 = 8;
}

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb(
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
    )
}

/// The palette used across the application for one appearance.
#[derive(Clone, Copy, Debug)]
pub struct Palette {
    /// Brand accent for icons, markers and outlines. Do not put text on it.
    pub primary: Color32,
    /// Brand surface that carries `text_on_primary`.
    pub primary_fill: Color32,
    /// Surface of the controls that grant write access; carries white text.
    pub warning_fill: Color32,
    pub slider_track: Color32,
    pub main_bg: Color32,
    pub content_bg: Color32,
    pub layout_bg: Color32,
    pub layout_tabs_bg: Color32,
    pub sidebar_bg: Color32,
    pub sidebar_logo_bg: Color32,
    pub sidebar_item_hover: Color32,
    pub sidebar_active_text: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_accent: Color32,
    pub text_on_primary: Color32,
    /// Glyphs of controls that cannot be used right now.
    pub text_disabled: Color32,
    /// Outline of the control that has the keyboard focus.
    pub focus_ring: Color32,
    pub border: Color32,
    pub table_stripe: Color32,
    pub table_hover: Color32,
    pub table_selected: Color32,
    pub table_header_bg: Color32,
    pub table_header_color: Color32,
    pub dock_head_bg: Color32,
    pub dock_info_bg: Color32,
    pub input_bg: Color32,
    pub input_border: Color32,
    pub button_default_bg: Color32,
    pub button_border: Color32,
    pub button_hover_border: Color32,
    pub color_success: Color32,
    pub color_info: Color32,
    pub color_error: Color32,
    pub color_error_bg: Color32,
    pub color_warning: Color32,
    pub cluster_menu_bg: Color32,
    /// Editor syntax colours, readable on `input_bg`.
    pub syntax_key: Color32,
    pub syntax_text: Color32,
    pub syntax_number: Color32,
    pub syntax_keyword: Color32,
    pub syntax_comment: Color32,
    /// Anchors, aliases and tags.
    pub syntax_reference: Color32,
}

impl Palette {
    pub fn of(dark: bool) -> Self {
        if dark {
            Self {
                primary: rgb(0x00a7a0),
                primary_fill: rgb(0x007b76),
                warning_fill: rgb(0x8f5600),
                slider_track: rgb(0x6f7a82),
                main_bg: rgb(0x1e2124),
                content_bg: rgb(0x262b2f),
                layout_bg: rgb(0x2e3136),
                layout_tabs_bg: rgb(0x252729),
                sidebar_bg: rgb(0x36393e),
                sidebar_logo_bg: rgb(0x414448),
                sidebar_item_hover: rgb(0x3a3e44),
                sidebar_active_text: rgb(0xffffff),
                text_primary: rgb(0xc0c5ca),
                text_secondary: rgb(0xa9afb5),
                text_accent: rgb(0xffffff),
                text_on_primary: rgb(0xffffff),
                text_disabled: rgb(0x8f969c),
                focus_ring: rgb(0xffffff),
                border: rgb(0x4c5053),
                table_stripe: rgb(0x2a2f34),
                table_hover: rgb(0x383c42),
                table_selected: rgb(0x1a4443),
                table_header_bg: rgb(0x262b2f),
                table_header_color: rgb(0xffffff),
                dock_head_bg: rgb(0x2e3136),
                dock_info_bg: rgb(0x1e2125),
                input_bg: rgb(0x1e2125),
                input_border: rgb(0x8a9297),
                button_default_bg: rgb(0x414448),
                button_border: rgb(0x8a9297),
                button_hover_border: rgb(0xffffff),
                color_success: rgb(0x66bb6a),
                color_info: rgb(0x3fc7c0),
                color_error: rgb(0xff8a8a),
                color_error_bg: rgb(0xce3933),
                color_warning: rgb(0xff9800),
                cluster_menu_bg: rgb(0x252729),
                syntax_key: rgb(0x5fd0ca),
                syntax_text: rgb(0xb5d99c),
                syntax_number: rgb(0xf0b27a),
                syntax_keyword: rgb(0xc7a6f5),
                syntax_comment: rgb(0x8f979e),
                syntax_reference: rgb(0xf09cc0),
            }
        } else {
            Self {
                primary: rgb(0x00807b),
                primary_fill: rgb(0x00807b),
                warning_fill: rgb(0x8f5600),
                slider_track: rgb(0x8a949b),
                main_bg: rgb(0xf1f1f1),
                content_bg: rgb(0xffffff),
                layout_bg: rgb(0xe8e8e8),
                layout_tabs_bg: rgb(0xf8f8f8),
                sidebar_bg: rgb(0xe8e8e8),
                sidebar_logo_bg: rgb(0xf1f1f1),
                sidebar_item_hover: rgb(0xf6f8f9),
                sidebar_active_text: rgb(0xffffff),
                text_primary: rgb(0x444b52),
                text_secondary: rgb(0x565e66),
                text_accent: rgb(0x222222),
                text_on_primary: rgb(0xffffff),
                text_disabled: rgb(0x7a8288),
                focus_ring: rgb(0x222222),
                border: rgb(0xc9cfd3),
                table_stripe: rgb(0xf8f8f8),
                table_hover: rgb(0xeef1f3),
                table_selected: rgb(0xd9eeec),
                table_header_bg: rgb(0xf1f1f1),
                table_header_color: rgb(0x444b52),
                dock_head_bg: rgb(0xe8e8e8),
                dock_info_bg: rgb(0xf3f3f3),
                input_bg: rgb(0xffffff),
                input_border: rgb(0x78838b),
                button_default_bg: rgb(0xffffff),
                button_border: rgb(0x78838b),
                button_hover_border: rgb(0x003e3a),
                color_success: rgb(0x206923),
                color_info: rgb(0x266594),
                color_error: rgb(0xba3333),
                color_error_bg: rgb(0xba3333),
                color_warning: rgb(0x9c5700),
                cluster_menu_bg: rgb(0xf4f4f4),
                syntax_key: rgb(0x00706b),
                syntax_text: rgb(0x2f6b1f),
                syntax_number: rgb(0x9c5700),
                syntax_keyword: rgb(0x7b3fa8),
                syntax_comment: rgb(0x687078),
                syntax_reference: rgb(0xa8326a),
            }
        }
    }

    /// Colour for a pod phase.
    pub fn phase_color(&self, phase: &str) -> Color32 {
        match phase {
            "Running" => self.color_success,
            "Pending" => self.color_warning,
            "Failed" => self.color_error,
            "Succeeded" => self.color_info,
            _ => self.text_primary,
        }
    }

    /// Whether this is the dark appearance.
    pub fn is_dark(&self) -> bool {
        self.main_bg.r() < 128
    }
}

/// Applies the Freelens-like palettes and typography to an egui context.
pub fn apply(ctx: &Context, dark: bool) {
    let palette = Palette::of(dark);
    let mut visuals = if dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    visuals.panel_fill = palette.main_bg;
    visuals.window_fill = palette.content_bg;
    visuals.faint_bg_color = palette.table_stripe;
    visuals.extreme_bg_color = palette.input_bg;
    visuals.selection.bg_fill = palette.primary_fill;
    visuals.selection.stroke.color = palette.text_on_primary;
    // egui otherwise fades placeholders and weak labels below a readable contrast.
    visuals.weak_text_color = Some(palette.text_secondary);
    visuals.window_corner_radius = radius::CARD.into();
    visuals.menu_corner_radius = radius::CARD.into();
    visuals.window_stroke = Stroke::new(1.0, palette.border);
    visuals.hyperlink_color = palette.color_info;
    visuals.widgets.noninteractive.bg_fill = palette.content_bg;
    visuals.widgets.noninteractive.weak_bg_fill = palette.content_bg;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, palette.text_primary);
    visuals.widgets.inactive.bg_fill = palette.button_default_bg;
    visuals.widgets.inactive.weak_bg_fill = palette.button_default_bg;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, palette.text_accent);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, palette.button_border);
    visuals.widgets.hovered.bg_fill = palette.sidebar_logo_bg;
    visuals.widgets.hovered.weak_bg_fill = palette.sidebar_logo_bg;
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, palette.text_accent);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, palette.button_hover_border);
    visuals.widgets.active.bg_fill = palette.primary_fill;
    visuals.widgets.active.weak_bg_fill = palette.primary_fill;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, palette.text_on_primary);
    visuals.widgets.active.bg_stroke = Stroke::new(2.0, palette.focus_ring);
    visuals.widgets.open.bg_fill = palette.content_bg;
    visuals.widgets.open.weak_bg_fill = palette.content_bg;
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, palette.text_accent);
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, palette.button_border);
    for widget in [
        &mut visuals.widgets.noninteractive,
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
    ] {
        widget.corner_radius = radius::CONTROL.into();
    }
    ctx.set_visuals(visuals);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size.y = 28.0;
        let body = FontId::new(text::BODY, FontFamily::Proportional);
        style.text_styles.insert(TextStyle::Body, body.clone());
        style.text_styles.insert(TextStyle::Button, body.clone());
        style.text_styles.insert(
            TextStyle::Small,
            FontId::new(text::SMALL, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(text::TITLE, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Monospace,
            FontId::new(text::DENSE, FontFamily::Monospace),
        );
    });
}

fn relative_luminance(color: Color32) -> f64 {
    fn linear(value: u8) -> f64 {
        let channel = f64::from(value) / 255.0;
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
}

/// WCAG contrast ratio of two opaque colours, from 1 to 21.
pub fn contrast_ratio(first: Color32, second: Color32) -> f64 {
    let first = relative_luminance(first);
    let second = relative_luminance(second);
    (first.max(second) + 0.05) / (first.min(second) + 0.05)
}

/// Moves `color` towards `ink` just enough to be readable as text on `surface`.
pub fn readable_on(surface: Color32, color: Color32, ink: Color32) -> Color32 {
    (0..=10)
        .map(|step| color.lerp_to_gamma(ink, step as f32 / 10.0))
        .find(|candidate| contrast_ratio(*candidate, surface) >= 4.5)
        .unwrap_or(ink)
}

const AVATAR_COLORS: [u32; 8] = [
    0xa55a5a, 0x926b4f, 0x777341, 0x4d8051, 0x007a75, 0x1565c0, 0x5c6bc0, 0x9c27b0,
];

/// Avatar colours used for cluster initials, close to the Freelens icon palette.
pub fn avatar_color(name: &str) -> Color32 {
    let hash = name.bytes().fold(0u32, |acc, byte| {
        acc.wrapping_mul(31).wrapping_add(u32::from(byte))
    });
    rgb(AVATAR_COLORS[(hash as usize) % AVATAR_COLORS.len()])
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN_TEXT_CONTRAST: f64 = 4.5;
    const MIN_NON_TEXT_CONTRAST: f64 = 3.0;

    #[test]
    fn widget_states_meet_contrast_targets_in_both_themes() {
        for dark in [false, true] {
            let p = Palette::of(dark);
            let ctx = Context::default();
            apply(&ctx, dark);
            let widgets = ctx.global_style().visuals.widgets.clone();
            for (state, widget) in [
                ("noninteractive", widgets.noninteractive),
                ("inactive", widgets.inactive),
                ("hovered", widgets.hovered),
                ("active", widgets.active),
                ("open", widgets.open),
            ] {
                for (surface, fill) in [
                    ("bg_fill", widget.bg_fill),
                    ("weak_bg_fill", widget.weak_bg_fill),
                ] {
                    let ratio = contrast_ratio(fill, widget.fg_stroke.color);
                    if state == "active" {
                        assert_eq!(fill, p.primary_fill);
                        assert_eq!(widget.fg_stroke.color, p.text_on_primary);
                    }
                    assert!(
                        ratio >= MIN_TEXT_CONTRAST,
                        "{state}.{surface} contrast {ratio:.2} is too low (dark={dark})"
                    );
                }
            }
        }
    }

    #[test]
    fn palette_text_pairs_meet_contrast_targets_in_both_themes() {
        for dark in [false, true] {
            let p = Palette::of(dark);
            let assert_pair =
                |surface_name: &str, surface: Color32, text_name: &str, text: Color32| {
                    let ratio = contrast_ratio(surface, text);
                    assert!(
                        ratio >= MIN_TEXT_CONTRAST,
                        "{surface_name}/{text_name} contrast {ratio:.2} is too low (dark={dark})"
                    );
                };
            let pairs = [
                ("main_bg", p.main_bg, "text_accent", p.text_accent),
                ("main_bg", p.main_bg, "text_primary", p.text_primary),
                ("main_bg", p.main_bg, "text_secondary", p.text_secondary),
                ("content_bg", p.content_bg, "text_accent", p.text_accent),
                ("content_bg", p.content_bg, "text_primary", p.text_primary),
                (
                    "content_bg",
                    p.content_bg,
                    "text_secondary",
                    p.text_secondary,
                ),
                ("layout_bg", p.layout_bg, "text_accent", p.text_accent),
                (
                    "layout_tabs_bg",
                    p.layout_tabs_bg,
                    "text_accent",
                    p.text_accent,
                ),
                ("sidebar_bg", p.sidebar_bg, "text_primary", p.text_primary),
                (
                    "sidebar_item_hover",
                    p.sidebar_item_hover,
                    "text_accent",
                    p.text_accent,
                ),
                (
                    "table_header_bg",
                    p.table_header_bg,
                    "table_header_color",
                    p.table_header_color,
                ),
                (
                    "table_selected",
                    p.table_selected,
                    "text_accent",
                    p.text_accent,
                ),
                (
                    "table_selected",
                    p.table_selected,
                    "table_header_color",
                    p.table_header_color,
                ),
                (
                    "table_selected",
                    p.table_selected,
                    "text_primary",
                    p.text_primary,
                ),
                ("table_stripe", p.table_stripe, "text_accent", p.text_accent),
                (
                    "table_stripe",
                    p.table_stripe,
                    "text_primary",
                    p.text_primary,
                ),
                ("input_bg", p.input_bg, "text_primary", p.text_primary),
                ("input_bg", p.input_bg, "syntax_key", p.syntax_key),
                ("input_bg", p.input_bg, "syntax_text", p.syntax_text),
                ("input_bg", p.input_bg, "syntax_number", p.syntax_number),
                ("input_bg", p.input_bg, "syntax_keyword", p.syntax_keyword),
                ("input_bg", p.input_bg, "syntax_comment", p.syntax_comment),
                (
                    "input_bg",
                    p.input_bg,
                    "syntax_reference",
                    p.syntax_reference,
                ),
                (
                    "cluster_menu_bg",
                    p.cluster_menu_bg,
                    "text_accent",
                    p.text_accent,
                ),
                (
                    "color_error_bg",
                    p.color_error_bg,
                    "text_on_primary",
                    p.text_on_primary,
                ),
                ("dock_head_bg", p.dock_head_bg, "text_accent", p.text_accent),
                (
                    "dock_head_bg",
                    p.dock_head_bg,
                    "text_primary",
                    p.text_primary,
                ),
                (
                    "dock_info_bg",
                    p.dock_info_bg,
                    "text_primary",
                    p.text_primary,
                ),
                (
                    "button_default_bg",
                    p.button_default_bg,
                    "text_accent",
                    p.text_accent,
                ),
            ];
            for (surface_name, surface, text_name, text) in pairs {
                assert_pair(surface_name, surface, text_name, text);
            }
            let surfaces = [
                ("content_bg", p.content_bg),
                ("main_bg", p.main_bg),
                ("layout_bg", p.layout_bg),
                ("layout_tabs_bg", p.layout_tabs_bg),
                ("sidebar_bg", p.sidebar_bg),
                ("sidebar_item_hover", p.sidebar_item_hover),
                ("table_stripe", p.table_stripe),
                ("table_hover", p.table_hover),
                ("table_selected", p.table_selected),
                ("table_header_bg", p.table_header_bg),
                ("dock_head_bg", p.dock_head_bg),
                ("dock_info_bg", p.dock_info_bg),
                ("input_bg", p.input_bg),
                ("cluster_menu_bg", p.cluster_menu_bg),
            ];
            for (surface_name, surface) in &surfaces {
                let icon_ratio = contrast_ratio(p.primary, *surface);
                assert!(
                    icon_ratio >= MIN_NON_TEXT_CONTRAST,
                    "primary icon on {surface_name} contrast {icon_ratio:.2} is too low \
                     (dark={dark})"
                );
                for (name, color) in [
                    ("text_disabled", p.text_disabled),
                    ("focus_ring", p.focus_ring),
                ] {
                    let ratio = contrast_ratio(color, *surface);
                    assert!(
                        ratio >= MIN_NON_TEXT_CONTRAST,
                        "{name} on {surface_name} contrast {ratio:.2} is too low (dark={dark})"
                    );
                }
                for (text_name, text) in [
                    ("text_accent", p.text_accent),
                    ("text_primary", p.text_primary),
                    ("text_secondary", p.text_secondary),
                    ("color_success", p.color_success),
                    ("color_info", p.color_info),
                    ("color_error", p.color_error),
                    ("color_warning", p.color_warning),
                ] {
                    assert_pair(surface_name, *surface, text_name, text);
                }
            }
            for (text_name, text) in [
                ("text_on_primary", p.text_on_primary),
                ("sidebar_active_text", p.sidebar_active_text),
            ] {
                assert_pair("primary_fill", p.primary_fill, text_name, text);
                assert_pair("warning_fill", p.warning_fill, text_name, text);
            }
            let track_ratio = contrast_ratio(p.slider_track, p.content_bg);
            assert!(
                track_ratio >= MIN_NON_TEXT_CONTRAST,
                "slider track/content contrast {track_ratio:.2} is too low (dark={dark})"
            );
            for color in AVATAR_COLORS {
                let ratio = contrast_ratio(rgb(color), Color32::WHITE);
                assert!(
                    ratio >= MIN_TEXT_CONTRAST,
                    "avatar {color:#08x} white initials contrast {ratio:.2} is too low"
                );
            }
        }
    }

    #[test]
    fn resting_controls_are_distinguishable_from_adjacent_surfaces() {
        for dark in [false, true] {
            let p = Palette::of(dark);
            let surfaces = [
                ("content_bg", p.content_bg),
                ("main_bg", p.main_bg),
                ("layout_bg", p.layout_bg),
                ("layout_tabs_bg", p.layout_tabs_bg),
                ("sidebar_bg", p.sidebar_bg),
                ("sidebar_item_hover", p.sidebar_item_hover),
                ("dock_head_bg", p.dock_head_bg),
                ("dock_info_bg", p.dock_info_bg),
                ("cluster_menu_bg", p.cluster_menu_bg),
            ];
            for (control, fill, border) in [
                ("button", p.button_default_bg, p.button_border),
                ("input", p.input_bg, p.input_border),
            ] {
                let border_vs_fill = contrast_ratio(border, fill);
                assert!(
                    border_vs_fill >= MIN_NON_TEXT_CONTRAST,
                    "{control} border/fill contrast {border_vs_fill:.2} is too low (dark={dark})"
                );
                for (surface_name, surface) in surfaces {
                    let fill_ratio = contrast_ratio(fill, surface);
                    let border_ratio = contrast_ratio(border, surface);
                    assert!(
                        fill_ratio.max(border_ratio) >= MIN_NON_TEXT_CONTRAST,
                        "{control} boundary on {surface_name} is too low \
                         (fill {fill_ratio:.2}, border {border_ratio:.2}, dark={dark})"
                    );
                }
            }
        }
    }

    #[test]
    fn hovered_controls_are_distinguishable_from_resting_state() {
        const MIN_NON_TEXT_CONTRAST: f64 = 3.0;
        for dark in [false, true] {
            let p = Palette::of(dark);
            let ctx = Context::default();
            apply(&ctx, dark);
            let widgets = ctx.global_style().visuals.widgets.clone();
            let fill_delta = contrast_ratio(widgets.hovered.bg_fill, widgets.inactive.bg_fill);
            let border_delta = contrast_ratio(
                widgets.hovered.bg_stroke.color,
                widgets.inactive.bg_stroke.color,
            );
            assert!(
                fill_delta.max(border_delta) >= MIN_NON_TEXT_CONTRAST,
                "hovered state is too close to resting \
                 (fill {fill_delta:.2}, border {border_delta:.2}, dark={dark})"
            );
            assert_eq!(widgets.hovered.bg_stroke.color, p.button_hover_border);
            let hover_border_vs_fill = contrast_ratio(p.button_hover_border, p.button_default_bg);
            assert!(
                hover_border_vs_fill >= MIN_NON_TEXT_CONTRAST,
                "hovered button border/fill contrast {hover_border_vs_fill:.2} is too low (dark={dark})"
            );
            for (surface_name, surface) in [
                ("content_bg", p.content_bg),
                ("main_bg", p.main_bg),
                ("layout_bg", p.layout_bg),
                ("layout_tabs_bg", p.layout_tabs_bg),
                ("sidebar_bg", p.sidebar_bg),
                ("sidebar_item_hover", p.sidebar_item_hover),
                ("dock_head_bg", p.dock_head_bg),
                ("dock_info_bg", p.dock_info_bg),
                ("cluster_menu_bg", p.cluster_menu_bg),
            ] {
                let hover_border_ratio = contrast_ratio(p.button_hover_border, surface);
                assert!(
                    hover_border_ratio >= MIN_NON_TEXT_CONTRAST,
                    "hovered button border on {surface_name} is too low \
                     ({hover_border_ratio:.2}, dark={dark})"
                );
            }
        }
    }
}
