//! Freelens-inspired visual theme for Kubecraft.
//!
//! Colours mirror the Freelens default theme tokens (dark and light) so the native UI
//! reads like the reference interface: slate-grey chrome, teal primary accent, content
//! panels and a status bar in the primary colour.

use egui::{Color32, Context, FontFamily, FontId, Stroke, TextStyle, Visuals};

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
    pub primary: Color32,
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
    pub border: Color32,
    pub table_stripe: Color32,
    pub table_selected: Color32,
    pub table_header_bg: Color32,
    pub table_header_color: Color32,
    pub dock_head_bg: Color32,
    pub dock_info_bg: Color32,
    pub input_bg: Color32,
    pub input_border: Color32,
    pub button_default_bg: Color32,
    pub color_success: Color32,
    pub color_info: Color32,
    pub color_error: Color32,
    pub color_soft_error: Color32,
    pub color_warning: Color32,
    pub cluster_menu_bg: Color32,
}

impl Palette {
    pub fn of(dark: bool) -> Self {
        if dark {
            Self {
                primary: rgb(0x00a7a0),
                main_bg: rgb(0x1e2124),
                content_bg: rgb(0x262b2f),
                layout_bg: rgb(0x2e3136),
                layout_tabs_bg: rgb(0x252729),
                sidebar_bg: rgb(0x36393e),
                sidebar_logo_bg: rgb(0x414448),
                sidebar_item_hover: rgb(0x3a3e44),
                sidebar_active_text: rgb(0xffffff),
                text_primary: rgb(0x8e9297),
                text_secondary: rgb(0xa0a0a0),
                text_accent: rgb(0xffffff),
                text_on_primary: rgb(0xffffff),
                border: rgb(0x4c5053),
                table_stripe: rgb(0x2a2d33),
                table_selected: rgb(0x383c42),
                table_header_bg: rgb(0x262b2f),
                table_header_color: rgb(0xffffff),
                dock_head_bg: rgb(0x2e3136),
                dock_info_bg: rgb(0x1e2125),
                input_bg: rgb(0x1e2125),
                input_border: rgb(0x414448),
                button_default_bg: rgb(0x414448),
                color_success: rgb(0x43a047),
                color_info: rgb(0x00a7a0),
                color_error: rgb(0xce3933),
                color_soft_error: rgb(0xe85555),
                color_warning: rgb(0xff9800),
                cluster_menu_bg: rgb(0x252729),
            }
        } else {
            Self {
                primary: rgb(0x00a7a0),
                main_bg: rgb(0xf1f1f1),
                content_bg: rgb(0xffffff),
                layout_bg: rgb(0xe8e8e8),
                layout_tabs_bg: rgb(0xf8f8f8),
                sidebar_bg: rgb(0xe8e8e8),
                sidebar_logo_bg: rgb(0xf1f1f1),
                sidebar_item_hover: rgb(0xf0f2f5),
                sidebar_active_text: rgb(0xffffff),
                text_primary: rgb(0x555555),
                text_secondary: rgb(0x51575d),
                text_accent: rgb(0x222222),
                text_on_primary: rgb(0xffffff),
                border: rgb(0xc9cfd3),
                table_stripe: rgb(0xf8f8f8),
                table_selected: rgb(0xf4f5f5),
                table_header_bg: rgb(0xf1f1f1),
                table_header_color: rgb(0x555555),
                dock_head_bg: rgb(0xe8e8e8),
                dock_info_bg: rgb(0xf3f3f3),
                input_bg: rgb(0xffffff),
                input_border: rgb(0xb9bfc4),
                button_default_bg: rgb(0x414448),
                color_success: rgb(0x206923),
                color_info: rgb(0x2d71a4),
                color_error: rgb(0xce3933),
                color_soft_error: rgb(0xe85555),
                color_warning: rgb(0xff9800),
                cluster_menu_bg: rgb(0xf4f4f4),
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
    visuals.selection.bg_fill = palette.primary;
    visuals.selection.stroke.color = palette.text_on_primary;
    visuals.hyperlink_color = palette.color_info;
    visuals.widgets.noninteractive.bg_fill = palette.content_bg;
    visuals.widgets.noninteractive.weak_bg_fill = palette.content_bg;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, palette.text_primary);
    visuals.widgets.inactive.bg_fill = palette.button_default_bg;
    visuals.widgets.inactive.weak_bg_fill = palette.button_default_bg;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, palette.text_accent);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, palette.border);
    visuals.widgets.hovered.bg_fill = palette.sidebar_logo_bg;
    visuals.widgets.hovered.weak_bg_fill = palette.sidebar_logo_bg;
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, palette.text_accent);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, palette.primary);
    visuals.widgets.active.bg_fill = palette.primary;
    visuals.widgets.active.weak_bg_fill = palette.primary;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, palette.text_on_primary);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, palette.primary);
    visuals.widgets.open.bg_fill = palette.content_bg;
    visuals.widgets.open.weak_bg_fill = palette.content_bg;
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, palette.text_accent);
    ctx.set_visuals(visuals);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size.y = 28.0;
        let body = FontId::new(14.0, FontFamily::Proportional);
        style.text_styles.insert(TextStyle::Body, body.clone());
        style.text_styles.insert(TextStyle::Button, body.clone());
        style.text_styles.insert(
            TextStyle::Small,
            FontId::new(12.0, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(20.0, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Monospace,
            FontId::new(13.0, FontFamily::Monospace),
        );
    });
}

/// Avatar colours used for cluster initials, close to the Freelens icon palette.
pub fn avatar_color(name: &str) -> Color32 {
    const COLORS: [u32; 8] = [
        0xa55a5a, 0x926b4f, 0x777341, 0x4d8051, 0x00a7a0, 0x2196f3, 0x5c6bc0, 0x9c27b0,
    ];
    let hash = name.bytes().fold(0u32, |acc, byte| {
        acc.wrapping_mul(31).wrapping_add(u32::from(byte))
    });
    rgb(COLORS[(hash as usize) % COLORS.len()])
}
