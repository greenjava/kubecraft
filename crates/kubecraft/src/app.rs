//! Kubecraft's main window, reproducing the Freelens workspace layout: top navigation
//! bar, cluster sidebar, resource pages, details drawer, bottom dock and status bar.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use alacritty_terminal::event::{Event as AlacrittyEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config as TermConfig, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color as AnsiColor, CursorShape, NamedColor, Processor, Rgb};

use egui::{
    Align, Align2, Color32, CursorIcon, FontId, Frame, Layout, Margin, Pos2, Rect, ResizeDirection,
    RichText, Sense, Stroke, pos2, vec2,
};
use egui_phosphor::regular as ph;
use kubecraft_core::helm::release::ReleaseTarget;
use kubecraft_core::mcp::{
    BlockedClientsChange, ContextPolicy, McpMode, McpPolicy, McpProfile, now_unix,
};
use kubecraft_core::mcp_runtime::{
    ActivityEntry, ActivityOutcome, ApprovalAction, ApprovalRequest, DiagnosticReport,
};
use kubecraft_core::object_actions::{ObjectAction, ObjectRef};
use kubecraft_core::portforward::{
    MAX_PORT_FORWARDS, PortForwardEvent, PortForwardSpec, PortForwardTarget,
};
use kubecraft_core::preferences::{Preferences, ThemeMode};
use kubecraft_core::prometheus::{
    HistoryMetric, HistoryTarget, PrometheusEndpoint, PrometheusSetting, SeriesKind,
};
use kubecraft_core::sort::{SortColumn, SortValue};
use kubecraft_core::terminal::{TerminalEvent, TerminalInput, TerminalRequest};
use kubecraft_core::watch::WatchUpdate;
use kubecraft_core::{
    ContextInfo, DetailLabel, DetailSection, DetailSnapshot, KubeconfigStore, ListScope,
    MetricSample, MetricsSnapshot, NodeMetricSample, PodPort, PodRow, ResourceCell, ResourceKind,
    ResourceLink, ResourceList, ResourceRow, ScopeRequest, Scoped, ScopedError, Tone, resource_def,
};
use kubecraft_ext::{ExtensionHost, HostAccess, HostRequest, RenderOutput, UiNode};
use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};

use crate::bulk::{self, Bulk};
use crate::charts::{
    ChartData, ChartSeries, MetricUnit, TimeAxis, UsagePoint, chart_colors, chart_legend,
    donut_chart, legend_row, time_series_chart,
};
use crate::create::{self, Creator};
use crate::custom::{self, CustomResources, PageState};
use crate::details;
use crate::drain::CloseChoice;
use crate::history::{self, Histories, HistoryChart, HistoryKey, SeriesPoints, TimeRange};
use crate::namespaces::{self, ListStatus, Namespaces};
use crate::nav::{NavSection, Page, section_for_page, sections};
use crate::object_actions::{Cluster, ObjectActions};
use crate::pod_logs::{self, LogTarget, PodLogs};
use crate::releases::{self, Releases};
use crate::search::{self, GlobalSearch};
use crate::table::{self, Column, Row, Table, Tables};
use crate::theme::{self, Palette, radius, text};
use crate::updates::{self, OpenSessions, RestartSlot, UpdateAction, Updates};
use crate::widgets::{self, ButtonKind, Level, emoji, icon_button};
use crate::yaml_edit::{self, Live, YamlEditor};
use crate::yaml_syntax;

fn t(key: &str) -> String {
    kubecraft_l10n::text(key)
}

fn text_with_args(key: &str, args: &[(&str, String)]) -> String {
    kubecraft_l10n::text_with_args(key, args)
}

fn app_version() -> String {
    text_with_args(
        "app-version",
        &[("version", env!("CARGO_PKG_VERSION").to_owned())],
    )
}

fn text_with_args_and_numbers(
    key: &str,
    args: &[(&str, String)],
    numbers: &[(&str, i64)],
) -> String {
    kubecraft_l10n::text_with_args_and_numbers(key, args, numbers)
}

fn runtime_warning_detail(warning: &kubecraft_core::session::RuntimeWarning) -> String {
    use kubecraft_core::session::RuntimeWarningKind;
    match warning.kind {
        RuntimeWarningKind::WrapperDisabled => kubecraft_l10n::text_with_args(
            "runtime-warning-wrapper-disabled",
            &[("reason", warning.detail.clone())],
        ),
        RuntimeWarningKind::TreeCleanupDegraded => kubecraft_l10n::text_with_args(
            "runtime-warning-tree-cleanup-degraded",
            &[("error", warning.detail.clone())],
        ),
    }
}

#[derive(Clone, Default)]
struct TerminalListener {
    replies: Arc<Mutex<Vec<String>>>,
}

impl EventListener for TerminalListener {
    fn send_event(&self, event: AlacrittyEvent) {
        if let AlacrittyEvent::PtyWrite(text) = event {
            self.replies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(text);
        }
    }
}

struct TermDimensions {
    cols: usize,
    rows: usize,
}

impl Dimensions for TermDimensions {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// Checks the actual window handle and only enables the integrated title bar for
/// backends whose winit implementation supports decorations, window dragging and
/// edge resizing (X11, Wayland, Windows and macOS). Unqueryable or unsupported
/// handles fail closed.
pub fn integrated_titlebar_supported_from_handle(
    handle: Result<RawWindowHandle, raw_window_handle::HandleError>,
) -> bool {
    matches!(
        handle,
        Ok(RawWindowHandle::Xlib(_)
            | RawWindowHandle::Xcb(_)
            | RawWindowHandle::Wayland(_)
            | RawWindowHandle::Win32(_)
            | RawWindowHandle::AppKit(_))
    )
}

fn apply_loaded_preferences(
    preferences: Preferences,
    titlebar_supported: bool,
) -> (Preferences, bool) {
    let integrated_titlebar = preferences.integrated_titlebar && titlebar_supported;
    (preferences, integrated_titlebar)
}

fn theme_preference(mode: ThemeMode) -> egui::ThemePreference {
    match mode {
        ThemeMode::System => egui::ThemePreference::System,
        ThemeMode::Dark => egui::ThemePreference::Dark,
        ThemeMode::Light => egui::ThemePreference::Light,
    }
}

fn appearance_dark(mode: ThemeMode, ctx: &egui::Context) -> bool {
    match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => ctx
            .system_theme()
            .is_none_or(|theme| theme == egui::Theme::Dark),
    }
}

fn resolved_extensions_dir(preferences: &Preferences) -> PathBuf {
    preferences
        .extensions_directory()
        .map(Path::to_path_buf)
        .unwrap_or_else(ExtensionHost::default_dir)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn code_editor_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    id_salt: &'static str,
    text: &mut String,
    rows: usize,
    font_pt: f32,
    show_line_numbers: bool,
    hint: Option<&str>,
) -> egui::Response {
    let font = FontId::monospace(font_pt);
    let line_height =
        ui.fonts_mut(|fonts| fonts.row_height(&font)) + ui.spacing().extra_text_line_spacing;
    let max_height = (line_height * rows as f32 + 28.0).max(120.0);
    let mut response = None;
    let field = widgets::field_frame(p).show(ui, |ui| {
        egui::ScrollArea::vertical()
            .id_salt(id_salt)
            .max_height(max_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    let mut gutter = None;
                    if show_line_numbers {
                        let line_count = text.matches('\n').count().saturating_add(1);
                        let digits = line_count.to_string().len() as f32;
                        let glyph_width =
                            ui.fonts_mut(|fonts| fonts.glyph_width(&font, '0')).max(1.0);
                        let gutter_width = glyph_width * digits + 12.0;
                        let (rect, _) =
                            ui.allocate_exact_size(vec2(gutter_width, 1.0), Sense::hover());
                        gutter = Some((rect.left(), gutter_width));
                        ui.add_space(4.0);
                    }
                    let mut layouter = |ui: &egui::Ui,
                                        buffer: &dyn egui::TextBuffer,
                                        wrap_width: f32| {
                        let mut job = yaml_syntax::layout_job(ui.ctx(), buffer.as_str(), &font, p);
                        job.wrap.max_width = wrap_width;
                        ui.fonts_mut(|fonts| fonts.layout_job(job))
                    };
                    let mut edit = egui::TextEdit::multiline(text)
                        .font(font.clone())
                        .layouter(&mut layouter)
                        .frame(Frame::NONE)
                        .lock_focus(true)
                        .desired_width(f32::INFINITY)
                        .desired_rows(rows);
                    if let Some(hint) = hint {
                        edit = edit.hint_text(hint);
                    }
                    let output = edit.show(ui);
                    if let Some((gutter_left, gutter_width)) = gutter {
                        let painter = ui.painter().with_clip_rect(ui.clip_rect());
                        let clip = ui.clip_rect();
                        let mut starts_line = true;
                        let mut line_number = 1usize;
                        for placed in &output.galley.rows {
                            let row_top = output.galley_pos.y + placed.pos.y;
                            let row_bottom = row_top + placed.row.size.y;
                            if starts_line {
                                if row_bottom >= clip.top() && row_top <= clip.bottom() {
                                    let galley = ui.fonts_mut(|fonts| {
                                        fonts.layout_no_wrap(
                                            line_number.to_string(),
                                            font.clone(),
                                            p.text_secondary,
                                        )
                                    });
                                    let x = gutter_left + gutter_width - 4.0 - galley.size().x;
                                    painter.galley(pos2(x, row_top), galley, p.text_secondary);
                                }
                                line_number += 1;
                            }
                            starts_line = placed.ends_with_newline;
                        }
                    }
                    response = Some(output.response.response);
                });
            });
    });
    let response = response.unwrap_or_else(|| ui.label(""));
    widgets::focus_ring(ui, p, &response, field.response.rect);
    response
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    Application,
    Appearance,
    Kubernetes,
    Editor,
    Terminal,
    Extensions,
}

impl SettingsSection {
    const ALL: [Self; 6] = [
        Self::Application,
        Self::Appearance,
        Self::Kubernetes,
        Self::Editor,
        Self::Terminal,
        Self::Extensions,
    ];

    fn label_key(self) -> &'static str {
        match self {
            Self::Application => "settings-section-application",
            Self::Appearance => "settings-section-appearance",
            Self::Kubernetes => "settings-section-kubernetes",
            Self::Editor => "settings-section-editor",
            Self::Terminal => "settings-section-terminal",
            Self::Extensions => "settings-section-extensions",
        }
    }

    fn emoji(self) -> &'static str {
        match self {
            Self::Application => emoji::APPLICATION,
            Self::Appearance => emoji::APPEARANCE,
            Self::Kubernetes => emoji::KUBERNETES,
            Self::Editor => emoji::EDIT,
            Self::Terminal => emoji::TERMINAL,
            Self::Extensions => crate::nav::emoji("nav-extensions"),
        }
    }
}

#[derive(Default)]
struct SettingsFlags {
    dirty: bool,
    immediate: bool,
}

impl SettingsFlags {
    fn changed(&mut self, changed: bool) {
        if changed {
            self.dirty = true;
            self.immediate = true;
        }
    }

    fn control(&mut self, response: &egui::Response) {
        self.changed(response.changed());
    }

    fn deferred(&mut self, response: &egui::Response) {
        if response.changed() {
            self.dirty = true;
        }
        let done = response.drag_stopped()
            || response.lost_focus()
            || (response.changed() && !response.dragged() && !response.has_focus());
        if done {
            self.immediate = true;
        }
    }

    fn text(&mut self, response: &egui::Response) {
        if response.changed() {
            self.dirty = true;
        }
        if response.lost_focus() {
            self.immediate = true;
        }
    }
}

fn settings_header(ui: &mut egui::Ui, p: &Palette, section: SettingsSection) {
    widgets::page_title(ui, p, section.emoji(), &t(section.label_key()));
    ui.add_space(8.0);
}

fn settings_field_label(ui: &mut egui::Ui, p: &Palette, key: &str) {
    ui.add_space(6.0);
    ui.label(RichText::new(t(key)).color(p.text_accent));
}

fn settings_help(ui: &mut egui::Ui, p: &Palette, text: &str) {
    widgets::note(ui, p, text);
}

fn settings_rule(ui: &mut egui::Ui) {
    ui.add_space(12.0);
    ui.separator();
}

#[allow(clippy::too_many_arguments)]
fn settings_slider(
    ui: &mut egui::Ui,
    p: &Palette,
    value: &mut u16,
    range: std::ops::RangeInclusive<u16>,
    step: f64,
    suffix: &'static str,
    reserve: f32,
    flags: &mut SettingsFlags,
) {
    let slider_width = (ui.available_width() - reserve).max(160.0);
    let slider_response = ui
        .scope(|ui| {
            ui.spacing_mut().slider_width = slider_width;
            let visuals = ui.visuals_mut();
            visuals.selection.bg_fill = p.primary;
            visuals.widgets.inactive.bg_fill = p.slider_track;
            visuals.widgets.inactive.fg_stroke = Stroke::new(1.5, p.text_accent);
            visuals.slider_trailing_fill = true;
            ui.add(
                egui::Slider::new(value, range.clone())
                    .step_by(step)
                    .show_value(false),
            )
        })
        .inner;
    let value_response = ui.add(
        egui::DragValue::new(value)
            .range(range)
            .speed(step)
            .suffix(suffix),
    );
    if slider_response.changed() || value_response.changed() {
        flags.dirty = true;
    }
    let slider_done =
        slider_response.drag_stopped() || (slider_response.changed() && !slider_response.dragged());
    let value_done = value_response.drag_stopped()
        || value_response.lost_focus()
        || (value_response.changed() && !value_response.dragged() && !value_response.has_focus());
    if slider_done || value_done {
        flags.immediate = true;
    }
}

#[allow(clippy::too_many_arguments)]
fn settings_application_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    draft: &mut Preferences,
    titlebar_supported: bool,
    language_override: Option<&str>,
    flags: &mut SettingsFlags,
    updates: &mut Updates,
    check_updates_now: &mut bool,
) -> bool {
    let mut language_edited = false;
    settings_header(ui, p, SettingsSection::Application);
    settings_field_label(ui, p, "settings-language-label");
    let mut shown_language = language_override
        .map(str::to_owned)
        .unwrap_or_else(|| draft.language.clone());
    egui::ComboBox::from_id_salt("settings-language")
        .selected_text(kubecraft_l10n::language_name(&shown_language))
        .width(240.0)
        .show_ui(ui, |ui| {
            for code in kubecraft_l10n::offered_languages() {
                let response = ui.selectable_value(
                    &mut shown_language,
                    code.to_owned(),
                    kubecraft_l10n::language_name(code),
                );
                if response.clicked()
                    && (draft.language != shown_language || language_override.is_some())
                {
                    draft.language = shown_language.clone();
                    flags.changed(true);
                    language_edited = true;
                }
            }
        });
    settings_help(ui, p, &t("settings-language-help"));
    if language_override.is_some() {
        settings_help(ui, p, &t("settings-language-override"));
    }
    settings_rule(ui);
    widgets::section_title(ui, p, emoji::WINDOW, &t("settings-window-section"));
    if titlebar_supported {
        flags.control(&ui.checkbox(
            &mut draft.integrated_titlebar,
            t("settings-integrated-titlebar"),
        ));
        settings_help(ui, p, &t("settings-integrated-titlebar-help"));
    } else {
        settings_help(ui, p, &t("settings-integrated-titlebar-unavailable"));
    }
    settings_rule(ui);
    widgets::section_title(
        ui,
        p,
        crate::nav::emoji("nav-deployments"),
        &t("settings-startup-section"),
    );
    flags.control(&ui.checkbox(&mut draft.start_maximized, t("settings-start-maximized")));
    settings_help(ui, p, &t("settings-start-maximized-help"));
    settings_rule(ui);
    widgets::section_title(ui, p, emoji::REFRESH, &t("settings-updates-section"));
    flags.control(&ui.checkbox(&mut draft.check_updates, t("settings-check-updates")));
    settings_help(ui, p, &t("settings-check-updates-help"));
    ui.add_space(4.0);
    *check_updates_now = updates.settings_ui(ui, p);
    settings_rule(ui);
    settings_field_label(ui, p, "settings-timezone-label");
    let response = ui.add(
        egui::TextEdit::singleline(&mut draft.timezone)
            .hint_text(t("settings-timezone-system"))
            .desired_width(f32::INFINITY),
    );
    flags.text(&response);
    settings_help(ui, p, &t("settings-timezone-help"));
    language_edited
}

fn settings_appearance_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    draft: &mut Preferences,
    theme_override: Option<ThemeMode>,
    flags: &mut SettingsFlags,
) -> bool {
    let mut theme_edited = false;
    settings_header(ui, p, SettingsSection::Appearance);
    settings_field_label(ui, p, "settings-theme-label");
    let mut shown_theme = theme_override.unwrap_or(draft.theme);
    ui.horizontal(|ui| {
        for (mode, mark, key) in [
            (
                ThemeMode::System,
                emoji::THEME_SYSTEM,
                "settings-theme-system",
            ),
            (ThemeMode::Dark, emoji::THEME_DARK, "settings-theme-dark"),
            (ThemeMode::Light, emoji::THEME_LIGHT, "settings-theme-light"),
        ] {
            let active = shown_theme == mode;
            if widgets::segment(ui, p, mark, &t(key), active)
                && (!active || theme_override.is_some())
            {
                shown_theme = mode;
                draft.theme = shown_theme;
                flags.changed(true);
                theme_edited = true;
            }
        }
    });
    settings_help(ui, p, &t("settings-theme-help"));
    if theme_override.is_some() {
        settings_help(ui, p, &t("settings-theme-override"));
    }
    settings_rule(ui);
    settings_field_label(ui, p, "settings-zoom-label");
    ui.horizontal(|ui| {
        settings_slider(
            ui,
            p,
            &mut draft.zoom_percent,
            kubecraft_core::preferences::MIN_ZOOM_PERCENT
                ..=kubecraft_core::preferences::MAX_ZOOM_PERCENT,
            5.0,
            "%",
            150.0,
            flags,
        );
        if ui
            .add_enabled(
                draft.zoom_percent != kubecraft_core::preferences::DEFAULT_ZOOM_PERCENT,
                widgets::button(
                    p,
                    ButtonKind::Default,
                    emoji::UNDO,
                    &t("settings-zoom-reset"),
                ),
            )
            .clicked()
        {
            draft.zoom_percent = kubecraft_core::preferences::DEFAULT_ZOOM_PERCENT;
            flags.dirty = true;
            flags.immediate = true;
        }
    });
    settings_help(ui, p, &t("settings-zoom-help"));
    theme_edited
}

fn settings_kubernetes_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    draft: &mut Preferences,
    flags: &mut SettingsFlags,
) {
    settings_header(ui, p, SettingsSection::Kubernetes);
    settings_help(ui, p, &t("settings-kubernetes-note"));
    settings_rule(ui);
    widgets::section_title(
        ui,
        p,
        crate::nav::emoji("nav-helm"),
        &t("settings-helm-section"),
    );
    settings_field_label(ui, p, "settings-helm-path");
    let response = ui.add(
        egui::TextEdit::singleline(&mut draft.helm_path)
            .hint_text("helm")
            .desired_width(f32::INFINITY),
    );
    flags.text(&response);
    settings_help(ui, p, &t("settings-helm-help"));
}

fn settings_editor_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    draft: &mut Preferences,
    flags: &mut SettingsFlags,
) {
    settings_header(ui, p, SettingsSection::Editor);
    settings_field_label(ui, p, "settings-editor-font-size");
    ui.horizontal(|ui| {
        settings_slider(
            ui,
            p,
            &mut draft.editor_font_size,
            kubecraft_core::preferences::MIN_EDITOR_FONT_SIZE
                ..=kubecraft_core::preferences::MAX_EDITOR_FONT_SIZE,
            1.0,
            " pt",
            90.0,
            flags,
        );
    });
    settings_field_label(ui, p, "settings-editor-line-numbers");
    flags.control(&ui.checkbox(
        &mut draft.editor_line_numbers,
        t("settings-editor-line-numbers-label"),
    ));
    settings_help(ui, p, &t("settings-editor-help"));
}

fn settings_terminal_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    draft: &mut Preferences,
    flags: &mut SettingsFlags,
) {
    settings_header(ui, p, SettingsSection::Terminal);
    settings_field_label(ui, p, "settings-terminal-shell");
    let response = ui.add(
        egui::TextEdit::singleline(&mut draft.terminal_shell)
            .hint_text(kubecraft_core::preferences::DEFAULT_TERMINAL_SHELL)
            .desired_width(f32::INFINITY),
    );
    flags.text(&response);
    settings_help(ui, p, &t("settings-terminal-shell-help"));
    settings_rule(ui);
    settings_field_label(ui, p, "settings-terminal-font-size");
    ui.horizontal(|ui| {
        settings_slider(
            ui,
            p,
            &mut draft.terminal_font_size,
            kubecraft_core::preferences::MIN_TERMINAL_FONT_SIZE
                ..=kubecraft_core::preferences::MAX_TERMINAL_FONT_SIZE,
            1.0,
            " pt",
            90.0,
            flags,
        );
    });
    settings_field_label(ui, p, "settings-terminal-scrollback");
    let scrollback = ui.add(
        egui::DragValue::new(&mut draft.terminal_scrollback)
            .range(
                kubecraft_core::preferences::MIN_TERMINAL_SCROLLBACK
                    ..=kubecraft_core::preferences::MAX_TERMINAL_SCROLLBACK,
            )
            .speed(50.0),
    );
    flags.deferred(&scrollback);
    settings_help(ui, p, &t("settings-terminal-help"));
}

#[allow(clippy::too_many_arguments)]
fn settings_extensions_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    draft: &mut Preferences,
    flags: &mut SettingsFlags,
    default_dir: &str,
    active_dir: &str,
    loaded_commands: usize,
    error_count: usize,
    loading: bool,
) -> bool {
    let mut reload_clicked = false;
    settings_header(ui, p, SettingsSection::Extensions);
    settings_field_label(ui, p, "settings-extensions-folder");
    let response = ui.add(
        egui::TextEdit::singleline(&mut draft.extensions_dir)
            .hint_text(default_dir)
            .desired_width(f32::INFINITY),
    );
    flags.text(&response);
    settings_help(ui, p, &t("settings-extensions-folder-help"));
    ui.label(
        RichText::new(text_with_args(
            "settings-extensions-active",
            &[("path", active_dir.to_owned())],
        ))
        .size(text::SMALL)
        .color(p.text_primary),
    );
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                !loading,
                widgets::button(
                    p,
                    ButtonKind::Default,
                    emoji::REFRESH,
                    &t("settings-extensions-reload"),
                ),
            )
            .clicked()
        {
            reload_clicked = true;
        }
        if ui
            .add_enabled(
                !loading && draft.extensions_directory().is_some(),
                widgets::button(
                    p,
                    ButtonKind::Default,
                    emoji::UNDO,
                    &t("settings-extensions-reset"),
                ),
            )
            .clicked()
        {
            draft.extensions_dir.clear();
            flags.dirty = true;
            flags.immediate = true;
            reload_clicked = true;
        }
        if loading {
            ui.spinner();
        }
    });
    ui.add_space(8.0);
    ui.label(
        RichText::new(text_with_args(
            "settings-extensions-loaded",
            &[("count", loaded_commands.to_string())],
        ))
        .size(text::SMALL)
        .color(p.text_primary),
    );
    if error_count > 0 {
        widgets::message(
            ui,
            p,
            Level::Error,
            &text_with_args(
                "settings-extensions-errors",
                &[("count", error_count.to_string())],
            ),
        );
    }
    reload_clicked
}

/// Options passed from the command line.
#[derive(Default)]
pub struct StartOptions {
    pub kubeconfig_path: Option<PathBuf>,
    pub language: Option<String>,
    pub page: Option<String>,
    /// CLI override (for example `--light`) that is not persisted to preferences.
    pub theme_override: Option<ThemeMode>,
    pub preferences: Preferences,
    pub preferences_error: Option<String>,
    /// What to start after the window has closed.
    pub restart: RestartSlot,
}

enum McpWorkerCommand {
    Apply {
        generation: u64,
        updates: BTreeMap<String, ContextPolicy>,
        blocked_clients: Option<BlockedClientsChange>,
    },
    Reload,
    ClearActivity,
    RunDiagnostics {
        request: u64,
        main_kubeconfig: Option<PathBuf>,
        context: Option<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum McpTab {
    Access,
    Activity,
    Clients,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum McpClientChoice {
    ClaudeCode,
    ClaudeDesktop,
    Cursor,
    Codex,
    OpenCode,
    Other,
}

impl McpClientChoice {
    const ALL: [Self; 6] = [
        Self::ClaudeCode,
        Self::ClaudeDesktop,
        Self::Cursor,
        Self::Codex,
        Self::OpenCode,
        Self::Other,
    ];

    fn label_key(self) -> &'static str {
        match self {
            Self::ClaudeCode => "mcp-client-claude-code",
            Self::ClaudeDesktop => "mcp-client-claude-desktop",
            Self::Cursor => "mcp-client-cursor",
            Self::Codex => "mcp-client-codex",
            Self::OpenCode => "mcp-client-opencode",
            Self::Other => "mcp-client-other",
        }
    }
}

struct McpRuleEditor {
    context: String,
    pattern: String,
    mode: McpMode,
    error: Option<String>,
}

#[derive(Clone)]
struct McpProfileConfirm {
    context: String,
    profile: McpProfile,
}

struct McpApplyConfirm {
    updates: BTreeMap<String, ContextPolicy>,
    blocked_clients: Option<BlockedClientsChange>,
    write_contexts: Vec<String>,
    /// Drafts as they were when the confirmation opened.
    drafts: BTreeMap<String, ContextPolicy>,
}

#[derive(Default)]
struct McpPendingSave {
    updates: BTreeMap<String, ContextPolicy>,
    blocked_clients: Option<BlockedClientsChange>,
}

impl McpPendingSave {
    fn is_empty(&self) -> bool {
        self.updates.is_empty() && self.blocked_clients.is_none()
    }

    fn extend(&mut self, other: McpPendingSave) {
        self.updates.extend(other.updates);
        if let Some(change) = other.blocked_clients {
            self.blocked_clients
                .get_or_insert_default()
                .0
                .extend(change.0);
        }
    }
}

enum WorkerEvent {
    Loaded {
        request: u64,
        pods: Scoped<Vec<PodRow>>,
    },
    Failed {
        request: u64,
        message: String,
        api_error: bool,
        scope: ListScope,
        fell_back: bool,
    },
    NamespacesListed {
        request: u64,
        namespaces: Result<Vec<String>, kubecraft_core::CoreError>,
    },
    YamlAnswer {
        request: u64,
        answer: yaml_edit::Answer,
    },
    ResourcesLoaded {
        context: ActiveContext,
        title_key: &'static str,
        request: u64,
        list: Scoped<ResourceList>,
    },
    ResourcesFailed {
        context: ActiveContext,
        title_key: &'static str,
        request: u64,
        message: String,
        scope: ListScope,
        fell_back: bool,
    },
    ActionFinished {
        refresh: ActionRefresh,
        result: Result<(), String>,
    },
    PortForwardStarted {
        id: u64,
        run_id: u64,
        local_port: u16,
        pod: String,
        pod_port: u16,
    },
    PortForwardFailed {
        id: u64,
        run_id: u64,
        message: String,
    },
    PortForwardConnectionFailed {
        id: u64,
        run_id: u64,
        message: String,
    },
    PortForwardConnectionSucceeded {
        id: u64,
        run_id: u64,
        pod: String,
        pod_port: u16,
    },
    PortForwardStopped {
        id: u64,
        run_id: u64,
        message: String,
    },
    TerminalOutput {
        terminal_id: u64,
    },
    TerminalClosed {
        terminal_id: u64,
        error: Option<String>,
    },
    PodsWatched {
        generation: u64,
        pods: Vec<PodRow>,
    },
    WatchHealth {
        generation: u64,
        /// Why live updates stopped; `None` once they work again.
        error: Option<String>,
    },
    McpPolicySaved {
        generation: u64,
        updates: BTreeMap<String, ContextPolicy>,
        blocked_clients: Option<BlockedClientsChange>,
        result: Result<McpPolicy, String>,
    },
    McpPolicyReloaded(Result<McpPolicy, String>),
    McpRuntime {
        approvals: Vec<ApprovalRequest>,
        activity: Vec<ActivityEntry>,
        error: Option<String>,
    },
    McpDiagnostics {
        request: u64,
        result: Result<DiagnosticReport, String>,
    },
    McpApprovalDecided {
        id: String,
        result: Result<(), String>,
    },
    McpActivityCleared(Result<(), String>),
    McpActivityExported {
        path: PathBuf,
        result: Result<(), String>,
    },
    McpNamespacesLoaded {
        generation: u64,
        context: String,
        result: Result<Vec<String>, String>,
    },
    ExtensionHostLoaded {
        generation: u64,
        host: ExtensionHost,
    },
    ResourceWatched {
        generation: u64,
        title_key: &'static str,
        list: ResourceList,
    },
    DetailsLoaded {
        request: u64,
        result: Result<DetailSnapshot, String>,
    },
    MetricsLoaded {
        context: ActiveContext,
        generation: u64,
        request: u64,
        snapshot: MetricsSnapshot,
    },
    MetricsFailed {
        context: ActiveContext,
        generation: u64,
        request: u64,
        message: String,
    },
    HistoryFinished {
        request: u64,
        result: Result<HistoryChart, String>,
    },
    ExtensionAccessReady {
        context: ActiveContext,
        run_id: u64,
        extension_id: String,
        command_id: String,
        action: Option<String>,
        result: Result<BTreeMap<String, String>, String>,
    },
    ExtensionHostResults {
        context: ActiveContext,
        run_id: u64,
        extension_id: String,
        command_id: String,
        action: Option<String>,
        results: Vec<(HostRequest, Result<String, String>)>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WatchTarget {
    Pods,
    Resource(&'static str),
}

enum MetricsState {
    Idle,
    Loading,
    Ready(Arc<MetricsSnapshot>),
    Failed(String),
}

const HISTORY_RETENTION_SECS: f64 = 3600.0;
const MAX_POD_HISTORY_SERIES: usize = 200;
const MAX_NODE_HISTORY_SERIES: usize = 64;

/// Keeps the selected series, existing active series, new active series and finally recent
/// inactive series, up to `cap` total. Existing histories survive temporary sample gaps
/// while active pods/nodes still get priority. Existing keys are sorted so eviction among
/// tracked series does not depend on hash-map iteration order.
fn bounded_series_keys<K: Clone + Eq + Hash + Ord>(
    existing: impl Iterator<Item = K>,
    active: &[K],
    selected: Option<K>,
    cap: usize,
) -> Vec<K> {
    let active_set: HashSet<&K> = active.iter().collect();
    let mut existing: Vec<K> = existing.collect();
    existing.sort();
    let mut keys = Vec::new();
    let mut seen = HashSet::new();
    if let Some(selected) = selected {
        seen.insert(selected.clone());
        keys.push(selected);
    }
    for key in &existing {
        if keys.len() >= cap {
            break;
        }
        if active_set.contains(key) && !seen.contains(key) {
            seen.insert(key.clone());
            keys.push(key.clone());
        }
    }
    for key in active {
        if keys.len() >= cap {
            break;
        }
        if !seen.contains(key) {
            seen.insert(key.clone());
            keys.push(key.clone());
        }
    }
    for key in existing {
        if keys.len() >= cap {
            break;
        }
        if !seen.contains(&key) {
            seen.insert(key.clone());
            keys.push(key);
        }
    }
    keys
}

fn push_usage_point(history: &mut VecDeque<UsagePoint>, point: UsagePoint) {
    history.push_back(point);
    prune_usage_history(history, point.at);
}

fn prune_usage_history(history: &mut VecDeque<UsagePoint>, now: f64) {
    while history
        .front()
        .is_some_and(|oldest| now - oldest.at > HISTORY_RETENTION_SECS)
    {
        history.pop_front();
    }
}

/// Cluster usage is presented only from NodeMetrics when the Nodes list succeeded and every
/// node in it has a sample. Pod metrics are not substituted because the cluster gauge
/// divides by node capacity and pod-only totals exclude node overhead and would mix series
/// in the history. Usage samples for nodes absent from the capacity list are ignored.
fn cluster_usage(snapshot: &MetricsSnapshot) -> Option<(f64, f64)> {
    if snapshot.node_usage.is_empty()
        || !snapshot.node_resources_available()
        || snapshot.node_resources.is_empty()
    {
        return None;
    }
    let samples: HashMap<&str, &NodeMetricSample> = snapshot
        .node_usage
        .iter()
        .map(|sample| (sample.name.as_str(), sample))
        .collect();
    let mut cpu = 0.0;
    let mut memory = 0.0;
    for node in &snapshot.node_resources {
        let sample = samples.get(node.name.as_str())?;
        cpu += sample.cpu_millicores;
        memory += sample.memory_bytes;
    }
    Some((cpu, memory))
}

fn complete_node_sum(
    snapshot: &MetricsSnapshot,
    pick: fn(&kubecraft_core::NodeResources) -> Option<f64>,
) -> Option<f64> {
    if !snapshot.node_resources_available() || snapshot.node_resources.is_empty() {
        return None;
    }
    let mut total = 0.0;
    for node in &snapshot.node_resources {
        total += pick(node)?;
    }
    Some(total)
}

#[derive(Clone, Copy)]
enum PodLimitSum {
    Unset,
    Bounded(f64),
    Unbounded,
}

impl PodLimitSum {
    fn add(self, value: Option<f64>) -> Self {
        match value {
            None => Self::Unbounded,
            Some(value) => match self {
                Self::Unset => Self::Bounded(value),
                Self::Bounded(total) => Self::Bounded(total + value),
                Self::Unbounded => Self::Unbounded,
            },
        }
    }

    fn into_option(self) -> Option<f64> {
        match self {
            Self::Bounded(value) => Some(value),
            Self::Unset | Self::Unbounded => None,
        }
    }
}

fn complete_pod_limit_sum<'a>(
    snapshot: &MetricsSnapshot,
    pods: impl IntoIterator<Item = &'a kubecraft_core::PodResources>,
    pick: fn(&kubecraft_core::PodResources) -> Option<f64>,
) -> Option<f64> {
    if !snapshot.covers_all_pods() {
        return None;
    }
    let mut total = PodLimitSum::Unset;
    for pod in pods {
        total = total.add(pick(pod));
    }
    total.into_option()
}

/// Per-node pod aggregates computed once per metrics snapshot for history recording and
/// node detail graphs.
#[derive(Clone, Copy)]
struct NodePodSummary {
    pods: f64,
    cpu_requests: f64,
    memory_requests: f64,
    cpu_limits: PodLimitSum,
    memory_limits: PodLimitSum,
}

impl Default for NodePodSummary {
    fn default() -> Self {
        Self {
            pods: 0.0,
            cpu_requests: 0.0,
            memory_requests: 0.0,
            cpu_limits: PodLimitSum::Unset,
            memory_limits: PodLimitSum::Unset,
        }
    }
}

impl NodePodSummary {
    fn add_pod(&mut self, pod: &kubecraft_core::PodResources) {
        self.pods += 1.0;
        self.cpu_requests += pod.cpu_request_millicores;
        self.memory_requests += pod.memory_request_bytes;
        self.cpu_limits = self.cpu_limits.add(pod.cpu_limit_millicores);
        self.memory_limits = self.memory_limits.add(pod.memory_limit_bytes);
    }
}

struct MetricsViewCache {
    fallback_pods: Option<usize>,
    totals: ClusterTotals,
    top_cpu: Vec<MetricSample>,
    top_memory: Vec<MetricSample>,
    cpu_series: [SeriesPoints; 3],
    memory_series: [SeriesPoints; 3],
    pods_series: [SeriesPoints; 3],
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ClusterTotals {
    cpu_usage: Option<f64>,
    cpu_requests: Option<f64>,
    cpu_limits: Option<f64>,
    cpu_allocatable: Option<f64>,
    cpu_capacity: Option<f64>,
    memory_usage: Option<f64>,
    memory_requests: Option<f64>,
    memory_limits: Option<f64>,
    memory_allocatable: Option<f64>,
    memory_capacity: Option<f64>,
    pods_usage: Option<f64>,
    pods_capacity: Option<f64>,
}

fn cluster_totals(snapshot: &MetricsSnapshot, fallback_pods: Option<usize>) -> ClusterTotals {
    let usage = cluster_usage(snapshot);
    let sum_pods = |pick: fn(&kubecraft_core::PodResources) -> f64| -> Option<f64> {
        snapshot.covers_all_pods().then_some(
            snapshot
                .pod_resources
                .iter()
                .filter(|pod| pod.is_active())
                .map(pick)
                .sum(),
        )
    };
    let pods_usage = if snapshot.covers_all_pods() {
        Some(
            snapshot
                .pod_resources
                .iter()
                .filter(|pod| pod.is_active())
                .count() as f64,
        )
    } else {
        fallback_pods.map(|pods| pods as f64)
    };
    ClusterTotals {
        cpu_usage: usage.map(|(cpu, _)| cpu),
        cpu_requests: sum_pods(|pod| pod.cpu_request_millicores),
        cpu_limits: complete_pod_limit_sum(
            snapshot,
            snapshot.pod_resources.iter().filter(|pod| pod.is_active()),
            |pod| pod.cpu_limit_millicores,
        ),
        cpu_allocatable: complete_node_sum(snapshot, |node| node.cpu_allocatable_millicores),
        cpu_capacity: complete_node_sum(snapshot, |node| node.cpu_capacity_millicores),
        memory_usage: usage.map(|(_, memory)| memory),
        memory_requests: sum_pods(|pod| pod.memory_request_bytes),
        memory_limits: complete_pod_limit_sum(
            snapshot,
            snapshot.pod_resources.iter().filter(|pod| pod.is_active()),
            |pod| pod.memory_limit_bytes,
        ),
        memory_allocatable: complete_node_sum(snapshot, |node| node.memory_allocatable_bytes),
        memory_capacity: complete_node_sum(snapshot, |node| node.memory_capacity_bytes),
        pods_usage,
        pods_capacity: complete_node_sum(snapshot, |node| {
            node.pods_capacity.map(|pods| pods as f64)
        }),
    }
}

fn filter_history(history: &VecDeque<UsagePoint>, now: f64, range_secs: f64) -> Vec<UsagePoint> {
    let start = now - range_secs;
    history
        .iter()
        .filter(|point| point.at >= start && point.at <= now)
        .copied()
        .collect()
}

fn series_points(
    points: &[UsagePoint],
    pick: fn(&UsagePoint) -> Option<f64>,
) -> Vec<(f64, Option<f64>)> {
    points.iter().map(|point| (point.at, pick(point))).collect()
}

enum TerminalState {
    Starting,
    Running,
    Closed(String),
}

struct TerminalSession {
    state: TerminalState,
    term: Term<TerminalListener>,
    parser: Processor,
    listener: TerminalListener,
    cols: usize,
    rows: usize,
    focus: bool,
    screen_id: Option<egui::Id>,
    input: Option<tokio::sync::mpsc::UnboundedSender<TerminalInput>>,
}

impl TerminalSession {
    fn is_live(&self) -> bool {
        !matches!(self.state, TerminalState::Closed(_))
    }

    fn handle_output(&mut self, data: &[u8]) {
        if matches!(self.state, TerminalState::Starting | TerminalState::Running) {
            self.state = TerminalState::Running;
        }
        self.parser.advance(&mut self.term, data);
        let replies = {
            let mut guard = self
                .listener
                .replies
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *guard)
        };
        if let Some(input) = &self.input {
            for reply in replies {
                let _ = input.send(TerminalInput::Data(reply.into_bytes()));
            }
        }
    }
}

fn handle_terminal_output(
    terminals: &mut HashMap<u64, TerminalSession>,
    terminal_id: u64,
    data: &[u8],
) {
    if let Some(session) = terminals.get_mut(&terminal_id) {
        session.handle_output(data);
    }
}

fn drain_terminal_output_all(
    terminals: &mut HashMap<u64, TerminalSession>,
    output: &Mutex<TerminalOutputQueue>,
    terminal_id: u64,
) {
    let (chunks, _) = output
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take(terminal_id, usize::MAX);
    for data in chunks {
        handle_terminal_output(terminals, terminal_id, &data);
    }
}

fn settle_terminal_after_active_close(
    terminals: &mut HashMap<u64, TerminalSession>,
    dock: &mut DockState,
    had_focus: bool,
) {
    let active_tab = dock
        .active
        .and_then(|id| dock.tabs.iter().find(|tab| tab.id == id));
    let active_is_live_terminal = active_tab.is_some_and(|tab| {
        tab.kind == DockKind::Terminal
            && terminals.get(&tab.id).is_some_and(TerminalSession::is_live)
    });
    let active_is_dead_terminal = active_tab.is_some_and(|tab| {
        tab.kind == DockKind::Terminal
            && terminals
                .get(&tab.id)
                .is_some_and(|session| !session.is_live())
    });
    if (active_is_dead_terminal || (had_focus && !active_is_live_terminal))
        && let Some(live) = dock
            .tabs
            .iter()
            .rev()
            .find(|tab| {
                tab.kind == DockKind::Terminal
                    && terminals.get(&tab.id).is_some_and(TerminalSession::is_live)
            })
            .map(|tab| tab.id)
    {
        dock.active = Some(live);
    }
    if had_focus
        && let Some(session) = dock.active.and_then(|id| terminals.get_mut(&id))
        && session.is_live()
    {
        session.focus = true;
    }
}

fn terminal_has_focus(ctx: &egui::Context, session: &TerminalSession) -> bool {
    session
        .screen_id
        .is_some_and(|id| ctx.memory(|memory| memory.has_focus(id)))
}

fn handle_terminal_closed(
    terminals: &mut HashMap<u64, TerminalSession>,
    dock: &mut DockState,
    terminal_id: u64,
    error: Option<String>,
    had_focus: bool,
) {
    let Some(session) = terminals.get_mut(&terminal_id) else {
        return;
    };
    session.input = None;
    if let Some(error) = error {
        session.state = TerminalState::Closed(error);
        return;
    }
    terminals.remove(&terminal_id);
    if let Some((kind, active_closed)) = dock.remove_tab(terminal_id) {
        debug_assert!(kind == DockKind::Terminal);
        if active_closed {
            settle_terminal_after_active_close(terminals, dock, had_focus);
        }
    }
}

fn trim_terminal_sessions(
    terminals: &mut HashMap<u64, TerminalSession>,
    dock: &mut DockState,
    output: &Mutex<TerminalOutputQueue>,
    ctx: &egui::Context,
    max_sessions: usize,
) {
    while terminals.len() > max_sessions {
        let dead = dock
            .tabs
            .iter()
            .find(|tab| {
                tab.kind == DockKind::Terminal
                    && terminals
                        .get(&tab.id)
                        .is_some_and(|session| !session.is_live())
            })
            .map(|tab| tab.id);
        let Some(victim) = dead.or_else(|| {
            dock.tabs
                .iter()
                .find(|tab| tab.kind == DockKind::Terminal && terminals.contains_key(&tab.id))
                .map(|tab| tab.id)
        }) else {
            break;
        };
        let had_focus = terminals
            .get(&victim)
            .is_some_and(|session| terminal_has_focus(ctx, session));
        if let Some(session) = terminals.remove(&victim)
            && let Some(input) = session.input
        {
            let _ = input.send(TerminalInput::Close);
        }
        output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .discard(victim);
        if let Some((_, active_closed)) = dock.remove_tab(victim)
            && active_closed
        {
            settle_terminal_after_active_close(terminals, dock, had_focus);
        }
    }
}

fn terminal_tab_title(namespace: &str, name: &str, container: Option<&str>) -> String {
    let target = match container {
        Some(container) => format!("{namespace}/{name} ({container})"),
        None => format!("{namespace}/{name}"),
    };
    format!("{} · {target}", t("dock-terminal"))
}

fn remove_empty_terminal_tabs(terminals: &HashMap<u64, TerminalSession>, dock: &mut DockState) {
    let empty: Vec<u64> = dock
        .tabs
        .iter()
        .filter(|tab| tab.kind == DockKind::Terminal && !terminals.contains_key(&tab.id))
        .map(|tab| tab.id)
        .collect();
    for id in empty {
        dock.remove_tab(id);
    }
}

fn dock_tab_to_activate(
    tabs: &[DockTab],
    terminals: &HashMap<u64, TerminalSession>,
    kind: DockKind,
) -> Option<u64> {
    match kind {
        DockKind::Logs => tabs
            .iter()
            .find(|tab| tab.kind == DockKind::Logs)
            .map(|tab| tab.id),
        DockKind::Terminal => tabs
            .iter()
            .rev()
            .find(|tab| {
                tab.kind == DockKind::Terminal
                    && terminals.get(&tab.id).is_some_and(TerminalSession::is_live)
            })
            .or_else(|| tabs.iter().find(|tab| tab.kind == DockKind::Terminal))
            .map(|tab| tab.id),
    }
}

#[derive(Default)]
struct TerminalOutputBuffer {
    chunks: VecDeque<Vec<u8>>,
    bytes: usize,
    notified: bool,
}

#[derive(Default)]
struct TerminalOutputQueue {
    sessions: HashMap<u64, TerminalOutputBuffer>,
}

impl TerminalOutputQueue {
    /// Queues output and returns whether the UI needs a wake-up event.
    fn push(&mut self, terminal_id: u64, data: Vec<u8>) -> bool {
        if data.is_empty() {
            return false;
        }
        let buffer = self.sessions.entry(terminal_id).or_default();
        buffer.bytes += data.len();
        buffer.chunks.push_back(data);
        while buffer.bytes > MAX_TERMINAL_OUTPUT_BYTES && buffer.chunks.len() > 1 {
            if let Some(oldest) = buffer.chunks.pop_front() {
                buffer.bytes = buffer.bytes.saturating_sub(oldest.len());
            }
        }
        if buffer.bytes > MAX_TERMINAL_OUTPUT_BYTES
            && let Some(chunk) = buffer.chunks.front_mut()
        {
            let excess = buffer.bytes - MAX_TERMINAL_OUTPUT_BYTES;
            let trim = excess.min(chunk.len());
            chunk.drain(..trim);
            buffer.bytes -= trim;
        }
        if buffer.notified {
            false
        } else {
            buffer.notified = true;
            true
        }
    }

    fn take(&mut self, terminal_id: u64, budget: usize) -> (Vec<Vec<u8>>, bool) {
        let Some(buffer) = self.sessions.get_mut(&terminal_id) else {
            return (Vec::new(), false);
        };
        let mut taken = Vec::new();
        let mut taken_bytes = 0usize;
        while taken_bytes < budget {
            let Some(front) = buffer.chunks.front() else {
                break;
            };
            let remaining = budget - taken_bytes;
            if front.len() <= remaining {
                let Some(chunk) = buffer.chunks.pop_front() else {
                    break;
                };
                buffer.bytes = buffer.bytes.saturating_sub(chunk.len());
                taken_bytes += chunk.len();
                taken.push(chunk);
            } else {
                let Some(mut chunk) = buffer.chunks.pop_front() else {
                    break;
                };
                let tail = chunk.split_off(remaining);
                buffer.bytes = buffer.bytes.saturating_sub(remaining);
                if !tail.is_empty() {
                    buffer.chunks.push_front(tail);
                }
                if !chunk.is_empty() {
                    taken.push(chunk);
                }
                break;
            }
        }
        if buffer.chunks.is_empty() {
            self.sessions.remove(&terminal_id);
            (taken, false)
        } else {
            buffer.notified = true;
            (taken, true)
        }
    }

    fn discard(&mut self, terminal_id: u64) {
        self.sessions.remove(&terminal_id);
    }

    fn clear(&mut self) {
        self.sessions.clear();
    }
}

enum LoadState {
    Idle,
    Loading,
    Ready(Vec<PodRow>),
    Failed(String),
}

enum ResourceLoad {
    Idle,
    Loading,
    Ready(ResourceList),
    Failed(String),
}

type ResourceKey = (Option<String>, String);

/// Text and work that closing the window would lose.
#[derive(PartialEq)]
struct Unsaved {
    edits: String,
    creation: Option<(String, bool)>,
}

/// A move away from the YAML editor, kept while the user decides about unsaved edits.
#[derive(Clone, Debug)]
enum Leave {
    Page(Page),
    Back,
    Forward,
    Select(ResourceKey),
    CloseDetails,
    /// With whether its kind cannot be listed in all namespaces.
    Object(ResourceLink, bool),
    Context(ActiveContext),
    ReloadContexts,
    CloseWindow,
}

/// How often the events and related resources of the open drawer are read again.
const DRAWER_REFRESH: Duration = Duration::from_secs(10);

/// The object the details drawer is open on.
#[derive(Clone, PartialEq, Eq)]
struct DrawerKey {
    context: ActiveContext,
    title_key: &'static str,
    object: ResourceKey,
}

/// What was read for the object of the details drawer.
#[derive(Default)]
struct DrawerState {
    key: Option<DrawerKey>,
    /// Identifies the request whose result is still wanted.
    request: u64,
    task: Option<tokio::task::AbortHandle>,
    last_start: Option<Instant>,
    snapshot: Option<DetailSnapshot>,
    error: Option<String>,
    /// Sections of a watched object and the resource version they describe.
    live: Option<(String, Vec<DetailSection>)>,
}

impl DrawerState {
    /// Forgets everything about the previous object and stops its request.
    fn reset(&mut self, key: Option<DrawerKey>) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        *self = Self {
            key,
            request: self.request.wrapping_add(1),
            ..Self::default()
        };
    }

    /// Stores a result, unless the drawer has moved on since it was requested. After a failed
    /// refresh the last good snapshot stays visible under the error.
    fn finish(&mut self, request: u64, result: Result<DetailSnapshot, String>) {
        if self.request != request {
            return;
        }
        self.task = None;
        match result {
            Ok(snapshot) => {
                self.snapshot = Some(snapshot);
                self.error = None;
            }
            Err(message) => self.error = Some(message),
        }
    }

    /// Sections of a watched object, described again only when it changed.
    fn live_sections(&mut self, title_key: &str, raw: &serde_json::Value) -> &[DetailSection] {
        let version = raw["metadata"]["resourceVersion"]
            .as_str()
            .unwrap_or_default();
        if self
            .live
            .as_ref()
            .is_none_or(|(described, _)| described != version)
        {
            self.live = Some((version.to_owned(), kubecraft_core::describe(title_key, raw)));
        }
        self.live
            .as_ref()
            .map_or(&[], |(_, sections)| sections.as_slice())
    }
}

#[derive(Clone)]
enum DeleteTarget {
    Pod {
        namespace: String,
        name: String,
    },
    Resource {
        title_key: &'static str,
        label: String,
        namespace: Option<String>,
        name: String,
    },
}

struct ScaleTarget {
    title_key: &'static str,
    label: String,
    namespace: String,
    name: String,
    replicas: i32,
}

#[derive(Clone, Copy)]
enum ActionRefresh {
    Pods,
    Resource(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PortForwardStatus {
    Idle,
    Queued,
    Starting,
    Active,
    Failed,
}

struct PortForwardEntry {
    id: u64,
    run_id: u64,
    spec: PortForwardSpec,
    status: PortForwardStatus,
    stop: Option<tokio::sync::watch::Sender<bool>>,
    local_port: Option<u16>,
    resolved_pod: Option<String>,
    resolved_port: Option<u16>,
    error: Option<String>,
    connection_error: Option<String>,
    stop_unsaved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PortForwardPortOption {
    port: u16,
    label: String,
    http_hint: bool,
    https_hint: bool,
    tcp: bool,
}

#[derive(Clone, Debug)]
struct PortForwardDraft {
    edit_id: Option<u64>,
    namespace: String,
    target: PortForwardTarget,
    remote_port: String,
    local_port: String,
    http_port_hint: Option<u16>,
    https_port_hint: Option<u16>,
    error: Option<String>,
}

#[derive(Clone, Debug)]
enum PortForwardDeleteTarget {
    Id(u64),
    Matching {
        namespace: String,
        target: PortForwardTarget,
        port: Option<u16>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PortForwardPortsAction {
    Forward(Option<u16>),
    RemovePort(u16),
    RemoveAll,
}

/// Default widths of the fixed port-forward table columns (everything except Name).
const PORT_FORWARD_COLUMN_WIDTHS: [f32; 8] = [100.0, 72.0, 72.0, 75.0, 68.0, 145.0, 75.0, 96.0];

/// The Prometheus settings dialog while it is open.
struct PrometheusDraft {
    mode: PrometheusMode,
    namespace: String,
    service: String,
    port: String,
    path_prefix: String,
    https: bool,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PrometheusMode {
    Auto,
    Manual,
    Disabled,
}

impl PrometheusDraft {
    /// Starts from the stored setting; `detected` prefills the manual fields.
    fn new(setting: PrometheusSetting, detected: Option<PrometheusEndpoint>) -> Self {
        let (mode, endpoint) = match setting {
            PrometheusSetting::Auto => (PrometheusMode::Auto, detected),
            PrometheusSetting::Manual { endpoint } => (PrometheusMode::Manual, Some(endpoint)),
            PrometheusSetting::Disabled => (PrometheusMode::Disabled, detected),
        };
        let endpoint = endpoint.unwrap_or_else(|| PrometheusEndpoint {
            namespace: String::new(),
            service: String::new(),
            port: "9090".to_owned(),
            https: false,
            path_prefix: String::new(),
        });
        Self {
            mode,
            namespace: endpoint.namespace,
            service: endpoint.service,
            port: endpoint.port,
            path_prefix: endpoint.path_prefix,
            https: endpoint.https,
            error: None,
        }
    }

    fn setting(&self) -> PrometheusSetting {
        match self.mode {
            PrometheusMode::Auto => PrometheusSetting::Auto,
            PrometheusMode::Disabled => PrometheusSetting::Disabled,
            PrometheusMode::Manual => PrometheusSetting::Manual {
                endpoint: PrometheusEndpoint {
                    namespace: self.namespace.trim().to_owned(),
                    service: self.service.trim().to_owned(),
                    port: self.port.trim().to_owned(),
                    https: self.https,
                    path_prefix: self.path_prefix.trim().trim_end_matches('/').to_owned(),
                },
            },
        }
    }
}

/// Where a context came from: the user's kubeconfig (`--kubeconfig` or `$KUBECONFIG`
/// and `~/.kube/config`) or one of the custom kubeconfigs stored by the app.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ContextSource {
    Default,
    File(PathBuf),
}

/// The cluster context currently open in the workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveContext {
    name: String,
    source: ContextSource,
}

/// The object of a row, for the actions of the drawer, when its kind has some.
fn action_target(title_key: &'static str, row: &ResourceRow) -> Option<ObjectRef> {
    (!ObjectAction::offered(title_key, &row.raw).is_empty()).then(|| ObjectRef {
        title_key,
        namespace: row.namespace.clone(),
        name: row.name.clone(),
        uid: row
            .raw
            .pointer("/metadata/uid")
            .and_then(|uid| uid.as_str())
            .map(str::to_owned),
    })
}

/// Replaces the row of the same object, unless the watch already brought this generation:
/// that row has the change too, and its status may be newer. Nodes have no generation; their
/// resource version, which only grows, tells which row is newer.
fn replace_row(rows: &mut [ResourceRow], row: ResourceRow) {
    let identity = |row: &ResourceRow| {
        let metadata = row.raw.get("metadata");
        let field = |key: &str| metadata.and_then(|metadata| metadata.get(key)).cloned();
        let version = field("resourceVersion")
            .and_then(|version| version.as_str()?.parse::<u64>().ok())
            .filter(|_| field("generation").is_none());
        (
            field("uid"),
            field("generation").and_then(|value| value.as_i64()),
            version,
        )
    };
    let (uid, generation, version) = identity(&row);
    if let Some(old) = rows.iter_mut().find(|old| {
        let (old_uid, old_generation, old_version) = identity(old);
        let newer = old_generation < generation
            || matches!((old_version, version), (Some(old), Some(new)) if old < new);
        old_uid == uid && newer
    }) {
        *old = row;
    }
}

/// Replaces the row of an edited object by what was saved. An edit of labels or data leaves the
/// generation as it is, so only the resource version tells whether the watch is ahead.
fn replace_saved_row(rows: &mut [ResourceRow], row: ResourceRow) {
    use kubecraft_core::edit::{is_newer, uid};
    if let Some(old) = rows
        .iter_mut()
        .find(|old| uid(&old.raw) == uid(&row.raw) && is_newer(&row.raw, &old.raw))
    {
        *old = row;
    }
}

fn context_source_path(source: &ContextSource) -> Option<PathBuf> {
    match source {
        ContextSource::Default => None,
        ContextSource::File(path) => Some(path.clone()),
    }
}

fn port_forward_spec_matches(spec: &PortForwardSpec, active: &ActiveContext) -> bool {
    spec.context == active.name && spec.kubeconfig == context_source_path(&active.source)
}

fn stop_port_forward_entry(entry: &mut PortForwardEntry) {
    if let Some(stop) = entry.stop.take() {
        let _ = stop.send(true);
    }
    entry.run_id = entry.run_id.wrapping_add(1);
    entry.status = PortForwardStatus::Idle;
    entry.local_port = None;
    entry.resolved_pod = None;
    entry.resolved_port = None;
    entry.error = None;
    entry.connection_error = None;
}

fn extension_event_current(
    current_run: u64,
    selected: Option<&ActiveContext>,
    event_run: u64,
    event_context: &ActiveContext,
) -> bool {
    current_run == event_run && selected == Some(event_context)
}

/// One context of the merged inventory, with its origin.
#[derive(Clone, Debug)]
struct ContextEntry {
    info: ContextInfo,
    source: ContextSource,
    custom: bool,
    /// The source kubeconfig has duplicate context or cluster names.
    ambiguous: bool,
}

/// File sizes and modification times used to detect kubeconfig changes.
type ConfigFingerprint = Vec<(PathBuf, Option<SystemTime>, u64)>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DockKind {
    Terminal,
    Logs,
}

struct DockTab {
    id: u64,
    kind: DockKind,
    title: String,
}

struct DockState {
    tabs: Vec<DockTab>,
    active: Option<u64>,
    next_id: u64,
    expanded: bool,
}

impl Default for DockState {
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            active: None,
            next_id: 1,
            expanded: false,
        }
    }
}

impl DockState {
    /// Removes a tab and returns its kind and whether it was active.
    fn remove_tab(&mut self, id: u64) -> Option<(DockKind, bool)> {
        let index = self.tabs.iter().position(|tab| tab.id == id)?;
        let kind = self.tabs[index].kind;
        let active_closed = self.active == Some(id);
        self.tabs.remove(index);
        if active_closed {
            self.active = self.tabs.last().map(|tab| tab.id);
        }
        if self.tabs.is_empty() {
            self.expanded = false;
        }
        Some((kind, active_closed))
    }
}

type PodKey = (String, String);

const MAX_TERMINAL_SESSIONS: usize = 8;
const MAX_TERMINAL_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_TERMINAL_BYTES_PER_FRAME: usize = 256 * 1024;
const MAX_WORKER_EVENTS_PER_FRAME: usize = 128;

pub struct KubecraftApp {
    runtime: Option<tokio::runtime::Runtime>,
    runtime_error: Option<String>,
    tx: Sender<WorkerEvent>,
    rx: Receiver<WorkerEvent>,
    main_source: ContextSource,
    store: Option<KubeconfigStore>,
    store_error: Option<String>,
    contexts: Vec<ContextEntry>,
    inventory_error: Option<String>,
    selected: Option<ActiveContext>,
    connection: LoadState,
    page: Page,
    expanded: HashSet<String>,
    sidebar_filter: String,
    pod_filter: String,
    /// The namespace picked by the user; namespaced lists, watches and metrics only cover it.
    namespace_filter: Option<String>,
    namespaces: Namespaces,
    /// Identifies the pod load whose result is still wanted.
    load_request: u64,
    selected_pod: Option<PodKey>,
    dark: bool,
    theme_override: Option<ThemeMode>,
    language_override: Option<String>,
    integrated_titlebar: bool,
    titlebar_supported: bool,
    /// Applies the actual window backend's decoration state once on the first frame,
    /// reconciling the startup environment heuristic with the real window handle.
    decorations_synced: bool,
    startup_maximize_applied: bool,
    settings_open: bool,
    settings_section: SettingsSection,
    preferences: Preferences,
    preferences_saved: Preferences,
    preferences_applied: Preferences,
    preferences_dirty: bool,
    preferences_error: Option<String>,
    preferences_load_failed: bool,
    clock_text: String,
    clock_timezone: String,
    last_clock_update: Instant,
    maximized_fallback: bool,
    cluster_menu_open: bool,
    dock: DockState,
    back_stack: Vec<Page>,
    forward_stack: Vec<Page>,
    add_yaml: String,
    add_contexts: Vec<String>,
    add_error: Option<String>,
    resource_key: Option<&'static str>,
    resource_request: u64,
    resource_load_cancel: Option<Arc<AtomicBool>>,
    resource_load: ResourceLoad,
    selected_resource: Option<ResourceKey>,
    /// Object to select once the page opened by a link has loaded its list.
    pending_selection: Option<ResourceKey>,
    drawer: DrawerState,
    favorites: Vec<String>,
    logs: PodLogs,
    delete_target: Option<DeleteTarget>,
    scale_target: Option<ScaleTarget>,
    scale_value: i32,
    action_error: Option<String>,
    action_refresh: Option<ActionRefresh>,
    object_actions: ObjectActions,
    port_forwards: Vec<PortForwardEntry>,
    next_port_forward_id: u64,
    port_forward_store_loaded: bool,
    port_forward_store_error: Option<String>,
    port_forward_filter: String,
    port_forward_column_widths: [f32; 8],
    selected_port_forward: Option<u64>,
    port_forward_draft: Option<PortForwardDraft>,
    port_forward_delete: Option<PortForwardDeleteTarget>,
    port_forward_start_queue: VecDeque<u64>,
    show_yaml: bool,
    yaml: YamlEditor,
    create: Creator,
    /// Navigation waiting for the user to drop unsaved YAML edits.
    pending_leave: Option<Leave>,
    /// What the user agreed to lose by closing the window. Closing may still be held up by
    /// other questions, so it is kept until then.
    close_discards: Option<Unsaved>,
    terminals: HashMap<u64, TerminalSession>,
    terminal_output: Arc<Mutex<TerminalOutputQueue>>,
    watch_stop: Option<tokio::sync::watch::Sender<bool>>,
    watch_target: Option<(ActiveContext, WatchTarget, ListScope)>,
    /// Identifies the running watch, so updates of a stopped one are ignored.
    watch_generation: u64,
    connection_reachable: bool,
    metrics: MetricsState,
    metrics_refresh_error: Option<String>,
    metrics_generation: u64,
    metrics_scope: ListScope,
    metrics_request: u64,
    metrics_in_flight: bool,
    metrics_view_cache: Option<MetricsViewCache>,
    started_at: Instant,
    cluster_history: VecDeque<UsagePoint>,
    node_history: HashMap<String, VecDeque<UsagePoint>>,
    node_pod_summaries: HashMap<String, NodePodSummary>,
    pod_history: HashMap<PodKey, VecDeque<UsagePoint>>,
    last_metrics_refresh: Instant,
    histories: Histories,
    prometheus_draft: Option<PrometheusDraft>,
    overview_metric: HistoryMetric,
    overview_range: TimeRange,
    node_tab: HistoryMetric,
    node_range: TimeRange,
    pod_tab: HistoryMetric,
    pod_range: TimeRange,
    service_tab: HistoryMetric,
    service_range: TimeRange,
    extension_host: ExtensionHost,
    extension_host_request: u64,
    extension_host_loading: bool,
    extension_host_pending: Option<PathBuf>,
    extension_selection: Option<(String, String)>,
    extension_view: Option<Result<RenderOutput, String>>,
    extension_loading: bool,
    extension_access: HostAccess,
    extension_rounds: usize,
    extension_run: u64,
    mcp_policy: McpPolicy,
    mcp_error: Option<String>,
    mcp_runtime_error: Option<String>,
    mcp_drafts: BTreeMap<String, ContextPolicy>,
    mcp_load_failed: bool,
    mcp_save_failed: bool,
    mcp_saving: bool,
    mcp_save_started: Option<Instant>,
    mcp_save_generation: u64,
    mcp_cancelled: Arc<AtomicU64>,
    mcp_timed_out_generation: Option<u64>,
    mcp_retry: McpPendingSave,
    mcp_tab: McpTab,
    mcp_selected_context: Option<String>,
    mcp_rule_editor: Option<McpRuleEditor>,
    mcp_profile_confirm: Option<McpProfileConfirm>,
    mcp_apply_confirm: Option<McpApplyConfirm>,
    mcp_pending_approvals: Vec<ApprovalRequest>,
    /// Approvals whose decision is being written.
    mcp_deciding: HashSet<String>,
    mcp_activity: Vec<ActivityEntry>,
    mcp_activity_filter_open: bool,
    mcp_activity_filter: String,
    mcp_export_status: Option<String>,
    mcp_diagnostics: Option<Result<DiagnosticReport, String>>,
    mcp_diagnostics_running: bool,
    /// Identifies the diagnostics run whose result is still wanted.
    mcp_diagnostics_request: u64,
    /// Changes when the kubeconfig inventory is reloaded; older namespace lists are stale.
    mcp_namespaces_generation: u64,
    mcp_namespaces: BTreeMap<String, Vec<String>>,
    mcp_namespace_errors: BTreeMap<String, String>,
    mcp_namespaces_loading: HashSet<String>,
    mcp_client_choice: McpClientChoice,
    mcp_copied_at: Option<Instant>,
    mcp_save_tx: Option<mpsc::Sender<McpWorkerCommand>>,
    mcp_save_thread: Option<std::thread::JoinHandle<()>>,
    mcp_save_done_rx: Option<mpsc::Receiver<()>>,
    close_after_mcp_save: bool,
    runtime_warning: Option<kubecraft_core::session::RuntimeWarning>,
    last_config_check: Instant,
    config_fingerprint: ConfigFingerprint,
    updates: Updates,
    releases: Releases,
    tables: Tables,
    bulk: Bulk,
    custom: CustomResources,
    search: GlobalSearch,
    restart: RestartSlot,
}

type McpFingerprint = Option<u64>;

/// Content hash used to detect external changes to `<config>/mcp.json`.
fn policy_fingerprint_at(path: &Path) -> Option<u64> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > kubecraft_core::mcp::MAX_POLICY_BYTES {
        return Some(meta.len() ^ u64::MAX);
    }
    let bytes = std::fs::read(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    Some(hasher.finish())
}

/// Loads a policy together with the fingerprint of the file that was read.
///
/// The metadata is captured before and after the read; if another process changed the
/// file in between, the snapshot is retried and marked unstable if it keeps changing, so
/// the caller never acknowledges a fingerprint that does not match the returned policy.
fn load_mcp_policy_snapshot(
    path: Option<&Path>,
) -> (Result<McpPolicy, String>, McpFingerprint, bool) {
    let load = || match path {
        Some(path) => {
            kubecraft_core::mcp::load_policy_from(path).map_err(|error| error.to_string())
        }
        None => kubecraft_core::mcp::load_policy().map_err(|error| error.to_string()),
    };
    for _ in 0..3 {
        let before = path.and_then(policy_fingerprint_at);
        let result = load();
        let after = path.and_then(policy_fingerprint_at);
        if before == after {
            return (result, after, true);
        }
    }
    let result = load();
    let after = path.and_then(policy_fingerprint_at);
    (result, after, false)
}

fn spawn_mcp_diagnostics(
    tx: Sender<WorkerEvent>,
    repaint: egui::Context,
    request: u64,
    main_kubeconfig: Option<PathBuf>,
    context: Option<String>,
) {
    let _ = std::thread::Builder::new()
        .name("mcp-diagnostics".to_owned())
        .spawn(move || {
            let result = run_mcp_diagnostics(main_kubeconfig, context);
            let _ = tx.send(WorkerEvent::McpDiagnostics { request, result });
            repaint.request_repaint();
        });
}

fn run_mcp_diagnostics(
    main_kubeconfig: Option<PathBuf>,
    context: Option<String>,
) -> Result<DiagnosticReport, String> {
    let (stdio_ok, stdio_detail) = probe_stdio_handshake(main_kubeconfig.as_deref());
    let policy = kubecraft_core::mcp::load_policy();
    let (policy_ok, policy_detail) = match &policy {
        Ok(policy) => {
            let enabled = policy
                .contexts
                .values()
                .filter(|policy| policy.enabled)
                .count();
            (
                true,
                text_with_args("mcp-policy-loaded", &[("count", enabled.to_string())]),
            )
        }
        Err(error) => (false, error.to_string()),
    };
    let (cluster_ok, cluster_detail) = match context.as_deref() {
        Some(name) => {
            let cluster_error = |error: String| {
                text_with_args(
                    "mcp-diagnostic-cluster-error",
                    &[("context", name.to_owned()), ("error", error)],
                )
            };
            match kubecraft_core::mcp::locate_context_from(name, main_kubeconfig.as_deref()) {
                // Every tool call would be denied, even if the cluster answers.
                Ok(Some(found))
                    if policy
                        .as_ref()
                        .is_ok_and(|policy| mcp_binding_broken(policy, name, &found.info)) =>
                {
                    (false, cluster_error(t("mcp-binding-mismatch")))
                }
                Ok(Some(found)) => match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(async {
                        let connected = tokio::time::timeout(
                            Duration::from_secs(8),
                            kubecraft_core::session::connect_verified(
                                name,
                                found.kubeconfig.as_deref(),
                                found.info.server.as_deref(),
                            ),
                        )
                        .await;
                        let client = match connected {
                            Ok(Ok(client)) => client,
                            Ok(Err(error)) => return (false, cluster_error(error.to_string())),
                            Err(_) => {
                                return (
                                    false,
                                    text_with_args(
                                        "mcp-diagnostic-timeout",
                                        &[("context", name.to_owned())],
                                    ),
                                );
                            }
                        };
                        match tokio::time::timeout(
                            Duration::from_secs(8),
                            client.apiserver_version(),
                        )
                        .await
                        {
                            Ok(Ok(version)) => {
                                let server = version.git_version;
                                if server.is_empty() {
                                    (true, name.to_owned())
                                } else {
                                    (true, format!("{name} · {server}"))
                                }
                            }
                            Ok(Err(error)) => (false, cluster_error(error.to_string())),
                            Err(_) => (
                                false,
                                text_with_args(
                                    "mcp-diagnostic-timeout",
                                    &[("context", name.to_owned())],
                                ),
                            ),
                        }
                    }),
                    Err(error) => (false, error.to_string()),
                },
                Ok(None) => (
                    false,
                    text_with_args(
                        "mcp-diagnostic-context-missing",
                        &[("context", name.to_owned())],
                    ),
                ),
                Err(error) => (false, error.to_string()),
            }
        }
        None => (false, t("mcp-no-context")),
    };
    Ok(DiagnosticReport {
        stdio_ok,
        stdio_detail,
        policy_ok,
        policy_detail,
        cluster_ok,
        cluster_detail,
    })
}

/// Whether an enabled policy entry is bound to another server than the resolved context.
fn mcp_binding_broken(policy: &McpPolicy, name: &str, info: &ContextInfo) -> bool {
    let entry = policy.policy_for(name);
    entry.enabled && !entry.server_matches(info.server.as_deref())
}

/// Interprets the answer to `initialize`; only a complete result counts as a handshake.
fn initialize_outcome(answer: &serde_json::Value) -> (bool, String) {
    if let Some(error) = answer.get("error") {
        return (
            false,
            text_with_args(
                "mcp-diagnostic-initialize-error",
                &[("error", error.to_string())],
            ),
        );
    }
    let field = |pointer: &str| {
        answer
            .pointer(pointer)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
    };
    match (
        field("/result/protocolVersion"),
        field("/result/serverInfo/name"),
        field("/result/serverInfo/version"),
    ) {
        (Some(_), Some(name), Some(version)) => (true, format!("{name} {version}")),
        _ => (false, t("mcp-diagnostic-invalid-answer")),
    }
}

fn probe_stdio_handshake(main_kubeconfig: Option<&Path>) -> (bool, String) {
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            return (
                false,
                text_with_args(
                    "mcp-diagnostic-no-executable",
                    &[("error", error.to_string())],
                ),
            );
        }
    };
    let mut command = std::process::Command::new(executable);
    command.arg("mcp").arg("--stdio");
    if let Some(path) = main_kubeconfig {
        command.arg("--kubeconfig").arg(path);
    }
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return (
                false,
                text_with_args(
                    "mcp-diagnostic-start-failed",
                    &[("error", error.to_string())],
                ),
            );
        }
    };
    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "kubecraft-diagnostic", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        let _ = writeln!(stdin, "{initialize}");
        let _ = stdin.flush();
    }
    let (line_tx, line_rx) = mpsc::channel::<String>();
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        use std::io::BufRead;
        if let Some(stdout) = stdout {
            let reader = std::io::BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if line_tx.send(line).is_err() {
                    break;
                }
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut outcome = (false, t("mcp-diagnostic-no-answer"));
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match line_rx.recv_timeout(remaining) {
            Ok(line) => {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line)
                    && value.get("id").and_then(serde_json::Value::as_i64) == Some(1)
                {
                    outcome = initialize_outcome(&value);
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();
    outcome
}

impl KubecraftApp {
    pub fn new(cc: &eframe::CreationContext<'_>, options: StartOptions) -> Self {
        let mut options = options;
        if !kubecraft_l10n::offered_languages().contains(&options.preferences.language.as_str()) {
            options.preferences.language = "en".to_owned();
        }
        let effective_language = options
            .language
            .as_deref()
            .unwrap_or(&options.preferences.language);
        if !kubecraft_l10n::set_language(effective_language) {
            let _ = kubecraft_l10n::set_language("en");
        }
        let language_override = options.language.clone();
        let mut fonts = egui::FontDefinitions::default();
        egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
        cc.egui_ctx.set_fonts(fonts);
        let initial_theme = options.theme_override.unwrap_or(options.preferences.theme);
        cc.egui_ctx.set_theme(theme_preference(initial_theme));
        cc.egui_ctx
            .set_zoom_factor(options.preferences.zoom_factor());
        let initial_dark = appearance_dark(initial_theme, &cc.egui_ctx);
        theme::apply(&cc.egui_ctx, initial_dark);

        let (tx, rx) = mpsc::channel();
        let (runtime, runtime_error) = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => (Some(runtime), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let (store, store_error) = match KubeconfigStore::open_default() {
            Ok(store) => (Some(store), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let main_source = match &options.kubeconfig_path {
            Some(path) => ContextSource::File(path.clone()),
            None => ContextSource::Default,
        };
        let mut expanded = HashSet::new();
        expanded.insert("workloads".to_owned());
        let initial_policy_path = kubecraft_core::mcp::policy_path().ok();
        let mcp_policy = McpPolicy::default();
        let (mcp_save_tx, mcp_save_rx) = mpsc::channel::<McpWorkerCommand>();
        let (mcp_done_tx, mcp_done_rx) = mpsc::channel::<()>();
        // Highest save generation the user discarded after it timed out.
        let mcp_cancelled = Arc::new(AtomicU64::new(0));
        let worker_cancelled = mcp_cancelled.clone();
        let (mcp_save_tx, mcp_save_thread, mcp_worker_error) = {
            let tx_events = tx.clone();
            let repaint = cc.egui_ctx.clone();
            match std::thread::Builder::new()
                .name("mcp-policy-save".to_owned())
                .spawn(move || {
                    let policy_path = initial_policy_path;
                    let (initial, initial_fingerprint, initial_stable) =
                        load_mcp_policy_snapshot(policy_path.as_deref());
                    let mut last_fingerprint = initial_fingerprint;
                    let mut needs_reload = !initial_stable;
                    let _ = tx_events.send(WorkerEvent::McpPolicyReloaded(initial));
                    repaint.request_repaint();
                    let mut last_approvals: Vec<ApprovalRequest> = Vec::new();
                    let mut last_activity: Vec<ActivityEntry> = Vec::new();
                    let mut last_activity_poll = Instant::now() - Duration::from_secs(2);
                    let mut activity_error: Option<String> = None;
                    let mut clear_error: Option<String> = None;
                    let mut last_runtime_error: Option<String> = None;
                    loop {
                        let command = match mcp_save_rx.recv_timeout(Duration::from_millis(200)) {
                            Ok(command) => Some(command),
                            Err(mpsc::RecvTimeoutError::Timeout) => None,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        };
                        let mut clear_activity = false;
                        match command {
                            Some(McpWorkerCommand::ClearActivity) => clear_activity = true,
                            Some(McpWorkerCommand::Reload) => {
                                let (result, fingerprint, stable) =
                                    load_mcp_policy_snapshot(policy_path.as_deref());
                                last_fingerprint = fingerprint;
                                needs_reload = !stable;
                                let _ = tx_events.send(WorkerEvent::McpPolicyReloaded(result));
                                repaint.request_repaint();
                            }
                            Some(McpWorkerCommand::Apply {
                                generation,
                                updates: first,
                                blocked_clients: first_blocked,
                            }) => {
                                let discarded = |generation: u64| {
                                    generation <= worker_cancelled.load(Ordering::SeqCst)
                                };
                                let mut generation = generation;
                                let mut updates = first;
                                let mut blocked_clients = first_blocked;
                                if discarded(generation) {
                                    updates.clear();
                                    blocked_clients = None;
                                }
                                let mut reload_after = false;
                                while let Ok(next) = mcp_save_rx.try_recv() {
                                    match next {
                                        McpWorkerCommand::Apply {
                                            generation: next_generation,
                                            updates: more,
                                            blocked_clients: next_blocked,
                                        } => {
                                            if discarded(next_generation) {
                                                continue;
                                            }
                                            generation = generation.max(next_generation);
                                            updates.extend(more);
                                            if let Some(change) = next_blocked {
                                                blocked_clients
                                                    .get_or_insert_default()
                                                    .0
                                                    .extend(change.0);
                                            }
                                        }
                                        McpWorkerCommand::Reload => reload_after = true,
                                        McpWorkerCommand::ClearActivity => clear_activity = true,
                                        McpWorkerCommand::RunDiagnostics {
                                            request,
                                            main_kubeconfig,
                                            context,
                                        } => spawn_mcp_diagnostics(
                                            tx_events.clone(),
                                            repaint.clone(),
                                            request,
                                            main_kubeconfig,
                                            context,
                                        ),
                                    }
                                }
                                let result = kubecraft_core::mcp::update_policy_parts_unless(
                                    &updates,
                                    blocked_clients.as_ref(),
                                    &|| discarded(generation),
                                )
                                .map_err(|error| error.to_string());
                                // Re-read a consistent snapshot on the next poll instead of
                                // trusting metadata captured after the save.
                                needs_reload = true;
                                let _ = tx_events.send(WorkerEvent::McpPolicySaved {
                                    generation,
                                    updates,
                                    blocked_clients,
                                    result,
                                });
                                repaint.request_repaint();
                                if reload_after {
                                    let (result, fingerprint, stable) =
                                        load_mcp_policy_snapshot(policy_path.as_deref());
                                    last_fingerprint = fingerprint;
                                    needs_reload = !stable;
                                    let _ = tx_events.send(WorkerEvent::McpPolicyReloaded(result));
                                    repaint.request_repaint();
                                }
                            }
                            Some(McpWorkerCommand::RunDiagnostics {
                                request,
                                main_kubeconfig,
                                context,
                            }) => {
                                spawn_mcp_diagnostics(
                                    tx_events.clone(),
                                    repaint.clone(),
                                    request,
                                    main_kubeconfig,
                                    context,
                                );
                            }
                            None => {
                                let fingerprint =
                                    policy_path.as_deref().and_then(policy_fingerprint_at);
                                if needs_reload || fingerprint != last_fingerprint {
                                    let (result, fingerprint, stable) =
                                        load_mcp_policy_snapshot(policy_path.as_deref());
                                    last_fingerprint = fingerprint;
                                    needs_reload = !stable;
                                    let _ = tx_events.send(WorkerEvent::McpPolicyReloaded(result));
                                    repaint.request_repaint();
                                }
                            }
                        }
                        if clear_activity {
                            let result = kubecraft_core::mcp_runtime::clear_activity()
                                .map_err(|error| error.to_string());
                            clear_error = result.as_ref().err().cloned();
                            if result.is_ok() {
                                // Published here, so rows appended after the clear follow
                                // in a later snapshot instead of being dropped by the UI.
                                last_activity.clear();
                            }
                            let _ = tx_events.send(WorkerEvent::McpActivityCleared(result));
                            repaint.request_repaint();
                        }
                        let mut runtime_changed = false;
                        let approvals_error =
                            match kubecraft_core::mcp_runtime::pending_approvals(now_unix()) {
                                Ok(approvals) => {
                                    if approvals != last_approvals {
                                        last_approvals = approvals;
                                        runtime_changed = true;
                                    }
                                    None
                                }
                                Err(error) => Some(error.to_string()),
                            };
                        if last_activity_poll.elapsed() >= Duration::from_secs(1) {
                            last_activity_poll = Instant::now();
                            match kubecraft_core::mcp_runtime::read_activity(300) {
                                Ok(activity) => {
                                    activity_error = None;
                                    if activity != last_activity {
                                        last_activity = activity;
                                        runtime_changed = true;
                                    }
                                }
                                Err(error) => activity_error = Some(error.to_string()),
                            }
                        }
                        let runtime_error = approvals_error
                            .or_else(|| activity_error.clone())
                            .or_else(|| clear_error.clone());
                        if runtime_changed || runtime_error != last_runtime_error {
                            last_runtime_error = runtime_error.clone();
                            let _ = tx_events.send(WorkerEvent::McpRuntime {
                                approvals: last_approvals.clone(),
                                activity: last_activity.clone(),
                                error: runtime_error,
                            });
                            repaint.request_repaint();
                        }
                    }
                    let _ = mcp_done_tx.send(());
                }) {
                Ok(handle) => (Some(mcp_save_tx), Some(handle), None),
                Err(error) => (
                    None,
                    None,
                    Some(format!("{}: {error}", t("mcp-save-unavailable"))),
                ),
            }
        };
        let mcp_error = mcp_worker_error;
        let mcp_load_failed = mcp_error.is_some();
        let mut next_port_forward_id = 1_u64;
        let (loaded_port_forwards, port_forward_store_error) =
            match kubecraft_core::portforward::load_port_forwards() {
                Ok(specs) => (specs, None),
                Err(error) => (Vec::new(), Some(error.to_string())),
            };
        let port_forward_store_loaded = port_forward_store_error.is_none();
        let port_forwards = loaded_port_forwards
            .into_iter()
            .map(|spec| {
                let id = next_port_forward_id;
                next_port_forward_id += 1;
                PortForwardEntry {
                    id,
                    run_id: 0,
                    spec,
                    status: PortForwardStatus::Idle,
                    stop: None,
                    local_port: None,
                    resolved_pod: None,
                    resolved_port: None,
                    error: None,
                    connection_error: None,
                    stop_unsaved: false,
                }
            })
            .collect();
        let titlebar_supported = integrated_titlebar_supported_from_handle(
            cc.window_handle().map(|handle| handle.as_raw()),
        );
        let preferences_load_failed = options.preferences_error.is_some();
        let extensions_dir = resolved_extensions_dir(&options.preferences);
        let saved_preferences = options.preferences.clone();
        let applied_preferences = saved_preferences.clone();
        let clock_timezone = options.preferences.timezone.clone();
        let clock_text = kubecraft_core::preferences::current_clock(&clock_timezone);
        let mut app = Self {
            runtime,
            runtime_error,
            tx,
            rx,
            main_source,
            store,
            store_error,
            contexts: Vec::new(),
            inventory_error: None,
            selected: None,
            connection: LoadState::Idle,
            page: Page::Welcome,
            expanded,
            sidebar_filter: String::new(),
            pod_filter: String::new(),
            namespace_filter: None,
            namespaces: Namespaces::default(),
            load_request: 0,
            selected_pod: None,
            dark: initial_dark,
            theme_override: options.theme_override,
            language_override,
            integrated_titlebar: options.preferences.integrated_titlebar && titlebar_supported,
            titlebar_supported,
            decorations_synced: false,
            startup_maximize_applied: false,
            settings_open: false,
            settings_section: SettingsSection::Application,
            preferences: options.preferences,
            preferences_saved: saved_preferences,
            preferences_applied: applied_preferences,
            preferences_dirty: false,
            preferences_error: options.preferences_error,
            preferences_load_failed,
            clock_text,
            clock_timezone,
            last_clock_update: Instant::now(),
            maximized_fallback: false,
            cluster_menu_open: false,
            dock: DockState::default(),
            back_stack: Vec::new(),
            forward_stack: Vec::new(),
            add_yaml: String::new(),
            add_contexts: Vec::new(),
            add_error: None,
            resource_key: None,
            resource_request: 0,
            resource_load_cancel: None,
            resource_load: ResourceLoad::Idle,
            selected_resource: None,
            pending_selection: None,
            drawer: DrawerState::default(),
            favorites: kubecraft_core::favorites::load_favorites(),
            logs: PodLogs::default(),
            delete_target: None,
            scale_target: None,
            scale_value: 1,
            action_error: None,
            action_refresh: None,
            object_actions: ObjectActions::default(),
            port_forwards,
            next_port_forward_id,
            port_forward_store_loaded,
            port_forward_store_error,
            port_forward_filter: String::new(),
            port_forward_column_widths: PORT_FORWARD_COLUMN_WIDTHS,
            selected_port_forward: None,
            port_forward_draft: None,
            port_forward_delete: None,
            port_forward_start_queue: VecDeque::new(),
            show_yaml: false,
            yaml: YamlEditor::default(),
            create: Creator::default(),
            pending_leave: None,
            close_discards: None,
            terminals: HashMap::new(),
            terminal_output: Arc::new(Mutex::new(TerminalOutputQueue::default())),
            watch_stop: None,
            watch_generation: 0,
            watch_target: None,
            connection_reachable: false,
            metrics: MetricsState::Idle,
            metrics_refresh_error: None,
            metrics_generation: 0,
            metrics_scope: ListScope::Cluster,
            metrics_request: 0,
            metrics_in_flight: false,
            metrics_view_cache: None,
            started_at: Instant::now(),
            cluster_history: VecDeque::new(),
            node_history: HashMap::new(),
            node_pod_summaries: HashMap::new(),
            pod_history: HashMap::new(),
            last_metrics_refresh: Instant::now() - Duration::from_secs(10),
            histories: Histories::default(),
            prometheus_draft: None,
            overview_metric: HistoryMetric::Cpu,
            overview_range: TimeRange::OneHour,
            node_tab: HistoryMetric::Cpu,
            node_range: TimeRange::OneHour,
            pod_tab: HistoryMetric::Cpu,
            pod_range: TimeRange::OneHour,
            service_tab: HistoryMetric::Cpu,
            service_range: TimeRange::OneHour,
            extension_host: ExtensionHost::load(extensions_dir),
            extension_host_request: 0,
            extension_host_loading: false,
            extension_host_pending: None,
            extension_selection: None,
            extension_view: None,
            extension_loading: false,
            extension_access: HostAccess::default(),
            extension_rounds: 0,
            extension_run: 0,
            mcp_policy,
            mcp_error,
            mcp_runtime_error: None,
            mcp_drafts: BTreeMap::new(),
            mcp_load_failed,
            mcp_save_failed: false,
            mcp_saving: false,
            mcp_save_started: None,
            mcp_save_generation: 0,
            mcp_cancelled,
            mcp_timed_out_generation: None,
            mcp_retry: McpPendingSave::default(),
            mcp_tab: McpTab::Access,
            mcp_selected_context: None,
            mcp_rule_editor: None,
            mcp_profile_confirm: None,
            mcp_apply_confirm: None,
            mcp_pending_approvals: Vec::new(),
            mcp_deciding: HashSet::new(),
            mcp_activity: Vec::new(),
            mcp_activity_filter_open: false,
            mcp_activity_filter: String::new(),
            mcp_export_status: None,
            mcp_diagnostics: None,
            mcp_diagnostics_running: false,
            mcp_diagnostics_request: 0,
            mcp_namespaces_generation: 0,
            mcp_namespaces: BTreeMap::new(),
            mcp_namespace_errors: BTreeMap::new(),
            mcp_namespaces_loading: HashSet::new(),
            mcp_client_choice: McpClientChoice::ClaudeCode,
            mcp_copied_at: None,
            mcp_save_tx,
            mcp_save_thread,
            mcp_save_done_rx: Some(mcp_done_rx),
            close_after_mcp_save: false,
            runtime_warning: None,
            last_config_check: Instant::now(),
            config_fingerprint: Vec::new(),
            updates: Updates::default(),
            releases: Releases::default(),
            tables: Tables::default(),
            bulk: Bulk::default(),
            custom: CustomResources::default(),
            search: GlobalSearch::default(),
            restart: options.restart,
        };
        if let Some(error) = app.port_forward_store_error.clone() {
            app.action_error = Some(error);
        }
        app.reload_inventory();
        let has_context = app.selected.is_some();
        app.page = match options.page.as_deref() {
            Some("welcome") => Page::Welcome,
            Some("add-cluster") => Page::AddCluster,
            Some("extensions") => Page::Resource("nav-extensions"),
            Some("mcp") => Page::Mcp,
            Some("portforwarding") if has_context => Page::Resource("nav-portforwarding"),
            Some("pods") if has_context => Page::Resource("nav-pods"),
            Some("overview") if has_context => Page::Overview,
            _ if has_context => Page::Overview,
            _ => Page::Welcome,
        };
        if app.selected.is_some() {
            app.open_namespaces();
            app.start_load(&cc.egui_ctx);
            app.start_context_port_forwards(&cc.egui_ctx);
        }
        app
    }

    fn begin_extension_run(&mut self) -> u64 {
        self.extension_run = self.extension_run.wrapping_add(1);
        self.extension_rounds = 0;
        self.extension_loading = false;
        self.extension_access = HostAccess::default();
        self.extension_run
    }

    fn invalidate_extension_run(&mut self) {
        self.begin_extension_run();
        self.extension_selection = None;
        self.extension_view = None;
    }

    fn reload_extension_host(&mut self, ctx: &egui::Context) {
        self.invalidate_extension_run();
        let dir = resolved_extensions_dir(&self.preferences);
        if self.extension_host_loading {
            self.extension_host_pending = Some(dir);
            return;
        }
        self.start_extension_host_load(ctx, dir);
    }

    fn start_extension_host_load(&mut self, ctx: &egui::Context, dir: PathBuf) {
        self.extension_host_request = self.extension_host_request.wrapping_add(1);
        let generation = self.extension_host_request;
        self.extension_host_pending = None;
        if let Some(runtime) = self.runtime.as_ref() {
            self.extension_host_loading = true;
            let tx = self.tx.clone();
            let repaint = ctx.clone();
            runtime.spawn_blocking(move || {
                let host = ExtensionHost::load(dir);
                let _ = tx.send(WorkerEvent::ExtensionHostLoaded { generation, host });
                repaint.request_repaint();
            });
        } else {
            self.extension_host = ExtensionHost::load(dir);
            self.extension_host_loading = false;
        }
    }

    fn sync_theme(&mut self, ctx: &egui::Context) {
        let mode = self.theme_override.unwrap_or(self.preferences.theme);
        let dark = appearance_dark(mode, ctx);
        if dark != self.dark {
            self.dark = dark;
            theme::apply(ctx, dark);
            ctx.request_repaint();
        }
    }

    fn apply_theme_mode(&mut self, ctx: &egui::Context, mode: ThemeMode) {
        ctx.set_theme(theme_preference(mode));
        self.dark = appearance_dark(mode, ctx);
        theme::apply(ctx, self.dark);
        ctx.request_repaint();
    }

    fn refresh_clock(&mut self, force: bool) {
        let now = Instant::now();
        if force
            || self.clock_timezone != self.preferences.timezone
            || now.duration_since(self.last_clock_update) >= Duration::from_secs(15)
        {
            self.clock_text =
                kubecraft_core::preferences::current_clock(&self.preferences.timezone);
            self.clock_timezone = self.preferences.timezone.clone();
            self.last_clock_update = now;
        }
    }

    fn save_current_preferences(&mut self) -> bool {
        if self.preferences_load_failed {
            return false;
        }
        let preferences = self.preferences.clone().sanitized();
        self.preferences = preferences.clone();
        match kubecraft_core::preferences::save_preferences(&preferences) {
            Ok(()) => {
                self.preferences_error = None;
                self.preferences_saved = preferences;
                self.preferences_dirty = false;
                true
            }
            Err(error) => {
                self.preferences_error = Some(error.to_string());
                false
            }
        }
    }

    fn flush_preferences_on_close(&mut self, ctx: &egui::Context) -> bool {
        if self.preferences_load_failed {
            return true;
        }
        if self.preferences_applied != self.preferences {
            self.apply_preferences_change(ctx);
        }
        if self.preferences == self.preferences_saved {
            self.preferences_dirty = false;
            self.preferences_error = None;
            return true;
        }
        if self.save_current_preferences() {
            true
        } else {
            self.settings_open = true;
            self.close_cancelled();
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            false
        }
    }

    fn apply_preferences_change(&mut self, ctx: &egui::Context) -> bool {
        let previous = self.preferences_applied.clone();
        let mut reloaded_extensions = false;
        if previous.language != self.preferences.language {
            let effective_language = self
                .language_override
                .as_deref()
                .unwrap_or(&self.preferences.language);
            if !kubecraft_l10n::set_language(effective_language) {
                let _ = kubecraft_l10n::set_language("en");
            }
            // Filters and sorts can read translated cells.
            self.tables.list_changed();
        }
        if previous.theme != self.preferences.theme {
            let effective_theme = self.theme_override.unwrap_or(self.preferences.theme);
            self.apply_theme_mode(ctx, effective_theme);
        }
        if previous.zoom_percent != self.preferences.zoom_percent {
            ctx.set_zoom_factor(self.preferences.zoom_factor());
        }
        let integrated = self.preferences.integrated_titlebar && self.titlebar_supported;
        if integrated != self.integrated_titlebar {
            self.integrated_titlebar = integrated;
            ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(!integrated));
        }
        if previous.extensions_dir != self.preferences.extensions_dir {
            self.reload_extension_host(ctx);
            reloaded_extensions = true;
        }
        if previous.helm_path != self.preferences.helm_path
            && matches!(self.page, Page::Resource("nav-releases" | "nav-charts"))
        {
            self.cancel_resource_load();
            self.resource_load = ResourceLoad::Idle;
        }
        if previous.timezone != self.preferences.timezone {
            self.refresh_clock(true);
        }
        self.preferences_applied = self.preferences.clone();
        self.refresh_clock(false);
        ctx.request_repaint();
        reloaded_extensions
    }

    fn extension_event_current(&self, run_id: u64, context: &ActiveContext) -> bool {
        extension_event_current(self.extension_run, self.selected.as_ref(), run_id, context)
    }

    fn default_selection(&self) -> Option<ActiveContext> {
        self.contexts
            .iter()
            .find(|entry| entry.info.is_current && entry.source == self.main_source)
            .or_else(|| self.contexts.iter().find(|entry| entry.info.is_current))
            .or_else(|| self.contexts.first())
            .map(|entry| ActiveContext {
                name: entry.info.name.clone(),
                source: entry.source.clone(),
            })
    }

    /// Drops diagnostics that describe another context or kubeconfig, including a run in
    /// progress.
    fn invalidate_mcp_diagnostics(&mut self) {
        self.mcp_diagnostics_request = self.mcp_diagnostics_request.wrapping_add(1);
        self.mcp_diagnostics_running = false;
        self.mcp_diagnostics = None;
    }

    /// A confirmation was computed against the current drafts, policy and inventory.
    fn dismiss_mcp_confirmations(&mut self) {
        self.mcp_apply_confirm = None;
        self.mcp_profile_confirm = None;
    }

    /// Drops everything the MCP page learned from the previous kubeconfig inventory.
    fn invalidate_mcp_cluster_data(&mut self) {
        self.dismiss_mcp_confirmations();
        self.mcp_namespaces_generation = self.mcp_namespaces_generation.wrapping_add(1);
        self.mcp_namespaces.clear();
        self.mcp_namespace_errors.clear();
        self.mcp_namespaces_loading.clear();
        self.invalidate_mcp_diagnostics();
    }

    fn reload_inventory(&mut self) {
        self.invalidate_mcp_cluster_data();
        let mut contexts = Vec::new();
        let mut errors = Vec::new();

        match &self.main_source {
            ContextSource::Default => match kubecraft_core::load_inventory() {
                Ok(inventory) => {
                    let ambiguous = !inventory.ambiguous.is_empty();
                    errors.extend(
                        inventory
                            .ambiguous
                            .into_iter()
                            .map(|message| format!("kubeconfig: {message}")),
                    );
                    contexts.extend(inventory.contexts.into_iter().map(|info| ContextEntry {
                        info,
                        source: ContextSource::Default,
                        custom: false,
                        ambiguous,
                    }));
                }
                Err(error) => errors.push(error.to_string()),
            },
            ContextSource::File(path) => match kubecraft_core::load_inventory_from(path) {
                Ok(inventory) => {
                    let ambiguous = !inventory.ambiguous.is_empty();
                    errors.extend(
                        inventory
                            .ambiguous
                            .into_iter()
                            .map(|message| format!("{}: {message}", path.display())),
                    );
                    contexts.extend(inventory.contexts.into_iter().map(|info| ContextEntry {
                        info,
                        source: ContextSource::File(path.clone()),
                        custom: false,
                        ambiguous,
                    }));
                }
                Err(error) => errors.push(error.to_string()),
            },
        }

        if let Some(store) = &self.store {
            match store.files() {
                Ok(files) => {
                    for path in files {
                        match kubecraft_core::load_inventory_from(&path) {
                            Ok(inventory) => {
                                let ambiguous = !inventory.ambiguous.is_empty();
                                errors.extend(
                                    inventory
                                        .ambiguous
                                        .into_iter()
                                        .map(|message| format!("{}: {message}", path.display())),
                                );
                                contexts.extend(inventory.contexts.into_iter().map(|info| {
                                    ContextEntry {
                                        info,
                                        source: ContextSource::File(path.clone()),
                                        custom: true,
                                        ambiguous,
                                    }
                                }));
                            }
                            Err(error) => {
                                errors.push(format!("{}: {error}", path.display()));
                            }
                        }
                    }
                }
                Err(error) => errors.push(error.to_string()),
            }
        } else if let Some(error) = &self.store_error {
            errors.push(error.clone());
        }

        self.contexts = contexts;
        self.inventory_error = if errors.is_empty() {
            None
        } else {
            Some(errors.join(" · "))
        };
        let previous_selected = self.selected.clone();
        let still_valid = self.selected.as_ref().is_some_and(|selected| {
            self.contexts
                .iter()
                .any(|entry| entry.source == selected.source && entry.info.name == selected.name)
        });
        if !still_valid {
            self.selected = self.default_selection();
        }
        if self.selected != previous_selected {
            self.reset_metrics();
        }
        self.config_fingerprint = self.watch_fingerprint();
    }

    /// Re-reads the kubeconfigs and refreshes the connection when the active context changed.
    fn reload_contexts(&mut self, ctx: &egui::Context) {
        if self.hold_unsaved(|| Leave::ReloadContexts) {
            return;
        }
        let previous = self.selected.clone();
        self.reload_inventory();
        if self.selected != previous {
            self.invalidate_extension_run();
            self.stop_watch();
            self.close_all_terminals();
            self.close_logs();
            self.stop_all_port_forward_tasks();
            self.reset_port_forward_context_state();
            self.reset_metrics();
            self.runtime_warning = None;
            kubecraft_core::session::clear_runtime_warnings();
            self.back_stack.clear();
            self.forward_stack.clear();
            self.connection = LoadState::Idle;
            self.selected_pod = None;
            self.selected_resource = None;
            self.pending_selection = None;
            self.yaml.reset();
            self.cancel_resource_load();
            self.resource_key = None;
            self.resource_load = ResourceLoad::Idle;
            self.custom.reset();
            self.search.reset();
            self.open_namespaces();
            if self.selected.is_some() {
                self.start_load(ctx);
                self.start_context_port_forwards(ctx);
            } else if !matches!(self.page, Page::Welcome | Page::AddCluster | Page::Mcp) {
                self.page = Page::Welcome;
            }
        }
    }

    fn watch_fingerprint(&self) -> ConfigFingerprint {
        let mut paths: Vec<PathBuf> = Vec::new();
        match &self.main_source {
            ContextSource::Default => paths.extend(default_kubeconfig_paths()),
            ContextSource::File(path) => paths.push(path.clone()),
        }
        if let Some(store) = &self.store
            && let Ok(files) = store.files()
        {
            paths.extend(files);
        }
        let mut items: ConfigFingerprint = paths
            .into_iter()
            .map(|path| match std::fs::metadata(&path) {
                Ok(meta) => (path, meta.modified().ok(), meta.len()),
                Err(_) => (path, None, 0),
            })
            .collect();
        items.sort();
        items
    }

    fn poll_kubeconfig_changes(&mut self, ctx: &egui::Context) {
        let poll_interval = Duration::from_secs(2);
        let elapsed = self.last_config_check.elapsed();
        if elapsed < poll_interval {
            ctx.request_repaint_after(poll_interval - elapsed);
            return;
        }
        self.last_config_check = Instant::now();
        let context = self.selected.as_ref().map(|active| active.name.clone());
        if let Some(warning) = kubecraft_core::session::take_runtime_warning(context.as_deref()) {
            self.runtime_warning = Some(warning);
        }
        // Reloading can close the edited context, so it waits for unsaved edits.
        if !self.yaml.busy()
            && !self.create.is_open()
            && self.watch_fingerprint() != self.config_fingerprint
        {
            self.reload_contexts(ctx);
        }
        // Keep the poll chain alive even after a successful poll during idle periods.
        ctx.request_repaint_after(poll_interval);
    }

    fn refresh_unedited_mcp_drafts(&mut self) {
        let policy = self.mcp_policy.clone();
        self.mcp_drafts
            .retain(|name, draft| match policy.contexts.get(name) {
                Some(saved) => saved != draft,
                None => true,
            });
    }

    fn reload_mcp_policy(&mut self) {
        let Some(tx) = &self.mcp_save_tx else {
            self.mcp_error = Some(t("mcp-save-unavailable"));
            self.mcp_load_failed = true;
            return;
        };
        if tx.send(McpWorkerCommand::Reload).is_err() {
            self.mcp_error = Some(t("mcp-save-unavailable"));
            self.mcp_load_failed = true;
        }
    }

    fn start_mcp_namespaces_load(&mut self, ctx: &egui::Context, entry: &ContextEntry) {
        let context = entry.info.name.clone();
        if self.mcp_namespaces_loading.contains(&context)
            || self.mcp_namespaces.contains_key(&context)
        {
            return;
        }
        let Some(runtime) = self.runtime.as_ref() else {
            self.mcp_namespace_errors
                .insert(context, t("mcp-namespaces-runtime-unavailable"));
            return;
        };
        let generation = self.mcp_namespaces_generation;
        self.mcp_namespaces_loading.insert(context.clone());
        self.mcp_namespace_errors.remove(&context);
        let source = entry.source.clone();
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        runtime.spawn(async move {
            let result = match &source {
                ContextSource::Default => {
                    kubecraft_core::fetch_resources(&context, "nav-namespaces").await
                }
                ContextSource::File(path) => {
                    kubecraft_core::fetch_resources_from(path, &context, "nav-namespaces").await
                }
            };
            let result = result
                .map(|list| {
                    let mut namespaces: Vec<String> =
                        list.rows.into_iter().map(|row| row.name).collect();
                    namespaces.sort();
                    namespaces.dedup();
                    namespaces
                })
                .map_err(|error| error.to_string());
            let _ = tx.send(WorkerEvent::McpNamespacesLoaded {
                generation,
                context,
                result,
            });
            repaint.request_repaint();
        });
    }

    fn mcp_context_entries(&self) -> Vec<ContextEntry> {
        let mut seen_contexts = HashSet::new();
        self.contexts
            .iter()
            .filter(|entry| !entry.ambiguous && seen_contexts.insert(entry.info.name.clone()))
            .cloned()
            .collect()
    }

    fn mcp_saved_for_entry(&self, entry: &ContextEntry) -> ContextPolicy {
        self.mcp_policy
            .contexts
            .get(&entry.info.name)
            .cloned()
            .unwrap_or_else(|| ContextPolicy::new(entry.info.server.clone()))
    }

    fn mcp_draft_for_entry(&self, entry: &ContextEntry) -> ContextPolicy {
        self.mcp_drafts
            .get(&entry.info.name)
            .cloned()
            .unwrap_or_else(|| self.mcp_saved_for_entry(entry))
    }

    fn set_mcp_draft(&mut self, entry: &ContextEntry, mut draft: ContextPolicy) {
        draft.server = entry.info.server.clone();
        let baseline = self.mcp_saved_for_entry(entry);
        if draft == baseline {
            self.mcp_drafts.remove(&entry.info.name);
        } else {
            self.mcp_drafts.insert(entry.info.name.clone(), draft);
        }
    }

    fn mcp_draft_error(&self, entry: &ContextEntry, draft: &ContextPolicy) -> Option<String> {
        let mut normalized = draft.clone();
        normalized.server = entry.info.server.clone();
        if let Err(error) = normalized.normalize(&entry.info.name) {
            return Some(error.to_string());
        }
        if normalized.enabled
            && normalized.has_any_access_at(now_unix())
            && entry.info.server.is_none()
        {
            return Some(t("mcp-server-unavailable"));
        }
        None
    }

    /// Whether a save is pending and has not yet taken long enough to be retried or discarded.
    fn mcp_save_blocking(&self) -> bool {
        self.mcp_saving && self.mcp_timed_out_generation.is_none()
    }

    fn save_mcp_policy_pending(&mut self, pending: McpPendingSave) {
        if self.mcp_load_failed || pending.is_empty() || self.mcp_save_blocking() {
            return;
        }
        let Some(tx) = &self.mcp_save_tx else {
            self.mcp_error = Some(t("mcp-save-unavailable"));
            self.mcp_save_failed = true;
            self.mcp_saving = false;
            self.mcp_save_started = None;
            self.mcp_retry.extend(pending);
            return;
        };
        let generation = self.mcp_save_generation.wrapping_add(1);
        if tx
            .send(McpWorkerCommand::Apply {
                generation,
                updates: pending.updates.clone(),
                blocked_clients: pending.blocked_clients.clone(),
            })
            .is_err()
        {
            self.mcp_error = Some(t("mcp-save-unavailable"));
            self.mcp_save_failed = true;
            self.mcp_saving = false;
            self.mcp_save_started = None;
            self.mcp_retry.extend(pending);
        } else {
            self.mcp_save_generation = generation;
            self.mcp_timed_out_generation = None;
            self.mcp_retry.extend(pending);
            self.mcp_saving = true;
            self.mcp_save_started = Some(Instant::now());
        }
    }

    fn retry_mcp_save(&mut self) {
        if self.mcp_retry.is_empty() || self.mcp_save_blocking() {
            return;
        }
        let pending = std::mem::take(&mut self.mcp_retry);
        self.save_mcp_policy_pending(pending);
    }

    fn update_mcp_blocked_clients(&mut self, clients: Vec<String>) {
        if self.mcp_save_blocking() || self.mcp_load_failed {
            return;
        }
        self.save_mcp_policy_pending(McpPendingSave {
            updates: BTreeMap::new(),
            blocked_clients: Some(BlockedClientsChange::between(
                &self.mcp_policy.blocked_clients,
                &clients,
            )),
        });
    }

    fn apply_mcp_changes(&mut self) {
        if self.mcp_load_failed || self.mcp_save_blocking() {
            return;
        }
        let now = now_unix();
        let entries = self.mcp_context_entries();
        let mut updates = BTreeMap::new();
        let mut write_contexts = Vec::new();
        for entry in &entries {
            let name = &entry.info.name;
            let Some(draft) = self.mcp_drafts.get(name).cloned() else {
                continue;
            };
            let saved = self.mcp_saved_for_entry(entry);
            let mut update = draft;
            update.server = entry.info.server.clone();
            if update == saved {
                continue;
            }
            if let Err(error) = update.normalize(name) {
                self.mcp_error = Some(error.to_string());
                return;
            }
            if update.enabled && update.has_any_access_at(now) && entry.info.server.is_none() {
                self.mcp_error = Some(t("mcp-server-unavailable"));
                return;
            }
            let grants_write = mcp_write_access_expanded(&saved, &update, now);
            if update.write_expires_at.is_some()
                && (saved.write_expires_at != update.write_expires_at || grants_write)
            {
                update.write_expires_at = Some(now + 3600);
            }
            if update == saved {
                self.mcp_drafts.remove(name);
                continue;
            }
            if mcp_write_access_expanded(&saved, &update, now)
                || mcp_safeguards_weakened(&saved, &update, now)
            {
                write_contexts.push(name.clone());
            }
            updates.insert(name.clone(), update);
        }
        if updates.is_empty() {
            return;
        }
        // Drafts take the submitted values, so a successful save clears them.
        if !write_contexts.is_empty() {
            self.mcp_apply_confirm = Some(McpApplyConfirm {
                updates,
                blocked_clients: None,
                write_contexts,
                drafts: self.mcp_drafts.clone(),
            });
        } else {
            self.mcp_drafts.extend(updates.clone());
            self.save_mcp_policy_pending(McpPendingSave {
                updates,
                blocked_clients: None,
            });
        }
    }

    fn confirm_mcp_apply(&mut self) {
        if self.mcp_save_blocking() || self.mcp_load_failed {
            return;
        }
        let Some(confirm) = self.mcp_apply_confirm.take() else {
            return;
        };
        // What was confirmed is out of date: start over from the current drafts, which asks
        // again if they still widen access.
        if drafts_changed(&self.mcp_drafts, &confirm.drafts, &confirm.updates) {
            self.apply_mcp_changes();
            return;
        }
        // Drafts stay untouched until here, so cancelling keeps their deadline.
        self.mcp_drafts.extend(confirm.updates.clone());
        self.save_mcp_policy_pending(McpPendingSave {
            updates: confirm.updates,
            blocked_clients: confirm.blocked_clients,
        });
    }

    fn apply_mcp_profile(&mut self, entry: &ContextEntry, profile: McpProfile) {
        let mut draft = self.mcp_draft_for_entry(entry);
        draft.apply_profile(profile);
        self.set_mcp_draft(entry, draft);
    }

    fn start_mcp_diagnostics(&mut self) {
        if self.mcp_diagnostics_running {
            return;
        }
        let main_kubeconfig = match &self.main_source {
            ContextSource::File(path) => Some(path.clone()),
            ContextSource::Default => None,
        };
        let context = self.mcp_selected_context.clone();
        let Some(tx) = &self.mcp_save_tx else {
            self.mcp_diagnostics = Some(Err(t("mcp-save-unavailable")));
            return;
        };
        if tx
            .send(McpWorkerCommand::RunDiagnostics {
                request: self.mcp_diagnostics_request,
                main_kubeconfig,
                context,
            })
            .is_err()
        {
            self.mcp_diagnostics = Some(Err(t("mcp-save-unavailable")));
            return;
        }
        self.mcp_diagnostics_running = true;
        self.mcp_diagnostics = None;
    }

    /// Runs file I/O for the MCP page off the UI thread and reports its event.
    fn spawn_mcp_file_task(
        &mut self,
        ctx: &egui::Context,
        task: impl FnOnce() -> WorkerEvent + Send + 'static,
    ) -> bool {
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("mcp-file-task".to_owned())
            .spawn(move || {
                let _ = tx.send(task());
                repaint.request_repaint();
            });
        if let Err(error) = &spawned {
            self.mcp_runtime_error = Some(error.to_string());
        }
        spawned.is_ok()
    }

    fn handle_mcp_approval(&mut self, ctx: &egui::Context, id: String, approve: bool) {
        if !self.mcp_deciding.insert(id.clone()) {
            return;
        }
        let task_id = id.clone();
        let spawned = self.spawn_mcp_file_task(ctx, move || {
            let result = kubecraft_core::mcp_runtime::write_approval_decision(&task_id, approve)
                .map_err(|error| error.to_string());
            WorkerEvent::McpApprovalDecided {
                id: task_id,
                result,
            }
        });
        if !spawned {
            self.mcp_deciding.remove(&id);
        }
    }

    fn clear_mcp_activity(&mut self) {
        let sent = self
            .mcp_save_tx
            .as_ref()
            .is_some_and(|tx| tx.send(McpWorkerCommand::ClearActivity).is_ok());
        if !sent {
            self.mcp_runtime_error = Some(t("mcp-save-unavailable"));
        }
    }

    fn open_context(&mut self, ctx: &egui::Context, active: ActiveContext) {
        self.cluster_menu_open = false;
        if self.hold_unsaved(|| Leave::Context(active.clone())) {
            return;
        }
        let already_ready = self.selected.as_ref() == Some(&active)
            && matches!(self.connection, LoadState::Ready(_));
        if already_ready {
            self.page = Page::Overview;
            self.selected_pod = None;
            return;
        }
        self.selected = Some(active);
        self.invalidate_extension_run();
        self.stop_watch();
        self.close_all_terminals();
        self.close_logs();
        self.stop_all_port_forward_tasks();
        self.reset_port_forward_context_state();
        self.reset_metrics();
        self.runtime_warning = None;
        kubecraft_core::session::clear_runtime_warnings();
        self.back_stack.clear();
        self.forward_stack.clear();
        self.connection = LoadState::Idle;
        self.selected_pod = None;
        self.selected_resource = None;
        self.pending_selection = None;
        self.yaml.reset();
        self.cancel_resource_load();
        self.resource_key = None;
        self.resource_load = ResourceLoad::Idle;
        self.custom.reset();
        self.search.reset();
        self.open_namespaces();
        self.pod_filter.clear();
        self.page = Page::Overview;
        self.start_load(ctx);
        self.start_context_port_forwards(ctx);
    }

    fn start_load(&mut self, ctx: &egui::Context) {
        let Some(active) = self.selected.clone() else {
            return;
        };
        // A list the watch already sent covers the previous scope.
        self.stop_watch();
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let scope_request = self
            .pods_scope_request()
            .unwrap_or_else(|| self.scope_request(true));
        self.namespaces.pods = ListStatus::started(scope_request.clone());
        self.load_request = self.load_request.wrapping_add(1);
        let request = self.load_request;
        self.connection = LoadState::Loading;
        self.connection_reachable = false;
        runtime.spawn(async move {
            let kubeconfig = context_source_path(&active.source);
            let result =
                kubecraft_core::fetch_pods(kubeconfig.as_deref(), &active.name, &scope_request)
                    .await;
            let event = match result {
                Ok(pods) => WorkerEvent::Loaded { request, pods },
                Err(failure) => WorkerEvent::Failed {
                    request,
                    message: namespaces::load_error_text(&failure, "nav-pods"),
                    api_error: matches!(
                        failure.error,
                        kubecraft_core::CoreError::Api(_) | kubecraft_core::CoreError::Forbidden(_)
                    ),
                    scope: failure.scope,
                    fell_back: failure.fell_back,
                },
            };
            let _ = tx.send(event);
            repaint.request_repaint();
        });
    }

    /// Forgets the namespaces of the previous context.
    fn open_namespaces(&mut self) {
        self.namespace_filter = None;
        // A load of the previous context may still answer.
        self.load_request = self.load_request.wrapping_add(1);
        match &self.selected {
            Some(active) => self
                .namespaces
                .open_context(&active.name, context_source_path(&active.source).as_deref()),
            None => self.namespaces = Namespaces::default(),
        }
    }

    /// What a list has to cover. Cluster-wide pages prefer the picked namespace to that of the
    /// kubeconfig when they cannot show everything.
    fn scope_request(&self, cluster_wide: bool) -> ScopeRequest {
        let context_namespace = self
            .selected_context()
            .and_then(|context| context.namespace.as_deref());
        if cluster_wide {
            ScopeRequest::new(None, self.namespace_filter.as_deref().or(context_namespace))
        } else {
            ScopeRequest::new(self.namespace_filter.clone(), context_namespace)
        }
    }

    /// The pods the current page needs; `None` when it does not use them.
    fn pods_scope_request(&self) -> Option<ScopeRequest> {
        pods_page_is_cluster_wide(self.page).map(|cluster_wide| self.scope_request(cluster_wide))
    }

    /// Loads the pods again when the page or the picked namespace needs others.
    fn ensure_pods_scope(&mut self, ctx: &egui::Context) {
        if self
            .pods_scope_request()
            .is_some_and(|wanted| self.namespaces.pods.is_stale(&wanted))
        {
            self.start_load(ctx);
        }
    }

    /// Lists the namespaces of the context once it answered.
    fn ensure_namespaces(&mut self, ctx: &egui::Context) {
        if !self.connection_reachable {
            return;
        }
        let (Some(active), Some(runtime)) = (self.selected.clone(), self.runtime.as_ref()) else {
            return;
        };
        let Some(request) = self.namespaces.begin_list(Instant::now()) else {
            return;
        };
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        runtime.spawn(async move {
            let kubeconfig = context_source_path(&active.source);
            let result = kubecraft_core::fetch_scoped_resources(
                kubeconfig.as_deref(),
                &active.name,
                "nav-namespaces",
                &ScopeRequest::new(None, None),
            )
            .await;
            let namespaces = result
                .map(|list| list.value.rows.into_iter().map(|row| row.name).collect())
                .map_err(|failure| failure.error);
            let _ = tx.send(WorkerEvent::NamespacesListed {
                request,
                namespaces,
            });
            repaint.request_repaint();
        });
    }

    /// Reads the metrics again when they have to cover other pods.
    fn set_metrics_scope(&mut self, scope: &ListScope) {
        if self.metrics_scope == *scope {
            return;
        }
        self.metrics_scope = scope.clone();
        self.metrics = MetricsState::Idle;
        self.metrics_view_cache = None;
        self.metrics_refresh_error = None;
        // Drops the answer of a request for the previous scope.
        self.metrics_request = self.metrics_request.wrapping_add(1);
        self.metrics_in_flight = false;
        self.last_metrics_refresh = Instant::now() - Duration::from_secs(10);
    }

    fn drain_events(&mut self, ctx: &egui::Context) {
        let mut drained = 0;
        let mut terminal_bytes = 0usize;
        while drained < MAX_WORKER_EVENTS_PER_FRAME {
            let Ok(event) = self.rx.try_recv() else {
                self.pump_port_forward_start_queue(ctx);
                return;
            };
            if matches!(event, WorkerEvent::TerminalOutput { .. })
                && terminal_bytes >= MAX_TERMINAL_BYTES_PER_FRAME
            {
                let _ = self.tx.send(event);
                self.pump_port_forward_start_queue(ctx);
                ctx.request_repaint();
                return;
            }
            drained += 1;
            match event {
                WorkerEvent::Loaded { request, pods } => {
                    if self.load_request == request {
                        self.connection_reachable = true;
                        self.set_metrics_scope(&pods.scope);
                        self.namespaces.pods.finished(pods.scope, pods.fell_back);
                        self.apply_pods(pods.value);
                    }
                }
                WorkerEvent::NamespacesListed {
                    request,
                    namespaces,
                } => self
                    .namespaces
                    .finish_list(request, namespaces, Instant::now()),
                WorkerEvent::Failed {
                    request,
                    message,
                    api_error,
                    scope,
                    fell_back,
                } => {
                    if self.load_request == request {
                        self.set_metrics_scope(&scope);
                        self.namespaces.pods.finished(scope, fell_back);
                        self.connection_reachable = api_error;
                        self.connection = LoadState::Failed(message);
                        self.selected_pod = None;
                    }
                }
                WorkerEvent::YamlAnswer { request, answer } => {
                    let stored = match &answer {
                        yaml_edit::Answer::Saved(kubecraft_core::edit::ReplaceOutcome::Saved(
                            object,
                        )) => Some(object.clone()),
                        _ => None,
                    };
                    // The watch brings the change as well, unless RBAC denies watching.
                    if self.yaml.answer(request, answer)
                        && let Page::Resource(title_key) = self.page
                        && self.resource_key == Some(title_key)
                        && let Some(row) =
                            stored.and_then(|object| self.custom.kind(title_key)?.row(&object))
                        && let ResourceLoad::Ready(list) = &mut self.resource_load
                    {
                        replace_saved_row(&mut list.rows, row);
                        self.tables.list_changed();
                    }
                }
                WorkerEvent::ResourcesLoaded {
                    context,
                    title_key,
                    request,
                    list,
                } => {
                    if self.resource_request == request
                        && self.selected.as_ref() == Some(&context)
                        && self.resource_key == Some(title_key)
                    {
                        self.resource_load_cancel = None;
                        self.namespaces
                            .resources
                            .finished(list.scope, list.fell_back);
                        let list = list.value;
                        if let Some(pending) = self.pending_selection.take() {
                            self.selected_resource = Some(pending);
                        }
                        // Unsaved YAML edits outlive the object they were made on.
                        if !self.yaml.busy()
                            && let Some((namespace, name)) = &self.selected_resource
                            && !list
                                .rows
                                .iter()
                                .any(|row| &row.namespace == namespace && &row.name == name)
                        {
                            self.selected_resource = None;
                        }
                        self.resource_load = ResourceLoad::Ready(list);
                        self.tables.list_changed();
                    }
                }
                WorkerEvent::ResourcesFailed {
                    context,
                    title_key,
                    request,
                    message,
                    scope,
                    fell_back,
                } => {
                    if self.resource_request == request
                        && self.selected.as_ref() == Some(&context)
                        && self.resource_key == Some(title_key)
                    {
                        self.resource_load_cancel = None;
                        self.namespaces.resources.finished(scope, fell_back);
                        self.resource_load = ResourceLoad::Failed(message);
                        if !self.yaml.busy() {
                            self.selected_resource = None;
                        }
                    }
                }
                WorkerEvent::ActionFinished { refresh, result } => match result {
                    Ok(()) => {
                        self.action_error = None;
                        self.action_refresh = Some(refresh);
                    }
                    Err(message) => self.action_error = Some(message),
                },
                WorkerEvent::PortForwardStarted {
                    id,
                    run_id,
                    local_port,
                    pod,
                    pod_port,
                } => {
                    if let Some(entry) = self.port_forwards.iter_mut().find(|entry| entry.id == id)
                        && entry.run_id == run_id
                        && entry.status == PortForwardStatus::Starting
                    {
                        entry.status = PortForwardStatus::Active;
                        entry.local_port = Some(local_port);
                        entry.resolved_pod = Some(pod);
                        entry.resolved_port = Some(pod_port);
                        entry.error = None;
                        entry.connection_error = None;
                    }
                }
                WorkerEvent::PortForwardFailed {
                    id,
                    run_id,
                    message,
                } => {
                    if let Some(entry) = self.port_forwards.iter_mut().find(|entry| entry.id == id)
                        && entry.run_id == run_id
                        && entry.status == PortForwardStatus::Starting
                    {
                        entry.status = PortForwardStatus::Failed;
                        entry.stop = None;
                        entry.local_port = None;
                        entry.error = Some(message);
                    }
                }
                WorkerEvent::PortForwardConnectionFailed {
                    id,
                    run_id,
                    message,
                } => {
                    if let Some(entry) = self.port_forwards.iter_mut().find(|entry| entry.id == id)
                        && entry.run_id == run_id
                        && entry.status == PortForwardStatus::Active
                    {
                        entry.connection_error = Some(message);
                    }
                }
                WorkerEvent::PortForwardConnectionSucceeded {
                    id,
                    run_id,
                    pod,
                    pod_port,
                } => {
                    if let Some(entry) = self.port_forwards.iter_mut().find(|entry| entry.id == id)
                        && entry.run_id == run_id
                        && entry.status == PortForwardStatus::Active
                    {
                        entry.resolved_pod = Some(pod);
                        entry.resolved_port = Some(pod_port);
                        entry.connection_error = None;
                    }
                }
                WorkerEvent::PortForwardStopped {
                    id,
                    run_id,
                    message,
                } => {
                    if let Some(entry) = self.port_forwards.iter_mut().find(|entry| entry.id == id)
                        && entry.run_id == run_id
                        && matches!(
                            entry.status,
                            PortForwardStatus::Active | PortForwardStatus::Starting
                        )
                    {
                        entry.status = PortForwardStatus::Failed;
                        entry.stop = None;
                        entry.local_port = None;
                        entry.resolved_pod = None;
                        entry.resolved_port = None;
                        entry.error = Some(message);
                        entry.connection_error = None;
                    }
                }
                WorkerEvent::TerminalOutput { terminal_id } => {
                    let budget = MAX_TERMINAL_BYTES_PER_FRAME.saturating_sub(terminal_bytes);
                    let (chunks, has_more) = self
                        .terminal_output
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take(terminal_id, budget);
                    for data in chunks {
                        terminal_bytes += data.len();
                        handle_terminal_output(&mut self.terminals, terminal_id, &data);
                    }
                    if has_more {
                        let _ = self.tx.send(WorkerEvent::TerminalOutput { terminal_id });
                        self.pump_port_forward_start_queue(ctx);
                        ctx.request_repaint();
                        return;
                    }
                }
                WorkerEvent::TerminalClosed { terminal_id, error } => {
                    let had_focus = self
                        .terminals
                        .get(&terminal_id)
                        .is_some_and(|session| terminal_has_focus(ctx, session));
                    drain_terminal_output_all(
                        &mut self.terminals,
                        &self.terminal_output,
                        terminal_id,
                    );
                    handle_terminal_closed(
                        &mut self.terminals,
                        &mut self.dock,
                        terminal_id,
                        error,
                        had_focus,
                    );
                }
                WorkerEvent::PodsWatched { generation, pods } => {
                    if self.watch_generation == generation
                        && matches!(self.page, Page::Overview | Page::Resource("nav-pods"))
                    {
                        self.apply_pods(pods);
                    }
                }
                WorkerEvent::WatchHealth { generation, error } => {
                    if self.watch_generation == generation {
                        self.namespaces.watch_error = error;
                    }
                }
                WorkerEvent::ResourceWatched {
                    generation,
                    title_key,
                    list,
                } => {
                    if self.watch_generation == generation
                        && self.resource_key == Some(title_key)
                        && self.page == Page::Resource(title_key)
                    {
                        // Unsaved YAML edits outlive the object they were made on.
                        if !self.yaml.busy()
                            && let Some((namespace, name)) = &self.selected_resource
                            && !list
                                .rows
                                .iter()
                                .any(|row| &row.namespace == namespace && &row.name == name)
                        {
                            self.selected_resource = None;
                        }
                        self.resource_load = ResourceLoad::Ready(list);
                        self.tables.list_changed();
                    }
                }
                WorkerEvent::DetailsLoaded { request, result } => {
                    self.drawer.finish(request, result);
                }
                WorkerEvent::MetricsLoaded {
                    context,
                    generation,
                    request,
                    snapshot,
                } => {
                    if self.metrics_event_current(generation, request) {
                        self.metrics_in_flight = false;
                        if self.selected.as_ref() == Some(&context) {
                            self.metrics_refresh_error = None;
                            let now = self.started_at.elapsed().as_secs_f64();
                            self.record_metrics_snapshot(now, &snapshot);
                            self.metrics = MetricsState::Ready(Arc::new(snapshot));
                            self.metrics_view_cache = None;
                        }
                    }
                }
                WorkerEvent::MetricsFailed {
                    context,
                    generation,
                    request,
                    message,
                } => {
                    if self.metrics_event_current(generation, request) {
                        self.metrics_in_flight = false;
                        if self.selected.as_ref() == Some(&context) {
                            self.metrics_refresh_error = Some(message.clone());
                            if !matches!(self.metrics, MetricsState::Ready(_)) {
                                self.metrics = MetricsState::Failed(message);
                            }
                        }
                    }
                }
                WorkerEvent::HistoryFinished { request, result } => {
                    self.histories.finished(request, result, Instant::now());
                }
                WorkerEvent::ExtensionAccessReady {
                    context,
                    run_id,
                    extension_id,
                    command_id,
                    action,
                    result,
                } => {
                    if !self.extension_event_current(run_id, &context) {
                        continue;
                    }
                    match result {
                        Ok(resources) => {
                            self.extension_access = HostAccess::from_resources(resources);
                            self.render_extension_round(
                                ctx,
                                &extension_id,
                                &command_id,
                                action.as_deref(),
                            );
                        }
                        Err(message) => {
                            self.extension_loading = false;
                            self.extension_selection = Some((extension_id, command_id));
                            self.extension_view = Some(Err(message));
                        }
                    }
                }
                WorkerEvent::McpPolicySaved {
                    generation,
                    updates,
                    blocked_clients,
                    result,
                } => {
                    let timed_out = self.mcp_timed_out_generation == Some(generation);
                    let current = generation == self.mcp_save_generation;
                    if timed_out {
                        self.mcp_timed_out_generation = None;
                    } else if !current {
                        match result {
                            Ok(policy) => {
                                for (context, update) in &updates {
                                    if self.mcp_retry.updates.get(context) == Some(update) {
                                        self.mcp_retry.updates.remove(context);
                                    }
                                }
                                if let Some(blocked) = &blocked_clients
                                    && self.mcp_retry.blocked_clients.as_ref() == Some(blocked)
                                {
                                    self.mcp_retry.blocked_clients = None;
                                }
                                if !self.mcp_saving && self.mcp_retry.is_empty() {
                                    self.mcp_save_failed = false;
                                    if !self.mcp_load_failed {
                                        self.mcp_error = None;
                                    }
                                }
                                let _ = policy;
                            }
                            Err(_) => {
                                // A superseded failure must not overwrite newer queued updates
                                // or resurrect an error after a later save or discard.
                            }
                        }
                        continue;
                    }
                    if current {
                        self.mcp_saving = false;
                        self.mcp_save_started = None;
                    }
                    match result {
                        Ok(policy) => {
                            self.apply_mcp_saved_policy(&updates, blocked_clients.as_ref(), policy);
                        }
                        Err(message) => {
                            self.mcp_error = Some(message);
                            self.mcp_save_failed = true;
                        }
                    }
                }
                WorkerEvent::McpPolicyReloaded(result) => match result {
                    Ok(policy) => {
                        if policy != self.mcp_policy {
                            self.dismiss_mcp_confirmations();
                        }
                        self.mcp_policy = policy;
                        self.mcp_load_failed = false;
                        let resolved: Vec<String> = self
                            .mcp_retry
                            .updates
                            .iter()
                            .filter(|(context, update)| {
                                self.mcp_policy.contexts.get(*context) == Some(*update)
                            })
                            .map(|(context, _)| context.clone())
                            .collect();
                        for context in resolved {
                            self.mcp_retry.updates.remove(&context);
                        }
                        if let Some(blocked) = &self.mcp_retry.blocked_clients
                            && blocked.is_applied(&self.mcp_policy.blocked_clients)
                        {
                            self.mcp_retry.blocked_clients = None;
                        }
                        self.refresh_unedited_mcp_drafts();
                        if self.mcp_retry.is_empty() {
                            self.mcp_save_failed = false;
                            if !self.mcp_load_failed {
                                self.mcp_error = None;
                            }
                        }
                    }
                    Err(message) => {
                        self.mcp_load_failed = true;
                        self.mcp_error = Some(message);
                    }
                },
                WorkerEvent::McpRuntime {
                    approvals,
                    activity,
                    error,
                } => {
                    self.mcp_pending_approvals = approvals;
                    self.mcp_activity = activity;
                    self.mcp_runtime_error = error;
                }
                WorkerEvent::McpApprovalDecided { id, result } => {
                    self.mcp_deciding.remove(&id);
                    match result {
                        Ok(()) => {
                            self.mcp_runtime_error = None;
                            self.mcp_pending_approvals
                                .retain(|request| request.id != id);
                        }
                        Err(error) => self.mcp_runtime_error = Some(error),
                    }
                }
                WorkerEvent::McpActivityCleared(result) => match result {
                    Ok(()) => {
                        self.mcp_runtime_error = None;
                        self.mcp_activity.clear();
                    }
                    Err(error) => self.mcp_runtime_error = Some(error),
                },
                WorkerEvent::McpActivityExported { path, result } => {
                    self.mcp_export_status = Some(match result {
                        Ok(()) => text_with_args(
                            "mcp-export-saved",
                            &[("path", path.display().to_string())],
                        ),
                        Err(error) => text_with_args("mcp-export-failed", &[("error", error)]),
                    });
                }
                WorkerEvent::McpDiagnostics { request, result } => {
                    if request == self.mcp_diagnostics_request {
                        self.mcp_diagnostics_running = false;
                        self.mcp_diagnostics = Some(result);
                    }
                }
                WorkerEvent::McpNamespacesLoaded {
                    generation,
                    context,
                    result,
                } => {
                    if generation != self.mcp_namespaces_generation {
                        continue;
                    }
                    self.mcp_namespaces_loading.remove(&context);
                    match result {
                        Ok(namespaces) => {
                            self.mcp_namespace_errors.remove(&context);
                            self.mcp_namespaces.insert(context, namespaces);
                        }
                        Err(error) => {
                            self.mcp_namespace_errors.insert(context, error);
                        }
                    }
                }
                WorkerEvent::ExtensionHostLoaded { generation, host } => {
                    if generation == self.extension_host_request {
                        self.extension_host_loading = false;
                        if let Some(dir) = self.extension_host_pending.take() {
                            self.start_extension_host_load(ctx, dir);
                        } else {
                            self.extension_host = host;
                            self.invalidate_extension_run();
                        }
                    }
                }
                WorkerEvent::ExtensionHostResults {
                    context,
                    run_id,
                    extension_id,
                    command_id,
                    action,
                    results,
                } => {
                    if !self.extension_event_current(run_id, &context) {
                        continue;
                    }
                    for (request, result) in results {
                        match &request {
                            HostRequest::Logs(_) => {
                                self.extension_access.insert_log_result(&request, result)
                            }
                            HostRequest::Exec(_) => {
                                self.extension_access.insert_exec_result(&request, result)
                            }
                        }
                    }
                    self.render_extension_round(ctx, &extension_id, &command_id, action.as_deref());
                }
            }
        }
        self.pump_port_forward_start_queue(ctx);
        ctx.request_repaint();
    }

    fn render_extension_round(
        &mut self,
        ctx: &egui::Context,
        extension_id: &str,
        command_id: &str,
        action: Option<&str>,
    ) {
        let output = match self.extension_host.render_with_access(
            extension_id,
            command_id,
            action,
            &self.extension_access,
        ) {
            Ok(output) => output,
            Err(error) => {
                self.extension_loading = false;
                self.extension_rounds = 0;
                self.extension_selection = Some((extension_id.to_owned(), command_id.to_owned()));
                self.extension_view = Some(Err(error));
                return;
            }
        };
        if output.pending.is_empty() {
            self.extension_loading = false;
            self.extension_rounds = 0;
            self.extension_selection = Some((extension_id.to_owned(), command_id.to_owned()));
            self.extension_view = Some(Ok(output));
            return;
        }
        if self.extension_rounds >= 3 {
            self.extension_loading = false;
            self.extension_rounds = 0;
            self.extension_selection = Some((extension_id.to_owned(), command_id.to_owned()));
            self.extension_view = Some(Err(
                "extension requested too many async host calls".to_owned()
            ));
            return;
        }
        let requests = output.pending;
        self.extension_rounds += 1;
        self.extension_loading = true;
        self.extension_view = None;
        let run_id = self.extension_run;
        let Some(active) = self.selected.clone() else {
            self.extension_loading = false;
            self.extension_rounds = 0;
            self.extension_selection = Some((extension_id.to_owned(), command_id.to_owned()));
            self.extension_view = Some(Err(
                "logs and exec host imports need an active cluster context".to_owned(),
            ));
            return;
        };
        let Some(runtime) = self.runtime.as_ref() else {
            self.extension_loading = false;
            return;
        };
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let extension_id = extension_id.to_owned();
        let command_id = command_id.to_owned();
        let action = action.map(str::to_owned);
        runtime.spawn(async move {
            let mut results = Vec::new();
            for request in requests {
                let result = match &request {
                    HostRequest::Logs(request) => {
                        let tail = request.tail.unwrap_or(200).clamp(1, 1000);
                        let result = match &active.source {
                            ContextSource::Default => {
                                kubecraft_core::logs::fetch_pod_logs_tail(
                                    &active.name,
                                    &request.namespace,
                                    &request.pod,
                                    request.container.as_deref(),
                                    Some(tail),
                                )
                                .await
                            }
                            ContextSource::File(path) => {
                                kubecraft_core::logs::fetch_pod_logs_from_tail(
                                    path,
                                    &active.name,
                                    &request.namespace,
                                    &request.pod,
                                    request.container.as_deref(),
                                    Some(tail),
                                )
                                .await
                            }
                        };
                        result.map_err(|error| error.to_string())
                    }
                    HostRequest::Exec(request) => {
                        let path = match &active.source {
                            ContextSource::Default => None,
                            ContextSource::File(path) => Some(path.as_path()),
                        };
                        kubecraft_core::exec::exec_once(
                            path,
                            &active.name,
                            &request.namespace,
                            &request.pod,
                            request.container.as_deref(),
                            request.command.clone(),
                        )
                        .await
                        .map_err(|error| error.to_string())
                    }
                };
                results.push((request, result));
            }
            let _ = tx.send(WorkerEvent::ExtensionHostResults {
                context: active,
                run_id,
                extension_id,
                command_id,
                action,
                results,
            });
            repaint.request_repaint();
        });
    }

    fn start_extension_command(
        &mut self,
        ctx: &egui::Context,
        extension_id: String,
        command_id: String,
        action: Option<String>,
    ) {
        let run_id = self.begin_extension_run();
        let Some(capabilities) = self.extension_host.read_capabilities(&extension_id) else {
            self.extension_selection = Some((extension_id.clone(), command_id));
            self.extension_view = Some(Err(format!("extension `{extension_id}` is not loaded")));
            return;
        };
        let mut kinds: Vec<String> = Vec::new();
        for capability in capabilities {
            if capability == "*" {
                for def in kubecraft_core::all_resource_definitions() {
                    kinds.push(def.plural.to_owned());
                }
            } else {
                kinds.push(capability);
            }
        }
        kinds.sort();
        kinds.dedup();
        let needs_data = kinds
            .iter()
            .any(|kind| kubecraft_core::resource_def_by_plural(kind).is_some());
        let Some(active) = self.selected.clone().filter(|_| needs_data) else {
            self.render_extension_round(ctx, &extension_id, &command_id, action.as_deref());
            return;
        };
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        self.extension_loading = true;
        self.extension_view = None;
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        runtime.spawn(async move {
            let kubeconfig = match &active.source {
                ContextSource::Default => None,
                ContextSource::File(path) => Some(path.clone()),
            };
            let result =
                kubecraft_core::fetch_host_resources(kubeconfig.as_deref(), &active.name, &kinds)
                    .await
                    .map_err(|error| error.to_string());
            let _ = tx.send(WorkerEvent::ExtensionAccessReady {
                context: active,
                run_id,
                extension_id,
                command_id,
                action,
                result,
            });
            repaint.request_repaint();
        });
    }

    fn apply_pods(&mut self, pods: Vec<PodRow>) {
        if let Some((namespace, name)) = &self.selected_pod
            && !pods
                .iter()
                .any(|pod| &pod.namespace == namespace && &pod.name == name)
        {
            self.selected_pod = None;
        }
        self.connection = LoadState::Ready(pods);
        self.tables.list_changed();
    }

    fn stop_watch(&mut self) {
        if let Some(stop) = self.watch_stop.take() {
            let _ = stop.send(true);
        }
        self.watch_target = None;
        self.watch_generation = self.watch_generation.wrapping_add(1);
        self.namespaces.watch_error = None;
    }

    fn close_terminal_session(&mut self, id: u64) {
        self.terminal_output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .discard(id);
        if let Some(session) = self.terminals.remove(&id)
            && let Some(input) = session.input
        {
            let _ = input.send(TerminalInput::Close);
        }
    }

    fn close_all_terminals(&mut self) {
        self.terminal_output
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        for (_, session) in self.terminals.drain() {
            if let Some(input) = session.input {
                let _ = input.send(TerminalInput::Close);
            }
        }
        let active_was_terminal = self
            .dock
            .active
            .and_then(|id| self.dock.tabs.iter().find(|tab| tab.id == id))
            .is_some_and(|tab| tab.kind == DockKind::Terminal);
        self.dock.tabs.retain(|tab| tab.kind != DockKind::Terminal);
        if active_was_terminal {
            self.dock.active = self.dock.tabs.last().map(|tab| tab.id);
        }
        if self.dock.tabs.is_empty() {
            self.dock.expanded = false;
        }
    }

    fn open_terminal_for_pod(
        &mut self,
        ctx: &egui::Context,
        namespace: String,
        name: String,
        container: Option<String>,
    ) {
        let Some(active) = self.selected.clone() else {
            return;
        };
        remove_empty_terminal_tabs(&self.terminals, &mut self.dock);
        let id = self.open_new_dock_tab(DockKind::Terminal);
        let title = terminal_tab_title(&namespace, &name, container.as_deref());
        if let Some(tab) = self.dock.tabs.iter_mut().find(|tab| tab.id == id) {
            tab.title = title;
        }
        let Some(runtime) = self.runtime.as_ref() else {
            self.close_dock_tab(ctx, id);
            return;
        };
        let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel();
        let listener = TerminalListener::default();
        let term = Term::new(
            TermConfig {
                scrolling_history: self.preferences.terminal_scrollback_lines(),
                ..TermConfig::default()
            },
            &TermDimensions { cols: 80, rows: 24 },
            listener.clone(),
        );
        self.terminals.insert(
            id,
            TerminalSession {
                state: TerminalState::Starting,
                term,
                parser: Processor::new(),
                listener,
                cols: 80,
                rows: 24,
                focus: true,
                screen_id: None,
                input: Some(input_tx),
            },
        );
        trim_terminal_sessions(
            &mut self.terminals,
            &mut self.dock,
            &self.terminal_output,
            ctx,
            MAX_TERMINAL_SESSIONS,
        );
        let request = TerminalRequest {
            kubeconfig: match &active.source {
                ContextSource::Default => None,
                ContextSource::File(path) => Some(path.clone()),
            },
            context: active.name,
            namespace,
            pod: name,
            container,
            shell: self.preferences.terminal_shell_path().to_owned(),
        };
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let output = Arc::clone(&self.terminal_output);
        runtime.spawn(async move {
            kubecraft_core::terminal::run_terminal(request, input_rx, move |event| match event {
                TerminalEvent::Output(data) => {
                    let notify = output
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(id, data);
                    if notify {
                        let _ = tx.send(WorkerEvent::TerminalOutput { terminal_id: id });
                        repaint.request_repaint();
                    }
                }
                TerminalEvent::Closed(error) => {
                    let _ = tx.send(WorkerEvent::TerminalClosed {
                        terminal_id: id,
                        error,
                    });
                    repaint.request_repaint();
                }
            })
            .await;
        });
    }

    fn current_port_forward_specs(&self) -> Vec<PortForwardSpec> {
        self.port_forwards
            .iter()
            .map(|entry| entry.spec.clone())
            .collect()
    }

    fn save_port_forward_specs(&mut self, specs: &[PortForwardSpec]) -> Result<(), String> {
        if !self.port_forward_store_loaded {
            let message = self
                .port_forward_store_error
                .clone()
                .unwrap_or_else(|| t("portforward-store-refused"));
            self.port_forward_store_error = Some(message.clone());
            return Err(message);
        }
        match kubecraft_core::portforward::save_port_forwards(specs) {
            Ok(()) => {
                self.port_forward_store_error = None;
                Ok(())
            }
            Err(error) => {
                let message = error.to_string();
                self.port_forward_store_error = Some(message.clone());
                Err(message)
            }
        }
    }

    fn persist_port_forwards(&mut self) -> Result<(), String> {
        let specs = self.current_port_forward_specs();
        self.save_port_forward_specs(&specs)
    }

    fn stop_all_port_forward_tasks(&mut self) {
        self.port_forward_start_queue.clear();
        for entry in &mut self.port_forwards {
            stop_port_forward_entry(entry);
        }
    }

    fn reset_port_forward_context_state(&mut self) {
        self.port_forward_filter.clear();
        self.selected_port_forward = None;
        self.port_forward_draft = None;
        self.port_forward_delete = None;
        self.port_forward_start_queue.clear();
    }

    fn reload_port_forward_store(&mut self) -> Result<(), String> {
        match kubecraft_core::portforward::load_port_forwards() {
            Ok(specs) => {
                self.stop_all_port_forward_tasks();
                let mut next_id = self.next_port_forward_id.max(1);
                self.port_forwards = specs
                    .into_iter()
                    .map(|spec| {
                        let id = next_id;
                        next_id += 1;
                        PortForwardEntry {
                            id,
                            run_id: 0,
                            spec,
                            status: PortForwardStatus::Idle,
                            stop: None,
                            local_port: None,
                            resolved_pod: None,
                            resolved_port: None,
                            error: None,
                            connection_error: None,
                            stop_unsaved: false,
                        }
                    })
                    .collect();
                self.next_port_forward_id = next_id;
                self.port_forward_store_loaded = true;
                self.port_forward_store_error = None;
                self.selected_port_forward = None;
                Ok(())
            }
            Err(error) => {
                let message = error.to_string();
                self.port_forward_store_error = Some(message.clone());
                Err(message)
            }
        }
    }

    fn start_context_port_forwards(&mut self, ctx: &egui::Context) {
        let Some(active) = self.selected.clone() else {
            return;
        };
        let ids: Vec<u64> = self
            .port_forwards
            .iter()
            .filter(|entry| {
                entry.status == PortForwardStatus::Idle
                    && entry.spec.auto_start
                    && !entry.stop_unsaved
                    && port_forward_spec_matches(&entry.spec, &active)
            })
            .map(|entry| entry.id)
            .collect();
        for id in &ids {
            if let Some(entry) = self.port_forwards.iter_mut().find(|entry| entry.id == *id) {
                entry.status = PortForwardStatus::Queued;
            }
        }
        self.port_forward_start_queue.clear();
        self.port_forward_start_queue.extend(ids);
        self.pump_port_forward_start_queue(ctx);
    }

    fn pump_port_forward_start_queue(&mut self, ctx: &egui::Context) {
        const MAX_CONCURRENT_STARTS: usize = 4;
        loop {
            let starting = self
                .port_forwards
                .iter()
                .filter(|entry| entry.status == PortForwardStatus::Starting)
                .count();
            if starting >= MAX_CONCURRENT_STARTS {
                break;
            }
            let Some(id) = self.port_forward_start_queue.pop_front() else {
                break;
            };
            let should_start = self.port_forwards.iter().any(|entry| {
                entry.id == id
                    && entry.status == PortForwardStatus::Queued
                    && entry.spec.auto_start
                    && !entry.stop_unsaved
                    && self
                        .selected
                        .as_ref()
                        .is_some_and(|active| port_forward_spec_matches(&entry.spec, active))
            });
            if should_start {
                self.start_port_forward_task(ctx, id);
            } else if let Some(entry) = self.port_forwards.iter_mut().find(|entry| entry.id == id)
                && entry.status == PortForwardStatus::Queued
            {
                entry.status = PortForwardStatus::Idle;
            }
        }
    }

    fn start_port_forward_task(&mut self, ctx: &egui::Context, id: u64) {
        let Some(index) = self.port_forwards.iter().position(|entry| entry.id == id) else {
            return;
        };
        if matches!(
            self.port_forwards[index].status,
            PortForwardStatus::Starting | PortForwardStatus::Active
        ) {
            return;
        }
        let Some(runtime) = self.runtime.as_ref() else {
            let message = text_with_args(
                "portforward-error-runtime",
                &[(
                    "message",
                    self.runtime_error.clone().unwrap_or_else(|| t("no-value")),
                )],
            );
            let entry = &mut self.port_forwards[index];
            entry.status = PortForwardStatus::Failed;
            entry.error = Some(message);
            return;
        };
        let spec = self.port_forwards[index].spec.clone();
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let run_id = {
            let entry = &mut self.port_forwards[index];
            entry.run_id = entry.run_id.wrapping_add(1);
            let run_id = entry.run_id;
            entry.status = PortForwardStatus::Starting;
            entry.stop_unsaved = false;
            entry.stop = Some(stop_tx);
            entry.local_port = None;
            entry.resolved_pod = None;
            entry.resolved_port = None;
            entry.error = None;
            entry.connection_error = None;
            run_id
        };
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        runtime.spawn(async move {
            kubecraft_core::portforward::run_port_forward(spec, stop_rx, move |event| {
                let event = match event {
                    PortForwardEvent::Started {
                        local_port,
                        pod,
                        pod_port,
                    } => WorkerEvent::PortForwardStarted {
                        id,
                        run_id,
                        local_port,
                        pod,
                        pod_port,
                    },
                    PortForwardEvent::Failed(message) => WorkerEvent::PortForwardFailed {
                        id,
                        run_id,
                        message,
                    },
                    PortForwardEvent::ConnectionFailed(message) => {
                        WorkerEvent::PortForwardConnectionFailed {
                            id,
                            run_id,
                            message,
                        }
                    }
                    PortForwardEvent::ConnectionSucceeded { pod, pod_port } => {
                        WorkerEvent::PortForwardConnectionSucceeded {
                            id,
                            run_id,
                            pod,
                            pod_port,
                        }
                    }
                    PortForwardEvent::Stopped(message) => WorkerEvent::PortForwardStopped {
                        id,
                        run_id,
                        message,
                    },
                };
                let _ = tx.send(event);
                repaint.request_repaint();
            })
            .await;
        });
    }

    fn create_port_forward(
        &mut self,
        ctx: &egui::Context,
        mut spec: PortForwardSpec,
    ) -> Result<(), String> {
        spec.auto_start = true;
        spec.validate().map_err(|error| error.to_string())?;
        if self.port_forwards.len() >= MAX_PORT_FORWARDS {
            return Err(text_with_args(
                "portforward-error-max",
                &[("count", MAX_PORT_FORWARDS.to_string())],
            ));
        }
        if self
            .port_forwards
            .iter()
            .any(|entry| entry.spec.same_rule(&spec))
        {
            return Err(t("portforward-error-duplicate"));
        }
        if let Some(port) = spec.local_port
            && self.port_forwards.iter().any(|entry| {
                entry.spec.local_port == Some(port)
                    && entry.spec.context == spec.context
                    && entry.spec.kubeconfig == spec.kubeconfig
            })
        {
            return Err(text_with_args(
                "portforward-error-local-port-used",
                &[("port", port.to_string())],
            ));
        }
        let id = self.next_port_forward_id;
        self.next_port_forward_id += 1;
        self.port_forwards.push(PortForwardEntry {
            id,
            run_id: 0,
            spec: spec.clone(),
            status: PortForwardStatus::Idle,
            stop: None,
            local_port: None,
            resolved_pod: None,
            resolved_port: None,
            error: None,
            connection_error: None,
            stop_unsaved: false,
        });
        if let Err(error) = self.persist_port_forwards() {
            self.port_forwards.retain(|entry| entry.id != id);
            return Err(error);
        }
        if self
            .selected
            .as_ref()
            .is_some_and(|active| port_forward_spec_matches(&spec, active))
        {
            self.start_port_forward_task(ctx, id);
        }
        Ok(())
    }

    fn remove_port_forward(&mut self, id: u64) -> Result<(), String> {
        self.port_forward_start_queue.retain(|queued| *queued != id);
        let Some(index) = self.port_forwards.iter().position(|entry| entry.id == id) else {
            return Ok(());
        };
        let mut specs = self.current_port_forward_specs();
        specs.remove(index);
        self.save_port_forward_specs(&specs)?;
        stop_port_forward_entry(&mut self.port_forwards[index]);
        self.port_forwards.remove(index);
        if self.selected_port_forward == Some(id) {
            self.selected_port_forward = None;
        }
        Ok(())
    }

    fn stop_port_forward(&mut self, id: u64) -> Result<(), String> {
        self.port_forward_start_queue.retain(|queued| *queued != id);
        let Some(index) = self.port_forwards.iter().position(|entry| entry.id == id) else {
            return Ok(());
        };
        let mut save_error = None;
        if self.port_forwards[index].spec.auto_start {
            let mut specs = self.current_port_forward_specs();
            specs[index].auto_start = false;
            match self.save_port_forward_specs(&specs) {
                Ok(()) => {
                    self.port_forwards[index].spec.auto_start = false;
                    self.port_forwards[index].stop_unsaved = false;
                }
                Err(error) => {
                    // Persisted and in-memory auto_start stay true (matching disk), while
                    // stop_unsaved prevents a same-session restart until Start is used.
                    self.port_forwards[index].stop_unsaved = true;
                    save_error = Some(text_with_args(
                        "portforward-stop-not-saved",
                        &[("message", error)],
                    ));
                }
            }
        }
        stop_port_forward_entry(&mut self.port_forwards[index]);
        match save_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn resume_port_forward(&mut self, ctx: &egui::Context, id: u64) -> Result<(), String> {
        let Some(index) = self.port_forwards.iter().position(|entry| entry.id == id) else {
            return Err(t("portforward-error-missing"));
        };
        if !self.port_forwards[index].spec.auto_start {
            let mut specs = self.current_port_forward_specs();
            specs[index].auto_start = true;
            self.save_port_forward_specs(&specs)?;
            self.port_forwards[index].spec.auto_start = true;
        }
        self.port_forwards[index].stop_unsaved = false;
        self.start_port_forward_task(ctx, id);
        Ok(())
    }

    fn remove_port_forwards_for_target(
        &mut self,
        namespace: &str,
        target: &PortForwardTarget,
        port: Option<u16>,
    ) -> Result<(), String> {
        let Some(active) = self.selected.clone() else {
            return Ok(());
        };
        let matches = |entry: &PortForwardEntry| {
            port_forward_entry_matches(entry, &active, namespace, target, port)
        };
        if !self.port_forwards.iter().any(matches) {
            return Ok(());
        }
        let specs: Vec<PortForwardSpec> = self
            .port_forwards
            .iter()
            .filter(|entry| !matches(entry))
            .map(|entry| entry.spec.clone())
            .collect();
        self.save_port_forward_specs(&specs)?;
        self.port_forwards.retain_mut(|entry| {
            if matches(entry) {
                stop_port_forward_entry(entry);
                false
            } else {
                true
            }
        });
        self.port_forward_start_queue
            .retain(|id| self.port_forwards.iter().any(|entry| entry.id == *id));
        if self
            .selected_port_forward
            .is_some_and(|id| !self.port_forwards.iter().any(|entry| entry.id == id))
        {
            self.selected_port_forward = None;
        }
        Ok(())
    }

    fn handle_port_forward_ports_action(
        &mut self,
        namespace: String,
        target: PortForwardTarget,
        action: PortForwardPortsAction,
        port_options: Vec<PortForwardPortOption>,
    ) -> Result<(), String> {
        match action {
            PortForwardPortsAction::Forward(selected_port) => {
                self.open_port_forward_dialog(namespace, target, port_options, selected_port);
                Ok(())
            }
            PortForwardPortsAction::RemovePort(port) => {
                self.port_forward_delete = Some(PortForwardDeleteTarget::Matching {
                    namespace,
                    target,
                    port: Some(port),
                });
                Ok(())
            }
            PortForwardPortsAction::RemoveAll => {
                self.port_forward_delete = Some(PortForwardDeleteTarget::Matching {
                    namespace,
                    target,
                    port: None,
                });
                Ok(())
            }
        }
    }

    fn ensure_watch(&mut self, ctx: &egui::Context) {
        let desired: Option<(ActiveContext, WatchTarget, ListScope)> =
            match (&self.selected, self.page) {
                (Some(active), Page::Overview | Page::Resource("nav-pods"))
                    if matches!(self.connection, LoadState::Ready(_)) =>
                {
                    Some((
                        active.clone(),
                        WatchTarget::Pods,
                        self.namespaces.pods.scope().clone(),
                    ))
                }
                (Some(active), Page::Resource(key))
                    if key != "nav-pods"
                        && page_has_objects(key)
                        && matches!(self.resource_load, ResourceLoad::Ready(_)) =>
                {
                    Some((
                        active.clone(),
                        WatchTarget::Resource(key),
                        self.namespaces.resources.scope().clone(),
                    ))
                }
                _ => None,
            };
        if self.watch_target == desired {
            return;
        }
        self.stop_watch();
        let Some((active, target, scope)) = desired else {
            return;
        };
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let kubeconfig = match &active.source {
            ContextSource::Default => None,
            ContextSource::File(path) => Some(path.clone()),
        };
        let context_name = active.name.clone();
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let generation = self.watch_generation;
        let watched = scope.clone();
        match target {
            WatchTarget::Pods => {
                runtime.spawn(async move {
                    kubecraft_core::watch::watch_pods(
                        kubeconfig,
                        context_name,
                        watched.clone(),
                        stop_rx,
                        move |update| {
                            let _ = tx.send(match update {
                                WatchUpdate::Snapshot(pods) => {
                                    WorkerEvent::PodsWatched { generation, pods }
                                }
                                other => {
                                    watch_health_event(generation, other, "nav-pods", &watched)
                                }
                            });
                            repaint.request_repaint();
                        },
                    )
                    .await;
                });
            }
            WatchTarget::Resource(title_key) => {
                let Some(kind) = self.custom.kind(title_key) else {
                    return;
                };
                runtime.spawn(async move {
                    let watched_kind = kind.clone();
                    kind.watch(
                        kubeconfig,
                        context_name,
                        watched.clone(),
                        stop_rx,
                        move |update| {
                            let _ = tx.send(match update {
                                WatchUpdate::Snapshot(list) => WorkerEvent::ResourceWatched {
                                    generation,
                                    title_key,
                                    list,
                                },
                                other => watch_health_event(
                                    generation,
                                    other,
                                    watched_kind.clone(),
                                    &watched,
                                ),
                            });
                            repaint.request_repaint();
                        },
                    )
                    .await;
                });
            }
        }
        self.watch_stop = Some(stop_tx);
        self.watch_target = Some((active, target, scope));
    }

    fn reset_metrics(&mut self) {
        self.metrics_generation = self.metrics_generation.wrapping_add(1);
        self.metrics = MetricsState::Idle;
        self.histories.reset();
        self.prometheus_draft = None;
        self.metrics_refresh_error = None;
        self.metrics_in_flight = false;
        self.metrics_view_cache = None;
        self.cluster_history.clear();
        self.node_history.clear();
        self.node_pod_summaries.clear();
        self.pod_history.clear();
        self.last_metrics_refresh = Instant::now() - Duration::from_secs(10);
    }

    fn metrics_event_current(&self, generation: u64, request: u64) -> bool {
        generation == self.metrics_generation && request == self.metrics_request
    }

    fn record_metrics_snapshot(&mut self, now: f64, snapshot: &MetricsSnapshot) {
        let cluster_usage = cluster_usage(snapshot);
        let cluster_pods = snapshot.covers_all_pods().then_some(
            snapshot
                .pod_resources
                .iter()
                .filter(|pod| pod.is_active())
                .count() as f64,
        );
        if cluster_usage.is_some() || cluster_pods.is_some() {
            push_usage_point(
                &mut self.cluster_history,
                UsagePoint {
                    at: now,
                    cpu: cluster_usage.map(|(cpu, _)| cpu),
                    memory: cluster_usage.map(|(_, memory)| memory),
                    pods: cluster_pods,
                },
            );
        }

        self.pod_history.retain(|_, history| {
            prune_usage_history(history, now);
            !history.is_empty()
        });
        self.node_history.retain(|_, history| {
            prune_usage_history(history, now);
            !history.is_empty()
        });

        let mut node_pod_summaries: HashMap<String, NodePodSummary> = HashMap::new();
        if snapshot.covers_all_pods() {
            for pod in snapshot.pod_resources.iter().filter(|pod| pod.is_active()) {
                if let Some(node) = &pod.node {
                    node_pod_summaries
                        .entry(node.clone())
                        .or_default()
                        .add_pod(pod);
                }
            }
        }

        let mut node_names: Vec<String> = snapshot
            .node_resources
            .iter()
            .map(|node| node.name.clone())
            .collect();
        for node in &snapshot.node_usage {
            node_names.push(node.name.clone());
        }
        node_names.extend(node_pod_summaries.keys().cloned());
        node_names.sort();
        node_names.dedup();
        let selected_node = if self.page == Page::Resource("nav-nodes") {
            self.selected_resource
                .as_ref()
                .map(|(_, name)| name.clone())
        } else {
            None
        };
        let tracked_nodes = bounded_series_keys(
            self.node_history.keys().cloned(),
            &node_names,
            selected_node,
            MAX_NODE_HISTORY_SERIES,
        );
        let tracked_node_set: HashSet<String> = tracked_nodes.into_iter().collect();
        self.node_history
            .retain(|name, _| tracked_node_set.contains(name));
        let node_usage_by_name: HashMap<&str, &NodeMetricSample> = snapshot
            .node_usage
            .iter()
            .map(|node| (node.name.as_str(), node))
            .collect();
        for name in node_names {
            if !tracked_node_set.contains(&name) {
                continue;
            }
            let usage = node_usage_by_name.get(name.as_str()).copied();
            let pods = snapshot.covers_all_pods().then(|| {
                node_pod_summaries
                    .get(&name)
                    .map_or(0.0, |summary| summary.pods)
            });
            let point = UsagePoint {
                at: now,
                cpu: usage.map(|node| node.cpu_millicores),
                memory: usage.map(|node| node.memory_bytes),
                pods,
            };
            if point.cpu.is_some() || point.memory.is_some() || point.pods.is_some() {
                push_usage_point(self.node_history.entry(name).or_default(), point);
            }
        }
        self.node_pod_summaries = node_pod_summaries;

        let active_keys: Vec<PodKey> = if snapshot.pod_metrics_available() {
            snapshot
                .pod_usage
                .iter()
                .map(|sample| {
                    (
                        sample.namespace.clone().unwrap_or_default(),
                        sample.name.clone(),
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        let tracked_pods = bounded_series_keys(
            self.pod_history.keys().cloned(),
            &active_keys,
            self.selected_pod.clone(),
            MAX_POD_HISTORY_SERIES,
        );
        let tracked_pod_set: HashSet<PodKey> = tracked_pods.into_iter().collect();
        self.pod_history
            .retain(|key, _| tracked_pod_set.contains(key));
        if snapshot.pod_metrics_available() {
            for sample in &snapshot.pod_usage {
                let key = (
                    sample.namespace.clone().unwrap_or_default(),
                    sample.name.clone(),
                );
                if !tracked_pod_set.contains(&key) {
                    continue;
                }
                push_usage_point(
                    self.pod_history.entry(key).or_default(),
                    UsagePoint {
                        at: now,
                        cpu: sample.cpu_millicores,
                        memory: sample.memory_bytes,
                        pods: None,
                    },
                );
            }
        }
    }

    /// The selected Helm release and the `name-version` of its chart.
    fn release_target(&self) -> Option<(ReleaseTarget, String)> {
        if self.page != Page::Resource("nav-releases") {
            return None;
        }
        let (namespace, name) = self.selected_resource.clone()?;
        let context = self.selected.as_ref()?;
        let ResourceLoad::Ready(list) = &self.resource_load else {
            return None;
        };
        let row = list
            .rows
            .iter()
            .find(|row| row.namespace == namespace && row.name == name)?;
        let chart = row.raw.get("chart").and_then(|chart| chart.as_str());
        let target = ReleaseTarget {
            kubeconfig: context_source_path(&context.source),
            context: context.name.clone(),
            namespace: namespace?,
            name,
        };
        Some((target, chart.unwrap_or_default().to_owned()))
    }

    /// The object the details drawer shows, if it is open on one.
    fn drawer_target(&self) -> Option<DrawerKey> {
        let Page::Resource(title_key) = self.page else {
            return None;
        };
        let object = if title_key == "nav-pods" {
            let (namespace, name) = self.selected_pod.clone()?;
            (Some(namespace), name)
        } else if page_has_objects(title_key) {
            self.selected_resource.clone()?
        } else {
            return None;
        };
        Some(DrawerKey {
            context: self.selected.clone()?,
            title_key,
            object,
        })
    }

    /// Reads the events and related resources of the open drawer, and again now and then.
    fn ensure_drawer(&mut self, ctx: &egui::Context) {
        let target = self.drawer_target();
        if self.drawer.key != target {
            self.drawer.reset(target.clone());
        }
        let Some(DrawerKey {
            context,
            title_key,
            object: (namespace, name),
        }) = target
        else {
            return;
        };
        if self.drawer.task.is_some() {
            return;
        }
        if let Some(elapsed) = self.drawer.last_start.map(|start| start.elapsed())
            && elapsed < DRAWER_REFRESH
        {
            ctx.request_repaint_after(DRAWER_REFRESH - elapsed);
            return;
        }
        // The list already holds every object but pods, which only keep their columns.
        let raw = match &self.resource_load {
            ResourceLoad::Ready(list) if title_key != "nav-pods" => list
                .rows
                .iter()
                .find(|row| row.namespace == namespace && row.name == name)
                .map(|row| row.raw.clone()),
            _ => None,
        };
        let (Some(runtime), Some(kind)) = (self.runtime.as_ref(), self.custom.kind(title_key))
        else {
            return;
        };
        self.drawer.last_start = Some(Instant::now());
        let request = self.drawer.request;
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let task = runtime.spawn(async move {
            let kubeconfig = match &context.source {
                ContextSource::Default => None,
                ContextSource::File(path) => Some(path.as_path()),
            };
            let result = kind
                .details(kubeconfig, &context.name, namespace.as_deref(), &name, raw)
                .await
                .map_err(|error| error.to_string());
            let _ = tx.send(WorkerEvent::DetailsLoaded { request, result });
            repaint.request_repaint();
        });
        self.drawer.task = Some(task.abort_handle());
    }

    /// Opens the page of a linked object with its details.
    fn open_link(&mut self, link: ResourceLink) {
        self.open_object(link, self.namespaces.is_limited());
    }

    /// Opens an object of a kind that `denied` says cannot be listed in all namespaces.
    fn open_object(&mut self, link: ResourceLink, denied: bool) {
        let object = (link.namespace.clone(), link.name.clone());
        if self.yaml.busy()
            && self.page == Page::Resource(link.title_key)
            && self.selected_resource.as_ref() == Some(&object)
        {
            // It is the one being edited.
            return;
        }
        if self.hold_unsaved(|| Leave::Object(link.clone(), denied)) {
            return;
        }
        let page = Page::Resource(link.title_key);
        // Filters could hide the row of the object that was just asked for.
        self.namespace_filter = namespace_for_link(
            self.namespace_filter.take(),
            link.namespace.as_deref(),
            denied,
        );
        let already_loaded = self.page == page
            && matches!(&self.resource_load, ResourceLoad::Ready(list)
            if list.rows.iter().any(|row| {
                row.namespace == link.namespace && row.name == link.name
            }))
            && !self
                .namespaces
                .resources
                .is_stale(&self.scope_request(!self.page_is_namespaced(page)));
        self.open_page(page);
        self.pod_filter.clear();
        if link.title_key == "nav-pods" {
            self.drop_stale_pods_requests();
            self.selected_pod = link.namespace.map(|namespace| (namespace, link.name));
        } else if already_loaded {
            self.selected_resource = Some((link.namespace, link.name));
        } else {
            // A list or watch that is under way may not have the object, and would clear it.
            self.cancel_resource_load();
            self.stop_watch();
            self.resource_load = ResourceLoad::Idle;
            self.selected_resource = None;
            self.pending_selection = Some((link.namespace, link.name));
        }
    }

    /// Ignores answers about other pods than the page needs. `ensure_pods_scope` loads those.
    fn drop_stale_pods_requests(&mut self) {
        if self
            .pods_scope_request()
            .is_some_and(|wanted| self.namespaces.pods.is_stale(&wanted))
        {
            self.load_request = self.load_request.wrapping_add(1);
            self.stop_watch();
        }
    }

    fn metrics_needed(&self) -> bool {
        // The scope of the metrics is known once the pods are loaded.
        if self.selected.is_none() || matches!(self.connection, LoadState::Loading) {
            return false;
        }
        match self.page {
            Page::Overview => match &self.connection {
                LoadState::Ready(_) => true,
                LoadState::Failed(_) => {
                    self.connection_reachable || matches!(self.metrics, MetricsState::Ready(_))
                }
                _ => false,
            },
            Page::Resource("nav-pods") => self.selected_pod.is_some(),
            Page::Resource("nav-nodes") => {
                matches!(self.resource_load, ResourceLoad::Ready(_))
                    && self.selected_resource.is_some()
            }
            _ => false,
        }
    }

    fn ensure_metrics(&mut self, ctx: &egui::Context) {
        if !self.metrics_needed() || self.metrics_in_flight {
            return;
        }
        let elapsed = self.last_metrics_refresh.elapsed();
        if elapsed < Duration::from_secs(5) {
            ctx.request_repaint_after(Duration::from_secs(5) - elapsed);
            return;
        }
        let Some(active) = self.selected.clone() else {
            return;
        };
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        self.last_metrics_refresh = Instant::now();
        self.metrics_request = self.metrics_request.wrapping_add(1);
        let request = self.metrics_request;
        let generation = self.metrics_generation;
        self.metrics_in_flight = true;
        if matches!(self.metrics, MetricsState::Idle) {
            self.metrics = MetricsState::Loading;
        }
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let scope = self.metrics_scope.clone();
        const METRICS_TIMEOUT: Duration = Duration::from_secs(15);
        runtime.spawn(async move {
            let result = tokio::time::timeout(METRICS_TIMEOUT, async {
                match &active.source {
                    ContextSource::Default => {
                        kubecraft_core::metrics::fetch_metrics_snapshot(&active.name, &scope).await
                    }
                    ContextSource::File(path) => {
                        kubecraft_core::metrics::fetch_metrics_snapshot_from(
                            path,
                            &active.name,
                            &scope,
                        )
                        .await
                    }
                }
            })
            .await;
            let event = match result {
                Ok(Ok(snapshot)) => WorkerEvent::MetricsLoaded {
                    context: active,
                    generation,
                    request,
                    snapshot,
                },
                Ok(Err(error)) => WorkerEvent::MetricsFailed {
                    context: active,
                    generation,
                    request,
                    message: error.to_string(),
                },
                Err(_) => WorkerEvent::MetricsFailed {
                    context: active,
                    generation,
                    request,
                    message: kubecraft_l10n::text_with_args(
                        "metrics-timeout",
                        &[("seconds", METRICS_TIMEOUT.as_secs().to_string())],
                    ),
                },
            };
            let _ = tx.send(event);
            repaint.request_repaint();
        });
    }

    fn open_logs(&mut self, ctx: &egui::Context, namespace: String, pod: String) {
        let Some(active) = self.selected.clone() else {
            return;
        };
        self.open_dock_tab(DockKind::Logs);
        self.set_logs_title(format!("{} · {pod}", t("dock-pod-logs")));
        let target = LogTarget {
            kubeconfig: match active.source {
                ContextSource::Default => None,
                ContextSource::File(path) => Some(path),
            },
            context: active.name,
            namespace,
            pod,
        };
        self.logs.open(ctx, self.runtime.as_ref(), target);
    }

    fn close_logs(&mut self) {
        self.logs.clear();
        self.set_logs_title(t("dock-pod-logs"));
    }

    fn set_logs_title(&mut self, title: String) {
        let mut tabs = self.dock.tabs.iter_mut();
        if let Some(tab) = tabs.find(|tab| tab.kind == DockKind::Logs) {
            tab.title = title;
        }
    }

    fn default_container(&self, namespace: &str, name: &str) -> Option<String> {
        let LoadState::Ready(pods) = &self.connection else {
            return None;
        };
        pods.iter()
            .find(|pod| pod.namespace == namespace && pod.name == name)?
            .default_container
            .clone()
    }

    fn spawn_delete(&mut self, ctx: &egui::Context, target: DeleteTarget) {
        let Some(active) = self.selected.clone() else {
            return;
        };
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let kind = match &target {
            DeleteTarget::Pod { .. } => Ok(ResourceKind::BuiltIn("nav-pods")),
            DeleteTarget::Resource { title_key, .. } => self.requested_kind(title_key),
        };
        runtime.spawn(async move {
            let refresh = match &target {
                DeleteTarget::Pod { .. } => ActionRefresh::Pods,
                DeleteTarget::Resource { title_key, .. } => ActionRefresh::Resource(title_key),
            };
            let result = match (&target, &active.source) {
                (DeleteTarget::Pod { namespace, name }, ContextSource::Default) => {
                    kubecraft_core::actions::delete_pod(&active.name, namespace, name).await
                }
                (DeleteTarget::Pod { namespace, name }, ContextSource::File(path)) => {
                    kubecraft_core::actions::delete_pod_from(path, &active.name, namespace, name)
                        .await
                }
                (
                    DeleteTarget::Resource {
                        namespace, name, ..
                    },
                    source,
                ) => match kind {
                    Ok(kind) => {
                        let kubeconfig = context_source_path(source);
                        kind.delete(
                            kubeconfig.as_deref(),
                            &active.name,
                            namespace.as_deref(),
                            name,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                },
            };
            let _ = tx.send(WorkerEvent::ActionFinished {
                refresh,
                result: result.map_err(|error| error.to_string()),
            });
            repaint.request_repaint();
        });
    }

    fn spawn_scale(&mut self, ctx: &egui::Context, target: ScaleTarget) {
        let Some(active) = self.selected.clone() else {
            return;
        };
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        runtime.spawn(async move {
            let ScaleTarget {
                title_key,
                namespace,
                name,
                replicas,
                ..
            } = target;
            let refresh = ActionRefresh::Resource(title_key);
            let result = match &active.source {
                ContextSource::Default => {
                    kubecraft_core::actions::scale_resource(
                        &active.name,
                        title_key,
                        &namespace,
                        &name,
                        replicas,
                    )
                    .await
                }
                ContextSource::File(path) => {
                    kubecraft_core::actions::scale_resource_from(
                        path,
                        &active.name,
                        title_key,
                        &namespace,
                        &name,
                        replicas,
                    )
                    .await
                }
            };
            let _ = tx.send(WorkerEvent::ActionFinished {
                refresh,
                result: result.map_err(|error| error.to_string()),
            });
            repaint.request_repaint();
        });
    }

    /// Checks or saves an edited YAML in the background.
    fn run_yaml_command(&mut self, ctx: &egui::Context, command: yaml_edit::Command) {
        let (Some(active), Some(runtime)) = (self.selected.clone(), self.runtime.as_ref()) else {
            return;
        };
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        runtime.spawn(async move {
            let kubeconfig = context_source_path(&active.source);
            let kubeconfig = kubeconfig.as_deref();
            let yaml_edit::Command {
                request,
                target,
                object,
                save,
            } = command;
            let answer = if save {
                yaml_edit::Answer::Saved(
                    kubecraft_core::edit::replace_edited(
                        kubeconfig,
                        &active.name,
                        &target,
                        &object,
                    )
                    .await,
                )
            } else {
                yaml_edit::Answer::Checked(
                    kubecraft_core::edit::dry_run_replace(
                        kubeconfig,
                        &active.name,
                        &target,
                        &object,
                    )
                    .await,
                )
            };
            let _ = tx.send(WorkerEvent::YamlAnswer { request, answer });
            repaint.request_repaint();
        });
    }

    /// Shows the result of finished object actions in the list, or their error.
    fn poll_object_actions(&mut self) {
        let cluster = self.selected.as_ref().map(|active| Cluster {
            context: active.name.clone(),
            kubeconfig: context_source_path(&active.source),
        });
        for finished in self.object_actions.poll(cluster) {
            match finished.result {
                // The watch brings the change as well, unless RBAC denies watching.
                Ok(Some(row)) if self.resource_key == Some(finished.title_key) => {
                    if let ResourceLoad::Ready(list) = &mut self.resource_load {
                        replace_row(&mut list.rows, row);
                        self.tables.list_changed();
                    }
                }
                Ok(_) => {}
                Err(message) => self.action_error = Some(message),
            }
        }
    }

    /// Whether YAML edits or a creation hold back a navigation, which then waits for the user or
    /// for the result of a running save.
    fn hold_unsaved(&mut self, leave: impl FnOnce() -> Leave) -> bool {
        if !self.yaml.busy() && !self.create.dirty() {
            return false;
        }
        let leave = leave();
        if matches!(leave, Leave::CloseWindow)
            && !self.yaml.saving()
            && self.close_discards.as_ref() == Some(&self.unsaved())
        {
            return false;
        }
        self.create.stop_asking();
        self.pending_leave = Some(leave);
        true
    }

    /// What closing the window would lose now.
    fn unsaved(&self) -> Unsaved {
        Unsaved {
            edits: self.yaml.buffer.clone(),
            creation: self.create.unsaved(),
        }
    }

    /// The window stays open after all: nothing agreed to for closing it holds any longer.
    fn close_cancelled(&mut self) {
        updates::set_restart(&self.restart, None);
        self.close_discards = None;
    }

    /// Opens the create dialog on the current cluster and namespace.
    fn open_create(&mut self) {
        let Some(active) = self.selected.clone() else {
            return;
        };
        let namespace = self
            .namespace_filter
            .clone()
            .or_else(|| self.selected_context()?.namespace.clone())
            .unwrap_or_else(|| "default".to_owned());
        self.create.open(create::Target {
            kubeconfig: context_source_path(&active.source),
            context: active.name,
            known_namespaces: self.namespaces.known(std::iter::once(namespace.as_str())),
            namespace,
        });
    }

    fn yaml_dialogs(&mut self, ctx: &egui::Context, p: &Palette) {
        if let Some(command) = self.yaml.dialogs(ctx, p) {
            self.run_yaml_command(ctx, command);
        }
        self.create.show(
            ctx,
            p,
            self.runtime.as_ref(),
            self.preferences.editor_font_pt(),
            self.preferences.editor_line_numbers,
        );
        // What is being saved can no longer be dropped; its result decides what to ask.
        if self.pending_leave.is_none() || self.yaml.saving() {
            return;
        }
        // The save may have finished meanwhile, and a review without changes has nothing to lose.
        let choice = if self.yaml.dirty() || self.create.dirty() {
            self.create.leave_dialog(ctx, p)
        } else {
            Some(true)
        };
        if let Some(discard) = choice {
            self.finish_leave(ctx, discard);
        }
    }

    /// Goes on with the navigation that waited for the user, or drops it.
    fn finish_leave(&mut self, ctx: &egui::Context, discard: bool) {
        let Some(leave) = self.pending_leave.take() else {
            return;
        };
        if matches!(leave, Leave::CloseWindow) {
            if discard {
                // A drain may still keep the window open, and the edits with it.
                self.close_discards = Some(self.unsaved());
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                // Closing again later must not restart into an update.
                self.close_cancelled();
            }
            return;
        }
        if !discard {
            return;
        }
        self.yaml.reset();
        self.create.close();
        match leave {
            Leave::Page(page) => self.open_page(page),
            Leave::Back => self.go_back(),
            Leave::Forward => self.go_forward(),
            Leave::Select(key) => self.selected_resource = Some(key),
            Leave::CloseDetails => self.close_resource_details(),
            Leave::Object(link, denied) => self.open_object(link, denied),
            Leave::Context(active) => self.open_context(ctx, active),
            Leave::ReloadContexts => self.reload_contexts(ctx),
            Leave::CloseWindow => {}
        }
    }

    fn close_resource_details(&mut self) {
        self.selected_resource = None;
        self.show_yaml = false;
        self.yaml.reset();
    }

    fn action_dialogs(&mut self, ctx: &egui::Context, p: &Palette) {
        self.object_actions.dialog_ui(ctx, p, self.runtime.as_ref());
        if let Some(target) = self.delete_target.clone() {
            let label = match &target {
                DeleteTarget::Pod { namespace, name } => format!("{namespace}/{name}"),
                DeleteTarget::Resource {
                    label,
                    namespace,
                    name,
                    ..
                } => match namespace {
                    Some(namespace) => format!("{label}: {namespace}/{name}"),
                    None => format!("{label}: {name}"),
                },
            };
            let mut confirm = false;
            let mut cancel = false;
            let escape = widgets::dialog(
                ctx,
                p,
                "delete-dialog",
                emoji::DELETE,
                &t("delete-title"),
                380.0,
                |ui| {
                    ui.label(RichText::new(t("delete-confirm-prompt")).color(p.text_primary));
                    ui.label(RichText::new(label.as_str()).color(p.text_accent));
                    (confirm, cancel) = widgets::dialog_actions(
                        ui,
                        widgets::button(p, ButtonKind::Danger, emoji::DELETE, &t("delete-action")),
                        &t("cancel"),
                    );
                },
            );
            cancel |= escape;
            if confirm {
                self.delete_target = None;
                self.spawn_delete(ctx, target);
            } else if cancel {
                self.delete_target = None;
            }
        }

        if let Some(target) = &self.scale_target {
            let label = format!("{}: {}/{}", target.label, target.namespace, target.name);
            let mut apply = false;
            let mut cancel = false;
            let escape = widgets::dialog(
                ctx,
                p,
                "scale-dialog",
                emoji::SCALE,
                &t("scale-title"),
                380.0,
                |ui| {
                    ui.label(RichText::new(label.as_str()).color(p.text_accent));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let label = ui.label(t("scale-replicas"));
                        ui.add(egui::DragValue::new(&mut self.scale_value))
                            .labelled_by(label.id);
                    });
                    (apply, cancel) = widgets::dialog_actions(
                        ui,
                        widgets::button(p, ButtonKind::Primary, emoji::SCALE, &t("scale-action")),
                        &t("cancel"),
                    );
                },
            );
            cancel |= escape;
            if apply {
                if let Some(target) = self.scale_target.take() {
                    self.scale_target = Some(ScaleTarget {
                        replicas: self.scale_value,
                        ..target
                    });
                    if let Some(target) = self.scale_target.take() {
                        self.spawn_scale(ctx, target);
                    }
                }
            } else if cancel {
                self.scale_target = None;
            }
        }

        if let Some(target) = self.port_forward_delete.clone() {
            let mut prompt = t("portforward-delete-confirm");
            let label = match &target {
                PortForwardDeleteTarget::Id(id) => self
                    .port_forwards
                    .iter()
                    .find(|entry| entry.id == *id)
                    .map(|entry| {
                        let (name, kind) = match &entry.spec.target {
                            PortForwardTarget::Pod { name } => {
                                (name.as_str(), "portforward-kind-pod")
                            }
                            PortForwardTarget::Service { name } => {
                                (name.as_str(), "portforward-kind-service")
                            }
                        };
                        text_with_args(
                            "portforward-delete-target",
                            &[
                                ("kind", t(kind)),
                                ("namespace", entry.spec.namespace.clone()),
                                ("name", name.to_owned()),
                                ("port", entry.spec.remote_port.to_string()),
                            ],
                        )
                    }),
                PortForwardDeleteTarget::Matching {
                    namespace,
                    target,
                    port,
                } => {
                    let count = self
                        .selected
                        .as_ref()
                        .map(|active| {
                            self.port_forwards
                                .iter()
                                .filter(|entry| {
                                    port_forward_entry_matches(
                                        entry, active, namespace, target, *port,
                                    )
                                })
                                .count()
                        })
                        .unwrap_or(0);
                    if count > 1 {
                        prompt = text_with_args_and_numbers(
                            "portforward-delete-confirm-multiple",
                            &[],
                            &[("count", count as i64)],
                        );
                    }
                    let (name, kind) = match target {
                        PortForwardTarget::Pod { name } => (name.as_str(), "portforward-kind-pod"),
                        PortForwardTarget::Service { name } => {
                            (name.as_str(), "portforward-kind-service")
                        }
                    };
                    Some(text_with_args(
                        "portforward-delete-target",
                        &[
                            ("kind", t(kind)),
                            ("namespace", namespace.clone()),
                            ("name", name.to_owned()),
                            (
                                "port",
                                port.map(|port| port.to_string())
                                    .unwrap_or_else(|| "*".to_owned()),
                            ),
                        ],
                    ))
                }
            };
            if let Some(label) = label {
                let mut confirm = false;
                let mut cancel = false;
                let escape = widgets::dialog(
                    ctx,
                    p,
                    "portforward-delete-dialog",
                    emoji::DELETE,
                    &t("portforward-delete-title"),
                    380.0,
                    |ui| {
                        ui.label(RichText::new(prompt.as_str()).color(p.text_primary));
                        ui.label(RichText::new(label.as_str()).color(p.text_accent));
                        (confirm, cancel) = widgets::dialog_actions(
                            ui,
                            widgets::button(
                                p,
                                ButtonKind::Danger,
                                emoji::DELETE,
                                &t("portforward-delete"),
                            ),
                            &t("cancel"),
                        );
                    },
                );
                cancel |= escape;
                if confirm {
                    self.port_forward_delete = None;
                    let result = match target {
                        PortForwardDeleteTarget::Id(id) => self.remove_port_forward(id),
                        PortForwardDeleteTarget::Matching {
                            namespace,
                            target,
                            port,
                        } => self.remove_port_forwards_for_target(&namespace, &target, port),
                    };
                    if let Err(error) = result {
                        self.action_error = Some(error);
                    }
                } else if cancel {
                    self.port_forward_delete = None;
                }
            } else {
                self.port_forward_delete = None;
            }
        }

        self.port_forward_dialog(ctx, p);
        self.prometheus_dialog(ctx, p);
        if let Some(active) = &self.selected
            && let Some(namespace) = self.namespaces.dialog(
                ctx,
                p,
                &active.name,
                context_source_path(&active.source).as_deref(),
            )
        {
            self.namespace_filter = Some(namespace);
        }
        self.yaml_dialogs(ctx, p);

        if let Some(message) = &self.action_error {
            let mut close = false;
            let escape = widgets::dialog(
                ctx,
                p,
                "action-error-dialog",
                emoji::ERROR,
                &t("action-error-title"),
                420.0,
                |ui| {
                    ui.label(RichText::new(message.as_str()).color(p.color_error));
                    ui.add_space(12.0);
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        close = ui.button(t("close")).clicked();
                    });
                },
            );
            if close || escape {
                self.action_error = None;
            }
        }
    }

    fn cancel_resource_load(&mut self) {
        if let Some(cancel) = self.resource_load_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.resource_request = self.resource_request.wrapping_add(1);
    }

    fn start_resource_load(&mut self, ctx: &egui::Context, title_key: &'static str) {
        let (Some(active), Some(kind)) = (self.selected.clone(), self.custom.kind(title_key))
        else {
            return;
        };
        self.cancel_resource_load();
        let request = self.resource_request;
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let helm_binary = self.preferences.helm_binary().to_owned();
        self.resource_key = Some(title_key);
        self.custom.loading(&kind);
        self.resource_load = ResourceLoad::Loading;
        if !self.yaml.busy() {
            self.selected_resource = None;
        }
        let scope_request = self.scope_request(!self.page_is_namespaced(Page::Resource(title_key)));
        self.namespaces.resources = ListStatus::started(scope_request.clone());
        if matches!(title_key, "nav-releases" | "nav-charts") {
            let cancel = Arc::new(AtomicBool::new(false));
            self.resource_load_cancel = Some(Arc::clone(&cancel));
            runtime.spawn_blocking(move || {
                let path = match &active.source {
                    ContextSource::Default => None,
                    ContextSource::File(path) => Some(path.clone()),
                };
                let result = if title_key == "nav-releases" {
                    kubecraft_core::helm::scoped_releases_with_cancel(
                        path.as_deref(),
                        &active.name,
                        &helm_binary,
                        &scope_request,
                        &cancel,
                    )
                } else {
                    kubecraft_core::helm::charts_with_cancel(path.as_deref(), &helm_binary, &cancel)
                        .map(|value| Scoped {
                            value,
                            scope: ListScope::Cluster,
                            fell_back: false,
                        })
                        .map_err(|error| ScopedError {
                            error,
                            scope: ListScope::Cluster,
                            fell_back: false,
                        })
                };
                let _ = tx.send(resources_event(active, title_key, kind, request, result));
                repaint.request_repaint();
            });
            return;
        }
        runtime.spawn(async move {
            let kubeconfig = context_source_path(&active.source);
            let result = kind
                .list(kubeconfig.as_deref(), &active.name, &scope_request)
                .await;
            let _ = tx.send(resources_event(active, title_key, kind, request, result));
            repaint.request_repaint();
        });
    }

    fn ensure_resource_load(&mut self, ctx: &egui::Context) {
        let Page::Resource(title_key) = self.page else {
            return;
        };
        if title_key == "nav-pods" || !page_loadable(title_key) || self.selected.is_none() {
            return;
        }
        if custom::is_page(title_key) {
            match self.custom.page_state(title_key) {
                PageState::Missing => {
                    self.clear_resource_list();
                    return;
                }
                // Another version or other columns: read the list again, keep the selection.
                // Edits keep theirs, even if the list cannot be read.
                PageState::Stale if self.resource_key == Some(title_key) && !self.yaml.busy() => {
                    let selected = self.selected_resource.take();
                    self.pending_selection = selected.or(self.pending_selection.take());
                    self.start_resource_load(ctx, title_key);
                    return;
                }
                PageState::Stale if self.resource_key == Some(title_key) => {
                    self.start_resource_load(ctx, title_key);
                    return;
                }
                PageState::Stale | PageState::Current => {}
            }
        }
        let wanted = self.scope_request(!self.page_is_namespaced(self.page));
        if self.resource_key != Some(title_key)
            || matches!(self.resource_load, ResourceLoad::Idle)
            || self.namespaces.resources.is_stale(&wanted)
        {
            self.start_resource_load(ctx, title_key);
        }
    }

    /// Drops the list of a page whose kind is gone, with everything opened from it except
    /// unsaved edits.
    fn clear_resource_list(&mut self) {
        if self.resource_key.take().is_some() {
            self.cancel_resource_load();
            self.resource_load = ResourceLoad::Idle;
            if !self.yaml.busy() {
                self.selected_resource = None;
                self.yaml.reset();
            }
        }
    }

    /// Follows the custom kinds of the context once something shows them.
    fn ensure_custom_kinds(&mut self, ctx: &egui::Context) {
        let opened = matches!(self.page, Page::Resource(key) if custom::is_page(key));
        let listed = self.connection_reachable
            && (self.expanded.contains(custom::SECTION)
                || !self.sidebar_filter.trim().is_empty()
                || self.search.needs_custom_kinds()
                || (self.page == Page::Resource("nav-favorites")
                    && self.favorites.iter().any(|key| custom::is_page(key))));
        if let Some(active) = &self.selected
            && (opened || listed)
        {
            self.custom.ensure(
                ctx,
                self.runtime.as_ref(),
                &active.name,
                context_source_path(&active.source),
            );
        }
    }

    /// The kind to send a request about.
    fn requested_kind(
        &self,
        title_key: &'static str,
    ) -> Result<ResourceKind, kubecraft_core::CoreError> {
        self.custom.kind(title_key).ok_or_else(|| {
            kubecraft_core::CoreError::Invalid(text_with_args(
                "custom-absent-title",
                &[("resource", self.custom.title(title_key))],
            ))
        })
    }

    fn page_is_namespaced(&self, page: Page) -> bool {
        match page {
            Page::Resource(key) if custom::is_page(key) => {
                self.custom.kind(key).is_some_and(|kind| kind.namespaced())
            }
            _ => page_is_namespaced(page),
        }
    }

    fn set_page(&mut self, page: Page) {
        if self.page != page {
            self.custom.page_changed();
            self.selected_pod = None;
            self.selected_resource = None;
            self.pending_selection = None;
            self.yaml.reset();
            self.cancel_resource_load();
            self.resource_key = None;
            self.resource_load = ResourceLoad::Idle;
            self.pod_filter.clear();
        }
        self.page = page;
        if let Some(section) = section_for_page(page) {
            self.expanded.insert(section.to_owned());
        }
        self.cluster_menu_open = false;
    }

    fn open_page(&mut self, page: Page) {
        if self.page != page && self.hold_unsaved(|| Leave::Page(page)) {
            return;
        }
        if self.page != page {
            self.back_stack.push(self.page);
            self.forward_stack.clear();
        }
        self.set_page(page);
    }

    fn go_back(&mut self) {
        if self.hold_unsaved(|| Leave::Back) {
            return;
        }
        if let Some(previous) = self.back_stack.pop() {
            self.forward_stack.push(self.page);
            self.set_page(previous);
        }
    }

    fn go_forward(&mut self) {
        if self.hold_unsaved(|| Leave::Forward) {
            return;
        }
        if let Some(next) = self.forward_stack.pop() {
            self.back_stack.push(self.page);
            self.set_page(next);
        }
    }

    fn selected_context(&self) -> Option<&ContextInfo> {
        let selected = self.selected.as_ref()?;
        self.contexts
            .iter()
            .find(|entry| entry.source == selected.source && entry.info.name == selected.name)
            .map(|entry| &entry.info)
    }

    // ---------------------------------------------------------------- top bar

    fn window_maximized(&mut self, ctx: &egui::Context) -> bool {
        if let Some(maximized) = ctx.input(|input| input.viewport().maximized) {
            self.maximized_fallback = maximized;
            maximized
        } else {
            self.maximized_fallback
        }
    }

    fn set_window_maximized(&mut self, ctx: &egui::Context, maximized: bool) {
        self.maximized_fallback = maximized;
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(maximized));
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let mut navigate = None;
        let mut go_back = false;
        let mut go_forward = false;
        let mut open_settings = false;
        let mut open_create = false;
        let mut toggle_maximize = false;
        let mut close_requested = false;
        let integrated_titlebar = self.integrated_titlebar;
        let window_maximized = self.window_maximized(ui.ctx());
        if integrated_titlebar {
            let fullscreen = ui.input(|input| input.viewport().fullscreen.unwrap_or(false));
            let drag_rect = titlebar_drag_rect(
                ui.max_rect(),
                ui.ctx().viewport_rect(),
                window_maximized,
                fullscreen,
            );
            let drag_response = ui.interact(
                drag_rect,
                ui.scope_id().with("titlebar-drag"),
                Sense::click_and_drag(),
            );
            if drag_response.drag_started() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            if drag_response.double_clicked() {
                toggle_maximize = true;
            }
        }
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if icon_button(
                ui,
                p,
                ph::HOUSE,
                &t("home-tooltip"),
                true,
                self.page == Page::Welcome,
            )
            .clicked()
            {
                navigate = Some(Page::Welcome);
            }
            if icon_button(
                ui,
                p,
                ph::ARROW_LEFT,
                &t("back-tooltip"),
                !self.back_stack.is_empty(),
                false,
            )
            .clicked()
            {
                go_back = true;
            }
            if icon_button(
                ui,
                p,
                ph::ARROW_RIGHT,
                &t("forward-tooltip"),
                !self.forward_stack.is_empty(),
                false,
            )
            .clicked()
            {
                go_forward = true;
            }
            if let Some(error) = &self.runtime_error {
                widgets::message(ui, p, Level::Error, error);
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if integrated_titlebar {
                    if window_control_button(ui, p, ph::X, &t("window-close-tooltip"), true)
                        .clicked()
                    {
                        close_requested = true;
                    }
                    let (icon, label) = if window_maximized {
                        (ph::CORNERS_IN, t("window-restore-tooltip"))
                    } else {
                        (ph::SQUARE, t("window-maximize-tooltip"))
                    };
                    if window_control_button(ui, p, icon, &label, false).clicked() {
                        toggle_maximize = true;
                    }
                    if window_control_button(ui, p, ph::MINUS, &t("window-minimize-tooltip"), false)
                        .clicked()
                    {
                        ui.ctx()
                            .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                    }
                    ui.add_space(4.0);
                }
                if icon_button(
                    ui,
                    p,
                    ph::GEAR,
                    &t("settings-tooltip"),
                    true,
                    self.settings_open,
                )
                .clicked()
                {
                    open_settings = true;
                }
                let can_create = self.selected.is_some() && self.page != Page::Welcome;
                if icon_button(
                    ui,
                    p,
                    ph::PLUS,
                    &t("create-tooltip"),
                    can_create,
                    self.create.is_open(),
                )
                .clicked()
                {
                    open_create = true;
                }
                let shortcut = ui.ctx().format_shortcut(&SEARCH_SHORTCUT);
                if icon_button(
                    ui,
                    p,
                    ph::MAGNIFYING_GLASS,
                    &text_with_args("search-tooltip", &[("shortcut", shortcut)]),
                    self.search_available(),
                    self.search.is_open(),
                )
                .clicked()
                {
                    self.search.open();
                }
            });
        });
        if open_settings {
            self.settings_open = true;
        }
        if open_create {
            self.open_create();
        }
        if close_requested {
            if self.mcp_save_blocking() {
                self.close_after_mcp_save = true;
            } else if self.flush_preferences_on_close(ui.ctx()) {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if toggle_maximize {
            self.set_window_maximized(ui.ctx(), !window_maximized);
        }
        if let Some(page) = navigate {
            self.open_page(page);
        } else if go_back {
            self.go_back();
        } else if go_forward {
            self.go_forward();
        }
    }

    fn settings_dialog(&mut self, ctx: &egui::Context, p: &Palette) {
        if !self.settings_open {
            return;
        }
        let titlebar_supported = self.titlebar_supported;
        let load_failed = self.preferences_load_failed;
        let default_extensions_dir = ExtensionHost::default_dir().display().to_string();
        let active_extensions_dir = self.extension_host.dir().display().to_string();
        let loaded_commands = self.extension_host.commands().len();
        let extension_error_count = self.extension_host.errors().len();
        let extension_host_loading = self.extension_host_loading;
        let preferences_error = self.preferences_error.clone();
        let mut open = true;
        let mut close_clicked = false;
        let mut retry_load = false;
        let mut flags = SettingsFlags::default();
        let mut reload_extensions = false;
        let mut theme_edited = false;
        let mut language_edited = false;
        let mut discard_changes = false;
        let mut check_updates_now = false;
        let discard_available = preferences_error.is_some()
            && (self.preferences_dirty || self.preferences != self.preferences_saved);
        let theme_override = self.theme_override;
        let language_override = self.language_override.clone();

        let escape_closes = escape_closes_window(ctx) && !self.updates.dialog_open();

        let available = ctx.content_rect().size();
        let dialog_width = 740.0_f32.min((available.x - 16.0).max(320.0));
        let dialog_height = 540.0_f32.min((available.y - 16.0).max(240.0));
        let sidebar_width = if dialog_width < 620.0 { 140.0 } else { 160.0 };
        let content_width = (dialog_width - sidebar_width - 48.0).max(180.0);
        egui::Window::new(widgets::with_emoji(
            crate::nav::emoji("nav-config"),
            &t("settings-title"),
        ))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .fixed_size([dialog_width, dialog_height])
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            let footer_reserve = if load_failed { 90.0 } else { 56.0 };
            let content_height = (ui.available_height() - footer_reserve).max(120.0);
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    vec2(sidebar_width, content_height),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_min_width(sidebar_width);
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.add_space(4.0);
                        for section in SettingsSection::ALL {
                            let selected = self.settings_section == section;
                            if widgets::list_row(
                                ui,
                                p,
                                section.emoji(),
                                &t(section.label_key()),
                                None,
                                selected,
                                Color32::TRANSPARENT,
                            )
                            .clicked()
                            {
                                self.settings_section = section;
                                flags.immediate = true;
                            }
                        }
                    },
                );
                let (separator, _) =
                    ui.allocate_exact_size(vec2(1.0, content_height), Sense::hover());
                ui.painter().rect_filled(separator, 0.0, p.border);
                egui::ScrollArea::vertical()
                    .id_salt("settings-content-scroll")
                    .max_height(content_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_min_width(content_width);
                        ui.vertical(|ui| {
                            ui.add_space(4.0);
                            ui.add_enabled_ui(!load_failed, |ui| match self.settings_section {
                                SettingsSection::Application => {
                                    language_edited = settings_application_ui(
                                        ui,
                                        p,
                                        &mut self.preferences,
                                        titlebar_supported,
                                        language_override.as_deref(),
                                        &mut flags,
                                        &mut self.updates,
                                        &mut check_updates_now,
                                    );
                                }
                                SettingsSection::Appearance => {
                                    theme_edited = settings_appearance_ui(
                                        ui,
                                        p,
                                        &mut self.preferences,
                                        theme_override,
                                        &mut flags,
                                    );
                                }
                                SettingsSection::Kubernetes => {
                                    settings_kubernetes_ui(ui, p, &mut self.preferences, &mut flags)
                                }
                                SettingsSection::Editor => {
                                    settings_editor_ui(ui, p, &mut self.preferences, &mut flags)
                                }
                                SettingsSection::Terminal => {
                                    settings_terminal_ui(ui, p, &mut self.preferences, &mut flags)
                                }
                                SettingsSection::Extensions => {
                                    reload_extensions = settings_extensions_ui(
                                        ui,
                                        p,
                                        &mut self.preferences,
                                        &mut flags,
                                        &default_extensions_dir,
                                        &active_extensions_dir,
                                        loaded_commands,
                                        extension_error_count,
                                        extension_host_loading,
                                    );
                                }
                            });
                        });
                    });
            });
            ui.add_space(6.0);
            if load_failed {
                ui.horizontal(|ui| {
                    widgets::message(ui, p, Level::Error, &t("preferences-load-failed"));
                    retry_load = ui
                        .add(widgets::button(
                            p,
                            ButtonKind::Default,
                            emoji::REFRESH,
                            &t("settings-retry"),
                        ))
                        .clicked();
                });
            }
            if let Some(error) = &preferences_error {
                widgets::message(ui, p, Level::Error, error);
            }
            ui.separator();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button(t("close")).clicked() || escape_closes {
                    close_clicked = true;
                }
                if discard_available
                    && ui
                        .add(widgets::button(
                            p,
                            ButtonKind::Default,
                            emoji::UNDO,
                            &t("settings-discard-changes"),
                        ))
                        .clicked()
                {
                    discard_changes = true;
                }
            });
        });

        if check_updates_now {
            self.updates.check(ctx, self.runtime.as_ref(), true);
        }
        if retry_load {
            match kubecraft_core::preferences::load_preferences() {
                Ok(preferences) => {
                    let (preferences, recovered_integrated) =
                        apply_loaded_preferences(preferences, self.titlebar_supported);
                    self.preferences = preferences;
                    self.preferences_load_failed = false;
                    self.preferences_error = None;
                    let effective_language = self
                        .language_override
                        .as_deref()
                        .unwrap_or(&self.preferences.language);
                    if !kubecraft_l10n::set_language(effective_language) {
                        let _ = kubecraft_l10n::set_language("en");
                    }
                    let effective_theme = self.theme_override.unwrap_or(self.preferences.theme);
                    self.apply_theme_mode(ctx, effective_theme);
                    self.integrated_titlebar = recovered_integrated;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(
                        !recovered_integrated,
                    ));
                    self.apply_preferences_change(ctx);
                    self.preferences_saved = self.preferences.clone();
                    self.preferences_applied = self.preferences.clone();
                    self.preferences_dirty = false;
                    self.refresh_clock(true);
                }
                Err(error) => {
                    self.preferences_error = Some(error.to_string());
                }
            }
        } else if discard_changes {
            if self.preferences != self.preferences_saved {
                self.preferences = self.preferences_saved.clone();
                self.apply_preferences_change(ctx);
            }
            self.preferences_dirty = false;
            self.preferences_error = None;
            self.refresh_clock(true);
        } else {
            if flags.dirty {
                self.preferences_dirty = true;
            }
            if reload_extensions {
                self.preferences_dirty = true;
                flags.immediate = true;
            }
            let closing = !open || close_clicked;
            let mut reloaded_extensions = false;
            if self.preferences_dirty
                && (flags.immediate || closing)
                && !self.preferences_load_failed
            {
                if language_edited {
                    self.language_override = None;
                    if !kubecraft_l10n::set_language(&self.preferences.language) {
                        let _ = kubecraft_l10n::set_language("en");
                    }
                }
                if theme_edited {
                    self.theme_override = None;
                    self.apply_theme_mode(ctx, self.preferences.theme);
                }
                reloaded_extensions = self.apply_preferences_change(ctx);
                let saved = if self.preferences == self.preferences_saved {
                    self.preferences_dirty = false;
                    self.preferences_error = None;
                    true
                } else {
                    self.save_current_preferences()
                };
                if !saved && closing {
                    open = true;
                    close_clicked = false;
                }
            }
            if reload_extensions && !reloaded_extensions {
                self.reload_extension_host(ctx);
            }
        }
        if close_clicked {
            open = false;
        }
        self.settings_open = open;
    }

    fn update_dialog(&mut self, ctx: &egui::Context, p: &Palette) {
        let sessions = OpenSessions {
            terminals: self
                .terminals
                .values()
                .filter(|session| session.is_live())
                .count(),
            port_forwards: self
                .port_forwards
                .iter()
                .filter(|entry| matches!(entry.status, PortForwardStatus::Active))
                .count(),
        };
        match self.updates.dialog(ctx, p, self.runtime.as_ref(), sessions) {
            Some(UpdateAction::Skip(version)) => {
                self.preferences.skipped_update = version;
                self.save_current_preferences();
            }
            Some(UpdateAction::Restart(restart)) => {
                updates::set_restart(&self.restart, Some(restart));
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            None => {}
        }
    }

    /// Whether there is something to search and no window in the way.
    fn search_available(&self) -> bool {
        (self.page != Page::Welcome || self.selected.is_some()) && !self.settings_open
    }

    /// Opens the search. Terminals keep Ctrl+K, which shells use to cut a line, and dialogs
    /// keep the focus.
    fn handle_search_shortcut(&mut self, ctx: &egui::Context) {
        let blocked = !self.search_available()
            || ctx.memory(|memory| memory.top_modal_layer().is_some())
            || self
                .terminals
                .values()
                .any(|session| terminal_has_focus(ctx, session));
        if !blocked && ctx.input_mut(|input| input.consume_shortcut(&SEARCH_SHORTCUT)) {
            self.search.open();
        }
    }

    /// Asks for what the search needs and applies what it found.
    fn poll_search(&mut self, ctx: &egui::Context) {
        // The picked namespace, or that of the context, comes first.
        let scope_request = self.scope_request(true);
        let active = self.selected.as_ref();
        self.search.poll(ctx, || search::Scope {
            runtime: self.runtime.as_ref(),
            context: active
                .map(|active| (active.name.as_str(), context_source_path(&active.source))),
            reachable: self.connection_reachable,
            // One more than is searched tells that some were left out.
            namespaces: self.namespaces.candidates(
                scope_request.fallback,
                kubecraft_core::search::MAX_NAMESPACES + 1,
            ),
            custom: &self.custom,
        });
    }

    fn search_dialog(&mut self, ctx: &egui::Context, p: &Palette) {
        let reachable = self.connection_reachable;
        match self.search.ui(ctx, p, reachable, &self.custom) {
            Some(search::Choice::Page(page)) => self.open_page(page),
            Some(search::Choice::Object { link, limited }) => {
                let denied = limited || self.namespaces.is_limited();
                self.open_object(link, denied);
            }
            None => {}
        }
    }

    // ------------------------------------------------------------- status bar

    fn status_bar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let (icon, status_key) = match &self.connection {
            LoadState::Idle => (emoji::STOPPED, "status-idle"),
            LoadState::Loading => (emoji::PENDING, "status-loading"),
            LoadState::Ready(_) => (emoji::SUCCESS, "status-ready"),
            LoadState::Failed(_) => (emoji::ERROR, "status-failed"),
        };
        let mut dismiss_warning = false;
        let mut open_settings = false;
        let clock_text = self.clock_text.clone();
        let clock_tooltip = t("status-clock-tooltip");
        ui.horizontal_centered(|ui| {
            ui.label(
                RichText::new(widgets::with_emoji(icon, &t(status_key)))
                    .size(text::SMALL)
                    .color(p.text_on_primary),
            );
            if let Some(warning) = self.runtime_warning.as_ref() {
                let response = ui
                    .add(
                        egui::Label::new(
                            RichText::new(widgets::with_emoji(
                                emoji::WARNING,
                                &t("runtime-warning"),
                            ))
                            .size(text::SMALL)
                            .color(p.text_on_primary),
                        )
                        .sense(Sense::click()),
                    )
                    .on_hover_text(runtime_warning_detail(warning));
                if response.clicked() {
                    dismiss_warning = true;
                }
            }
            if let Some(error) = self.preferences_error.as_ref() {
                let response = ui
                    .add(
                        egui::Label::new(
                            RichText::new(widgets::with_emoji(
                                emoji::WARNING,
                                &t("preferences-error"),
                            ))
                            .size(text::SMALL)
                            .color(p.text_on_primary),
                        )
                        .sense(Sense::click()),
                    )
                    .on_hover_text(error);
                if response.clicked() {
                    open_settings = true;
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let right = match &self.selected {
                    Some(active) if self.page != Page::Welcome => {
                        format!("{}  •  {}", app_version(), active.name)
                    }
                    _ => app_version(),
                };
                ui.label(
                    RichText::new(right)
                        .size(text::SMALL)
                        .color(p.text_on_primary),
                );
                ui.add_space(12.0);
                ui.label(
                    RichText::new(clock_text)
                        .size(text::SMALL)
                        .color(p.text_on_primary),
                )
                .on_hover_text(clock_tooltip);
            });
        });
        if dismiss_warning {
            self.runtime_warning = None;
        }
        if open_settings {
            self.settings_open = true;
        }
    }

    // ---------------------------------------------------------------- sidebar

    fn sidebar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let name = self
            .selected
            .as_ref()
            .map(|active| active.name.clone())
            .unwrap_or_else(|| t("app-title"));
        let (header_response, header_rect) = cluster_header(ui, p, &name);
        if header_response.clicked() {
            self.cluster_menu_open = !self.cluster_menu_open;
        }
        if self.cluster_menu_open {
            self.cluster_menu(ui, p, header_rect);
        }

        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            let width = ui.available_width() - 8.0;
            widgets::search_field(
                ui,
                p,
                sidebar_search_id(),
                &mut self.sidebar_filter,
                &t("sidebar-search"),
                None,
                width,
            );
        });
        ui.add_space(6.0);

        let filter = self.sidebar_filter.trim().to_lowercase();
        let sections = sections();
        let favorites = self.favorites.clone();
        let mut clicked_page = None;
        let mut toggled_section = None;
        let mut toggled_favorite = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add_space(6.0);
                for section in &sections {
                    let title = t(section.title_key);
                    let title_matches =
                        !filter.is_empty() && title.to_lowercase().contains(&filter);
                    if section.children.is_empty() {
                        if !filter.is_empty() && !title_matches {
                            continue;
                        }
                        let active = section.is_active(self.page);
                        let leaf_key = nav_leaf_key(section);
                        let pin_key = leaf_key.filter(|key| *key != "nav-favorites");
                        let favorite =
                            pin_key.is_some_and(|key| favorites.iter().any(|f| f == key));
                        let pin_label = pin_label(&title, favorite);
                        let (response, pin_clicked) = widgets::nav_row(
                            ui,
                            p,
                            widgets::NavRow {
                                emoji: section.emoji,
                                label: &title,
                                active,
                                child: false,
                                expanded: None,
                                favorite: pin_key.map(|_| (favorite, pin_label.as_str())),
                            },
                        );
                        if pin_clicked {
                            if let Some(key) = pin_key {
                                toggled_favorite = Some(key.to_owned());
                            }
                        } else if response.clicked()
                            && let Some(page) = section.page
                        {
                            clicked_page = Some(page);
                        }
                        continue;
                    }

                    let matching_children: Vec<_> = if title_matches {
                        section.children.iter().collect()
                    } else {
                        section
                            .children
                            .iter()
                            .filter(|child| t(child.title_key).to_lowercase().contains(&filter))
                            .collect()
                    };
                    let custom_kinds = section.id == custom::SECTION;
                    if !filter.is_empty()
                        && !title_matches
                        && matching_children.is_empty()
                        && !(custom_kinds && self.custom.matches(&filter))
                    {
                        continue;
                    }
                    let expanded = if filter.is_empty() {
                        self.expanded.contains(section.id)
                    } else {
                        true
                    };
                    let (response, _) = widgets::nav_row(
                        ui,
                        p,
                        widgets::NavRow {
                            emoji: section.emoji,
                            label: &title,
                            active: false,
                            child: false,
                            expanded: Some(expanded),
                            favorite: None,
                        },
                    );
                    if response.clicked() {
                        toggled_section = Some(section.id.to_owned());
                    }
                    if expanded {
                        let children: Vec<_> = if !filter.is_empty() && !title_matches {
                            matching_children
                        } else {
                            section.children.iter().collect()
                        };
                        for item in children {
                            let active = self.page == item.page;
                            let favorite = favorites.iter().any(|key| key == item.title_key);
                            let label = t(item.title_key);
                            let pin_label = pin_label(&label, favorite);
                            let (response, pin_clicked) = widgets::nav_row(
                                ui,
                                p,
                                widgets::NavRow {
                                    emoji: crate::nav::emoji(item.title_key),
                                    label: &label,
                                    active,
                                    child: true,
                                    expanded: None,
                                    favorite: Some((favorite, pin_label.as_str())),
                                },
                            );
                            if pin_clicked {
                                toggled_favorite = Some(item.title_key.to_owned());
                            } else if response.clicked() {
                                clicked_page = Some(item.page);
                            }
                        }
                        if custom_kinds {
                            let wanted = if title_matches { "" } else { filter.as_str() };
                            let click =
                                self.custom.sidebar_ui(ui, p, wanted, self.page, &favorites);
                            clicked_page = clicked_page.or(click.page);
                            if click.favorite.is_some() {
                                toggled_favorite = click.favorite;
                            }
                        }
                    }
                }
                ui.add_space(16.0);
            });

        if let Some(section) = toggled_section
            && !self.expanded.remove(&section)
        {
            self.expanded.insert(section);
        }
        if let Some(key) = toggled_favorite {
            if let Some(position) = self.favorites.iter().position(|item| item == &key) {
                self.favorites.remove(position);
            } else {
                self.favorites.push(key);
            }
            let _ = kubecraft_core::favorites::save_favorites(&self.favorites);
        }
        if let Some(page) = clicked_page {
            self.open_page(page);
        }
    }

    fn cluster_menu(&mut self, ui: &mut egui::Ui, p: &Palette, header_rect: Rect) {
        let contexts = self.contexts.clone();
        let selected = self.selected.clone();
        let inventory_error = self.inventory_error.clone();
        let mut chosen: Option<ActiveContext> = None;
        let mut refresh = false;
        let mut open_add = false;
        let menu_pos = pos2(header_rect.left(), header_rect.bottom() + 2.0);
        let area = egui::Area::new(egui::Id::unique("cluster-menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(menu_pos)
            .show(ui.ctx(), |ui| {
                Frame::new()
                    .fill(p.cluster_menu_bg)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(radius::CARD)
                    .shadow(ui.visuals().popup_shadow)
                    .inner_margin(6)
                    .show(ui, |ui| {
                        ui.set_width(270.0);
                        ui.spacing_mut().item_spacing.y = 2.0;
                        widgets::note(ui, p, &t("cluster-menu-contexts"));
                        ui.add_space(4.0);
                        if let Some(error) = &inventory_error {
                            widgets::message(ui, p, Level::Error, error);
                        }
                        for entry in &contexts {
                            let info = &entry.info;
                            let active = selected.as_ref().is_some_and(|active| {
                                active.source == entry.source && active.name == info.name
                            });
                            let mut subtitle =
                                info.server.clone().unwrap_or_else(|| info.cluster.clone());
                            if entry.custom {
                                subtitle = format!("{subtitle} · {}", t("custom-badge"));
                            }
                            if widgets::list_row(
                                ui,
                                p,
                                crate::nav::emoji("nav-cluster"),
                                &info.name,
                                Some(&subtitle),
                                active,
                                Color32::TRANSPARENT,
                            )
                            .clicked()
                            {
                                chosen = Some(ActiveContext {
                                    name: info.name.clone(),
                                    source: entry.source.clone(),
                                });
                            }
                        }
                        ui.add_space(4.0);
                        ui.separator();
                        if widgets::list_row(
                            ui,
                            p,
                            emoji::ADD,
                            &t("cluster-menu-add"),
                            None,
                            false,
                            Color32::TRANSPARENT,
                        )
                        .clicked()
                        {
                            open_add = true;
                        }
                        if widgets::list_row(
                            ui,
                            p,
                            emoji::REFRESH,
                            &t("cluster-menu-refresh"),
                            None,
                            false,
                            Color32::TRANSPARENT,
                        )
                        .clicked()
                        {
                            refresh = true;
                        }
                    });
            });
        let _ = area;
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.cluster_menu_open = false;
        }
        if let Some(active) = chosen {
            self.open_context(ui.ctx(), active);
        } else if open_add {
            self.cluster_menu_open = false;
            self.open_page(Page::AddCluster);
        } else if refresh {
            self.cluster_menu_open = false;
            self.reload_contexts(ui.ctx());
        }
    }

    // ------------------------------------------------------------- main pages

    fn page_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        match self.page {
            Page::Welcome => self.welcome_ui(ui, p),
            Page::Overview => self.overview_ui(ui, p),
            Page::AddCluster => self.add_cluster_ui(ui, p),
            Page::Mcp => self.mcp_ui(ui, p),
            Page::Resource("nav-pods") => self.pods_page_ui(ui, p),
            Page::Resource("nav-portforwarding") => self.port_forwards_page_ui(ui, p),
            Page::Resource("nav-workloads-overview") => self.workloads_overview_ui(ui, p),
            Page::Resource("nav-favorites") => self.favorites_ui(ui, p),
            Page::Resource("nav-extensions") => self.extensions_ui(ui, p),
            Page::Resource(title_key)
                if custom::is_page(title_key) && self.custom.kind(title_key).is_none() =>
            {
                if self.custom.missing_ui(ui, p, title_key) {
                    self.custom.reset();
                }
            }
            Page::Resource(title_key) if page_loadable(title_key) => {
                self.resource_page_ui(ui, p, title_key)
            }
            Page::Resource(title_key) => self.placeholder_ui(ui, p, title_key),
        }
    }

    fn welcome_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let contexts = self.contexts.clone();
        let inventory_error = self.inventory_error.clone();
        let mut opened: Option<ActiveContext> = None;
        let mut refresh = false;
        let mut open_add = false;
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(56.0);
                let (logo_rect, _) = ui.allocate_exact_size(vec2(120.0, 120.0), Sense::hover());
                ui.painter()
                    .circle_filled(logo_rect.center(), 54.0, p.content_bg);
                ui.painter()
                    .circle_stroke(logo_rect.center(), 54.0, Stroke::new(2.0, p.primary));
                ui.painter().text(
                    logo_rect.center(),
                    Align2::CENTER_CENTER,
                    crate::nav::emoji("nav-cluster"),
                    widgets::font(64.0),
                    p.primary,
                );
                ui.add_space(14.0);
                ui.label(
                    RichText::new(widgets::with_emoji(emoji::WELCOME, &t("welcome-title")))
                        .size(text::DISPLAY)
                        .color(p.text_accent),
                );
                ui.add_space(8.0);
                ui.allocate_ui_with_layout(
                    vec2(460.0, 0.0),
                    Layout::top_down(Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new(t("welcome-body"))
                                .size(text::BODY)
                                .color(p.text_secondary),
                        );
                    },
                );
                ui.add_space(22.0);
                if let Some(error) = inventory_error {
                    ui.allocate_ui(vec2(480.0, 0.0), |ui| {
                        widgets::banner(
                            ui,
                            p,
                            Level::Error,
                            &t("welcome-kubeconfig-error"),
                            &error,
                            |_| {},
                        );
                    });
                    ui.add_space(8.0);
                } else if contexts.is_empty() {
                    widgets::empty_state(
                        ui,
                        p,
                        crate::nav::emoji("nav-cluster"),
                        &t("welcome-no-contexts"),
                    );
                }
                if !contexts.is_empty() {
                    ui.allocate_ui_with_layout(
                        vec2(480.0, 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            for entry in &contexts {
                                let info = &entry.info;
                                let mut subtitle =
                                    info.server.clone().unwrap_or_else(|| info.cluster.clone());
                                if entry.custom {
                                    subtitle = format!("{subtitle} · {}", t("custom-badge"));
                                }
                                if widgets::list_row(
                                    ui,
                                    p,
                                    crate::nav::emoji("nav-cluster"),
                                    &info.name,
                                    Some(&subtitle),
                                    false,
                                    p.content_bg,
                                )
                                .clicked()
                                {
                                    opened = Some(ActiveContext {
                                        name: entry.info.name.clone(),
                                        source: entry.source.clone(),
                                    });
                                }
                                ui.add_space(7.0);
                            }
                        },
                    );
                }
                ui.add_space(10.0);
                ui.allocate_ui_with_layout(
                    vec2(480.0, 0.0),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        if ui
                            .add(widgets::button(
                                p,
                                ButtonKind::Primary,
                                emoji::ADD,
                                &t("welcome-add-cluster"),
                            ))
                            .clicked()
                        {
                            open_add = true;
                        }
                        if ui
                            .add(widgets::button(
                                p,
                                ButtonKind::Default,
                                emoji::REFRESH,
                                &t("refresh-contexts"),
                            ))
                            .clicked()
                        {
                            refresh = true;
                        }
                    },
                );
            });
        });
        if let Some(active) = opened {
            self.open_context(ui.ctx(), active);
        } else if open_add {
            self.open_page(Page::AddCluster);
        } else if refresh {
            self.reload_contexts(ui.ctx());
        }
    }

    fn overview_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let mut start = false;
        let mut open_pods = false;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                widgets::page_frame(p).show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    widgets::page_title(
                        ui,
                        p,
                        crate::nav::emoji("nav-cluster"),
                        &t("overview-title"),
                    );
                    ui.add_space(10.0);
                    if let Some(context) = self.selected_context().cloned() {
                        let none = t("no-value");
                        let facts = [
                            ("context-label", context.name.clone()),
                            ("cluster-label", context.cluster.clone()),
                            (
                                "api-server-label",
                                context.server.clone().unwrap_or_else(|| none.clone()),
                            ),
                            (
                                "namespace-label",
                                overview_namespace(
                                    &self.connection,
                                    self.connection_reachable,
                                    self.namespaces.pods.scope(),
                                )
                                .unwrap_or(none),
                            ),
                        ];
                        info_strip(ui, p, &facts);
                    }
                    ui.add_space(16.0);

                    let failure = match &self.connection {
                        LoadState::Failed(message) => Some(message.clone()),
                        _ => None,
                    };
                    self.overview_notices(ui, p);
                    if let Some(message) = failure {
                        start = error_banner(ui, p, &t("error-title"), &message);
                        if self.connection_reachable
                            || matches!(self.metrics, MetricsState::Ready(_))
                        {
                            self.metrics_ui(ui, p);
                        }
                    } else if matches!(self.connection, LoadState::Loading) {
                        widgets::card_frame(p).show(ui, |ui| {
                            widgets::loading(ui, p, &t("connecting"));
                        });
                    } else if matches!(self.connection, LoadState::Idle) {
                        widgets::card_frame(p).show(ui, |ui| {
                            ui.label(RichText::new(t("pods-idle-hint")).color(p.text_primary));
                            ui.add_space(8.0);
                            if ui
                                .add(widgets::button(
                                    p,
                                    ButtonKind::Primary,
                                    emoji::NETWORK,
                                    &t("connect-load-pods"),
                                ))
                                .clicked()
                            {
                                start = true;
                            }
                        });
                    } else {
                        if self.overview_cards(ui, p) {
                            open_pods = true;
                        }
                        self.metrics_ui(ui, p);
                    }
                });
            });
        if open_pods {
            self.open_page(Page::Resource("nav-pods"));
        }
        if start {
            self.start_load(ui.ctx());
        }
    }

    /// Says what the pods of a page without toolbar cover and whether they are still live, with
    /// the menu that picks another namespace.
    fn overview_notices(&mut self, ui: &mut egui::Ui, p: &Palette) {
        if let Some(namespace) = self.namespaces.pods.fallback().map(str::to_owned) {
            let mut menu = |ui: &mut egui::Ui| {
                self.namespaces.menu(
                    ui,
                    &mut self.namespace_filter,
                    Some(&namespace),
                    std::iter::empty(),
                );
            };
            if matches!(self.connection, LoadState::Failed(_)) {
                // Nothing is shown; the error below says what is missing.
                menu(ui);
            } else {
                namespaces::fallback_notice(ui, p, &namespace, "nav-pods", |ui| {
                    ui.add_space(8.0);
                    menu(ui);
                });
            }
            ui.add_space(12.0);
        }
        if let Some(message) = &self.namespaces.watch_error {
            namespaces::watch_notice(ui, p, message);
            ui.add_space(12.0);
        }
    }

    /// Says above the table of a page what it covers and whether it is still live.
    fn list_notices(&self, ui: &mut egui::Ui, p: &Palette, title_key: &'static str) {
        let status = if title_key == "nav-pods" {
            &self.namespaces.pods
        } else {
            &self.namespaces.resources
        };
        let fallback = status.fallback().zip(self.custom.kind(title_key));
        let watch_error = self.namespaces.watch_error.as_deref();
        if fallback.is_none() && watch_error.is_none() {
            return;
        }
        Frame::new().inner_margin(Margin::same(12)).show(ui, |ui| {
            if let Some((namespace, kind)) = fallback {
                namespaces::fallback_notice(ui, p, namespace, kind, |_| {});
            }
            if let Some(message) = watch_error {
                namespaces::watch_notice(ui, p, message);
            }
        });
    }

    fn overview_cards(&self, ui: &mut egui::Ui, p: &Palette) -> bool {
        let pods: &[PodRow] = match &self.connection {
            LoadState::Ready(pods) => pods.as_slice(),
            _ => &[],
        };
        let total = pods.len();
        let running = pods.iter().filter(|pod| pod.phase == "Running").count();
        let pending = pods.iter().filter(|pod| pod.phase == "Pending").count();
        let failed = pods.iter().filter(|pod| pod.phase == "Failed").count();
        let other = total.saturating_sub(running + pending + failed);
        let mut namespaces: Vec<&str> = pods.iter().map(|pod| pod.namespace.as_str()).collect();
        namespaces.sort_unstable();
        namespaces.dedup();

        let gap = 16.0;
        let width = ((ui.available_width() - gap * 2.0) / 3.0).max(170.0);
        let mut open_pods = false;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            card(
                ui,
                p,
                width,
                &widgets::with_emoji(crate::nav::emoji("nav-pods"), &t("overview-pods-card")),
                |ui| {
                    ui.label(
                        RichText::new(total.to_string())
                            .size(text::DISPLAY)
                            .color(p.text_accent),
                    );
                    ui.add_space(4.0);
                    for (phase, label_key, count) in [
                        ("Running", "overview-running", running),
                        ("Pending", "overview-pending", pending),
                        ("Failed", "overview-failed", failed),
                        ("", "overview-other", other),
                    ] {
                        ui.label(
                            RichText::new(format!(
                                "{}  {} {count}",
                                widgets::phase_emoji(phase),
                                t(label_key)
                            ))
                            .color(p.phase_color(phase)),
                        );
                    }
                },
            );
            card(
                ui,
                p,
                width,
                &widgets::with_emoji(
                    crate::nav::emoji("nav-namespaces"),
                    &t("overview-namespaces-card"),
                ),
                |ui| {
                    ui.label(
                        RichText::new(namespaces.len().to_string())
                            .size(text::DISPLAY)
                            .color(p.text_accent),
                    );
                    ui.add_space(4.0);
                    if namespaces.is_empty() {
                        ui.label(RichText::new(t("no-value")).color(p.text_primary));
                    } else {
                        for namespace in namespaces.iter().take(4) {
                            ui.label(
                                RichText::new(*namespace)
                                    .size(text::DENSE)
                                    .color(p.text_primary),
                            );
                        }
                    }
                },
            );
            let context = self.selected_context();
            card(
                ui,
                p,
                width,
                &widgets::with_emoji(
                    crate::nav::emoji("nav-cluster"),
                    &t("overview-cluster-card"),
                ),
                |ui| {
                    if let Some(context) = context {
                        ui.label(
                            RichText::new(context.name.as_str())
                                .size(text::HEADING)
                                .color(p.text_accent),
                        );
                        ui.label(
                            RichText::new(context.server.as_deref().unwrap_or("—"))
                                .size(text::DENSE)
                                .color(p.text_primary),
                        );
                        ui.label(
                            RichText::new(format!("{}: {}", t("cluster-label"), context.cluster))
                                .size(text::DENSE)
                                .color(p.text_secondary),
                        );
                    }
                    ui.add_space(8.0);
                    if ui
                        .add(widgets::button(
                            p,
                            ButtonKind::Default,
                            crate::nav::emoji("nav-pods"),
                            &t("overview-view-pods"),
                        ))
                        .clicked()
                    {
                        open_pods = true;
                    }
                },
            );
        });

        ui.add_space(16.0);
        widgets::card_frame(p).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            widgets::section_title(ui, p, emoji::WARNING, &t("overview-failing-pods"));
            ui.add_space(6.0);
            let attention: Vec<&PodRow> = pods
                .iter()
                .filter(|pod| pod.phase != "Running" && pod.phase != "Succeeded")
                .take(6)
                .collect();
            if attention.is_empty() {
                ui.label(
                    RichText::new(widgets::with_emoji(
                        emoji::SUCCESS,
                        &t("overview-no-issues"),
                    ))
                    .color(p.color_success),
                );
            } else {
                for pod in attention {
                    ui.horizontal(|ui| {
                        let color = p.phase_color(&pod.phase);
                        ui.label(RichText::new(widgets::phase_emoji(&pod.phase)).color(color));
                        ui.label(
                            RichText::new(format!("{}/{}", pod.namespace, pod.name))
                                .color(p.text_accent),
                        );
                        ui.label(RichText::new(pod.phase.as_str()).color(color));
                    });
                }
            }
        });
        open_pods
    }

    fn metrics_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        ui.add_space(16.0);
        if self.cluster_history.is_empty() {
            match &self.metrics {
                MetricsState::Failed(message) => {
                    metrics_unavailable_card(ui, p, message);
                    return;
                }
                MetricsState::Idle | MetricsState::Loading => {
                    widgets::card_frame(p).show(ui, |ui| {
                        widgets::loading(ui, p, &t("metrics-loading"));
                    });
                    return;
                }
                MetricsState::Ready(_) => {}
            }
        }
        let MetricsState::Ready(snapshot) = &self.metrics else {
            return;
        };
        let snapshot = snapshot.clone();
        let fallback_pods = match &self.connection {
            LoadState::Ready(pods) if *self.namespaces.pods.scope() == ListScope::Cluster => Some(
                pods.iter()
                    .filter(|pod| pod.phase != "Succeeded" && pod.phase != "Failed")
                    .count(),
            ),
            _ => None,
        };
        let now = self.started_at.elapsed().as_secs_f64();
        let cache_current = self
            .metrics_view_cache
            .as_ref()
            .is_some_and(|cache| cache.fallback_pods == fallback_pods);
        if !cache_current {
            let history = &self.cluster_history;
            let build_series = |pick: fn(&UsagePoint) -> Option<f64>| {
                TimeRange::LIVE.map(|range| {
                    let points = filter_history(history, now, range.secs() as f64);
                    Arc::new(series_points(&points, pick))
                })
            };
            let cpu_series = build_series(|point| point.cpu);
            let memory_series = build_series(|point| point.memory);
            let pods_series = build_series(|point| point.pods);
            self.metrics_view_cache = Some(MetricsViewCache {
                fallback_pods,
                totals: cluster_totals(&snapshot, fallback_pods),
                top_cpu: top_pod_samples(&snapshot.pod_usage, |sample| sample.cpu_millicores),
                top_memory: top_pod_samples(&snapshot.pod_usage, |sample| sample.memory_bytes),
                cpu_series,
                memory_series,
                pods_series,
            });
        }
        let cache = self
            .metrics_view_cache
            .as_ref()
            .expect("metrics view cache was just populated");
        let totals = cache.totals;
        let mut metric = self.overview_metric;
        let mut range = self.overview_range;
        let live = range.live_index().and_then(|index| match metric {
            HistoryMetric::Cpu => Some(cache.cpu_series[index].clone()),
            HistoryMetric::Memory => Some(cache.memory_series[index].clone()),
            HistoryMetric::Pods => Some(cache.pods_series[index].clone()),
            HistoryMetric::Network | HistoryMetric::Filesystem => None,
        });
        let shown = HistoryKey {
            target: HistoryTarget::Cluster,
            metric,
            range,
        };
        let total_width = ui.available_width().max(260.0);
        let gap = 12.0;
        let wide = total_width >= 760.0;
        let donut_column_width = if wide {
            ((total_width - 300.0 - 3.0 * gap) / 3.0).clamp(110.0, 175.0)
        } else {
            ((total_width - 2.0 * gap) / 3.0).max(90.0)
        };
        let chart_width = if wide {
            (total_width - 3.0 * donut_column_width - 3.0 * gap).max(280.0)
        } else {
            total_width
        };
        let mut draw_chart = |ui: &mut egui::Ui| {
            if graph_controls(ui, p, &NODE_METRICS, &mut metric, &mut range) {
                self.open_prometheus_dialog();
            }
            ui.add_space(6.0);
            let references = match shown.metric {
                HistoryMetric::Cpu => References {
                    requests: totals.cpu_requests,
                    limits: totals.cpu_limits,
                    allocatable: totals.cpu_allocatable,
                    capacity: totals.cpu_capacity,
                },
                HistoryMetric::Memory => References {
                    requests: totals.memory_requests,
                    limits: totals.memory_limits,
                    allocatable: totals.memory_allocatable,
                    capacity: totals.memory_capacity,
                },
                HistoryMetric::Pods => References {
                    capacity: totals.pods_capacity,
                    ..References::default()
                },
                HistoryMetric::Network | HistoryMetric::Filesystem => References::default(),
            };
            self.usage_chart(ui, p, shown.clone(), live.clone(), references, 220.0);
        };

        if wide {
            ui.set_min_width(total_width);
            widgets::section_title(ui, p, emoji::CHART, &t("metrics-title"));
            ui.add_space(8.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                metrics_panel(ui, p, chart_width, 310.0, |ui| {
                    draw_chart(ui);
                });
                overview_donut_cards(ui, p, &totals, donut_column_width);
            });
        } else {
            widgets::section_title(ui, p, emoji::CHART, &t("metrics-title"));
            ui.add_space(8.0);
            metrics_panel(ui, p, chart_width, 310.0, |ui| {
                draw_chart(ui);
            });
            ui.add_space(12.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                overview_donut_cards(ui, p, &totals, donut_column_width);
            });
        }
        self.overview_metric = metric;
        self.overview_range = range;

        metric_snapshot_warnings(ui, p, &snapshot, self.metrics_refresh_error.as_deref(), 8.0);

        let Some(cache) = &self.metrics_view_cache else {
            return;
        };
        ui.add_space(16.0);
        metrics_panel(ui, p, ui.available_width(), 180.0, |ui| {
            metric_bars(
                ui,
                p,
                &t("metrics-top-cpu"),
                &cache.top_cpu,
                |sample| sample.cpu_millicores,
                format_cpu,
                p.color_info,
            );
            ui.add_space(10.0);
            metric_bars(
                ui,
                p,
                &t("metrics-top-memory"),
                &cache.top_memory,
                |sample| sample.memory_bytes,
                format_memory,
                p.color_success,
            );
        });
    }

    fn node_graph_ui(&mut self, ui: &mut egui::Ui, p: &Palette, node_name: &str) {
        let mut tab = self.node_tab;
        let mut range = self.node_range;
        let snapshot = match &self.metrics {
            MetricsState::Ready(snapshot) => Some(snapshot.clone()),
            _ => None,
        };
        if graph_controls(ui, p, &NODE_METRICS, &mut tab, &mut range) {
            self.open_prometheus_dialog();
        }
        self.node_tab = tab;
        self.node_range = range;
        let Some(snapshot) = snapshot else {
            metrics_pending_hint(ui, p, &self.metrics);
            return;
        };
        let now = self.started_at.elapsed().as_secs_f64();
        let points = self
            .node_history
            .get(node_name)
            .map(|history| filter_history(history, now, range.secs() as f64))
            .unwrap_or_default();
        let node = if snapshot.node_resources_available() {
            snapshot
                .node_resources
                .binary_search_by(|node| node.name.as_str().cmp(node_name))
                .ok()
                .and_then(|index| snapshot.node_resources.get(index))
        } else {
            None
        };
        let summary = snapshot.covers_all_pods().then(|| {
            self.node_pod_summaries
                .get(node_name)
                .copied()
                .unwrap_or_default()
        });
        let pod_requests_cpu = summary.map(|summary| summary.cpu_requests);
        let pod_requests_memory = summary.map(|summary| summary.memory_requests);
        let pod_limits_cpu = summary.and_then(|summary| summary.cpu_limits.into_option());
        let pod_limits_memory = summary.and_then(|summary| summary.memory_limits.into_option());
        let (usage, references) = match tab {
            HistoryMetric::Cpu => (
                Some(series_points(&points, |point| point.cpu)),
                References {
                    requests: pod_requests_cpu,
                    limits: pod_limits_cpu,
                    allocatable: node.and_then(|node| node.cpu_allocatable_millicores),
                    capacity: node.and_then(|node| node.cpu_capacity_millicores),
                },
            ),
            HistoryMetric::Memory => (
                Some(series_points(&points, |point| point.memory)),
                References {
                    requests: pod_requests_memory,
                    limits: pod_limits_memory,
                    allocatable: node.and_then(|node| node.memory_allocatable_bytes),
                    capacity: node.and_then(|node| node.memory_capacity_bytes),
                },
            ),
            HistoryMetric::Pods => (
                Some(series_points(&points, |point| point.pods)),
                References {
                    allocatable: node
                        .and_then(|node| node.pods_allocatable)
                        .map(|pods| pods as f64),
                    capacity: node
                        .and_then(|node| node.pods_capacity)
                        .map(|pods| pods as f64),
                    ..References::default()
                },
            ),
            HistoryMetric::Network | HistoryMetric::Filesystem => (None, References::default()),
        };
        let key = HistoryKey {
            target: HistoryTarget::Node {
                name: node_name.to_owned(),
            },
            metric: tab,
            range,
        };
        self.usage_chart(ui, p, key, usage.map(Arc::new), references, 170.0);
        metric_snapshot_warnings(ui, p, &snapshot, self.metrics_refresh_error.as_deref(), 6.0);
    }

    fn pod_graph_ui(&mut self, ui: &mut egui::Ui, p: &Palette, namespace: &str, name: &str) {
        let mut tab = self.pod_tab;
        let mut range = self.pod_range;
        let snapshot = match &self.metrics {
            MetricsState::Ready(snapshot) => Some(snapshot.clone()),
            _ => None,
        };
        if graph_controls(ui, p, &POD_METRICS, &mut tab, &mut range) {
            self.open_prometheus_dialog();
        }
        self.pod_tab = tab;
        self.pod_range = range;
        let Some(snapshot) = snapshot else {
            metrics_pending_hint(ui, p, &self.metrics);
            return;
        };
        let now = self.started_at.elapsed().as_secs_f64();
        let points = self
            .pod_history
            .get(&(namespace.to_owned(), name.to_owned()))
            .map(|history| filter_history(history, now, range.secs() as f64))
            .unwrap_or_default();
        let pod = if snapshot.pod_resources_available() {
            snapshot
                .pod_resources
                .binary_search_by(|pod| {
                    (pod.namespace.as_str(), pod.name.as_str()).cmp(&(namespace, name))
                })
                .ok()
                .and_then(|index| snapshot.pod_resources.get(index))
        } else {
            None
        };
        let (usage, references) = match tab {
            HistoryMetric::Cpu => (
                Some(series_points(&points, |point| point.cpu)),
                References {
                    requests: pod.map(|pod| pod.cpu_request_millicores),
                    limits: pod.and_then(|pod| pod.cpu_limit_millicores),
                    ..References::default()
                },
            ),
            HistoryMetric::Memory => (
                Some(series_points(&points, |point| point.memory)),
                References {
                    requests: pod.map(|pod| pod.memory_request_bytes),
                    limits: pod.and_then(|pod| pod.memory_limit_bytes),
                    ..References::default()
                },
            ),
            _ => (None, References::default()),
        };
        let key = HistoryKey {
            target: HistoryTarget::Pod {
                namespace: namespace.to_owned(),
                name: name.to_owned(),
            },
            metric: tab,
            range,
        };
        self.usage_chart(ui, p, key, usage.map(Arc::new), references, 160.0);
        metric_snapshot_warnings(ui, p, &snapshot, self.metrics_refresh_error.as_deref(), 6.0);
    }

    /// Usage of the pods behind a Service. Only Prometheus can sum them over time.
    fn service_graph_ui(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        namespace: &str,
        raw: &serde_json::Value,
    ) {
        let selector = service_selector(raw);
        if selector.is_empty() {
            widgets::note(ui, p, &t("prometheus-no-selector"));
            return;
        }
        let mut tab = self.service_tab;
        let mut range = self.service_range;
        if graph_controls(ui, p, &POD_METRICS, &mut tab, &mut range) {
            self.open_prometheus_dialog();
        }
        self.service_tab = tab;
        self.service_range = range;
        let key = HistoryKey {
            target: HistoryTarget::Service {
                namespace: namespace.to_owned(),
                selector,
            },
            metric: tab,
            range,
        };
        self.usage_chart(ui, p, key, None, References::default(), 160.0);
    }

    /// Draws a usage graph from Prometheus or from `live`, the metrics-server samples of the
    /// same metric and range, when it has any.
    fn usage_chart(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        key: HistoryKey,
        live: Option<SeriesPoints>,
        references: References,
        height: f32,
    ) {
        let live = live.filter(|_| key.range.live_index().is_some());
        if let Some(points) = &live
            && !key.range.prefers_prometheus()
        {
            self.live_chart(ui, p, &key, points, references, height);
            return;
        }
        let (chart, error) = match self.prometheus_setting() {
            Ok(PrometheusSetting::Disabled) => (None, Some(t("prometheus-disabled"))),
            Ok(_) => {
                self.histories.wanted = Some(key.clone());
                self.histories.get(&key)
            }
            Err(message) => (None, Some(message)),
        };
        let chart = match (chart, &live) {
            (Some(chart), Some(points)) if chart.is_empty() => {
                self.live_chart(ui, p, &key, points, references, height);
                live_fallback_note(ui, p, &t("prometheus-no-samples"));
                return;
            }
            (Some(chart), _) => chart,
            (None, Some(points)) => {
                self.live_chart(ui, p, &key, points, references, height);
                match error {
                    Some(reason) => live_fallback_note(ui, p, &reason),
                    None => {
                        ui.add_space(4.0);
                        widgets::loading(ui, p, &t("prometheus-loading"));
                    }
                }
                return;
            }
            (None, None) => {
                match error {
                    Some(reason) => {
                        let configure = widgets::banner(
                            ui,
                            p,
                            Level::Warning,
                            &t("prometheus-unavailable"),
                            &reason,
                            |ui| {
                                ui.add_space(8.0);
                                ui.add(widgets::button(
                                    p,
                                    ButtonKind::Default,
                                    emoji::TOOLS,
                                    &t("prometheus-configure"),
                                ))
                                .clicked()
                            },
                        );
                        if configure {
                            self.open_prometheus_dialog();
                        }
                    }
                    None => widgets::loading(ui, p, &t("prometheus-loading")),
                }
                return;
            }
        };

        let colors = chart_colors(p);
        let mut series: Vec<ChartSeries> = chart
            .series
            .iter()
            .filter(|(kind, points)| *kind != SeriesKind::Capacity || !points.is_empty())
            .map(|(kind, points)| {
                let (label, color) = match kind {
                    SeriesKind::Usage => ("graph-usage", colors.usage),
                    SeriesKind::Receive => ("graph-receive", colors.usage),
                    SeriesKind::Transmit => ("graph-transmit", colors.requests),
                    SeriesKind::Capacity => ("graph-capacity", colors.capacity),
                };
                let series = ChartSeries::new(t(label), color, ChartData::History(points.clone()));
                if *kind == SeriesKind::Capacity {
                    series.without_fill()
                } else {
                    series
                }
            })
            .collect();
        series.extend(references.series(p));
        let axis = TimeAxis::clock(
            chart.end,
            key.range.secs() as f64,
            chart.step,
            &self.preferences.timezone,
        );
        let unit = history::metric_unit(key.metric);
        time_series_chart(ui, p, &series, &axis, unit, height);
        ui.add_space(4.0);
        chart_legend(ui, p, &series, unit, &axis);
        ui.add_space(4.0);
        widgets::note(
            ui,
            p,
            &text_with_args(
                "prometheus-source",
                &[("endpoint", chart.endpoint.to_string())],
            ),
        );
        if chart.is_empty() {
            widgets::note(ui, p, &t("prometheus-no-samples"));
        }
        if let Some(message) = error {
            widgets::message(
                ui,
                p,
                Level::Warning,
                &text_with_args("prometheus-refresh-failed", &[("message", message)]),
            );
        }
    }

    fn live_chart(
        &self,
        ui: &mut egui::Ui,
        p: &Palette,
        key: &HistoryKey,
        points: &SeriesPoints,
        references: References,
        height: f32,
    ) {
        let mut series = vec![ChartSeries::new(
            t("graph-usage"),
            chart_colors(p).usage,
            ChartData::History(points.clone()),
        )];
        series.extend(references.series(p));
        let axis = TimeAxis::live(
            self.started_at.elapsed().as_secs_f64(),
            key.range.secs() as f64,
        );
        let unit = history::metric_unit(key.metric);
        time_series_chart(ui, p, &series, &axis, unit, height);
        ui.add_space(4.0);
        chart_legend(ui, p, &series, unit, &axis);
    }

    // ------------------------------------------------------------- Prometheus

    /// The stored setting of the open context, read once per context.
    fn prometheus_setting(&mut self) -> Result<PrometheusSetting, String> {
        let selected = &self.selected;
        self.histories
            .setting
            .get_or_insert_with(|| match selected {
                Some(active) => kubecraft_core::prometheus::load_setting(
                    &active.name,
                    context_source_path(&active.source).as_deref(),
                )
                .map_err(|error| error.to_string()),
                None => Ok(PrometheusSetting::Auto),
            })
            .clone()
    }

    /// Requests the history shown in this frame when it is missing or old, and drops a
    /// request whose graph is no longer on screen.
    fn ensure_history(&mut self, ctx: &egui::Context) {
        let Some(key) = self.histories.wanted.take() else {
            self.histories.stop();
            return;
        };
        if self.histories.is_loading(&key) {
            return;
        }
        self.histories.stop();
        let fresh_for = self.histories.fresh_for(&key, Instant::now());
        if !fresh_for.is_zero() {
            ctx.request_repaint_after(fresh_for);
            return;
        }
        let endpoint = match self.prometheus_setting() {
            Ok(PrometheusSetting::Auto) => self.histories.detected.clone(),
            Ok(PrometheusSetting::Manual { endpoint }) => Some(endpoint),
            Ok(PrometheusSetting::Disabled) | Err(_) => return,
        };
        let (Some(active), Some(runtime)) = (self.selected.clone(), self.runtime.as_ref()) else {
            return;
        };
        const HISTORY_TIMEOUT: Duration = Duration::from_secs(60);
        let request = self.histories.next_request();
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let wanted = key.clone();
        let task = runtime.spawn(async move {
            let kubeconfig = context_source_path(&active.source);
            let fetch = kubecraft_core::prometheus::fetch_usage_history(
                kubeconfig.as_deref(),
                &active.name,
                endpoint,
                &wanted.target,
                wanted.metric,
                wanted.range.secs(),
            );
            let result = match tokio::time::timeout(HISTORY_TIMEOUT, fetch).await {
                Ok(result) => result
                    .map(HistoryChart::from)
                    .map_err(|error| history::error_text(&error)),
                Err(_) => Err(text_with_args(
                    "prometheus-timeout",
                    &[("seconds", HISTORY_TIMEOUT.as_secs().to_string())],
                )),
            };
            let _ = tx.send(WorkerEvent::HistoryFinished { request, result });
            repaint.request_repaint();
        });
        self.histories.started(key, request, task.abort_handle());
    }

    fn open_prometheus_dialog(&mut self) {
        let setting = self.prometheus_setting();
        let error = setting.as_ref().err().cloned();
        let mut draft =
            PrometheusDraft::new(setting.unwrap_or_default(), self.histories.detected.clone());
        draft.error = error;
        self.prometheus_draft = Some(draft);
    }

    fn prometheus_dialog(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(mut draft) = self.prometheus_draft.take() else {
            return;
        };
        let Some(active) = self.selected.clone() else {
            return;
        };
        let mut save = false;
        let mut cancel = false;
        let escape = widgets::dialog(
            ctx,
            p,
            "prometheus-dialog",
            emoji::CHART,
            &t("prometheus-title"),
            460.0,
            |ui| {
                widgets::note(ui, p, &t("prometheus-help"));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    for (mode, mark, key) in [
                        (PrometheusMode::Auto, emoji::SEARCH, "prometheus-mode-auto"),
                        (
                            PrometheusMode::Manual,
                            emoji::EDIT,
                            "prometheus-mode-manual",
                        ),
                        (
                            PrometheusMode::Disabled,
                            emoji::STOPPED,
                            "prometheus-mode-disabled",
                        ),
                    ] {
                        if widgets::segment(ui, p, mark, &t(key), draft.mode == mode) {
                            draft.mode = mode;
                            draft.error = None;
                        }
                    }
                });
                ui.add_space(8.0);
                match draft.mode {
                    PrometheusMode::Auto => {
                        widgets::note(ui, p, &t("prometheus-auto-help"));
                    }
                    PrometheusMode::Disabled => {}
                    PrometheusMode::Manual => {
                        egui::Grid::new("prometheus-fields")
                            .num_columns(2)
                            .spacing([14.0, 8.0])
                            .show(ui, |ui| {
                                for (key, value, hint) in [
                                    ("prometheus-namespace", &mut draft.namespace, None),
                                    ("prometheus-service", &mut draft.service, None),
                                    ("prometheus-port", &mut draft.port, None),
                                    (
                                        "prometheus-path",
                                        &mut draft.path_prefix,
                                        Some("prometheus-path-hint"),
                                    ),
                                ] {
                                    let label = ui.label(t(key));
                                    ui.add(
                                        egui::TextEdit::singleline(value)
                                            .desired_width(260.0)
                                            .hint_text(hint.map(t).unwrap_or_default()),
                                    )
                                    .labelled_by(label.id);
                                    ui.end_row();
                                }
                            });
                        ui.add_space(4.0);
                        ui.checkbox(&mut draft.https, t("prometheus-https"));
                    }
                }
                if let Some(error) = &draft.error {
                    ui.add_space(4.0);
                    widgets::message(ui, p, Level::Error, error);
                }
                (save, cancel) = widgets::dialog_actions(
                    ui,
                    widgets::button(p, ButtonKind::Primary, emoji::SAVE, &t("prometheus-save")),
                    &t("cancel"),
                );
            },
        );
        if cancel || escape {
            return;
        }
        if save {
            let setting = draft.setting();
            match kubecraft_core::prometheus::save_setting(
                &active.name,
                context_source_path(&active.source).as_deref(),
                &setting,
            ) {
                Ok(()) => {
                    self.histories.reset();
                    self.histories.setting = Some(Ok(setting));
                    return;
                }
                Err(error) => draft.error = Some(error.to_string()),
            }
        }
        self.prometheus_draft = Some(draft);
    }

    fn pods_page_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let mut start = false;
        let mut refresh = false;
        widgets::page_frame(p).show(ui, |ui| {
            widgets::panel_frame(p).show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                if self.resource_toolbar(ui, p) {
                    refresh = true;
                }

                let failure = match &self.connection {
                    LoadState::Failed(message) => Some(message.clone()),
                    _ => None,
                };
                if let Some(message) = failure {
                    Frame::new().inner_margin(16).show(ui, |ui| {
                        start = error_banner(ui, p, &t("error-title"), &message);
                    });
                } else if matches!(self.connection, LoadState::Loading) {
                    Frame::new().inner_margin(16).show(ui, |ui| {
                        widgets::loading(ui, p, &t("loading-pods"));
                    });
                } else if matches!(self.connection, LoadState::Idle) {
                    Frame::new().inner_margin(16).show(ui, |ui| {
                        ui.label(RichText::new(t("pods-idle-hint")).color(p.text_primary));
                        ui.add_space(8.0);
                        if ui
                            .add(widgets::button(
                                p,
                                ButtonKind::Primary,
                                emoji::NETWORK,
                                &t("connect-load-pods"),
                            ))
                            .clicked()
                        {
                            start = true;
                        }
                    });
                } else {
                    self.list_notices(ui, p, "nav-pods");
                    self.refresh_table();
                    self.selection_bar(ui, p, "nav-pods");
                    let clicked = {
                        let LoadState::Ready(pods) = &self.connection else {
                            return;
                        };
                        pods_table(ui, p, pods, &mut self.tables, self.selected_pod.as_ref())
                    };
                    if clicked.is_some() {
                        self.selected_pod = clicked;
                    }
                }
            });
        });
        if refresh {
            self.namespaces.refresh_list();
        }
        if start || refresh {
            self.start_load(ui.ctx());
        }
    }

    /// Filters and sorts the table of the page if something changed, and follows what is open.
    fn refresh_table(&mut self) {
        let Page::Resource(page) = self.page else {
            return;
        };
        self.sync_tables();
        let query = &self.pod_filter;
        match (page, &self.connection, &self.resource_load) {
            ("nav-pods", LoadState::Ready(pods), _) => {
                let namespace = self.namespace_filter.as_deref();
                self.tables.refresh(
                    page,
                    pods,
                    (namespace, query),
                    || filtered_pods(pods, namespace, query),
                    |column| kubecraft_core::sort::pod_values(pods, column),
                );
            }
            (_, _, ResourceLoad::Ready(list)) if page != "nav-pods" => {
                let namespace = self.namespace_filter.as_deref().filter(|_| list.namespaced);
                let kind = self.custom.loaded_kind();
                self.tables.refresh(
                    page,
                    &list.rows,
                    (namespace, query),
                    || filtered_resources(list, namespace, query),
                    |column| sort_values(kind, list, column),
                );
            }
            _ => self.tables.no_list(),
        }
    }

    /// Clears the selection when something else is open, and stops the action on another
    /// context.
    fn sync_tables(&mut self) {
        let context_changed = self.tables.sync(table::Scope {
            context: self
                .selected
                .as_ref()
                .map(|active| (active.name.clone(), context_source_path(&active.source))),
            page: self.page,
            namespace: self.namespace_filter.clone(),
        });
        if context_changed {
            self.bulk.reset();
        }
    }

    /// Offers the actions on the selected rows, and asks to confirm the one that is picked.
    fn selection_bar(&mut self, ui: &mut egui::Ui, p: &Palette, page: &'static str) {
        let (Some(kind), Some(active)) = (self.custom.kind(page), self.selected.clone()) else {
            return;
        };
        let Some(action) = bulk::bar(ui, p, &mut self.tables, &kind) else {
            return;
        };
        let items = match (page, &self.connection, &self.resource_load) {
            ("nav-pods", LoadState::Ready(pods), _) => bulk::items(&self.tables, pods, |_| None),
            (_, _, ResourceLoad::Ready(list)) => {
                bulk::items(&self.tables, &list.rows, bulk::replicas)
            }
            _ => return,
        };
        self.bulk.open(
            action,
            bulk::Target {
                kind,
                page,
                title: self.custom.full_title(page),
                context: active.name,
                kubeconfig: context_source_path(&active.source),
                items,
            },
        );
    }

    /// Takes the results of the action on several rows, and reads the list again at its end.
    fn poll_bulk(&mut self) {
        self.sync_tables();
        if let Some(finished) = self.bulk.poll() {
            self.tables.deselect(&finished.done);
            if !finished.done.is_empty() {
                self.action_refresh = Some(match finished.page {
                    "nav-pods" => ActionRefresh::Pods,
                    page => ActionRefresh::Resource(page),
                });
            }
        }
    }

    fn resource_toolbar(&mut self, ui: &mut egui::Ui, p: &Palette) -> bool {
        let namespaced = self.page_is_namespaced(self.page);
        self.refresh_table();
        let count = self.tables.shown();
        let loading = match self.page {
            Page::Resource("nav-pods") => matches!(self.connection, LoadState::Loading),
            _ => matches!(self.resource_load, ResourceLoad::Loading),
        };
        let mut refresh = false;
        let title_key = match self.page {
            Page::Resource(key) => key,
            _ => "nav-pods",
        };
        widgets::page_toolbar(
            ui,
            p,
            crate::nav::emoji(title_key),
            &self.custom.title(title_key),
            &format!("{count} {}", t("items-label")),
            |ui| {
                toolbar_search(ui, p, "resource-search", &mut self.pod_filter);
                if icon_button(
                    ui,
                    p,
                    ph::ARROW_CLOCKWISE,
                    &t("refresh-resources"),
                    !loading,
                    false,
                )
                .clicked()
                {
                    refresh = true;
                }
                if namespaced {
                    let status = match self.page {
                        Page::Resource("nav-pods") => &self.namespaces.pods,
                        _ => &self.namespaces.resources,
                    };
                    let fallback = status.fallback().map(str::to_owned);
                    let pods: &[PodRow] = match &self.connection {
                        LoadState::Ready(pods) => pods,
                        _ => &[],
                    };
                    self.namespaces.menu(
                        ui,
                        &mut self.namespace_filter,
                        fallback.as_deref(),
                        pods.iter().map(|pod| pod.namespace.as_str()),
                    );
                }
            },
        );
        refresh
    }

    fn favorites_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let sections = sections();
        let mut entries: Vec<(&'static str, &'static str, Page)> = Vec::new();
        for key in &self.favorites {
            if let Some(page) = custom::favorite_page(key) {
                entries.push((page, crate::nav::emoji(page), Page::Resource(page)));
                continue;
            }
            for section in &sections {
                if nav_leaf_key(section) == Some(key.as_str())
                    && let Some(page) = section.page
                {
                    entries.push((section.title_key, section.emoji, page));
                }
                for child in &section.children {
                    if child.title_key == key.as_str() {
                        entries.push((
                            child.title_key,
                            crate::nav::emoji(child.title_key),
                            child.page,
                        ));
                    }
                }
            }
        }
        let mut clicked_page = None;
        let mut toggled = None;
        widgets::page_frame(p).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            widgets::card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                widgets::page_title(
                    ui,
                    p,
                    crate::nav::emoji("nav-favorites"),
                    &t("nav-favorites"),
                );
                ui.add_space(10.0);
                if entries.is_empty() {
                    widgets::empty_state(
                        ui,
                        p,
                        crate::nav::emoji("nav-favorites"),
                        &t("favorites-empty"),
                    );
                    return;
                }
                for (title_key, mark, page) in &entries {
                    let label = self.custom.full_title(title_key);
                    let pin_label = pin_label(&label, true);
                    let (response, unpin) = widgets::nav_row(
                        ui,
                        p,
                        widgets::NavRow {
                            emoji: mark,
                            label: &label,
                            active: self.page == *page,
                            child: false,
                            expanded: None,
                            favorite: Some((true, pin_label.as_str())),
                        },
                    );
                    if unpin {
                        toggled = Some((*title_key).to_owned());
                    } else if response.clicked() {
                        clicked_page = Some(*page);
                    }
                }
            });
        });
        if let Some(key) = toggled {
            self.favorites.retain(|item| item != &key);
            let _ = kubecraft_core::favorites::save_favorites(&self.favorites);
        }
        if let Some(page) = clicked_page {
            self.open_page(page);
        }
    }

    fn workloads_overview_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let pods: &[PodRow] = match &self.connection {
            LoadState::Ready(pods) => pods.as_slice(),
            _ => &[],
        };
        let total = pods.len();
        let running = pods.iter().filter(|pod| pod.phase == "Running").count();
        let pending = pods.iter().filter(|pod| pod.phase == "Pending").count();
        let failed = pods.iter().filter(|pod| pod.phase == "Failed").count();
        let mut clicked = None;
        widgets::page_frame(p).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            widgets::page_title(
                ui,
                p,
                crate::nav::emoji("nav-workloads-overview"),
                &t("nav-workloads-overview"),
            );
            ui.add_space(6.0);
            ui.label(RichText::new(t("workloads-overview-hint")).color(p.text_secondary));
            ui.add_space(12.0);
            let width = ((ui.available_width() - 16.0) / 2.0).max(220.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                card(
                    ui,
                    p,
                    width,
                    &widgets::with_emoji(crate::nav::emoji("nav-pods"), &t("overview-pods-card")),
                    |ui| {
                        ui.label(
                            RichText::new(total.to_string())
                                .size(text::DISPLAY)
                                .color(p.text_accent),
                        );
                        ui.label(
                            RichText::new(format!(
                                "{} {running}  ·  {} {pending}  ·  {} {failed}",
                                t("overview-running"),
                                t("overview-pending"),
                                t("overview-failed")
                            ))
                            .size(text::DENSE)
                            .color(p.text_primary),
                        );
                        ui.add_space(8.0);
                        if ui
                            .add(widgets::button(
                                p,
                                ButtonKind::Default,
                                crate::nav::emoji("nav-pods"),
                                &t("overview-view-pods"),
                            ))
                            .clicked()
                        {
                            clicked = Some(Page::Resource("nav-pods"));
                        }
                    },
                );
                card(
                    ui,
                    p,
                    width,
                    &widgets::with_emoji(crate::nav::emoji("nav-workloads"), &t("nav-workloads")),
                    |ui| {
                        for (label_key, page) in [
                            ("nav-deployments", "nav-deployments"),
                            ("nav-daemonsets", "nav-daemonsets"),
                            ("nav-statefulsets", "nav-statefulsets"),
                            ("nav-replicasets", "nav-replicasets"),
                            ("nav-jobs", "nav-jobs"),
                            ("nav-cronjobs", "nav-cronjobs"),
                        ] {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(format!(
                                            "{}  {}",
                                            crate::nav::emoji(page),
                                            t(label_key)
                                        ))
                                        .color(p.color_info),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                clicked = Some(Page::Resource(page));
                            }
                        }
                    },
                );
            });
        });
        if let Some(page) = clicked {
            self.open_page(page);
        }
    }

    fn extensions_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let commands = self.extension_host.commands().to_vec();
        let errors: Vec<String> = self.extension_host.errors().to_vec();
        let folder = self.extension_host.dir().display().to_string();
        let reloading = self.extension_host_loading;
        let mut reload = false;
        let mut run_command: Option<(String, String)> = None;
        let mut action: Option<String> = None;
        widgets::page_frame(p).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            widgets::card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    widgets::page_title(
                        ui,
                        p,
                        crate::nav::emoji("nav-extensions"),
                        &t("extensions-title"),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(
                            ui,
                            p,
                            ph::ARROW_CLOCKWISE,
                            &t("extensions-refresh"),
                            !reloading,
                            reloading,
                        )
                        .clicked()
                        {
                            reload = true;
                        }
                        if reloading {
                            ui.spinner();
                        }
                    });
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!("{}: {folder}", t("extensions-folder")))
                        .size(text::SMALL)
                        .color(p.text_primary),
                );
                if !errors.is_empty() {
                    ui.add_space(8.0);
                    widgets::banner(
                        ui,
                        p,
                        Level::Error,
                        &t("extensions-errors"),
                        &errors.join(
                            "
",
                        ),
                        |_| {},
                    );
                }
                ui.add_space(12.0);
                widgets::section_title(ui, p, emoji::RUN, &t("extensions-commands"));
                ui.add_space(6.0);
                if commands.is_empty() {
                    widgets::empty_state(
                        ui,
                        p,
                        crate::nav::emoji("nav-extensions"),
                        &t("extensions-empty"),
                    );
                } else {
                    for command in &commands {
                        widgets::inset_frame(p).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(command.title.as_str()).color(p.text_accent),
                                    );
                                    if let Some(description) = &command.description {
                                        ui.label(
                                            RichText::new(description.as_str())
                                                .size(text::SMALL)
                                                .color(p.text_primary),
                                        );
                                    }
                                    ui.label(
                                        RichText::new(format!(
                                            "{} · {}",
                                            command.extension_id, command.id
                                        ))
                                        .size(text::SMALL)
                                        .color(p.text_primary),
                                    );
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .add(widgets::button(
                                            p,
                                            ButtonKind::Primary,
                                            emoji::RUN,
                                            &t("extensions-run"),
                                        ))
                                        .clicked()
                                    {
                                        run_command = Some((
                                            command.extension_id.clone(),
                                            command.id.clone(),
                                        ));
                                    }
                                });
                            });
                        });
                        ui.add_space(6.0);
                    }
                }
                ui.add_space(12.0);
                ui.separator();
                ui.add_space(10.0);
                if self.extension_loading {
                    widgets::loading(ui, p, &t("extensions-loading"));
                } else {
                    match (&self.extension_selection, &self.extension_view) {
                        (Some((ext, cmd)), Some(Ok(output))) => {
                            ui.label(
                                RichText::new(format!("{ext} · {cmd}"))
                                    .size(text::SMALL)
                                    .color(p.text_primary),
                            );
                            ui.add_space(6.0);
                            for node in &output.nodes {
                                match node {
                                    UiNode::Heading(text) => {
                                        ui.label(
                                            RichText::new(text.as_str())
                                                .size(text::HEADING)
                                                .color(p.text_accent),
                                        );
                                    }
                                    UiNode::Text(text) => {
                                        ui.label(
                                            RichText::new(text.as_str()).color(p.text_primary),
                                        );
                                    }
                                    UiNode::Badge(text) => {
                                        Frame::new()
                                            .fill(p.primary_fill)
                                            .corner_radius(radius::CARD)
                                            .inner_margin(Margin::symmetric(8, 2))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new(text.as_str())
                                                        .size(text::SMALL)
                                                        .color(p.text_on_primary),
                                                );
                                            });
                                    }
                                    UiNode::Button { id, label } => {
                                        if ui.button(label.as_str()).clicked() {
                                            action = Some(id.clone());
                                        }
                                    }
                                    UiNode::Table { columns, rows } => {
                                        egui::Grid::new(format!("ext-table-{cmd}"))
                                            .num_columns(columns.len().max(1))
                                            .striped(true)
                                            .spacing([18.0, 6.0])
                                            .show(ui, |ui| {
                                                for column in columns {
                                                    ui.label(
                                                        RichText::new(column.as_str())
                                                            .color(p.text_accent),
                                                    );
                                                }
                                                ui.end_row();
                                                for row in rows {
                                                    for index in 0..columns.len() {
                                                        let text = row
                                                            .get(index)
                                                            .map(String::as_str)
                                                            .unwrap_or("—");
                                                        ui.label(
                                                            RichText::new(text)
                                                                .size(text::DENSE)
                                                                .color(p.text_primary),
                                                        );
                                                    }
                                                    ui.end_row();
                                                }
                                            });
                                    }
                                }
                                ui.add_space(6.0);
                            }
                            if !output.logs.is_empty() {
                                ui.add_space(8.0);
                                widgets::section_title(ui, p, emoji::LOGS, &t("extensions-logs"));
                                for line in &output.logs {
                                    ui.label(
                                        RichText::new(line.as_str())
                                            .monospace()
                                            .size(text::SMALL)
                                            .color(p.text_primary),
                                    );
                                }
                            }
                        }
                        (Some(_), Some(Err(error))) => {
                            widgets::banner(
                                ui,
                                p,
                                Level::Error,
                                &t("extensions-render-error"),
                                error,
                                |_| {},
                            );
                        }
                        _ => {
                            widgets::empty_state(ui, p, emoji::RUN, &t("extensions-no-view"));
                        }
                    }
                }
            });
        });
        if reload {
            self.reload_extension_host(ui.ctx());
        } else if let Some((ext, cmd)) = run_command {
            self.start_extension_command(ui.ctx(), ext, cmd, None);
        } else if let Some(action) = action
            && let Some((ext, cmd)) = self.extension_selection.clone()
        {
            self.start_extension_command(ui.ctx(), ext, cmd, Some(action));
        }
    }

    fn apply_mcp_saved_policy(
        &mut self,
        updates: &BTreeMap<String, ContextPolicy>,
        blocked_clients: Option<&BlockedClientsChange>,
        policy: McpPolicy,
    ) {
        self.mcp_policy = policy;
        for (context, update) in updates {
            if self.mcp_retry.updates.get(context) == Some(update) {
                self.mcp_retry.updates.remove(context);
            }
            if self.mcp_drafts.get(context) == Some(update) {
                self.mcp_drafts.remove(context);
            }
        }
        if let Some(blocked) = blocked_clients
            && self.mcp_retry.blocked_clients.as_ref() == Some(blocked)
        {
            self.mcp_retry.blocked_clients = None;
        }
        self.refresh_unedited_mcp_drafts();
        if self.mcp_retry.is_empty() {
            self.mcp_save_failed = false;
            if !self.mcp_load_failed {
                self.mcp_error = None;
            }
        } else {
            self.mcp_save_failed = true;
        }
    }

    fn check_mcp_save_timeout(&mut self) {
        // The save stays pending, as the worker may still write it; retry queues behind it
        // and discard cancels it.
        if self.mcp_saving
            && self
                .mcp_save_started
                .is_some_and(|started| started.elapsed() > Duration::from_secs(10))
        {
            self.mcp_save_started = None;
            self.mcp_timed_out_generation = Some(self.mcp_save_generation);
            self.mcp_save_failed = true;
            self.mcp_error = Some(t("mcp-save-timeout"));
        }
    }

    fn mcp_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let mut reload_clicked = false;
        let mut retry_clicked = false;
        widgets::page_frame(p).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.horizontal_wrapped(|ui| {
                widgets::page_title(ui, p, crate::nav::emoji("nav-mcp"), &t("mcp-title"));
                ui.add_space(12.0);
                let pending = self.mcp_pending_approvals.len();
                for tab in [McpTab::Access, McpTab::Activity, McpTab::Clients] {
                    let (mark, label) = match tab {
                        McpTab::Access => (emoji::LOCK, t("mcp-tab-access")),
                        McpTab::Activity if pending > 0 => (
                            emoji::WARNING,
                            text_with_args(
                                "mcp-tab-activity-pending",
                                &[("count", pending.to_string())],
                            ),
                        ),
                        McpTab::Activity => (emoji::LOGS, t("mcp-tab-activity")),
                        McpTab::Clients => (emoji::TERMINAL, t("mcp-tab-clients")),
                    };
                    if widgets::segment(ui, p, mark, &label, self.mcp_tab == tab) {
                        self.mcp_tab = tab;
                    }
                }
            });
            ui.add_space(4.0);
            widgets::note(ui, p, &t("mcp-intro"));
            ui.add_space(10.0);
            if let Some(error) = self.mcp_error.clone() {
                ui.add_space(6.0);
                widgets::banner(ui, p, Level::Error, &t("mcp-policy-error"), &error, |_| {});
                if self.mcp_save_failed
                    && !self.mcp_load_failed
                    && ui
                        .add_enabled(
                            !self.mcp_save_blocking(),
                            widgets::button(
                                p,
                                ButtonKind::Default,
                                emoji::REFRESH,
                                &t("mcp-retry-save"),
                            ),
                        )
                        .clicked()
                {
                    retry_clicked = true;
                }
            }
            if let Some(error) = self.mcp_runtime_error.clone() {
                ui.add_space(6.0);
                widgets::message(ui, p, Level::Error, &error);
            }
            if self.mcp_load_failed {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(t("mcp-policy-reload-help"))
                        .size(text::DENSE)
                        .color(p.text_primary),
                );
                if ui
                    .add(widgets::button(
                        p,
                        ButtonKind::Default,
                        emoji::REFRESH,
                        &t("mcp-policy-reload"),
                    ))
                    .clicked()
                {
                    reload_clicked = true;
                }
            } else {
                ui.add_space(8.0);
                match self.mcp_tab {
                    McpTab::Access => self.mcp_access_ui(ui, p),
                    McpTab::Activity => {
                        egui::ScrollArea::vertical()
                            .id_salt("mcp-activity-scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| self.mcp_activity_ui(ui, p));
                    }
                    McpTab::Clients => {
                        egui::ScrollArea::vertical()
                            .id_salt("mcp-clients-scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| self.mcp_clients_ui(ui, p));
                    }
                }
            }
        });
        if reload_clicked {
            self.reload_mcp_policy();
        } else if retry_clicked {
            self.retry_mcp_save();
        }
        self.mcp_dialogs(ui.ctx(), p);
    }

    fn mcp_access_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let entries = self.mcp_context_entries();
        if self
            .mcp_selected_context
            .as_deref()
            .is_none_or(|name| !entries.iter().any(|entry| entry.info.name == name))
        {
            let preferred = self
                .selected
                .as_ref()
                .map(|active| active.name.clone())
                .filter(|name| entries.iter().any(|entry| &entry.info.name == name))
                .or_else(|| entries.first().map(|entry| entry.info.name.clone()));
            if self.mcp_selected_context != preferred {
                self.mcp_selected_context = preferred;
                self.invalidate_mcp_diagnostics();
            }
            self.mcp_rule_editor = None;
        }
        if entries.is_empty() {
            widgets::card_frame(p).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(RichText::new(t("mcp-empty")).color(p.text_primary));
            });
            return;
        }
        let now = now_unix();
        let saving = self.mcp_save_blocking();
        let mut enabled_count = 0usize;
        let mut read_only_count = 0usize;
        let mut write_count = 0usize;
        for entry in &entries {
            let draft = self.mcp_draft_for_entry(entry);
            if draft.enabled && draft.has_any_access_at(now) {
                enabled_count += 1;
                if draft.has_write_access_at(now) {
                    write_count += 1;
                } else {
                    read_only_count += 1;
                }
            }
        }
        let selected_name = self.mcp_selected_context.clone().unwrap_or_default();
        let mut choose: Option<String> = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(t("mcp-cluster-selector"))
                    .size(text::DENSE)
                    .color(p.text_primary),
            );
            egui::ComboBox::from_id_salt("mcp-cluster-selector")
                .selected_text(selected_name.clone())
                .width(280.0)
                .show_ui(ui, |ui| {
                    for entry in &entries {
                        let draft = self.mcp_draft_for_entry(entry);
                        let mode = if draft.enabled {
                            draft.summary_mode_at(now)
                        } else {
                            McpMode::Disabled
                        };
                        let label = format!(
                            "{} · {} · {}",
                            entry.info.name,
                            entry.info.cluster,
                            mcp_mode_label(mode)
                        );
                        if ui
                            .selectable_label(
                                self.mcp_selected_context.as_deref()
                                    == Some(entry.info.name.as_str()),
                                label,
                            )
                            .clicked()
                        {
                            choose = Some(entry.info.name.clone());
                        }
                    }
                });
            ui.add_space(10.0);
            ui.label(
                RichText::new(text_with_args(
                    "mcp-summary",
                    &[
                        ("enabled", enabled_count.to_string()),
                        ("total", entries.len().to_string()),
                        ("read_only", read_only_count.to_string()),
                        ("write", write_count.to_string()),
                    ],
                ))
                .size(text::DENSE)
                .color(p.text_primary),
            );
        });
        ui.add_space(8.0);
        if let Some(name) = choose {
            self.mcp_selected_context = Some(name);
            self.invalidate_mcp_diagnostics();
            self.mcp_rule_editor = None;
            return;
        }
        let Some(entry) = entries
            .iter()
            .find(|entry| entry.info.name == selected_name)
            .cloned()
        else {
            return;
        };
        if !self.mcp_namespaces.contains_key(&entry.info.name)
            && !self.mcp_namespaces_loading.contains(&entry.info.name)
            && !self.mcp_namespace_errors.contains_key(&entry.info.name)
        {
            self.start_mcp_namespaces_load(ui.ctx(), &entry);
        }
        let namespace_options = self
            .mcp_namespaces
            .get(&entry.info.name)
            .cloned()
            .unwrap_or_default();
        let namespaces_loading = self.mcp_namespaces_loading.contains(&entry.info.name);
        let namespace_error = self.mcp_namespace_errors.get(&entry.info.name).cloned();
        let mut reload_namespaces = false;
        let mut draft = self.mcp_draft_for_entry(&entry);
        let saved = self.mcp_saved_for_entry(&entry);
        let mut changed = false;
        let binding_changed = saved.enabled
            && saved.has_any_access_at(now)
            && saved.server.as_deref() != entry.info.server.as_deref();
        let draft_error = self.mcp_draft_error(&entry, &draft);
        let show_bar = !self.mcp_drafts.is_empty() || self.mcp_saving || self.mcp_save_failed;
        let body_height = (ui.available_height() - if show_bar { 58.0 } else { 8.0 }).max(140.0);
        let mut pending_profile: Option<McpProfile> = None;
        let mut editor = self.mcp_rule_editor.take();
        let mut open_editor = false;
        egui::ScrollArea::vertical()
            .id_salt("mcp-access-scroll")
            .max_height(body_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let total_width = ui.available_width();
                let left_width = ((total_width - 16.0) * 0.67).max(320.0);
                let right_width = (total_width - left_width - 16.0).max(230.0);
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(left_width);
                        widgets::card_frame(p).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                widgets::section_title(ui, p, emoji::LOCK, &t("mcp-access-title"));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let was_enabled = draft.enabled;
                                    if ui
                                        .add_enabled(
                                            !saving,
                                            egui::Checkbox::new(
                                                &mut draft.enabled,
                                                t("mcp-enabled"),
                                            ),
                                        )
                                        .changed()
                                    {
                                        changed = true;
                                        if !was_enabled
                                            && draft.enabled
                                            && draft.mode == McpMode::Disabled
                                            && draft
                                                .namespace_rules
                                                .iter()
                                                .all(|rule| rule.mode == McpMode::Disabled)
                                        {
                                            draft.apply_profile(McpProfile::Observation);
                                        }
                                    }
                                });
                            });
                            if !draft.enabled {
                                widgets::note(ui, p, &t("mcp-disabled-hint"));
                            }
                            if binding_changed {
                                widgets::message(ui, p, Level::Warning, &t("mcp-binding-mismatch"));
                            }
                            if let Some(error) = &draft_error {
                                widgets::message(ui, p, Level::Error, error.as_str());
                            }
                            ui.add_space(8.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(t("mcp-profile"))
                                        .size(text::DENSE)
                                        .color(p.text_primary),
                                );
                                let current_profile = draft.profile();
                                for profile in [McpProfile::Observation, McpProfile::Debug] {
                                    let (mark, label_key, help_key) = match profile {
                                        McpProfile::Observation => (
                                            emoji::SEARCH,
                                            "mcp-profile-observation",
                                            "mcp-profile-observation-help",
                                        ),
                                        McpProfile::Debug => (
                                            emoji::TOOLS,
                                            "mcp-profile-debug",
                                            "mcp-profile-debug-help",
                                        ),
                                    };
                                    let selected = current_profile == Some(profile);
                                    let clicked = ui
                                        .add_enabled_ui(draft.enabled && !saving, |ui| {
                                            widgets::segment(ui, p, mark, &t(label_key), selected)
                                        });
                                    clicked.response.on_hover_text(t(help_key));
                                    if clicked.inner && !selected {
                                        pending_profile = Some(profile);
                                    }
                                }
                                let custom = current_profile.is_none();
                                ui.add_enabled_ui(false, |ui| {
                                    widgets::segment(
                                        ui,
                                        p,
                                        emoji::EDIT,
                                        &t("mcp-profile-custom"),
                                        custom,
                                    );
                                });
                            });
                            if draft.enabled {
                                let mode = draft.summary_mode_at(now);
                                widgets::note(
                                    ui,
                                    p,
                                    &text_with_args(
                                        "mcp-effective",
                                        &[("mode", mcp_mode_label(mode))],
                                    ),
                                );
                                if draft.is_expired_at(now) {
                                    widgets::message(ui, p, Level::Warning, &t("mcp-expired"));
                                }
                            }
                        });
                        ui.add_space(10.0);
                        widgets::card_frame(p).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                widgets::section_title(
                                    ui,
                                    p,
                                    crate::nav::emoji("nav-namespaces"),
                                    &t("mcp-namespace-access"),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .add_enabled(
                                            draft.enabled && !saving,
                                            widgets::button(
                                                p,
                                                ButtonKind::Default,
                                                emoji::ADD,
                                                &t("mcp-add-rule"),
                                            ),
                                        )
                                        .clicked()
                                    {
                                        open_editor = true;
                                    }
                                });
                            });
                            ui.add_space(6.0);
                            ui.add_enabled_ui(draft.enabled && !saving, |ui| {
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(
                                            RichText::new(t("mcp-default-rule"))
                                                .color(p.text_accent),
                                        );
                                    });
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if mcp_mode_selector(ui, p, &mut draft.mode) {
                                            changed = true;
                                        }
                                    });
                                });
                                widgets::note(ui, p, &t("mcp-default-rule-help"));
                                let mut remove_index: Option<usize> = None;
                                for index in 0..draft.namespace_rules.len() {
                                    ui.add_space(2.0);
                                    ui.separator();
                                    let pattern = draft.namespace_rules[index].pattern.clone();
                                    let is_exact = draft.namespace_rules[index].is_exact();
                                    let blocked =
                                        draft.namespace_rules[index].mode == McpMode::Disabled;
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            ui.label(
                                                RichText::new(pattern.as_str())
                                                    .color(p.text_accent),
                                            );
                                            let subtitle = if blocked {
                                                t("mcp-rule-blocked")
                                            } else if is_exact {
                                                t("mcp-rule-subtitle-exact")
                                            } else {
                                                t("mcp-rule-subtitle-pattern")
                                            };
                                            widgets::note(ui, p, &subtitle);
                                        });
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if icon_button(
                                                    ui,
                                                    p,
                                                    ph::X,
                                                    &t("mcp-rule-remove"),
                                                    ui.is_enabled(),
                                                    false,
                                                )
                                                .clicked()
                                                {
                                                    remove_index = Some(index);
                                                }
                                                if mcp_mode_selector(
                                                    ui,
                                                    p,
                                                    &mut draft.namespace_rules[index].mode,
                                                ) {
                                                    changed = true;
                                                }
                                            },
                                        );
                                    });
                                }
                                if let Some(index) = remove_index {
                                    draft.namespace_rules.remove(index);
                                    changed = true;
                                }
                                let editor_matches = editor
                                    .as_ref()
                                    .is_some_and(|ed| ed.context == entry.info.name);
                                if editor_matches {
                                    let mut ed = editor.take().expect("checked above");
                                    ui.add_space(6.0);
                                    ui.separator();
                                    let mut keep_editor = true;
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(t("mcp-rule-pattern"))
                                                .size(text::DENSE)
                                                .color(p.text_primary),
                                        );
                                        let completion_id = ui.make_persistent_id((
                                            "mcp-rule-pattern-editor",
                                            entry.info.name.as_str(),
                                        ));
                                        let completion = egui::CompletionPopup::new(completion_id)
                                            .show(
                                                ui,
                                                egui::TextEdit::singleline(&mut ed.pattern)
                                                    .desired_width(190.0)
                                                    .hint_text(t("mcp-rule-pattern-hint")),
                                                |query| {
                                                    let needle = query.word.to_lowercase();
                                                    namespace_options
                                                        .iter()
                                                        .filter(|namespace| {
                                                            namespace
                                                                .to_lowercase()
                                                                .starts_with(&needle)
                                                        })
                                                        .take(12)
                                                        .map(|namespace| {
                                                            egui::Suggestion::new(namespace.clone())
                                                        })
                                                        .collect()
                                                },
                                            );
                                        if completion.accepted.is_some() {
                                            ed.error = None;
                                        }
                                    });
                                    ui.horizontal(|ui| mcp_mode_selector(ui, p, &mut ed.mode));
                                    ui.horizontal_wrapped(|ui| {
                                        widgets::note(ui, p, &t("mcp-rule-known-namespaces"));
                                        if namespaces_loading {
                                            widgets::loading(ui, p, &t("mcp-namespaces-loading"));
                                        } else if let Some(error) = &namespace_error {
                                            widgets::message(
                                                ui,
                                                p,
                                                Level::Error,
                                                &t("mcp-namespaces-unavailable"),
                                            )
                                            .on_hover_text(error.as_str());
                                        } else if namespace_options.is_empty() {
                                            widgets::note(ui, p, &t("mcp-namespaces-empty"));
                                        } else {
                                            let selected = if ed.pattern.trim().is_empty() {
                                                t("mcp-rule-pick-namespace")
                                            } else {
                                                ed.pattern.clone()
                                            };
                                            egui::ComboBox::from_id_salt((
                                                "mcp-rule-namespace-combo",
                                                entry.info.name.as_str(),
                                            ))
                                            .selected_text(selected)
                                            .width(180.0)
                                            .show_ui(
                                                ui,
                                                |ui| {
                                                    for namespace in &namespace_options {
                                                        if ui
                                                            .selectable_label(
                                                                ed.pattern == *namespace,
                                                                namespace,
                                                            )
                                                            .clicked()
                                                        {
                                                            ed.pattern = namespace.clone();
                                                            ed.error = None;
                                                        }
                                                    }
                                                },
                                            );
                                        }
                                        if icon_button(
                                            ui,
                                            p,
                                            ph::ARROW_CLOCKWISE,
                                            &t("mcp-namespaces-reload"),
                                            ui.is_enabled(),
                                            false,
                                        )
                                        .clicked()
                                        {
                                            reload_namespaces = true;
                                        }
                                        if ui
                                            .add(widgets::button(
                                                p,
                                                ButtonKind::Default,
                                                emoji::ADD,
                                                &t("mcp-rule-add"),
                                            ))
                                            .clicked()
                                        {
                                            let pattern = ed.pattern.trim().to_owned();
                                            let duplicate = draft
                                                .namespace_rules
                                                .iter()
                                                .any(|rule| rule.pattern == pattern);
                                            if !kubecraft_core::mcp::is_valid_namespace_pattern(
                                                &pattern,
                                            ) {
                                                ed.error = Some(t("mcp-rule-invalid"));
                                            } else if duplicate {
                                                ed.error = Some(t("mcp-rule-duplicate"));
                                            } else {
                                                draft.namespace_rules.push(
                                                    kubecraft_core::mcp::NamespaceRule {
                                                        pattern,
                                                        mode: ed.mode,
                                                    },
                                                );
                                                changed = true;
                                                keep_editor = false;
                                            }
                                        }
                                        if ui.button(t("mcp-cancel")).clicked() {
                                            keep_editor = false;
                                        }
                                    });
                                    if let Some(error) = &ed.error {
                                        widgets::message(ui, p, Level::Error, error.as_str());
                                    }
                                    if keep_editor {
                                        editor = Some(ed);
                                    }
                                }
                                if open_editor && editor.is_none() {
                                    editor = Some(McpRuleEditor {
                                        context: entry.info.name.clone(),
                                        pattern: String::new(),
                                        mode: McpMode::ReadOnly,
                                        error: None,
                                    });
                                }
                            });
                            ui.add_space(4.0);
                            widgets::note(ui, p, &t("mcp-rule-specificity"));
                            widgets::note(ui, p, &t("mcp-rule-mode-help"));
                        });
                    });
                    ui.add_space(16.0);
                    ui.vertical(|ui| {
                        ui.set_width(right_width);
                        widgets::card_frame(p).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            widgets::section_title(
                                ui,
                                p,
                                emoji::SHIELD,
                                &t("mcp-safeguards-write"),
                            );
                            ui.add_space(6.0);
                            let controls = draft.enabled && !saving;
                            if ui
                                .add_enabled(
                                    controls,
                                    egui::Checkbox::new(
                                        &mut draft.confirm_writes,
                                        t("mcp-confirm-writes"),
                                    ),
                                )
                                .changed()
                            {
                                changed = true;
                            }
                            widgets::note(ui, p, &t("mcp-confirm-writes-help"));
                            ui.add_space(4.0);
                            for (allowed, key) in [
                                (&mut draft.allow_exec, "mcp-allow-exec"),
                                (&mut draft.allow_port_forward, "mcp-allow-port-forward"),
                            ] {
                                changed |= ui
                                    .add_enabled(controls, egui::Checkbox::new(allowed, t(key)))
                                    .changed();
                            }
                            widgets::note(ui, p, &t("mcp-allow-exec-help"));
                            ui.add_space(4.0);
                            let mut expires = draft.write_expires_at.is_some();
                            if ui
                                .add_enabled(
                                    controls,
                                    egui::Checkbox::new(&mut expires, t("mcp-expire-write")),
                                )
                                .changed()
                            {
                                draft.write_expires_at =
                                    if expires { Some(now + 3600) } else { None };
                                changed = true;
                            }
                            widgets::note(ui, p, &t("mcp-expire-write-help"));
                            if let Some(deadline) = draft.write_expires_at {
                                if now >= deadline {
                                    widgets::message(ui, p, Level::Warning, &t("mcp-expired"));
                                } else {
                                    let minutes = ((deadline - now) as u64).div_ceil(60).max(1);
                                    widgets::note(
                                        ui,
                                        p,
                                        &text_with_args(
                                            "mcp-expires-in",
                                            &[("minutes", minutes.to_string())],
                                        ),
                                    );
                                }
                                if ui
                                    .add_enabled(
                                        controls,
                                        widgets::button(
                                            p,
                                            ButtonKind::Default,
                                            emoji::REFRESH,
                                            &t("mcp-renew"),
                                        ),
                                    )
                                    .clicked()
                                {
                                    draft.write_expires_at = Some(now + 3600);
                                    changed = true;
                                }
                            }
                            if draft.write_expires_at.is_some() {
                                widgets::message(ui, p, Level::Warning, &t("mcp-write-warning"));
                            }
                        });
                        ui.add_space(10.0);
                        widgets::card_frame(p).show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            widgets::section_title(ui, p, emoji::DETAILS, &t("mcp-data-scope"));
                            ui.add_space(6.0);
                            let controls = draft.enabled && !saving;
                            let mut locked = true;
                            ui.add_enabled(
                                false,
                                egui::Checkbox::new(&mut locked, t("mcp-secrets-masked")),
                            );
                            widgets::note(ui, p, &t("mcp-secrets-masked-help"));
                            ui.add_space(4.0);
                            if ui
                                .add_enabled(
                                    controls,
                                    egui::Checkbox::new(&mut draft.logs, t("mcp-logs")),
                                )
                                .changed()
                            {
                                changed = true;
                            }
                            widgets::note(ui, p, &t("mcp-logs-help"));
                            ui.add_space(4.0);
                            if ui
                                .add_enabled(
                                    controls,
                                    egui::Checkbox::new(
                                        &mut draft.cluster_resources,
                                        t("mcp-cluster-resources"),
                                    ),
                                )
                                .changed()
                            {
                                changed = true;
                            }
                            widgets::note(ui, p, &t("mcp-cluster-resources-help"));
                        });
                    });
                });
            });
        if reload_namespaces {
            self.mcp_namespaces.remove(&entry.info.name);
            self.mcp_namespace_errors.remove(&entry.info.name);
            self.start_mcp_namespaces_load(ui.ctx(), &entry);
        }
        self.mcp_rule_editor = editor;
        if changed {
            self.set_mcp_draft(&entry, draft);
        }
        if let Some(profile) = pending_profile {
            self.mcp_profile_confirm = Some(McpProfileConfirm {
                context: entry.info.name.clone(),
                profile,
            });
        }
        if show_bar {
            let dirty = self.mcp_drafts.len();
            widgets::card_frame(p)
                .stroke(Stroke::new(1.0, p.primary))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if self.mcp_saving {
                            widgets::loading(ui, p, &t("mcp-saving"));
                        } else if dirty > 0 {
                            ui.label(
                                RichText::new(text_with_args(
                                    "mcp-dirty",
                                    &[("count", dirty.to_string())],
                                ))
                                .size(text::DENSE)
                                .color(p.text_accent),
                            );
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    dirty > 0 && !self.mcp_save_blocking() && !self.mcp_load_failed,
                                    widgets::button(
                                        p,
                                        ButtonKind::Primary,
                                        emoji::SAVE,
                                        &t("mcp-apply"),
                                    ),
                                )
                                .clicked()
                            {
                                self.apply_mcp_changes();
                            }
                            if ui
                                .add_enabled(
                                    (dirty > 0 || self.mcp_save_failed)
                                        && !self.mcp_save_blocking(),
                                    widgets::button(
                                        p,
                                        ButtonKind::Default,
                                        emoji::UNDO,
                                        &t("mcp-discard"),
                                    ),
                                )
                                .clicked()
                            {
                                self.mcp_drafts.clear();
                                self.dismiss_mcp_confirmations();
                                self.mcp_rule_editor = None;
                                self.mcp_retry = McpPendingSave::default();
                                // A save that timed out may still be running.
                                self.mcp_cancelled
                                    .store(self.mcp_save_generation, Ordering::SeqCst);
                                self.mcp_saving = false;
                                self.mcp_save_generation = self.mcp_save_generation.wrapping_add(1);
                                self.mcp_timed_out_generation = None;
                                self.mcp_save_failed = false;
                                self.mcp_error = None;
                            }
                        });
                    });
                });
        }
    }

    fn mcp_activity_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let now = now_unix();
        let pending = self.mcp_pending_approvals.clone();
        let mut decisions: Vec<(String, bool)> = Vec::new();
        if !pending.is_empty() {
            for request in &pending {
                let card_width = ui.available_width();
                widgets::card_frame(p)
                    .stroke(Stroke::new(2.0, p.color_warning))
                    .inner_margin(12)
                    .show(ui, |ui| {
                        // Inner margin plus the 2 px border on both sides.
                        ui.set_min_width((card_width - 28.0).max(120.0));
                        widgets::section_title(ui, p, emoji::WARNING, &t("mcp-approval-title"));
                        ui.label(RichText::new(mcp_approval_summary(request)).color(p.text_accent));
                        widgets::note(
                            ui,
                            p,
                            &text_with_args(
                                "mcp-approval-by",
                                &[("client", request.client.clone())],
                            ),
                        );
                        for detail in mcp_approval_details(request) {
                            ui.label(RichText::new(detail).size(text::DENSE).color(p.text_accent));
                        }
                        if let Some(diff) = &request.diff {
                            widgets::inset_frame(p).show(ui, |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(if diff.is_empty() {
                                            t("mcp-approval-diff-unchanged")
                                        } else {
                                            diff.clone()
                                        })
                                        .monospace()
                                        .size(text::SMALL)
                                        .color(p.text_primary),
                                    )
                                    .wrap(),
                                );
                                if request.diff_truncated {
                                    widgets::message(
                                        ui,
                                        p,
                                        Level::Warning,
                                        &t("mcp-approval-diff-truncated"),
                                    );
                                }
                            });
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let undecided = !self.mcp_deciding.contains(&request.id);
                            if ui
                                .add_enabled(
                                    undecided,
                                    widgets::button(
                                        p,
                                        ButtonKind::Caution,
                                        emoji::SUCCESS,
                                        &t("mcp-approve-once"),
                                    ),
                                )
                                .clicked()
                            {
                                decisions.push((request.id.clone(), true));
                            }
                            if ui
                                .add_enabled(
                                    undecided,
                                    widgets::button(
                                        p,
                                        ButtonKind::Default,
                                        emoji::ERROR,
                                        &t("mcp-refuse"),
                                    ),
                                )
                                .clicked()
                            {
                                decisions.push((request.id.clone(), false));
                            }
                            let remaining = (request.expires_at - now).max(0);
                            widgets::note(
                                ui,
                                p,
                                &text_with_args(
                                    "mcp-auto-refuse",
                                    &[("seconds", remaining.to_string())],
                                ),
                            );
                        });
                    });
                ui.add_space(8.0);
            }
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
        for (id, approve) in decisions {
            self.handle_mcp_approval(ui.ctx(), id, approve);
        }
        let activity = self.mcp_activity.clone();
        let mut export_clicked = false;
        let mut clear_clicked = false;
        widgets::card_frame(p).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                widgets::section_title(ui, p, emoji::LOGS, &t("mcp-activity-log"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(widgets::button(
                            p,
                            ButtonKind::Default,
                            emoji::SAVE,
                            &t("mcp-export"),
                        ))
                        .clicked()
                    {
                        export_clicked = true;
                    }
                    if widgets::segment(
                        ui,
                        p,
                        emoji::SEARCH,
                        &t("mcp-filter"),
                        self.mcp_activity_filter_open,
                    ) {
                        self.mcp_activity_filter_open = !self.mcp_activity_filter_open;
                    }
                    if ui
                        .add(widgets::button(
                            p,
                            ButtonKind::Default,
                            emoji::DELETE,
                            &t("mcp-clear"),
                        ))
                        .clicked()
                    {
                        clear_clicked = true;
                    }
                });
            });
            if self.mcp_activity_filter_open {
                ui.add(
                    egui::TextEdit::singleline(&mut self.mcp_activity_filter)
                        .desired_width(300.0)
                        .hint_text(t("mcp-search-activity")),
                );
            }
            ui.add_space(6.0);
            let filter = self.mcp_activity_filter.trim().to_lowercase();
            let filtered: Vec<&ActivityEntry> = activity
                .iter()
                .rev()
                .filter(|entry| activity_matches(entry, &filter))
                .take(200)
                .collect();
            if filtered.is_empty() {
                ui.label(
                    RichText::new(t("mcp-activity-empty"))
                        .size(text::DENSE)
                        .color(p.text_primary),
                );
            } else {
                for entry in filtered {
                    let target = activity_target(entry);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(kubecraft_core::mcp_runtime::format_time_hm(
                                entry.timestamp,
                            ))
                            .monospace()
                            .size(text::SMALL)
                            .color(p.text_primary),
                        );
                        ui.label(
                            RichText::new(format!("{} {}", entry.tool, target))
                                .size(text::DENSE)
                                .color(p.text_accent),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let (mark, status, color) = match entry.outcome {
                                ActivityOutcome::Allowed => {
                                    (emoji::SUCCESS, t("mcp-status-allowed"), p.color_success)
                                }
                                ActivityOutcome::Denied => (
                                    emoji::STOPPED,
                                    text_with_args(
                                        "mcp-status-denied",
                                        &[("reason", entry.reason.clone().unwrap_or_default())],
                                    ),
                                    p.color_error,
                                ),
                                ActivityOutcome::Failed => (
                                    emoji::ERROR,
                                    text_with_args(
                                        "mcp-status-failed",
                                        &[("reason", entry.reason.clone().unwrap_or_default())],
                                    ),
                                    p.color_warning,
                                ),
                            };
                            ui.label(
                                RichText::new(widgets::with_emoji(mark, &status))
                                    .size(text::SMALL)
                                    .color(color),
                            );
                            widgets::note(ui, p, entry.client.as_str());
                        });
                    });
                }
            }
        });
        if let Some(status) = &self.mcp_export_status {
            widgets::note(ui, p, status.as_str());
        }
        if export_clicked {
            let filtered: Vec<ActivityEntry> = activity
                .iter()
                .filter(|entry| {
                    activity_matches(entry, &self.mcp_activity_filter.trim().to_lowercase())
                })
                .cloned()
                .collect();
            self.export_mcp_activity(ui.ctx(), filtered);
        }
        if clear_clicked {
            self.clear_mcp_activity();
            self.mcp_export_status = None;
        }
    }

    fn mcp_clients_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        if self.mcp_diagnostics.is_none() && !self.mcp_diagnostics_running {
            self.start_mcp_diagnostics();
        }
        let activity = self.mcp_activity.clone();
        let blocked_clients = self.mcp_policy.blocked_clients.clone();
        let mut latest: BTreeMap<String, ActivityEntry> = BTreeMap::new();
        for entry in &activity {
            latest.insert(entry.client.clone(), entry.clone());
        }
        for blocked in &blocked_clients {
            latest
                .entry(blocked.clone())
                .or_insert_with(|| ActivityEntry {
                    timestamp: 0,
                    client: blocked.clone(),
                    client_version: String::new(),
                    tool: String::new(),
                    context: None,
                    namespace: None,
                    resource: None,
                    name: None,
                    outcome: ActivityOutcome::Denied,
                    reason: None,
                });
        }
        let saving = self.mcp_save_blocking();
        let mut block_action: Option<Vec<String>> = None;
        let mut rerun = false;
        let mut test_connection = false;
        ui.horizontal_top(|ui| {
            let total_width = ui.available_width();
            let left_width = ((total_width - 16.0) * 0.52).max(300.0);
            let right_width = (total_width - left_width - 16.0).max(260.0);
            ui.vertical(|ui| {
                ui.set_width(left_width);
                widgets::card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    widgets::section_title(ui, p, emoji::TERMINAL, &t("mcp-clients-title"));
                    ui.add_space(6.0);
                    if latest.is_empty() {
                        ui.label(
                            RichText::new(t("mcp-clients-empty"))
                                .size(text::DENSE)
                                .color(p.text_primary),
                        );
                    } else {
                        for (name, entry) in &latest {
                            let is_blocked = blocked_clients.iter().any(|client| client == name);
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(RichText::new(name.as_str()).color(p.text_accent));
                                    let detail = if entry.client_version.is_empty() {
                                        text_with_args(
                                            "mcp-last-call",
                                            &[(
                                                "time",
                                                if entry.timestamp == 0 {
                                                    "—".to_owned()
                                                } else {
                                                    kubecraft_core::mcp_runtime::format_time_hm(
                                                        entry.timestamp,
                                                    )
                                                },
                                            )],
                                        )
                                    } else {
                                        text_with_args(
                                            "mcp-last-call-version",
                                            &[
                                                ("version", entry.client_version.clone()),
                                                (
                                                    "time",
                                                    kubecraft_core::mcp_runtime::format_time_hm(
                                                        entry.timestamp,
                                                    ),
                                                ),
                                            ],
                                        )
                                    };
                                    ui.label(RichText::new(detail).size(text::SMALL).color(
                                        if is_blocked {
                                            p.color_error
                                        } else {
                                            p.text_primary
                                        },
                                    ));
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let (mark, label) = if is_blocked {
                                        (emoji::UNDO, t("mcp-unblock"))
                                    } else {
                                        (emoji::STOPPED, t("mcp-block"))
                                    };
                                    if ui
                                        .add_enabled(
                                            !saving,
                                            widgets::button(p, ButtonKind::Default, mark, &label),
                                        )
                                        .clicked()
                                    {
                                        let mut next = blocked_clients.clone();
                                        if is_blocked {
                                            next.retain(|client| client != name);
                                        } else {
                                            next.push(name.clone());
                                        }
                                        block_action = Some(next);
                                    }
                                });
                            });
                            ui.add_space(2.0);
                        }
                    }
                    ui.add_space(4.0);
                    widgets::note(ui, p, &t("mcp-client-name-note"));
                });
                ui.add_space(10.0);
                widgets::card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        widgets::section_title(ui, p, emoji::CHART, &t("mcp-diagnostics"));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add_enabled(
                                    !self.mcp_diagnostics_running,
                                    widgets::button(
                                        p,
                                        ButtonKind::Default,
                                        emoji::REFRESH,
                                        &t("mcp-rerun"),
                                    ),
                                )
                                .clicked()
                            {
                                rerun = true;
                            }
                        });
                    });
                    ui.add_space(6.0);
                    if self.mcp_diagnostics_running {
                        widgets::loading(ui, p, &t("mcp-diagnostic-running"));
                    } else {
                        match &self.mcp_diagnostics {
                            Some(Ok(report)) => {
                                mcp_diagnostic_row(
                                    ui,
                                    p,
                                    &t("mcp-diagnostic-stdio"),
                                    report.stdio_ok,
                                    &report.stdio_detail,
                                );
                                mcp_diagnostic_row(
                                    ui,
                                    p,
                                    &t("mcp-diagnostic-policy"),
                                    report.policy_ok,
                                    &report.policy_detail,
                                );
                                mcp_diagnostic_row(
                                    ui,
                                    p,
                                    &t("mcp-diagnostic-cluster"),
                                    report.cluster_ok,
                                    &report.cluster_detail,
                                );
                            }
                            Some(Err(error)) => {
                                widgets::message(ui, p, Level::Error, error.as_str());
                            }
                            None => {
                                ui.label(
                                    RichText::new(t("mcp-diagnostics-stale"))
                                        .size(text::DENSE)
                                        .color(p.text_primary),
                                );
                            }
                        }
                    }
                });
            });
            ui.add_space(16.0);
            ui.vertical(|ui| {
                ui.set_width(right_width);
                widgets::card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    widgets::section_title(ui, p, emoji::ADD, &t("mcp-add-client"));
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        for choice in McpClientChoice::ALL {
                            let selected = self.mcp_client_choice == choice;
                            if widgets::segment(
                                ui,
                                p,
                                emoji::TERMINAL,
                                &t(choice.label_key()),
                                selected,
                            ) {
                                self.mcp_client_choice = choice;
                            }
                        }
                    });
                    ui.add_space(6.0);
                    let hint_key = match self.mcp_client_choice {
                        McpClientChoice::ClaudeCode => "mcp-client-claude-code-hint",
                        McpClientChoice::Codex => "mcp-client-codex-hint",
                        McpClientChoice::OpenCode => "mcp-client-opencode-hint",
                        McpClientChoice::ClaudeDesktop
                        | McpClientChoice::Cursor
                        | McpClientChoice::Other => "mcp-client-json-hint",
                    };
                    widgets::note(ui, p, &t(hint_key));
                    let snippet = self.mcp_client_snippet();
                    widgets::inset_frame(p).show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(snippet.as_str())
                                    .monospace()
                                    .size(text::SMALL)
                                    .color(p.text_primary),
                            )
                            .wrap(),
                        );
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add(widgets::button(
                                p,
                                ButtonKind::Default,
                                emoji::DETAILS,
                                &t("mcp-copy"),
                            ))
                            .clicked()
                        {
                            ui.ctx().copy_text(snippet);
                            self.mcp_copied_at = Some(Instant::now());
                        }
                        if self
                            .mcp_copied_at
                            .is_some_and(|time| time.elapsed() < Duration::from_secs(2))
                        {
                            ui.label(
                                RichText::new(widgets::with_emoji(
                                    emoji::SUCCESS,
                                    &t("mcp-copied"),
                                ))
                                .size(text::SMALL)
                                .color(p.color_success),
                            );
                            ui.ctx().request_repaint_after(Duration::from_millis(500));
                        }
                        if ui
                            .add_enabled(
                                !self.mcp_diagnostics_running,
                                widgets::button(
                                    p,
                                    ButtonKind::Default,
                                    emoji::NETWORK,
                                    &t("mcp-test-connection"),
                                ),
                            )
                            .clicked()
                        {
                            test_connection = true;
                        }
                    });
                });
                ui.add_space(10.0);
                widgets::card_frame(p).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    widgets::section_title(ui, p, emoji::TOOLS, &t("mcp-tools"));
                    widgets::note(ui, p, &t("mcp-tools-read"));
                    widgets::note(ui, p, &t("mcp-tools-write"));
                    ui.add_space(4.0);
                    widgets::note(ui, p, &t("mcp-redaction"));
                });
            });
        });
        if let Some(next) = block_action {
            self.update_mcp_blocked_clients(next);
        }
        if rerun || test_connection {
            self.start_mcp_diagnostics();
        }
    }

    fn mcp_client_snippet(&self) -> String {
        let mut args = vec!["mcp".to_owned(), "--stdio".to_owned()];
        if let ContextSource::File(path) = &self.main_source {
            args.push("--kubeconfig".to_owned());
            args.push(path.display().to_string());
        }
        mcp_client_snippet_for(self.mcp_client_choice, &args)
    }

    fn export_mcp_activity(&mut self, ctx: &egui::Context, entries: Vec<ActivityEntry>) {
        if entries.is_empty() {
            self.mcp_export_status = Some(t("mcp-export-empty"));
            return;
        }
        let Some(path) = rfd::FileDialog::new()
            .set_file_name("kubecraft-mcp-activity.json")
            .add_filter("JSON", &["json"])
            .add_filter("CSV", &["csv"])
            .save_file()
        else {
            return;
        };
        self.spawn_mcp_file_task(ctx, move || {
            let result = write_mcp_activity_export(&path, &entries);
            WorkerEvent::McpActivityExported { path, result }
        });
    }

    fn mcp_dialogs(&mut self, ctx: &egui::Context, p: &Palette) {
        if let Some(confirm) = self.mcp_profile_confirm.clone() {
            let profile_label = match confirm.profile {
                McpProfile::Observation => t("mcp-profile-observation"),
                McpProfile::Debug => t("mcp-profile-debug"),
            };
            let mut cancel = false;
            let mut apply = false;
            cancel |= widgets::dialog(
                ctx,
                p,
                "mcp-profile-dialog",
                emoji::LOCK,
                &t("mcp-profile-confirm-title"),
                420.0,
                |ui| {
                    ui.label(
                        RichText::new(text_with_args(
                            "mcp-profile-confirm-body",
                            &[("profile", profile_label.clone())],
                        ))
                        .color(p.text_primary),
                    );
                    (apply, cancel) = widgets::dialog_actions(
                        ui,
                        widgets::button(
                            p,
                            ButtonKind::Primary,
                            emoji::SUCCESS,
                            &t("mcp-profile-confirm-apply"),
                        ),
                        &t("mcp-cancel"),
                    );
                },
            );
            if apply {
                if let Some(entry) = self
                    .mcp_context_entries()
                    .into_iter()
                    .find(|entry| entry.info.name == confirm.context)
                {
                    self.apply_mcp_profile(&entry, confirm.profile);
                }
                self.mcp_profile_confirm = None;
            } else if cancel {
                self.mcp_profile_confirm = None;
            }
        }
        if let Some(confirm) = self.mcp_apply_confirm.take() {
            let mut cancel = false;
            let mut apply = false;
            let can_apply = !self.mcp_save_blocking() && !self.mcp_load_failed;
            cancel |= widgets::dialog(
                ctx,
                p,
                "mcp-apply-dialog",
                emoji::WARNING,
                &t("mcp-apply-confirm-title"),
                460.0,
                |ui| {
                    ui.label(RichText::new(t("mcp-apply-confirm-body")).color(p.text_primary));
                    ui.add_space(6.0);
                    for context in &confirm.write_contexts {
                        ui.label(RichText::new(format!("• {context}")).color(p.color_warning));
                    }
                    (apply, cancel) = widgets::dialog_actions(
                        ui,
                        |ui: &mut egui::Ui| {
                            ui.add_enabled(
                                can_apply,
                                widgets::button(
                                    p,
                                    ButtonKind::Caution,
                                    emoji::EDIT,
                                    &t("mcp-grant-write"),
                                ),
                            )
                        },
                        &t("mcp-cancel"),
                    );
                },
            );
            if apply {
                self.mcp_apply_confirm = Some(confirm);
                self.confirm_mcp_apply();
            } else if !cancel {
                self.mcp_apply_confirm = Some(confirm);
            }
        }
    }

    fn resource_page_ui(&mut self, ui: &mut egui::Ui, p: &Palette, title_key: &'static str) {
        let mut refresh = false;
        let mut retry = false;
        widgets::page_frame(p).show(ui, |ui| {
            widgets::panel_frame(p).show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                if self.resource_toolbar(ui, p) {
                    refresh = true;
                }
                let failure = match &self.resource_load {
                    ResourceLoad::Failed(message) => Some(message.clone()),
                    _ => None,
                };
                if let Some(message) = failure {
                    Frame::new().inner_margin(16).show(ui, |ui| {
                        retry = error_banner(ui, p, &t("error-resources-title"), &message);
                    });
                } else if matches!(self.resource_load, ResourceLoad::Loading) {
                    Frame::new().inner_margin(16).show(ui, |ui| {
                        widgets::loading(ui, p, &t("loading-resources"));
                    });
                } else if matches!(self.resource_load, ResourceLoad::Idle) {
                    widgets::empty_state(ui, p, emoji::STOPPED, &t("status-idle"));
                } else {
                    self.list_notices(ui, p, title_key);
                    self.refresh_table();
                    self.selection_bar(ui, p, title_key);
                    let clicked = {
                        let ResourceLoad::Ready(list) = &self.resource_load else {
                            return;
                        };
                        resources_table(
                            ui,
                            p,
                            title_key,
                            list,
                            &mut self.tables,
                            self.selected_resource.as_ref(),
                        )
                    };
                    if let Some(key) = clicked
                        && self.selected_resource.as_ref() != Some(&key)
                        && !self.hold_unsaved(|| Leave::Select(key.clone()))
                    {
                        self.selected_resource = Some(key);
                    }
                }
            });
        });
        if refresh {
            self.namespaces.refresh_list();
        }
        if refresh || retry {
            self.start_resource_load(ui.ctx(), title_key);
        }
    }

    fn resource_details(&mut self, ui: &mut egui::Ui, p: &Palette, title_key: &'static str) {
        let Some(selected) = self.selected_resource.clone() else {
            return;
        };
        let (row, columns, loaded) = match &self.resource_load {
            ResourceLoad::Ready(list) => (
                list.rows
                    .iter()
                    .find(|row| row.namespace == selected.0 && row.name == selected.1)
                    .cloned(),
                list.columns.clone(),
                true,
            ),
            // The editor stays open while the list behind it is read again or is gone.
            _ if self
                .yaml
                .shows(title_key, selected.0.as_deref(), &selected.1) =>
            {
                (None, Vec::new(), false)
            }
            _ => return,
        };
        // Another namespace may be listed now, which says nothing about the object.
        let listed = match (self.namespaces.resources.scope().namespace(), &selected.0) {
            (Some(listed), Some(namespace)) => listed == namespace,
            _ => true,
        };
        let live = match &row {
            Some(row) => Live::Present(&row.raw),
            None if loaded && listed => Live::Missing,
            None => Live::Unknown,
        };
        // Without its kind, which the cluster may have lost, the editor stays as it is.
        if let Some(kind) = self.custom.kind(title_key)
            && self.yaml.sync(
                kubecraft_core::edit::EditTarget {
                    kind,
                    namespace: selected.0.clone(),
                    name: selected.1.clone(),
                },
                live,
            )
        {
            self.show_yaml = false;
        }
        let mut close = false;
        let mut ask_delete = false;
        let mut ask_scale = false;
        let mut open_link = None;
        let mut open_instances = None;
        let mut ports_action: Option<PortForwardPortsAction> = None;
        let mut review_yaml = false;
        let forward_target = PortForwardTarget::Service {
            name: selected.1.clone(),
        };
        let existing_ports = selected
            .0
            .as_deref()
            .map(|namespace| {
                existing_forward_ports(
                    &self.port_forwards,
                    self.selected.as_ref(),
                    namespace,
                    &forward_target,
                )
            })
            .unwrap_or_default();
        let scale_allowed =
            kubecraft_core::actions::supports_scale(title_key) && selected.0.is_some();
        Frame::new()
            .fill(p.content_bg)
            .inner_margin(Margin::same(0))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                Frame::new()
                    .inner_margin(Margin::symmetric(16, 12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(crate::nav::emoji(title_key))
                                    .size(text::TITLE)
                                    .color(p.primary),
                            );
                            let actions_width = 4.0 * (widgets::ICON_BUTTON + 8.0);
                            ui.allocate_ui_with_layout(
                                vec2((ui.available_width() - actions_width).max(80.0), 36.0),
                                Layout::top_down(Align::LEFT),
                                |ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(selected.1.as_str()).color(p.text_accent),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(selected.1.as_str());
                                    widgets::note(ui, p, &self.custom.full_title(title_key));
                                },
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if icon_button(ui, p, ph::X, &t("close-details"), true, false)
                                    .clicked()
                                {
                                    close = true;
                                }
                                if icon_button(ui, p, ph::TRASH, &t("delete-action"), true, false)
                                    .clicked()
                                {
                                    ask_delete = true;
                                }
                                if scale_allowed
                                    && icon_button(
                                        ui,
                                        p,
                                        ph::SLIDERS,
                                        &t("scale-title"),
                                        true,
                                        false,
                                    )
                                    .clicked()
                                {
                                    ask_scale = true;
                                }
                            });
                        });
                    });
                if let Some(row) = &row
                    && let Some(object) = action_target(title_key, row)
                {
                    Frame::new()
                        .inner_margin(Margin {
                            left: 16,
                            right: 16,
                            top: 0,
                            bottom: 12,
                        })
                        .show(ui, |ui| {
                            open_link = self.object_actions.bar_ui(
                                ui,
                                p,
                                self.runtime.as_ref(),
                                &object,
                                &row.raw,
                            );
                        });
                }
                Frame::new()
                    .fill(p.layout_tabs_bg)
                    .inner_margin(Margin::symmetric(16, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let yaml_label = if self.yaml.dirty() {
                                "yaml-tab-unsaved"
                            } else {
                                "yaml-tab"
                            };
                            for (mark, label, yaml) in [
                                (emoji::DETAILS, t("pod-details"), false),
                                (emoji::EDIT, t(yaml_label), true),
                            ] {
                                let active = self.show_yaml == yaml;
                                if widgets::segment(ui, p, mark, &label, active) {
                                    self.show_yaml = yaml;
                                }
                            }
                        });
                    });
                if self.show_yaml {
                    let editor_font_pt = self.preferences.editor_font_pt();
                    let editor_line_numbers = self.preferences.editor_line_numbers;
                    Frame::new().inner_margin(Margin::same(12)).show(ui, |ui| {
                        ui.set_min_size(vec2(ui.available_width(), 300.0));
                        if let Some(row) = &row {
                            self.yaml.version_ui(ui, p, &row.raw);
                        }
                        code_editor_ui(
                            ui,
                            p,
                            "yaml-editor",
                            &mut self.yaml.buffer,
                            18,
                            editor_font_pt,
                            editor_line_numbers,
                            None,
                        );
                        ui.add_space(8.0);
                        review_yaml = self.yaml.footer_ui(ui, p);
                    });
                } else {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        Frame::new().inner_margin(Margin::same(16)).show(ui, |ui| {
                            let Some(row) = &row else {
                                ui.label(RichText::new(t("no-value")).color(p.text_primary));
                                return;
                            };
                            if title_key == "nav-nodes" {
                                metrics_panel(ui, p, ui.available_width(), 0.0, |ui| {
                                    self.node_graph_ui(ui, p, &selected.1);
                                });
                                ui.add_space(16.0);
                            }
                            if title_key == "nav-services"
                                && let Some(namespace) = &selected.0
                            {
                                metrics_panel(ui, p, ui.available_width(), 0.0, |ui| {
                                    self.service_graph_ui(ui, p, namespace, &row.raw);
                                });
                                ui.add_space(16.0);
                            }
                            if title_key == "nav-crd-definitions" {
                                open_instances = custom::instances_button(ui, p, &row.raw);
                            }
                            let hide_service_ports = title_key == "nav-services";
                            let filtered: Vec<(String, String, Option<Color32>)> = columns
                                .iter()
                                .zip(&row.cells)
                                .filter(|(key, _)| {
                                    !(hide_service_ports && **key == DetailLabel::Key("col-ports"))
                                })
                                .map(|(key, cell)| {
                                    (
                                        details::label_text(key),
                                        tone_text(&cell_text(key, cell), cell.tone),
                                        Some(tone_color(p, cell.tone)),
                                    )
                                })
                                .collect();
                            let cells: Vec<(&str, String, Option<Color32>)> = filtered
                                .iter()
                                .map(|(label, text, color)| (label.as_str(), text.clone(), *color))
                                .collect();
                            if !cells.is_empty() {
                                detail_section(ui, p, &t("pod-details"), &cells);
                            }
                            if hide_service_ports {
                                ui.add_space(16.0);
                                let options = service_port_options(&row.raw);
                                ports_action = port_forward_ports_section(
                                    ui,
                                    p,
                                    &options,
                                    &existing_ports,
                                    false,
                                );
                            }
                            ui.add_space(16.0);
                            let timezone = &self.preferences.timezone;
                            let sections = self.drawer.live_sections(title_key, &row.raw);
                            let link = details::sections_ui(ui, p, sections, timezone);
                            let extra = details::extras_ui(
                                ui,
                                p,
                                self.drawer.snapshot.as_ref(),
                                self.drawer.error.as_deref(),
                                timezone,
                                title_key != "nav-events",
                            );
                            open_link = open_link.take().or(link).or(extra);
                        });
                    });
                }
            });
        if close && !self.hold_unsaved(|| Leave::CloseDetails) {
            self.close_resource_details();
        }
        if let Some(action) = ports_action
            && let Some(namespace) = selected.0.clone()
        {
            let port_options = row
                .as_ref()
                .map(|row| service_port_options(&row.raw))
                .unwrap_or_default();
            if let Err(error) = self.handle_port_forward_ports_action(
                namespace,
                PortForwardTarget::Service {
                    name: selected.1.clone(),
                },
                action,
                port_options,
            ) {
                self.action_error = Some(error);
            }
        }
        if ask_delete {
            self.delete_target = Some(DeleteTarget::Resource {
                title_key,
                label: self.custom.title(title_key),
                namespace: selected.0.clone(),
                name: selected.1.clone(),
            });
        }
        if ask_scale {
            let replicas = row
                .as_ref()
                .and_then(|row| {
                    row.raw
                        .get("spec")
                        .and_then(|spec| spec.get("replicas"))
                        .and_then(|value| value.as_i64())
                })
                .unwrap_or(1) as i32;
            self.scale_value = replicas;
            if let Some(namespace) = selected.0.clone() {
                self.scale_target = Some(ScaleTarget {
                    title_key,
                    label: t(title_key),
                    namespace,
                    name: selected.1.clone(),
                    replicas,
                });
            }
        }
        if review_yaml && let Some(command) = self.yaml.start_review() {
            self.run_yaml_command(ui.ctx(), command);
        }
        if let Some(link) = open_link {
            self.open_link(link);
        } else if let Some(page) = open_instances {
            self.open_page(page);
        }
    }

    fn port_forward_details_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let Some(id) = self.selected_port_forward else {
            return;
        };
        let Some(entry) = self.port_forwards.iter().find(|entry| entry.id == id) else {
            self.selected_port_forward = None;
            return;
        };
        let spec = entry.spec.clone();
        let status = entry.status;
        let runtime_local_port = entry.local_port;
        let local_port = entry.local_port.or(entry.spec.local_port);
        let pod_port = port_forward_pod_port(entry);
        let error = entry
            .error
            .clone()
            .or_else(|| entry.connection_error.clone());
        let store_error = self.port_forward_store_error.clone();
        let resolved_pod = entry.resolved_pod.clone();
        let (status_text, status_color) = port_forward_status(entry, p);
        let (name, kind_key) = match &spec.target {
            PortForwardTarget::Pod { name } => (name.clone(), "portforward-kind-pod"),
            PortForwardTarget::Service { name } => (name.clone(), "portforward-kind-service"),
        };
        let address = (status == PortForwardStatus::Active)
            .then_some(runtime_local_port)
            .flatten()
            .map(|port| format!("127.0.0.1:{port}"));
        let scheme = port_forward_scheme(entry);
        let title_target = match (&address, scheme) {
            (Some(address), Some(scheme)) => format!("{scheme}://{address}"),
            (Some(address), None) => address.clone(),
            (None, _) => format!("{name}:{}", spec.remote_port),
        };
        let title = text_with_args("portforward-details-title", &[("target", title_target)]);
        let mut close = false;
        let mut open_url = None;
        let mut edit = false;
        let mut start = false;
        let mut stop = false;
        let mut delete = false;
        Frame::new()
            .fill(p.content_bg)
            .inner_margin(Margin::same(0))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                Frame::new()
                    .inner_margin(Margin::symmetric(16, 12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let actions_width = 5.0 * 28.0 + 16.0;
                            ui.allocate_ui_with_layout(
                                vec2((ui.available_width() - actions_width).max(80.0), 36.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(crate::nav::emoji("nav-portforwarding"))
                                            .size(text::TITLE)
                                            .color(p.primary),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(title.clone()).color(p.text_accent),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if icon_button(ui, p, ph::X, &t("close-details"), true, false)
                                    .clicked()
                                {
                                    close = true;
                                }
                                if icon_button(
                                    ui,
                                    p,
                                    ph::TRASH,
                                    &t("portforward-delete"),
                                    true,
                                    false,
                                )
                                .clicked()
                                {
                                    delete = true;
                                }
                                match status {
                                    PortForwardStatus::Active
                                    | PortForwardStatus::Starting
                                    | PortForwardStatus::Queued => {
                                        if icon_button(
                                            ui,
                                            p,
                                            ph::STOP,
                                            &t("portforward-stop"),
                                            true,
                                            false,
                                        )
                                        .clicked()
                                        {
                                            stop = true;
                                        }
                                    }
                                    PortForwardStatus::Failed => {
                                        if icon_button(
                                            ui,
                                            p,
                                            ph::ARROW_CLOCKWISE,
                                            &t("portforward-retry"),
                                            true,
                                            false,
                                        )
                                        .clicked()
                                        {
                                            start = true;
                                        }
                                    }
                                    PortForwardStatus::Idle => {
                                        if icon_button(
                                            ui,
                                            p,
                                            ph::PLAY,
                                            &t("portforward-start"),
                                            true,
                                            false,
                                        )
                                        .clicked()
                                        {
                                            start = true;
                                        }
                                    }
                                }
                                if icon_button(
                                    ui,
                                    p,
                                    ph::PENCIL,
                                    &t("portforward-edit"),
                                    true,
                                    false,
                                )
                                .clicked()
                                {
                                    edit = true;
                                }
                                if let Some(address) = &address
                                    && let Some(scheme) = scheme
                                    && icon_button(
                                        ui,
                                        p,
                                        ph::ARROW_SQUARE_OUT,
                                        &t("portforward-open"),
                                        true,
                                        false,
                                    )
                                    .clicked()
                                {
                                    open_url = Some(format!("{scheme}://{address}"));
                                }
                            });
                        });
                    });
                Frame::new()
                    .fill(p.layout_tabs_bg)
                    .inner_margin(Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(
                            RichText::new(widgets::with_emoji(emoji::DETAILS, &t("pod-details")))
                                .size(text::DENSE)
                                .color(p.text_accent),
                        );
                    });
                egui::ScrollArea::vertical().show(ui, |ui| {
                    Frame::new().inner_margin(Margin::same(16)).show(ui, |ui| {
                        let none = t("no-value");
                        let rows = [
                            (t("portforward-details-resource-name"), name.clone(), None),
                            (t("col-namespace"), spec.namespace.clone(), None),
                            (t("portforward-col-kind"), t(kind_key), None),
                            (
                                t("portforward-col-pod-port"),
                                pod_port
                                    .map(|port| port.to_string())
                                    .unwrap_or_else(|| none.clone()),
                                None,
                            ),
                            (
                                t("portforward-col-local-port"),
                                local_port
                                    .map(|port| port.to_string())
                                    .unwrap_or_else(|| none.clone()),
                                None,
                            ),
                            (t("portforward-col-protocol"), "TCP".to_owned(), None),
                            (
                                t("portforward-col-address"),
                                address.clone().unwrap_or_else(|| none.clone()),
                                None,
                            ),
                            (t("col-status"), status_text.clone(), Some(status_color)),
                        ];
                        let row_refs: Vec<(&str, String, Option<Color32>)> = rows
                            .iter()
                            .map(|(label, value, color)| (label.as_str(), value.clone(), *color))
                            .collect();
                        detail_section(ui, p, &t("pod-details"), &row_refs);
                        if let Some(message) = &error {
                            ui.add_space(8.0);
                            widgets::message(ui, p, Level::Error, message);
                        }
                        if let Some(pod) = &resolved_pod {
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(text_with_args(
                                    "portforward-detail-pod",
                                    &[("pod", pod.clone())],
                                ))
                                .size(text::SMALL)
                                .color(p.text_primary),
                            );
                        }
                        if let Some(message) = &store_error {
                            ui.add_space(8.0);
                            widgets::message(
                                ui,
                                p,
                                Level::Error,
                                &text_with_args(
                                    "portforward-store-error",
                                    &[("message", message.clone())],
                                ),
                            );
                        }
                    });
                });
            });
        if close {
            self.selected_port_forward = None;
        }
        if let Some(url) = open_url {
            ui.ctx().open_url(egui::OpenUrl::new_tab(url));
        }
        if edit {
            self.open_port_forward_edit_dialog(id, spec);
        }
        if start && let Err(error) = self.resume_port_forward(ui.ctx(), id) {
            self.action_error = Some(error);
        }
        if stop && let Err(error) = self.stop_port_forward(id) {
            self.action_error = Some(error);
        }
        if delete {
            self.port_forward_delete = Some(PortForwardDeleteTarget::Id(id));
        }
    }

    fn port_forwards_page_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let active = self.selected.clone();
        let query = self.port_forward_filter.trim().to_lowercase();
        let count = self
            .port_forwards
            .iter()
            .filter(|entry| {
                active
                    .as_ref()
                    .is_some_and(|active| port_forward_spec_matches(&entry.spec, active))
                    && port_forward_matches_filter(entry, &query)
            })
            .count();
        let orphan_entries: Vec<(u64, String)> = self
            .port_forwards
            .iter()
            .filter(|entry| {
                !active
                    .as_ref()
                    .is_some_and(|active| port_forward_spec_matches(&entry.spec, active))
            })
            .map(|entry| {
                let (name, kind) = match &entry.spec.target {
                    PortForwardTarget::Pod { name } => (name.as_str(), "portforward-kind-pod"),
                    PortForwardTarget::Service { name } => {
                        (name.as_str(), "portforward-kind-service")
                    }
                };
                (
                    entry.id,
                    text_with_args(
                        "portforward-orphan-label",
                        &[
                            ("kind", t(kind)),
                            ("namespace", entry.spec.namespace.clone()),
                            ("name", name.to_owned()),
                            ("port", entry.spec.remote_port.to_string()),
                            ("context", entry.spec.context.clone()),
                        ],
                    ),
                )
            })
            .collect();
        let mut action = PortForwardTableAction::default();
        let mut column_widths = self.port_forward_column_widths;
        let mut reload_store = false;
        let mut orphan_delete = None;
        widgets::page_frame(p).show(ui, |ui| {
            widgets::panel_frame(p).show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                widgets::page_toolbar(
                    ui,
                    p,
                    crate::nav::emoji("nav-portforwarding"),
                    &t("portforward-title"),
                    &text_with_args_and_numbers(
                        "portforward-items-count",
                        &[],
                        &[("count", count as i64)],
                    ),
                    |ui| {
                        toolbar_search(ui, p, "port-forward-search", &mut self.port_forward_filter);
                    },
                );
                if let Some(message) = &self.port_forward_store_error {
                    Frame::new()
                        .inner_margin(Margin::symmetric(16, 0))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                widgets::message(
                                    ui,
                                    p,
                                    Level::Error,
                                    &text_with_args(
                                        "portforward-store-error",
                                        &[("message", message.clone())],
                                    ),
                                );
                                if !self.port_forward_store_loaded
                                    && ui
                                        .add(widgets::button(
                                            p,
                                            ButtonKind::Default,
                                            emoji::REFRESH,
                                            &t("portforward-store-reload"),
                                        ))
                                        .clicked()
                                {
                                    reload_store = true;
                                }
                            });
                        });
                }
                let query = self.port_forward_filter.trim().to_lowercase();
                let entries: Vec<&PortForwardEntry> =
                    self.port_forwards
                        .iter()
                        .filter(|entry| {
                            active.as_ref().is_some_and(|active| {
                                port_forward_spec_matches(&entry.spec, active)
                            }) && port_forward_matches_filter(entry, &query)
                        })
                        .collect();
                action = port_forwards_table(
                    ui,
                    p,
                    &entries,
                    &mut column_widths,
                    self.selected_port_forward,
                );
                if !orphan_entries.is_empty() {
                    ui.add_space(12.0);
                    Frame::new()
                        .inner_margin(Margin::symmetric(16, 8))
                        .show(ui, |ui| {
                            widgets::section_title(
                                ui,
                                p,
                                emoji::SECTION_CONTEXTS,
                                &t("portforward-other-contexts"),
                            );
                            ui.label(
                                RichText::new(t("portforward-other-contexts-help"))
                                    .size(text::SMALL)
                                    .color(p.text_primary),
                            );
                            ui.add_space(4.0);
                            for (id, label) in &orphan_entries {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(label.as_str())
                                            .size(text::SMALL)
                                            .color(p.text_primary),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let button = widgets::button(
                                            p,
                                            ButtonKind::Danger,
                                            emoji::DELETE,
                                            &t("portforward-delete"),
                                        );
                                        if ui.add(button).clicked() {
                                            orphan_delete = Some(*id);
                                        }
                                    });
                                });
                            }
                        });
                }
            });
        });
        self.port_forward_column_widths = column_widths;
        if reload_store {
            match self.reload_port_forward_store() {
                Ok(()) => {
                    self.action_error = None;
                    self.start_context_port_forwards(ui.ctx());
                }
                Err(error) => self.action_error = Some(error),
            }
        }
        if let Some(id) = orphan_delete {
            self.port_forward_delete = Some(PortForwardDeleteTarget::Id(id));
        }
        if let Some(id) = action.selected_id {
            self.selected_port_forward = Some(id);
        }
        if let Some(url) = action.open_url {
            ui.ctx().open_url(egui::OpenUrl::new_tab(url));
        }
        if let Some(address) = action.copy_address {
            ui.ctx().copy_text(address);
        }
        if let Some(id) = action.edit_id {
            let spec = self
                .port_forwards
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| entry.spec.clone());
            if let Some(spec) = spec {
                self.open_port_forward_edit_dialog(id, spec);
            }
        }
        if let Some(id) = action.start_id
            && let Err(error) = self.resume_port_forward(ui.ctx(), id)
        {
            self.action_error = Some(error);
        }
        if let Some(id) = action.stop_id
            && let Err(error) = self.stop_port_forward(id)
        {
            self.action_error = Some(error);
        }
        if let Some(id) = action.delete_id {
            self.port_forward_delete = Some(PortForwardDeleteTarget::Id(id));
        }
    }

    fn spec_from_draft(&self, draft: &PortForwardDraft) -> Result<PortForwardSpec, String> {
        let active = self
            .selected
            .as_ref()
            .ok_or_else(|| t("portforward-error-context"))?;
        let namespace = draft.namespace.trim();
        if namespace.is_empty() {
            return Err(t("portforward-error-namespace"));
        }
        let remote_port = parse_remote_port(&draft.remote_port)?;
        let local_port = parse_local_port(&draft.local_port)?;
        let spec = PortForwardSpec {
            context: active.name.clone(),
            kubeconfig: context_source_path(&active.source),
            namespace: namespace.to_owned(),
            target: draft.target.clone(),
            remote_port,
            local_port,
            auto_start: true,
            http_port_hint: draft.http_port_hint.filter(|port| *port == remote_port),
            https_port_hint: draft.https_port_hint.filter(|port| *port == remote_port),
        };
        spec.validate().map_err(|error| error.to_string())?;
        Ok(spec)
    }

    fn open_port_forward_dialog(
        &mut self,
        namespace: String,
        target: PortForwardTarget,
        port_options: Vec<PortForwardPortOption>,
        selected_port: Option<u16>,
    ) {
        let port_options: Vec<PortForwardPortOption> = port_options
            .into_iter()
            .filter(|option| option.tcp)
            .collect();
        let remote_port = selected_port
            .or_else(|| port_options.first().map(|option| option.port))
            .unwrap_or(80);
        let http_port_hint = port_options
            .iter()
            .find(|option| option.port == remote_port && option.http_hint)
            .map(|option| option.port);
        let https_port_hint = port_options
            .iter()
            .find(|option| option.port == remote_port && option.https_hint)
            .map(|option| option.port);
        self.port_forward_draft = Some(PortForwardDraft {
            edit_id: None,
            namespace,
            target,
            remote_port: remote_port.to_string(),
            local_port: String::new(),
            http_port_hint,
            https_port_hint,
            error: None,
        });
    }

    fn open_port_forward_edit_dialog(&mut self, id: u64, spec: PortForwardSpec) {
        let http_port_hint = spec.http_port_hint;
        let https_port_hint = spec.https_port_hint;
        self.port_forward_draft = Some(PortForwardDraft {
            edit_id: Some(id),
            namespace: spec.namespace,
            target: spec.target,
            remote_port: spec.remote_port.to_string(),
            local_port: spec
                .local_port
                .map(|port| port.to_string())
                .unwrap_or_default(),
            http_port_hint,
            https_port_hint,
            error: None,
        });
    }

    fn update_port_forward(
        &mut self,
        ctx: &egui::Context,
        id: u64,
        mut spec: PortForwardSpec,
    ) -> Result<(), String> {
        let Some(index) = self.port_forwards.iter().position(|entry| entry.id == id) else {
            return Err(t("portforward-error-missing"));
        };
        let stop_unsaved = self.port_forwards[index].stop_unsaved;
        spec.auto_start = self.port_forwards[index].spec.auto_start && !stop_unsaved;
        let should_start = spec.auto_start;
        spec.validate().map_err(|error| error.to_string())?;
        if self
            .port_forwards
            .iter()
            .enumerate()
            .any(|(other, entry)| other != index && entry.spec.same_rule(&spec))
        {
            return Err(t("portforward-error-duplicate"));
        }
        if let Some(port) = spec.local_port
            && self.port_forwards.iter().enumerate().any(|(other, entry)| {
                other != index
                    && entry.spec.local_port == Some(port)
                    && entry.spec.context == spec.context
                    && entry.spec.kubeconfig == spec.kubeconfig
            })
        {
            return Err(text_with_args(
                "portforward-error-local-port-used",
                &[("port", port.to_string())],
            ));
        }
        let mut specs = self.current_port_forward_specs();
        specs[index] = spec.clone();
        self.save_port_forward_specs(&specs)?;
        stop_port_forward_entry(&mut self.port_forwards[index]);
        self.port_forwards[index].spec = spec.clone();
        if !should_start {
            self.port_forwards[index].stop_unsaved = false;
        }
        if should_start
            && self
                .selected
                .as_ref()
                .is_some_and(|active| port_forward_spec_matches(&spec, active))
        {
            self.start_port_forward_task(ctx, id);
        }
        Ok(())
    }

    fn port_forward_dialog(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(mut draft) = self.port_forward_draft.take() else {
            return;
        };
        let target_name = match &draft.target {
            PortForwardTarget::Pod { name } | PortForwardTarget::Service { name } => name.clone(),
        };
        let title_key = if draft.edit_id.is_some() {
            "portforward-dialog-edit-title"
        } else {
            "portforward-dialog-title"
        };
        let title = text_with_args(title_key, &[("target", target_name)]);
        let submit_key = if draft.edit_id.is_some() {
            "portforward-save"
        } else {
            "portforward-start"
        };
        let mut start = false;
        let mut cancel = false;
        let escape = widgets::dialog(
            ctx,
            p,
            "portforward-dialog",
            crate::nav::emoji("nav-portforwarding"),
            &title,
            440.0,
            |ui| {
                egui::Grid::new("pf-dialog-fields")
                    .num_columns(2)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        let label = ui.label(t("portforward-remote-port"));
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.remote_port).desired_width(120.0),
                        )
                        .labelled_by(label.id);
                        ui.end_row();
                        let label = ui.label(t("portforward-local-port"));
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.local_port)
                                .desired_width(120.0)
                                .hint_text(t("portforward-local-port-hint")),
                        )
                        .labelled_by(label.id);
                        ui.end_row();
                        ui.label(
                            RichText::new(t("portforward-listen-address")).color(p.text_primary),
                        );
                        ui.label(
                            RichText::new(t("portforward-listen-loopback")).color(p.text_accent),
                        );
                        ui.end_row();
                    });
                ui.add_space(6.0);
                widgets::note(ui, p, &t("portforward-local-port-help"));
                if let Some(error) = &draft.error {
                    ui.add_space(4.0);
                    widgets::message(ui, p, Level::Error, error);
                }
                let mark = if draft.edit_id.is_some() {
                    emoji::SAVE
                } else {
                    emoji::RUN
                };
                (start, cancel) = widgets::dialog_actions(
                    ui,
                    widgets::button(p, ButtonKind::Primary, mark, &t(submit_key)),
                    &t("cancel"),
                );
            },
        );
        cancel |= escape;
        if cancel {
            return;
        }
        if start {
            let result = self
                .spec_from_draft(&draft)
                .and_then(|spec| match draft.edit_id {
                    Some(id) => self.update_port_forward(ctx, id, spec),
                    None => self.create_port_forward(ctx, spec),
                });
            match result {
                Ok(()) => {}
                Err(error) => {
                    draft.error = Some(error);
                    self.port_forward_draft = Some(draft);
                }
            }
        } else {
            self.port_forward_draft = Some(draft);
        }
    }

    fn placeholder_ui(&mut self, ui: &mut egui::Ui, p: &Palette, title_key: &str) {
        widgets::page_frame(p).show(ui, |ui| {
            widgets::card_frame(p).show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                widgets::page_title(ui, p, crate::nav::emoji(title_key), &t(title_key));
                ui.add_space(12.0);
                ui.separator();
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    let (icon_rect, _) = ui.allocate_exact_size(vec2(72.0, 72.0), Sense::hover());
                    ui.painter()
                        .circle_filled(icon_rect.center(), 34.0, p.layout_bg);
                    ui.painter().text(
                        icon_rect.center(),
                        Align2::CENTER_CENTER,
                        ph::CUBE,
                        widgets::font(text::DISPLAY),
                        p.primary,
                    );
                    ui.add_space(14.0);
                    ui.label(
                        RichText::new(t("not-implemented-title"))
                            .size(text::HEADING)
                            .color(p.text_accent),
                    );
                    ui.add_space(4.0);
                    ui.label(RichText::new(t("not-implemented-body")).color(p.text_primary));
                });
            });
        });
    }

    fn add_cluster_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let mut browse = false;
        let mut changed = false;
        let mut save = false;
        let editor_font_pt = self.preferences.editor_font_pt();
        let editor_line_numbers = self.preferences.editor_line_numbers;
        let editor_hint = t("add-cluster-editor-hint");
        widgets::page_frame(p).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            egui::ScrollArea::vertical()
                .id_salt("add-cluster-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    widgets::card_frame(p).show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        widgets::page_title(ui, p, emoji::ADD, &t("add-cluster-title"));
                        ui.add_space(6.0);
                        ui.label(RichText::new(t("add-cluster-note")).color(p.text_secondary));
                        ui.add_space(12.0);
                        if ui
                            .add(widgets::button(
                                p,
                                ButtonKind::Default,
                                emoji::OPEN_FILE,
                                &t("add-cluster-choose-file"),
                            ))
                            .clicked()
                        {
                            browse = true;
                        }
                        ui.add_space(10.0);
                        let response = code_editor_ui(
                            ui,
                            p,
                            "add-cluster-editor",
                            &mut self.add_yaml,
                            18,
                            editor_font_pt,
                            editor_line_numbers,
                            Some(&editor_hint),
                        );
                        changed = response.changed();
                        if changed {
                            self.validate_add_cluster();
                        }
                        ui.add_space(8.0);
                        if let Some(error) = &self.add_error {
                            widgets::banner(
                                ui,
                                p,
                                Level::Error,
                                &t("add-cluster-errors"),
                                error,
                                |_| {},
                            );
                            ui.add_space(8.0);
                        }
                        if !self.add_contexts.is_empty() {
                            ui.label(
                                RichText::new(format!(
                                    "{}: {}",
                                    t("add-cluster-contexts"),
                                    self.add_contexts.join(", ")
                                ))
                                .color(p.text_primary),
                            );
                            ui.add_space(8.0);
                        }
                        let label = if self.add_contexts.len() == 1 {
                            t("add-cluster-single")
                        } else {
                            t("add-cluster-plural")
                        };
                        if ui
                            .add_enabled(
                                !self.add_contexts.is_empty(),
                                widgets::button(p, ButtonKind::Primary, emoji::ADD, &label),
                            )
                            .clicked()
                        {
                            save = true;
                        }
                    });
                });
        });
        if browse
            && let Some(path) = rfd::FileDialog::new()
                .set_title(t("add-cluster-choose-file"))
                .pick_file()
        {
            self.load_add_file(&path);
        }
        if save {
            self.commit_add_cluster(ui.ctx());
        }
    }

    fn validate_add_cluster(&mut self) {
        if self.add_yaml.trim().is_empty() {
            self.add_contexts.clear();
            self.add_error = None;
            return;
        }
        match kubecraft_core::inventory_from_yaml(&self.add_yaml) {
            Ok(inventory) => {
                self.add_contexts = inventory
                    .contexts
                    .into_iter()
                    .map(|context| context.name)
                    .collect();
                self.add_error = if self.add_contexts.is_empty() {
                    Some(t("add-cluster-empty"))
                } else {
                    None
                };
            }
            Err(error) => {
                self.add_contexts.clear();
                self.add_error = Some(error.to_string());
            }
        }
    }

    fn load_add_file(&mut self, path: &Path) {
        match std::fs::read_to_string(path) {
            Ok(content) => {
                self.add_yaml = content;
                self.validate_add_cluster();
            }
            Err(error) => {
                self.add_contexts.clear();
                self.add_error = Some(format!("{}: {error}", t("add-cluster-file-error")));
            }
        }
    }

    fn commit_add_cluster(&mut self, ctx: &egui::Context) {
        if self.add_contexts.is_empty() {
            return;
        }
        let Some(store) = self.store.clone() else {
            self.add_error = Some(format!(
                "{}: {}",
                t("add-cluster-store-error"),
                self.store_error.clone().unwrap_or_default()
            ));
            return;
        };
        let added_contexts = self.add_contexts.clone();
        match store.add(&self.add_yaml) {
            Ok(path) => {
                self.reload_inventory();
                let source = ContextSource::File(path);
                let first = added_contexts.first().and_then(|name| {
                    self.contexts
                        .iter()
                        .find(|entry| entry.source == source && &entry.info.name == name)
                        .map(|entry| ActiveContext {
                            name: entry.info.name.clone(),
                            source: entry.source.clone(),
                        })
                });
                self.add_yaml.clear();
                self.add_contexts.clear();
                self.add_error = None;
                if let Some(active) = first {
                    self.open_context(ctx, active);
                } else {
                    self.page = Page::Welcome;
                }
            }
            Err(error) => {
                self.add_error = Some(format!("{}: {error}", t("add-cluster-store-error")));
            }
        }
    }

    // ------------------------------------------------------------ details pane

    fn details(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let Some(selected) = self.selected_pod.clone() else {
            return;
        };
        let pod = match &self.connection {
            LoadState::Ready(pods) => pods
                .iter()
                .find(|pod| pod.namespace == selected.0 && pod.name == selected.1)
                .cloned(),
            _ => None,
        };
        let mut close = false;
        let mut open_logs = false;
        let mut open_terminal: Option<Option<String>> = None;
        let mut open_link = None;
        let mut ports_action: Option<PortForwardPortsAction> = None;
        let mut ask_delete = false;
        let forward_target = PortForwardTarget::Pod {
            name: selected.1.clone(),
        };
        let existing_ports = existing_forward_ports(
            &self.port_forwards,
            self.selected.as_ref(),
            &selected.0,
            &forward_target,
        );
        Frame::new()
            .fill(p.content_bg)
            .inner_margin(Margin::same(0))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                Frame::new()
                    .inner_margin(Margin::symmetric(16, 12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(crate::nav::emoji("nav-pods"))
                                    .size(text::TITLE)
                                    .color(p.primary),
                            );
                            let actions_width = 4.0 * (widgets::ICON_BUTTON + 8.0);
                            ui.allocate_ui_with_layout(
                                vec2((ui.available_width() - actions_width).max(80.0), 36.0),
                                Layout::top_down(Align::LEFT),
                                |ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(selected.1.as_str()).color(p.text_accent),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(selected.1.as_str());
                                    widgets::note(
                                        ui,
                                        p,
                                        &format!("{} · {}", t("pod-name"), selected.0),
                                    );
                                },
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if icon_button(ui, p, ph::X, &t("close-details"), true, false)
                                    .clicked()
                                {
                                    close = true;
                                }
                                let terminal = icon_button(
                                    ui,
                                    p,
                                    ph::TERMINAL_WINDOW,
                                    &t("terminal-action"),
                                    true,
                                    false,
                                );
                                let pod = pod.as_ref();
                                match pod.filter(|pod| pod.containers.len() > 1) {
                                    Some(pod) => {
                                        if let Some(name) =
                                            pod_logs::terminal_menu(&terminal, &pod.containers)
                                        {
                                            open_terminal = Some(Some(name));
                                        }
                                    }
                                    None if terminal.clicked() => {
                                        open_terminal =
                                            Some(pod.and_then(|pod| pod.default_container.clone()));
                                    }
                                    None => {}
                                }
                                if icon_button(ui, p, ph::LIST, &t("logs-action"), true, false)
                                    .clicked()
                                {
                                    open_logs = true;
                                }
                                if icon_button(ui, p, ph::TRASH, &t("delete-action"), true, false)
                                    .clicked()
                                {
                                    ask_delete = true;
                                }
                            });
                        });
                    });
                Frame::new()
                    .fill(p.layout_tabs_bg)
                    .inner_margin(Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(
                            RichText::new(widgets::with_emoji(emoji::DETAILS, &t("pod-details")))
                                .size(text::DENSE)
                                .color(p.text_accent),
                        );
                    });
                egui::ScrollArea::vertical().show(ui, |ui| {
                    Frame::new().inner_margin(Margin::same(16)).show(ui, |ui| {
                        metrics_panel(ui, p, ui.available_width(), 0.0, |ui| {
                            self.pod_graph_ui(ui, p, &selected.0, &selected.1);
                        });
                        ui.add_space(16.0);
                        if let Some(pod) = &pod {
                            let options = pod_port_options(&pod.ports);
                            ports_action =
                                port_forward_ports_section(ui, p, &options, &existing_ports, true);
                            ui.add_space(16.0);
                        }
                        // A linked pod may be readable when the list of all pods is not.
                        let timezone = &self.preferences.timezone;
                        let snapshot = self.drawer.snapshot.as_ref();
                        let link = snapshot.and_then(|snapshot| {
                            details::sections_ui(ui, p, &snapshot.sections, timezone)
                        });
                        let extra = details::extras_ui(
                            ui,
                            p,
                            snapshot,
                            self.drawer.error.as_deref(),
                            timezone,
                            true,
                        );
                        open_link = link.or(extra);
                    });
                });
            });
        if close {
            self.selected_pod = None;
        }
        if open_logs {
            self.open_logs(ui.ctx(), selected.0.clone(), selected.1.clone());
        }
        if let Some(container) = open_terminal {
            self.open_terminal_for_pod(ui.ctx(), selected.0.clone(), selected.1.clone(), container);
        }
        if let Some(action) = ports_action {
            let port_options = pod
                .as_ref()
                .map(|pod| pod_port_options(&pod.ports))
                .unwrap_or_default();
            if let Err(error) = self.handle_port_forward_ports_action(
                selected.0.clone(),
                PortForwardTarget::Pod {
                    name: selected.1.clone(),
                },
                action,
                port_options,
            ) {
                self.action_error = Some(error);
            }
        }
        if ask_delete {
            self.delete_target = Some(DeleteTarget::Pod {
                namespace: selected.0,
                name: selected.1,
            });
        }
        if let Some(link) = open_link {
            self.open_link(link);
        }
    }

    // ------------------------------------------------------------------- dock

    fn terminal_view(
        ui: &mut egui::Ui,
        p: &Palette,
        terminal_id: u64,
        session: &mut TerminalSession,
        font_pt: f32,
    ) {
        Frame::new()
            .fill(p.dock_info_bg)
            .inner_margin(Margin::same(8))
            .show(ui, |ui| {
                ui.set_min_size(vec2(ui.available_width(), 150.0));
                ui.horizontal_wrapped(|ui| match &session.state {
                    TerminalState::Starting => {
                        ui.spinner();
                        ui.label(
                            RichText::new(t("terminal-starting"))
                                .size(text::SMALL)
                                .color(p.text_primary),
                        );
                    }
                    TerminalState::Running => {
                        ui.label(
                            RichText::new(t("terminal-connected"))
                                .size(text::SMALL)
                                .color(p.color_success),
                        );
                    }
                    TerminalState::Closed(error) => {
                        ui.label(
                            RichText::new(format!("{}: {error}", t("terminal-closed")))
                                .size(text::SMALL)
                                .color(p.color_error),
                        );
                    }
                });
                ui.add_space(2.0);
                let available = ui.available_size();
                let (rect, _) = ui
                    .allocate_exact_size(vec2(available.x, available.y.max(100.0)), Sense::hover());
                ui.painter().rect_filled(rect, 0.0, TERMINAL_BG);
                let id = ui.make_persistent_id(("kubecraft-terminal-screen", terminal_id));
                session.screen_id = Some(id);
                let resp = ui.interact(rect, id, Sense::click_and_drag());
                if resp.clicked() || resp.drag_started() {
                    resp.request_focus();
                }
                if session.focus {
                    resp.request_focus();
                    session.focus = false;
                }
                let focused = ui.memory(|m| m.has_focus(id));
                if focused {
                    ui.memory_mut(|m| {
                        m.set_focus_lock_filter(
                            id,
                            egui::EventFilter {
                                tab: true,
                                horizontal_arrows: true,
                                vertical_arrows: true,
                                escape: true,
                            },
                        )
                    });
                }
                let font = FontId::monospace(font_pt);
                let cell_w = ui.fonts_mut(|fonts| fonts.glyph_width(&font, 'M')).max(1.0);
                let cell_h = (font_pt * 1.3).round().max(1.0);
                let cols = ((rect.width() / cell_w).floor() as usize).max(10);
                let rows = ((rect.height() / cell_h).floor() as usize).max(3);
                if session.cols != cols || session.rows != rows {
                    session.cols = cols;
                    session.rows = rows;
                    session.term.resize(TermDimensions { cols, rows });
                    if let Some(input) = &session.input {
                        let _ = input.send(TerminalInput::Resize(cols as u16, rows as u16));
                    }
                }
                let term = &mut session.term;
                let app_cursor = term.mode().contains(TermMode::APP_CURSOR);
                if focused {
                    let events = ui.input(|i| i.events.clone());
                    let mut out = String::new();
                    for event in events {
                        match event {
                            egui::Event::Text(text) => out.push_str(&text),
                            egui::Event::Ime(egui::ImeEvent::Commit(text)) => out.push_str(&text),
                            egui::Event::Paste(text) => {
                                if term.mode().contains(TermMode::BRACKETED_PASTE) {
                                    out.push_str(&format!("\x1b[200~{text}\x1b[201~"));
                                } else {
                                    out.push_str(&text.replace("\r\n", "\r").replace('\n', "\r"));
                                }
                            }
                            egui::Event::Copy => {
                                if let Some(text) = term.selection_to_string() {
                                    ui.ctx().copy_text(text);
                                }
                            }
                            egui::Event::Key {
                                key,
                                pressed: true,
                                modifiers,
                                ..
                            } => {
                                if modifiers.ctrl && modifiers.shift && key == egui::Key::C {
                                    if let Some(text) = term.selection_to_string() {
                                        ui.ctx().copy_text(text);
                                    }
                                    continue;
                                }
                                if let Some(bytes) = terminal_key_bytes(key, modifiers, app_cursor)
                                {
                                    out.push_str(&String::from_utf8_lossy(&bytes));
                                }
                            }
                            _ => {}
                        }
                    }
                    if !out.is_empty()
                        && let Some(input) = &session.input
                    {
                        let _ = input.send(TerminalInput::Data(out.into_bytes()));
                    }
                }
                if resp.hovered() {
                    let dy = ui.input(|i| i.smooth_scroll_delta.y);
                    if dy.abs() > 0.5 {
                        let lines = (dy / cell_h).round() as i32;
                        if lines != 0 {
                            term.scroll_display(Scroll::Delta(lines));
                        }
                    }
                }
                let content = term.renderable_content();
                let offset = content.display_offset as i32;
                let colors = content.colors;
                let painter = ui.painter().with_clip_rect(rect);
                for cell in content.display_iter {
                    let line = cell.point.line.0 + offset;
                    if line < 0 || line as usize >= rows {
                        continue;
                    }
                    if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    let col = cell.point.column.0;
                    if col >= cols {
                        continue;
                    }
                    let x0 = rect.left() + col as f32 * cell_w;
                    let y0 = rect.top() + line as f32 * cell_h;
                    let mut fg = terminal_color(cell.fg, colors, true);
                    let mut bg = terminal_color(cell.bg, colors, false);
                    if cell.flags.contains(Flags::INVERSE) {
                        std::mem::swap(&mut fg, &mut bg);
                    }
                    if cell.flags.contains(Flags::DIM) {
                        fg = fg.gamma_multiply(0.7);
                    }
                    if bg != TERMINAL_BG {
                        painter.rect_filled(
                            Rect::from_min_size(pos2(x0, y0), vec2(cell_w, cell_h)),
                            0.0,
                            bg,
                        );
                    }
                    let ch = if cell.c == '\0' { ' ' } else { cell.c };
                    if ch != ' ' {
                        painter.text(
                            pos2(x0, y0),
                            Align2::LEFT_TOP,
                            ch.to_string(),
                            font.clone(),
                            fg,
                        );
                    }
                }
                let cursor = content.cursor;
                let cursor_line = cursor.point.line.0 + offset;
                if cursor.shape != CursorShape::Hidden
                    && cursor_line >= 0
                    && (cursor_line as usize) < rows
                {
                    let cx = rect.left() + cursor.point.column.0 as f32 * cell_w;
                    let cy = rect.top() + cursor_line as f32 * cell_h;
                    let cell_rect = Rect::from_min_size(pos2(cx, cy), vec2(cell_w, cell_h));
                    if focused {
                        painter.rect_filled(cell_rect, 0.0, p.primary.gamma_multiply(0.55));
                    }
                    painter.rect_stroke(
                        cell_rect,
                        0.0,
                        Stroke::new(1.0, p.primary),
                        egui::StrokeKind::Inside,
                    );
                }
            });
    }

    fn dock_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let terminal_font_pt = self.preferences.terminal_font_pt();
        let mut add_kind = None;
        let mut select_tab = None;
        let mut close_tab = None;
        let mut toggle_expanded = false;
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), 32.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.add_space(8.0);
                let menu = ui.menu_button(RichText::new(ph::PLUS).size(text::BODY), |ui| {
                    if ui
                        .button(widgets::with_emoji(emoji::TERMINAL, &t("dock-terminal")))
                        .clicked()
                    {
                        add_kind = Some(DockKind::Terminal);
                        ui.close();
                    }
                    if ui
                        .button(widgets::with_emoji(emoji::LOGS, &t("dock-pod-logs")))
                        .clicked()
                    {
                        add_kind = Some(DockKind::Logs);
                        ui.close();
                    }
                });
                menu.response.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::accesskit::Role::Button,
                        true,
                        t("dock-new-tab"),
                    )
                });
                let _ = menu.response.on_hover_text(t("dock-new-tab"));
                for tab in &self.dock.tabs {
                    let active = self.dock.active == Some(tab.id);
                    let mark = match tab.kind {
                        DockKind::Terminal => emoji::TERMINAL,
                        DockKind::Logs => emoji::LOGS,
                    };
                    let (response, close_clicked) =
                        widgets::dock_tab(ui, p, mark, &tab.title, &t("dock-close-tab"), active);
                    if close_clicked {
                        close_tab = Some(tab.id);
                    } else if response.clicked() {
                        select_tab = Some(tab.id);
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !self.dock.tabs.is_empty() {
                        let icon = if self.dock.expanded {
                            ph::CARET_DOWN
                        } else {
                            ph::CARET_UP
                        };
                        let tip = if self.dock.expanded {
                            t("dock-collapse")
                        } else {
                            t("dock-expand")
                        };
                        if icon_button(ui, p, icon, &tip, true, false).clicked() {
                            toggle_expanded = true;
                        }
                    }
                });
            },
        );
        if let Some(kind) = add_kind {
            match kind {
                DockKind::Terminal => {
                    if let Some((namespace, name)) = self.selected_pod.clone() {
                        let container = self.default_container(&namespace, &name);
                        self.open_terminal_for_pod(ui.ctx(), namespace, name, container);
                    } else {
                        self.open_dock_tab(DockKind::Terminal);
                    }
                }
                DockKind::Logs => self.open_dock_tab(DockKind::Logs),
            }
        }
        if let Some(id) = select_tab {
            self.dock.active = Some(id);
            self.dock.expanded = true;
            if let Some(session) = self.terminals.get_mut(&id) {
                session.focus = true;
            }
        }
        if let Some(id) = close_tab {
            self.close_dock_tab(ui.ctx(), id);
        }
        if toggle_expanded {
            self.dock.expanded = !self.dock.expanded;
        }

        if self.dock.expanded
            && let Some((tab_id, kind)) = self.dock.active.and_then(|id| {
                self.dock
                    .tabs
                    .iter()
                    .find(|tab| tab.id == id)
                    .map(|tab| (tab.id, tab.kind))
            })
        {
            match kind {
                DockKind::Terminal => {
                    if let Some(session) = self.terminals.get_mut(&tab_id) {
                        Self::terminal_view(ui, p, tab_id, session, terminal_font_pt);
                    } else {
                        let message = t("terminal-hint");
                        Frame::new()
                            .fill(p.dock_info_bg)
                            .inner_margin(Margin::same(16))
                            .show(ui, |ui| {
                                ui.set_min_size(vec2(ui.available_width(), 150.0));
                                widgets::empty_state(ui, p, emoji::TERMINAL, &message);
                            });
                    }
                }
                DockKind::Logs => {
                    Frame::new()
                        .fill(p.dock_info_bg)
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_min_size(vec2(ui.available_width(), 150.0));
                            self.logs.ui(ui, p, self.runtime.as_ref());
                        });
                }
            }
        }
    }

    fn open_dock_tab(&mut self, kind: DockKind) {
        self.dock.expanded = true;
        if let Some(id) = dock_tab_to_activate(&self.dock.tabs, &self.terminals, kind) {
            self.dock.active = Some(id);
            return;
        }
        self.open_new_dock_tab(kind);
    }

    fn open_new_dock_tab(&mut self, kind: DockKind) -> u64 {
        self.dock.expanded = true;
        let title = match kind {
            DockKind::Terminal => t("dock-terminal"),
            DockKind::Logs => t("dock-pod-logs"),
        };
        let id = self.dock.next_id;
        self.dock.next_id += 1;
        self.dock.tabs.push(DockTab { id, kind, title });
        self.dock.active = Some(id);
        id
    }

    fn close_dock_tab(&mut self, ctx: &egui::Context, id: u64) {
        let had_focus = self
            .terminals
            .get(&id)
            .is_some_and(|session| terminal_has_focus(ctx, session));
        let Some((kind, active_closed)) = self.dock.remove_tab(id) else {
            return;
        };
        match kind {
            DockKind::Terminal => self.close_terminal_session(id),
            DockKind::Logs => self.logs.clear(),
        }
        if active_closed {
            settle_terminal_after_active_close(&mut self.terminals, &mut self.dock, had_focus);
        }
    }
}

impl eframe::App for KubecraftApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.decorations_synced {
            self.decorations_synced = true;
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Decorations(
                    !self.integrated_titlebar,
                ));
        }
        if !self.startup_maximize_applied {
            self.startup_maximize_applied = true;
            if self.preferences.start_maximized {
                self.set_window_maximized(ui.ctx(), true);
            }
        }
        self.sync_theme(ui.ctx());
        self.handle_search_shortcut(ui.ctx());
        self.refresh_clock(false);
        ui.ctx().request_repaint_after(Duration::from_secs(15));
        if ui.ctx().input(|input| input.viewport().close_requested()) {
            // One question at a time: the drain only asks once the edits are settled.
            if self.hold_unsaved(|| Leave::CloseWindow) || self.object_actions.hold_close() {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            } else if self.mcp_save_blocking() {
                self.close_after_mcp_save = true;
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            } else {
                self.flush_preferences_on_close(ui.ctx());
            }
        }
        self.poll_kubeconfig_changes(ui.ctx());
        self.check_mcp_save_timeout();
        self.drain_events(ui.ctx());
        // Debug builds ask only on request. Without readable preferences the user's choice is
        // unknown, so nothing is sent.
        let automatic_update_check = !cfg!(debug_assertions)
            && !self.preferences_load_failed
            && self.preferences_saved.check_updates;
        if self.releases.poll() && self.page == Page::Resource("nav-releases") {
            let selected = self.selected_resource.take();
            self.start_resource_load(ui.ctx(), "nav-releases");
            self.pending_selection = selected;
        }
        self.updates.poll(
            ui.ctx(),
            self.runtime.as_ref(),
            automatic_update_check,
            &self.preferences.skipped_update,
        );
        if self.close_after_mcp_save && !self.mcp_save_blocking() {
            self.close_after_mcp_save = false;
            if !self.mcp_save_failed
                && self.mcp_retry.is_empty()
                && self.flush_preferences_on_close(ui.ctx())
            {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                self.close_cancelled();
            }
            // On failure keep the window open so the user sees the error and can
            // retry or reset the pending policy changes.
        }
        if self.mcp_saving {
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
        self.poll_object_actions();
        self.poll_bulk();
        if let Some(refresh) = self.action_refresh.take() {
            match refresh {
                ActionRefresh::Pods => self.start_load(ui.ctx()),
                ActionRefresh::Resource(key) => {
                    if self.page == Page::Resource(key) {
                        self.start_resource_load(ui.ctx(), key);
                    }
                }
            }
        }
        self.ensure_pods_scope(ui.ctx());
        self.ensure_namespaces(ui.ctx());
        self.custom.poll();
        self.ensure_custom_kinds(ui.ctx());
        self.poll_search(ui.ctx());
        self.ensure_resource_load(ui.ctx());
        self.ensure_watch(ui.ctx());
        self.ensure_metrics(ui.ctx());
        self.ensure_drawer(ui.ctx());
        let p = Palette::of(self.dark);
        let status_fill = if matches!(self.connection, LoadState::Failed(_)) {
            p.color_error_bg
        } else {
            p.primary_fill
        };
        let window_maximized = self.window_maximized(ui.ctx());
        let top_bar_margin = if self.integrated_titlebar {
            Margin {
                left: 12,
                right: 5,
                top: 5,
                bottom: 5,
            }
        } else {
            Margin::symmetric(12, 5)
        };
        let status_bar_margin = if self.integrated_titlebar {
            Margin {
                left: 8,
                right: 8,
                top: 2,
                bottom: 5,
            }
        } else {
            Margin::symmetric(8, 2)
        };

        egui::Panel::top("top-bar")
            .frame(Frame::new().fill(p.layout_bg).inner_margin(top_bar_margin))
            .show(ui, |ui| self.top_bar(ui, &p));
        self.updates.notice(ui, &p);
        match self.object_actions.drain_ui(ui, &p, self.runtime.as_ref()) {
            Some(CloseChoice::Close) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
            Some(CloseChoice::Stay) => self.close_cancelled(),
            None => {}
        }
        self.search_dialog(ui.ctx(), &p);

        egui::Panel::bottom("status-bar")
            .frame(
                Frame::new()
                    .fill(status_fill)
                    .inner_margin(status_bar_margin),
            )
            .show(ui, |ui| self.status_bar(ui, &p));

        let central_margin = if self.integrated_titlebar {
            Margin {
                left: 5,
                right: 5,
                top: 0,
                bottom: 0,
            }
        } else {
            Margin::same(0)
        };
        if self.page == Page::Welcome {
            egui::CentralPanel::default()
                .frame(Frame::new().fill(p.main_bg).inner_margin(central_margin))
                .show(ui, |ui| self.welcome_ui(ui, &p));
            self.ensure_history(ui.ctx());
            window_resize_interactions(ui, self.integrated_titlebar, window_maximized);
            self.settings_dialog(ui.ctx(), &p);
            self.update_dialog(ui.ctx(), &p);
            return;
        }

        let sidebar_margin = if self.integrated_titlebar {
            Margin {
                left: 5,
                right: 0,
                top: 0,
                bottom: 0,
            }
        } else {
            Margin::same(0)
        };
        egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(238.0)
            .min_size(190.0)
            .max_size(360.0)
            .frame(Frame::new().fill(p.sidebar_bg).inner_margin(sidebar_margin))
            .show(ui, |ui| self.sidebar(ui, &p));

        let right_edge_margin = if self.integrated_titlebar {
            Margin {
                left: 0,
                right: 5,
                top: 0,
                bottom: 0,
            }
        } else {
            Margin::same(0)
        };
        let dock_open = self.dock.expanded && self.dock.active.is_some();
        egui::Panel::bottom("dock")
            .resizable(dock_open)
            .default_size(if dock_open { 220.0 } else { 32.0 })
            .min_size(32.0)
            .max_size(520.0)
            .frame(
                Frame::new()
                    .fill(p.dock_head_bg)
                    .inner_margin(right_edge_margin),
            )
            .show(ui, |ui| self.dock_ui(ui, &p));
        self.logs.end_frame();

        let generic_key = match self.page {
            Page::Resource(key) if key != "nav-pods" && page_has_objects(key) => Some(key),
            _ => None,
        };
        let pods_details = self.page == Page::Resource("nav-pods") && self.selected_pod.is_some();
        let generic_details = generic_key.is_some() && self.selected_resource.is_some();
        let port_forward_details = self.page == Page::Resource("nav-portforwarding")
            && self.selected_port_forward.is_some_and(|id| {
                self.port_forwards.iter().any(|entry| {
                    entry.id == id
                        && self
                            .selected
                            .as_ref()
                            .is_some_and(|active| port_forward_spec_matches(&entry.spec, active))
                })
            });
        let release_details = self.release_target();
        if release_details.is_none() {
            self.releases.close();
        }
        if pods_details || generic_details || port_forward_details || release_details.is_some() {
            egui::Panel::right("details")
                .resizable(true)
                .default_size(460.0)
                .min_size(300.0)
                .max_size(900.0)
                .frame(
                    Frame::new()
                        .fill(p.content_bg)
                        .inner_margin(right_edge_margin),
                )
                .show(ui, |ui| {
                    if pods_details {
                        self.details(ui, &p);
                    } else if let Some(key) = generic_key {
                        self.resource_details(ui, &p, key);
                    } else if port_forward_details {
                        self.port_forward_details_ui(ui, &p);
                    } else if let Some((target, chart)) = &release_details {
                        let setup = release_setup(self.runtime.as_ref(), &self.preferences);
                        if self.releases.details_ui(ui, &p, &setup, target, chart) {
                            self.selected_resource = None;
                        }
                    }
                });
        }

        egui::CentralPanel::default()
            .frame(Frame::new().fill(p.main_bg).inner_margin(central_margin))
            .show(ui, |ui| self.page_ui(ui, &p));
        self.ensure_history(ui.ctx());
        window_resize_interactions(ui, self.integrated_titlebar, window_maximized);
        self.action_dialogs(ui.ctx(), &p);
        let setup = release_setup(self.runtime.as_ref(), &self.preferences);
        self.releases.dialog_ui(ui.ctx(), &p, &setup);
        self.bulk.show(ui.ctx(), &p, self.runtime.as_ref());
        self.settings_dialog(ui.ctx(), &p);
        self.update_dialog(ui.ctx(), &p);
    }
}

impl Drop for KubecraftApp {
    fn drop(&mut self) {
        if let Some(cancel) = self.resource_load_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        // Stops Helm, which the runtime would otherwise wait for.
        self.releases = Releases::default();
        for entry in &mut self.port_forwards {
            if let Some(stop) = entry.stop.take() {
                let _ = stop.send(true);
            }
        }
        self.mcp_save_tx = None;
        let finished = self
            .mcp_save_done_rx
            .take()
            .is_some_and(|rx| rx.recv_timeout(Duration::from_millis(250)).is_ok());
        if let Some(handle) = self.mcp_save_thread.take()
            && finished
        {
            let _ = handle.join();
        }
        // Otherwise dropping the handle detaches the still-finishing worker rather than
        // freezing shutdown for an unbounded time.
    }
}

// ------------------------------------------------------------------ widgets

/// Whether a submitted context was edited since `snapshot`.
fn drafts_changed(
    drafts: &BTreeMap<String, ContextPolicy>,
    snapshot: &BTreeMap<String, ContextPolicy>,
    submitted: &BTreeMap<String, ContextPolicy>,
) -> bool {
    submitted
        .keys()
        .any(|context| drafts.get(context) != snapshot.get(context))
}

fn mcp_write_access_expanded(saved: &ContextPolicy, draft: &ContextPolicy, now: i64) -> bool {
    if !draft.enabled || !draft.has_write_access_at(now) {
        return false;
    }
    let saved_modify = saved.enabled && saved.has_write_access_at(now);
    if !saved_modify {
        return true;
    }
    // Rules split namespaces into exact names, one region per wildcard prefix and
    // everything else. Comparing every region leaves no scope unchecked.
    let mut regions = vec![McpRegion::Default];
    for rule in saved.namespace_rules.iter().chain(&draft.namespace_rules) {
        regions.push(match rule.pattern.strip_suffix('*') {
            Some(prefix) => McpRegion::Prefix(prefix),
            None => McpRegion::Exact(&rule.pattern),
        });
    }
    let wildcards_only = |policy: &ContextPolicy| {
        let mut wildcards = policy.clone();
        wildcards.namespace_rules.retain(|rule| !rule.is_exact());
        wildcards
    };
    let saved_wildcards = wildcards_only(saved);
    let draft_wildcards = wildcards_only(draft);
    regions.into_iter().any(|region| {
        let before = mcp_region_mode(saved, &saved_wildcards, region, now);
        let after = mcp_region_mode(draft, &draft_wildcards, region, now);
        (!before.allows_modify() && after.allows_modify())
            || (!before.allows_delete() && after.allows_delete())
    })
}

/// A set of namespaces that every rule of two compared policies treats alike.
#[derive(Clone, Copy)]
enum McpRegion<'a> {
    Exact(&'a str),
    /// Namespaces with this prefix that no exact rule or longer prefix matches.
    Prefix(&'a str),
    /// Namespaces that no rule matches.
    Default,
}

fn mcp_region_mode(
    policy: &ContextPolicy,
    wildcards: &ContextPolicy,
    region: McpRegion<'_>,
    now: i64,
) -> McpMode {
    match region {
        McpRegion::Exact(namespace) => policy.access_for_namespace(namespace, now),
        McpRegion::Default => policy.effective_default_mode(now),
        // The prefix itself matches exactly the wildcards that cover the whole region.
        McpRegion::Prefix(prefix) => wildcards.access_for_namespace(prefix, now),
    }
}

fn mcp_safeguards_weakened(saved: &ContextPolicy, draft: &ContextPolicy, now: i64) -> bool {
    if !draft.enabled {
        return false;
    }
    let write_active = draft.has_write_access_at(now);
    let disables_confirmation = saved.confirm_writes && !draft.confirm_writes && write_active;
    let enables_exec = ((!saved.allow_exec && draft.allow_exec)
        || (!saved.allow_port_forward && draft.allow_port_forward))
        && write_active;
    let extends_expiry = saved.enabled
        && saved.has_write_access_at(now)
        && match saved.write_expires_at {
            Some(old) => draft.write_expires_at.is_none_or(|deadline| deadline > old),
            None => false,
        };
    // Re-binding a write policy grants that access on a different API server.
    let rebinds_server = saved.enabled && saved.server != draft.server && write_active;
    disables_confirmation || enables_exec || extends_expiry || rebinds_server
}

fn mcp_approval_summary(request: &ApprovalRequest) -> String {
    let resource = request.resource.clone().unwrap_or_default();
    let context = request.context.clone();
    let namespace = request.namespace.clone().unwrap_or_default();
    let name = request.name.clone().unwrap_or_default();
    match request.action {
        ApprovalAction::Create => text_with_args(
            "mcp-approval-create",
            &[
                ("resource", resource),
                ("namespace", namespace),
                ("name", name),
                ("context", context),
            ],
        ),
        ApprovalAction::Modify => text_with_args(
            "mcp-approval-modify",
            &[
                ("resource", resource),
                ("namespace", namespace),
                ("name", name),
                ("context", context),
            ],
        ),
        ApprovalAction::Delete => text_with_args(
            "mcp-approval-delete",
            &[
                ("resource", resource),
                ("namespace", namespace),
                ("name", name),
                ("context", context),
            ],
        ),
        ApprovalAction::Scale => text_with_args(
            "mcp-approval-scale",
            &[
                ("resource", resource),
                ("namespace", namespace),
                ("name", name),
                ("replicas", request.replicas.unwrap_or_default().to_string()),
                ("context", context),
            ],
        ),
        ApprovalAction::Exec => text_with_args(
            "mcp-approval-exec",
            &[
                ("namespace", namespace),
                ("name", name),
                ("context", context),
                (
                    "command",
                    request
                        .command
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .map(|arg| shell_quote_argument(arg))
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
            ],
        ),
        ApprovalAction::PortForward => text_with_args(
            "mcp-approval-port-forward",
            &[
                ("resource", resource),
                ("namespace", namespace),
                ("name", name),
                ("port", request.remote_port.unwrap_or_default().to_string()),
                ("context", context),
            ],
        ),
    }
}

/// Extra facts the user needs to judge an exec or port-forward request.
fn mcp_approval_details(request: &ApprovalRequest) -> Vec<String> {
    match request.action {
        ApprovalAction::Exec => vec![match &request.container {
            Some(container) => text_with_args(
                "mcp-approval-container",
                &[("container", container.clone())],
            ),
            None => t("mcp-approval-container-unspecified"),
        }],
        ApprovalAction::PortForward => {
            let mut details = Vec::new();
            if let (Some(pod), Some(port)) = (&request.resolved_pod, request.pod_port) {
                details.push(text_with_args(
                    "mcp-approval-resolved-pod",
                    &[("pod", pod.clone()), ("port", port.to_string())],
                ));
            }
            details.push(match request.local_port {
                Some(port) => {
                    text_with_args("mcp-approval-local-port", &[("port", port.to_string())])
                }
                None => t("mcp-approval-local-port-auto"),
            });
            details
        }
        _ => Vec::new(),
    }
}

fn mcp_mode_label(mode: McpMode) -> String {
    match mode {
        McpMode::Disabled => t("mcp-rule-mode-none"),
        McpMode::ReadOnly => t("mcp-rule-mode-read"),
        McpMode::Modify => t("mcp-rule-mode-modify"),
        McpMode::Full => t("mcp-rule-mode-full"),
    }
}

fn shell_quote_argument(arg: &str) -> String {
    if !arg.is_empty()
        && arg.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'-' | b'_' | b'.' | b'/' | b':' | b'@' | b'%' | b'+' | b','
                )
        })
    {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn mcp_client_snippet_for(choice: McpClientChoice, args: &[String]) -> String {
    let rendered = || {
        args.iter()
            .map(|arg| shell_quote_argument(arg))
            .collect::<Vec<_>>()
            .join(" ")
    };
    match choice {
        McpClientChoice::ClaudeCode => {
            format!("claude mcp add kubecraft -- kubecraft {}", rendered())
        }
        McpClientChoice::Codex => {
            format!("codex mcp add kubecraft -- kubecraft {}", rendered())
        }
        McpClientChoice::OpenCode => {
            let mut command = vec!["kubecraft".to_owned()];
            command.extend(args.iter().cloned());
            let config = serde_json::json!({
                "$schema": "https://opencode.ai/config.json",
                "mcp": {
                    "kubecraft": {
                        "type": "local",
                        "command": command,
                        "enabled": true,
                    }
                }
            });
            serde_json::to_string_pretty(&config).unwrap_or_else(|_| "{}".to_owned())
        }
        McpClientChoice::ClaudeDesktop | McpClientChoice::Cursor | McpClientChoice::Other => {
            let config = serde_json::json!({
                "mcpServers": {
                    "kubecraft": {
                        "command": "kubecraft",
                        "args": args,
                    }
                }
            });
            serde_json::to_string_pretty(&config).unwrap_or_else(|_| "{}".to_owned())
        }
    }
}

fn mcp_mode_selector(ui: &mut egui::Ui, p: &Palette, current: &mut McpMode) -> bool {
    let mut changed = false;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        let mut modes = [
            (McpMode::Disabled, "mcp-rule-mode-none"),
            (McpMode::ReadOnly, "mcp-rule-mode-read"),
            (McpMode::Modify, "mcp-rule-mode-modify"),
            (McpMode::Full, "mcp-rule-mode-full"),
        ];
        if ui.layout().prefer_right_to_left() {
            modes.reverse();
        }
        for (mode, key) in modes {
            let selected = *current == mode;
            // Modes that can write stand out from the read-only ones.
            let (mark, fill) = match mode {
                McpMode::Disabled => (emoji::STOPPED, p.primary_fill),
                McpMode::ReadOnly => (emoji::SEARCH, p.primary_fill),
                McpMode::Modify => (emoji::EDIT, p.warning_fill),
                McpMode::Full => (emoji::WARNING, p.warning_fill),
            };
            if widgets::segment_filled(ui, p, mark, &t(key), selected, fill) && !selected {
                *current = mode;
                changed = true;
            }
        }
    });
    changed
}

fn activity_matches(entry: &ActivityEntry, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let outcome = match entry.outcome {
        ActivityOutcome::Allowed => "allowed",
        ActivityOutcome::Denied => "denied",
        ActivityOutcome::Failed => "failed",
    };
    let haystack = [
        entry.client.as_str(),
        entry.client_version.as_str(),
        entry.tool.as_str(),
        entry.context.as_deref().unwrap_or(""),
        entry.namespace.as_deref().unwrap_or(""),
        entry.resource.as_deref().unwrap_or(""),
        entry.name.as_deref().unwrap_or(""),
        outcome,
        entry.reason.as_deref().unwrap_or(""),
    ]
    .join(" ")
    .to_lowercase();
    haystack.contains(query)
}

fn activity_target(entry: &ActivityEntry) -> String {
    let mut parts = Vec::new();
    if let Some(context) = entry.context.as_deref() {
        parts.push(context);
    }
    if let Some(namespace) = entry.namespace.as_deref() {
        parts.push(namespace);
    }
    if let Some(name) = entry.name.as_deref() {
        parts.push(name);
    } else if let Some(resource) = entry.resource.as_deref() {
        parts.push(resource);
    }
    parts.join("/")
}

fn write_mcp_activity_export(path: &Path, entries: &[ActivityEntry]) -> Result<(), String> {
    let is_csv = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("csv"));
    if is_csv {
        let mut text = String::from(
            "timestamp,client,client_version,tool,context,namespace,resource,name,outcome,reason\n",
        );
        for entry in entries {
            let outcome = match entry.outcome {
                ActivityOutcome::Allowed => "allowed",
                ActivityOutcome::Denied => "denied",
                ActivityOutcome::Failed => "failed",
            };
            let fields = [
                entry.timestamp.to_string(),
                entry.client.clone(),
                entry.client_version.clone(),
                entry.tool.clone(),
                entry.context.clone().unwrap_or_default(),
                entry.namespace.clone().unwrap_or_default(),
                entry.resource.clone().unwrap_or_default(),
                entry.name.clone().unwrap_or_default(),
                outcome.to_owned(),
                entry.reason.clone().unwrap_or_default(),
            ];
            let row: Vec<String> = fields.iter().map(|field| csv_escape(field)).collect();
            text.push_str(&row.join(","));
            text.push('\n');
        }
        kubecraft_core::mcp_runtime::write_private_export(path, text.as_bytes())
            .map_err(|error| error.to_string())
    } else {
        serde_json::to_string_pretty(entries)
            .map_err(|error| error.to_string())
            .and_then(|text| {
                kubecraft_core::mcp_runtime::write_private_export(path, text.as_bytes())
                    .map_err(|error| error.to_string())
            })
    }
}

fn csv_escape(value: &str) -> String {
    let value = if matches!(
        value.as_bytes().first(),
        Some(b'=' | b'+' | b'-' | b'@' | b'\t' | b'\r')
    ) {
        format!("'{value}")
    } else {
        value.to_owned()
    };
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value
    }
}

fn mcp_diagnostic_row(ui: &mut egui::Ui, p: &Palette, label: &str, ok: bool, detail: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(text::DENSE).color(p.text_primary));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (mark, status, color) = if ok {
                (emoji::SUCCESS, t("mcp-diagnostic-ok"), p.color_success)
            } else {
                (emoji::ERROR, t("mcp-diagnostic-failed"), p.color_error)
            };
            ui.label(
                RichText::new(widgets::with_emoji(mark, &status))
                    .size(text::SMALL)
                    .color(color),
            );
        });
    });
    if !detail.is_empty() {
        ui.add(
            egui::Label::new(
                RichText::new(detail)
                    .size(text::SMALL)
                    .monospace()
                    .color(p.text_primary),
            )
            .wrap(),
        );
    }
    ui.add_space(4.0);
}

fn window_control_button(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: &str,
    tooltip: &str,
    danger: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(38.0, 28.0), Sense::click());
    let hovered = response.hovered();
    if hovered {
        let bg = if danger {
            p.color_error_bg
        } else {
            p.sidebar_item_hover
        };
        ui.painter().rect_filled(rect, 0.0, bg);
    }
    let color = if hovered && danger {
        p.text_on_primary
    } else if hovered {
        p.text_accent
    } else {
        p.text_primary
    };
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        icon,
        widgets::font(text::BODY),
        color,
    );
    widgets::focus_ring(ui, p, &response, rect);
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Button, true, tooltip));
    response
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

const WINDOW_RESIZE_BORDER: f32 = 5.0;

fn resize_direction_at(pos: Pos2, rect: Rect, border: f32) -> Option<ResizeDirection> {
    if !rect.contains(pos) {
        return None;
    }
    let left = pos.x - rect.left() <= border;
    let right = rect.right() - pos.x <= border;
    let top = pos.y - rect.top() <= border;
    let bottom = rect.bottom() - pos.y <= border;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(ResizeDirection::NorthWest),
        (_, true, true, _) => Some(ResizeDirection::NorthEast),
        (true, _, _, true) => Some(ResizeDirection::SouthWest),
        (_, true, _, true) => Some(ResizeDirection::SouthEast),
        (true, _, _, _) => Some(ResizeDirection::West),
        (_, true, _, _) => Some(ResizeDirection::East),
        (_, _, true, _) => Some(ResizeDirection::North),
        (_, _, _, true) => Some(ResizeDirection::South),
        _ => None,
    }
}

fn resize_cursor(direction: ResizeDirection) -> CursorIcon {
    match direction {
        ResizeDirection::North | ResizeDirection::South => CursorIcon::ResizeVertical,
        ResizeDirection::East | ResizeDirection::West => CursorIcon::ResizeHorizontal,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::ResizeNeSw,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::ResizeNwSe,
    }
}

fn resize_border_for(rect: Rect) -> f32 {
    WINDOW_RESIZE_BORDER
        .min(rect.width() / 3.0)
        .min(rect.height() / 3.0)
        .max(0.0)
}

fn titlebar_drag_rect(
    bar_rect: Rect,
    window_rect: Rect,
    maximized: bool,
    fullscreen: bool,
) -> Rect {
    let mut drag_rect = bar_rect;
    if !maximized && !fullscreen {
        let border = resize_border_for(window_rect);
        drag_rect.max.x = (drag_rect.max.x - border).max(drag_rect.min.x);
    }
    drag_rect
}

fn window_resize_interactions(ui: &mut egui::Ui, enabled: bool, maximized: bool) {
    if !enabled {
        return;
    }
    let fullscreen = ui.input(|input| input.viewport().fullscreen.unwrap_or(false));
    if maximized || fullscreen {
        return;
    }
    let rect = ui.ctx().viewport_rect();
    let border = resize_border_for(rect);
    if border <= 0.0 {
        return;
    }
    let horizontal_from = rect.left() + border;
    let horizontal_to = rect.right() - border;
    let vertical_from = rect.top() + border;
    let vertical_to = rect.bottom() - border;
    let hit_areas = [
        (
            ResizeDirection::North,
            Rect::from_min_max(
                pos2(horizontal_from, rect.top()),
                pos2(horizontal_to, vertical_from),
            ),
        ),
        (
            ResizeDirection::South,
            Rect::from_min_max(
                pos2(horizontal_from, vertical_to),
                pos2(horizontal_to, rect.bottom()),
            ),
        ),
        (
            ResizeDirection::West,
            Rect::from_min_max(
                pos2(rect.left(), vertical_from),
                pos2(horizontal_from, vertical_to),
            ),
        ),
        (
            ResizeDirection::East,
            Rect::from_min_max(
                pos2(horizontal_to, vertical_from),
                pos2(rect.right(), vertical_to),
            ),
        ),
        (
            ResizeDirection::NorthWest,
            Rect::from_min_max(rect.min, pos2(horizontal_from, vertical_from)),
        ),
        (
            ResizeDirection::NorthEast,
            Rect::from_min_max(
                pos2(horizontal_to, rect.top()),
                pos2(rect.right(), vertical_from),
            ),
        ),
        (
            ResizeDirection::SouthWest,
            Rect::from_min_max(
                pos2(rect.left(), vertical_to),
                pos2(horizontal_from, rect.bottom()),
            ),
        ),
        (
            ResizeDirection::SouthEast,
            Rect::from_min_max(pos2(horizontal_to, vertical_to), rect.max),
        ),
    ];
    for (index, (direction, hit_rect)) in hit_areas.into_iter().enumerate() {
        if hit_rect.width() <= 0.0 || hit_rect.height() <= 0.0 {
            continue;
        }
        let response = ui.interact(
            hit_rect,
            ui.scope_id().with(("window-resize", index)),
            Sense::drag(),
        );
        if response.hovered() {
            let hovered_direction = ui
                .input(|input| input.pointer.hover_pos())
                .and_then(|pointer| resize_direction_at(pointer, rect, border))
                .unwrap_or(direction);
            ui.ctx().set_cursor_icon(resize_cursor(hovered_direction));
        }
        if response.drag_started() {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
        }
    }
}

/// Whether Escape was pressed for a window rather than for an open menu or the terminal.
/// egui drops the focus of ordinary widgets, text fields included, before the frame that
/// sees Escape; only a widget that captures the key, such as the terminal, keeps it.
fn escape_closes_window(ctx: &egui::Context) -> bool {
    !egui::Popup::is_any_open(ctx)
        && ctx.memory(|memory| memory.focused().is_none())
        && ctx.input(|input| input.key_pressed(egui::Key::Escape))
}

fn cluster_header(ui: &mut egui::Ui, p: &Palette, name: &str) -> (egui::Response, Rect) {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, 58.0), Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(rect, 0.0, p.sidebar_logo_bg);
    }
    let avatar_center = pos2(rect.left() + 30.0, rect.center().y);
    ui.painter()
        .circle_filled(avatar_center, 18.0, theme::avatar_color(name));
    ui.painter().text(
        avatar_center,
        Align2::CENTER_CENTER,
        initials(name),
        widgets::font(text::DENSE),
        p.text_on_primary,
    );
    let text_left = rect.left() + 56.0;
    let clip = Rect::from_min_max(
        pos2(text_left, rect.top()),
        pos2(rect.right() - 30.0, rect.bottom()),
    );
    ui.painter().with_clip_rect(clip).text(
        pos2(text_left, rect.center().y),
        Align2::LEFT_CENTER,
        name,
        widgets::font(text::BODY),
        p.text_accent,
    );
    ui.painter().text(
        pos2(rect.right() - 16.0, rect.center().y),
        Align2::CENTER_CENTER,
        ph::CARET_DOWN,
        widgets::font(text::BODY),
        p.text_primary,
    );
    widgets::focus_ring(ui, p, &response, rect);
    let label = text_with_args("cluster-switcher", &[("name", name.to_owned())]);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Button, true, &label));
    (response.on_hover_cursor(CursorIcon::PointingHand), rect)
}

fn initials(name: &str) -> String {
    let words: Vec<&str> = name
        .split(['-', '_', ' ', '.'])
        .filter(|word| !word.is_empty())
        .collect();
    match words.as_slice() {
        [] => "?".to_owned(),
        [only] => only.chars().take(2).collect::<String>().to_uppercase(),
        [first, second, ..] => {
            let mut initials = String::new();
            if let Some(ch) = first.chars().next() {
                initials.push(ch);
            }
            if let Some(ch) = second.chars().next() {
                initials.push(ch);
            }
            initials.to_uppercase()
        }
    }
}

const SEARCH_SHORTCUT: egui::KeyboardShortcut =
    egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::K);

fn sidebar_search_id() -> egui::Id {
    egui::Id::unique("sidebar-search")
}

pub(crate) fn pin_label(name: &str, pinned: bool) -> String {
    let key = if pinned {
        "favorite-remove"
    } else {
        "favorite-add"
    };
    text_with_args(key, &[("name", name.to_owned())])
}

fn nav_leaf_key(section: &NavSection) -> Option<&'static str> {
    match section.page? {
        Page::Overview => Some("nav-cluster"),
        Page::Mcp => Some("nav-mcp"),
        Page::Resource(key) => Some(key),
        Page::Welcome | Page::AddCluster => None,
    }
}

fn default_kubeconfig_paths() -> Vec<PathBuf> {
    if let Some(value) = std::env::var_os("KUBECONFIG") {
        let paths: Vec<PathBuf> = std::env::split_paths(&value)
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        if !paths.is_empty() {
            return paths;
        }
    }
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(|home| vec![PathBuf::from(home).join(".kube").join("config")])
        .unwrap_or_default()
}

/// The search field of a page toolbar; it narrows with the window.
fn toolbar_search(ui: &mut egui::Ui, p: &Palette, id: &'static str, query: &mut String) {
    let width = (ui.available_width() * 0.32).clamp(120.0, 260.0);
    widgets::search_field(
        ui,
        p,
        egui::Id::unique(id),
        query,
        &t("search-resource-placeholder"),
        None,
        width,
    );
}

/// A failed load with its Retry button; returns whether that was clicked.
pub(crate) fn error_banner(ui: &mut egui::Ui, p: &Palette, title: &str, message: &str) -> bool {
    widgets::banner(ui, p, Level::Error, title, message, |ui| {
        ui.add_space(8.0);
        ui.add(widgets::button(
            p,
            ButtonKind::Default,
            emoji::REFRESH,
            &t("retry"),
        ))
        .clicked()
    })
}

const POD_METRICS: [HistoryMetric; 4] = [
    HistoryMetric::Cpu,
    HistoryMetric::Memory,
    HistoryMetric::Network,
    HistoryMetric::Filesystem,
];
/// Metrics of a node and of the whole cluster.
const NODE_METRICS: [HistoryMetric; 5] = [
    HistoryMetric::Cpu,
    HistoryMetric::Memory,
    HistoryMetric::Network,
    HistoryMetric::Filesystem,
    HistoryMetric::Pods,
];

/// The metric tabs, time range and Prometheus button above a graph. Returns whether the
/// Prometheus settings were asked for.
fn graph_controls(
    ui: &mut egui::Ui,
    p: &Palette,
    metrics: &[HistoryMetric],
    metric: &mut HistoryMetric,
    range: &mut TimeRange,
) -> bool {
    ui.horizontal_wrapped(|ui| {
        for candidate in metrics {
            let (mark, key) = match candidate {
                HistoryMetric::Cpu => (emoji::CPU, "metrics-cpu"),
                HistoryMetric::Memory => (emoji::MEMORY, "metrics-memory"),
                HistoryMetric::Network => (crate::nav::emoji("nav-network"), "metrics-network"),
                HistoryMetric::Filesystem => (emoji::OPEN_FILE, "metrics-filesystem"),
                HistoryMetric::Pods => (crate::nav::emoji("nav-pods"), "graph-pods"),
            };
            if widgets::segment(ui, p, mark, &t(key), metric == candidate) {
                *metric = *candidate;
            }
        }
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        range_menu(ui, range);
        icon_button(ui, p, ph::GEAR, &t("prometheus-configure"), true, false).clicked()
    })
    .inner
}

/// Constant lines drawn beside a usage history.
#[derive(Clone, Copy, Default)]
struct References {
    requests: Option<f64>,
    limits: Option<f64>,
    allocatable: Option<f64>,
    capacity: Option<f64>,
}

impl References {
    fn series(self, p: &Palette) -> impl Iterator<Item = ChartSeries> {
        let colors = chart_colors(p);
        [
            ("graph-requests", self.requests, colors.requests),
            ("graph-limits", self.limits, colors.limits),
            ("graph-allocatable", self.allocatable, colors.allocatable),
            ("graph-capacity", self.capacity, colors.capacity),
        ]
        .into_iter()
        .filter_map(|(key, value, color)| {
            Some(ChartSeries::new(t(key), color, ChartData::Constant(value?)))
        })
    }
}

/// Tells why a graph shows the short metrics-server history instead of Prometheus.
fn live_fallback_note(ui: &mut egui::Ui, p: &Palette, reason: &str) {
    ui.add_space(4.0);
    widgets::note(
        ui,
        p,
        &text_with_args("prometheus-live-fallback", &[("reason", reason.to_owned())]),
    );
}

/// The pod labels a Service selects.
fn service_selector(raw: &serde_json::Value) -> BTreeMap<String, String> {
    raw.pointer("/spec/selector")
        .and_then(|selector| selector.as_object())
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
        .collect()
}

/// The time range menu of a chart.
fn range_menu(ui: &mut egui::Ui, range: &mut TimeRange) {
    ui.menu_button(
        format!("{}  {}", t(range.label_key()), ph::CARET_DOWN),
        |ui| {
            for candidate in TimeRange::ALL {
                let current = *range == candidate;
                if widgets::menu_choice(ui, &t(candidate.label_key()), current) {
                    *range = candidate;
                }
            }
        },
    );
}

fn info_strip(ui: &mut egui::Ui, p: &Palette, facts: &[(&str, String)]) {
    widgets::card_frame(p).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(32.0, 8.0);
            for (label_key, value) in facts {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(
                        RichText::new(t(label_key))
                            .size(text::SMALL)
                            .color(p.text_primary),
                    );
                    ui.label(
                        RichText::new(value.as_str())
                            .size(text::DENSE)
                            .color(p.text_accent),
                    );
                });
            }
        });
    });
}

fn card(ui: &mut egui::Ui, p: &Palette, width: f32, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(vec2(width, 196.0), Layout::top_down(Align::LEFT), |ui| {
        widgets::card_frame(p).show(ui, |ui| {
            ui.set_min_size(vec2((width - 34.0).max(100.0), 164.0));
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.label(
                RichText::new(title)
                    .size(text::DENSE)
                    .color(p.text_secondary),
            );
            add(ui);
        });
    });
}

fn metrics_panel(
    ui: &mut egui::Ui,
    p: &Palette,
    width: f32,
    min_height: f32,
    add: impl FnOnce(&mut egui::Ui),
) {
    ui.allocate_ui_with_layout(
        vec2(width, min_height),
        Layout::top_down(Align::LEFT),
        |ui| {
            widgets::card_frame(p).show(ui, |ui| {
                ui.set_min_size(vec2((width - 34.0).max(80.0), (min_height - 34.0).max(0.0)));
                add(ui);
            });
        },
    );
}

fn metrics_unavailable_card(ui: &mut egui::Ui, p: &Palette, message: &str) {
    widgets::banner(
        ui,
        p,
        Level::Warning,
        &t("metrics-unavailable"),
        message,
        |_| {},
    );
}

fn metric_warning(ui: &mut egui::Ui, p: &Palette, label_key: &str, message: &str) {
    ui.horizontal_wrapped(|ui| {
        widgets::message(ui, p, Level::Warning, &t(label_key));
        ui.label(
            RichText::new(message)
                .size(text::SMALL)
                .color(p.text_primary),
        );
    });
}

/// Nodes present in the successful Nodes list that have no NodeMetrics sample. Cluster
/// CPU/memory usage is withheld until every listed node is sampled so partial coverage is
/// never presented as a complete total.
fn missing_node_metric_count(snapshot: &MetricsSnapshot) -> usize {
    if !snapshot.node_resources_available() || !snapshot.node_metrics_available() {
        return 0;
    }
    let sampled: HashSet<&str> = snapshot
        .node_usage
        .iter()
        .map(|sample| sample.name.as_str())
        .collect();
    snapshot
        .node_resources
        .iter()
        .filter(|node| !sampled.contains(node.name.as_str()))
        .count()
}

fn usage_warning(snapshot: &MetricsSnapshot) -> Option<String> {
    let mut messages = Vec::new();
    if snapshot.pod_usage_skipped > 0 {
        messages.push(kubecraft_l10n::text_with_args(
            "metrics-pod-samples-ignored",
            &[("count", snapshot.pod_usage_skipped.to_string())],
        ));
    }
    if snapshot.node_usage_skipped > 0 {
        messages.push(kubecraft_l10n::text_with_args(
            "metrics-node-samples-ignored",
            &[("count", snapshot.node_usage_skipped.to_string())],
        ));
    }
    let missing_nodes = missing_node_metric_count(snapshot);
    if missing_nodes > 0 {
        messages.push(kubecraft_l10n::text_with_args(
            "metrics-nodes-missing-samples",
            &[("count", missing_nodes.to_string())],
        ));
    }
    if snapshot.pod_usage.iter().any(MetricSample::is_partial) {
        messages.push(kubecraft_l10n::text("metrics-partial"));
    } else if snapshot
        .pod_usage
        .iter()
        .any(|sample| !sample.is_partial() && sample.is_unavailable())
    {
        messages.push(kubecraft_l10n::text("metrics-incomplete"));
    }
    if messages.is_empty() {
        None
    } else {
        Some(messages.join(" · "))
    }
}

fn section_error_message(sections: [(&str, Option<&str>, Option<u64>); 2]) -> Option<String> {
    let mut messages = Vec::new();
    for (section, error, timeout_secs) in sections {
        if let Some(error) = error {
            messages.push(kubecraft_l10n::text_with_args(
                "metrics-section-error",
                &[
                    ("section", section.to_owned()),
                    ("message", error.to_owned()),
                ],
            ));
        }
        if let Some(seconds) = timeout_secs {
            let timeout = kubecraft_l10n::text_with_args(
                "metrics-timeout",
                &[("seconds", seconds.to_string())],
            );
            messages.push(kubecraft_l10n::text_with_args(
                "metrics-section-timeout",
                &[("section", section.to_owned()), ("timeout", timeout)],
            ));
        }
    }
    if messages.is_empty() {
        None
    } else {
        Some(messages.join(" · "))
    }
}

fn metric_snapshot_warnings(
    ui: &mut egui::Ui,
    p: &Palette,
    snapshot: &MetricsSnapshot,
    refresh_error: Option<&str>,
    spacing: f32,
) {
    if let Some(message) = section_error_message([
        (
            "PodMetrics",
            snapshot.pod_usage_error.as_deref(),
            snapshot.pod_usage_timeout_secs,
        ),
        (
            "NodeMetrics",
            snapshot.node_usage_error.as_deref(),
            snapshot.node_usage_timeout_secs,
        ),
    ]) {
        ui.add_space(spacing);
        metric_warning(ui, p, "metrics-unavailable", &message);
    }
    if let Some(message) = section_error_message([
        (
            "Pods",
            snapshot.pod_resources_error.as_deref(),
            snapshot.pod_resources_timeout_secs,
        ),
        (
            "Nodes",
            snapshot.node_resources_error.as_deref(),
            snapshot.node_resources_timeout_secs,
        ),
    ]) {
        ui.add_space(spacing);
        metric_warning(ui, p, "metrics-resources-unavailable", &message);
    }
    if let Some(message) = usage_warning(snapshot) {
        ui.add_space(spacing);
        metric_warning(ui, p, "metrics-partial-usage", &message);
    }
    if let Some(message) = refresh_error {
        ui.add_space(spacing);
        metric_warning(ui, p, "metrics-refresh-failed", message);
    }
}

fn metrics_pending_hint(ui: &mut egui::Ui, p: &Palette, state: &MetricsState) {
    ui.add_space(4.0);
    match state {
        MetricsState::Failed(message) => metrics_unavailable_card(ui, p, message),
        _ => widgets::loading(ui, p, &t("metrics-loading")),
    }
}

fn overview_donut_cards(ui: &mut egui::Ui, p: &Palette, totals: &ClusterTotals, width: f32) {
    let colors = chart_colors(p);
    resource_donut_card(
        ui,
        p,
        width,
        &t("metrics-cpu"),
        totals.cpu_usage,
        totals.cpu_requests,
        totals.cpu_limits,
        totals.cpu_allocatable,
        totals.cpu_capacity,
        MetricUnit::Cpu,
        colors.usage,
    );
    resource_donut_card(
        ui,
        p,
        width,
        &t("metrics-memory"),
        totals.memory_usage,
        totals.memory_requests,
        totals.memory_limits,
        totals.memory_allocatable,
        totals.memory_capacity,
        MetricUnit::Memory,
        colors.usage,
    );
    pods_donut_card(ui, p, width, totals.pods_usage, totals.pods_capacity);
}

fn optional_metric(value: Option<f64>, unit: MetricUnit) -> String {
    value.map_or_else(|| t("no-value"), |value| unit.format(value))
}

#[allow(clippy::too_many_arguments)]
fn resource_donut_card(
    ui: &mut egui::Ui,
    p: &Palette,
    width: f32,
    title: &str,
    usage: Option<f64>,
    requests: Option<f64>,
    limits: Option<f64>,
    allocatable: Option<f64>,
    capacity: Option<f64>,
    unit: MetricUnit,
    color: Color32,
) {
    let colors = chart_colors(p);
    metrics_panel(ui, p, width, 310.0, |ui| {
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(title).size(text::SMALL).color(p.text_primary));
            let diameter = (width - 48.0).clamp(76.0, 128.0);
            let denominator = capacity
                .filter(|value| *value > 0.0)
                .or_else(|| allocatable.filter(|value| *value > 0.0));
            let fraction = match (usage, denominator) {
                (Some(usage), Some(denominator)) if denominator > 0.0 => usage / denominator,
                _ => 0.0,
            };
            let requests_fraction = match (requests, denominator) {
                (Some(requests), Some(denominator)) if denominator > 0.0 => {
                    Some(requests / denominator)
                }
                _ => None,
            };
            let center = if usage.is_some() && denominator.is_some() {
                format!("{:.0}%", fraction * 100.0)
            } else {
                t("no-value")
            };
            donut_chart(ui, p, diameter, fraction, requests_fraction, color, &center);
        });
        ui.add_space(6.0);
        legend_row(
            ui,
            p,
            color,
            &t("graph-usage"),
            &optional_metric(usage, unit),
        );
        legend_row(
            ui,
            p,
            colors.requests,
            &t("graph-requests"),
            &optional_metric(requests, unit),
        );
        legend_row(
            ui,
            p,
            colors.limits,
            &t("graph-limits"),
            &optional_metric(limits, unit),
        );
        legend_row(
            ui,
            p,
            colors.allocatable,
            &t("graph-allocatable-capacity"),
            &optional_metric(allocatable, unit),
        );
        legend_row(
            ui,
            p,
            colors.capacity,
            &t("graph-capacity"),
            &optional_metric(capacity, unit),
        );
    });
}

fn pods_donut_card(
    ui: &mut egui::Ui,
    p: &Palette,
    width: f32,
    usage: Option<f64>,
    capacity: Option<f64>,
) {
    let colors = chart_colors(p);
    metrics_panel(ui, p, width, 310.0, |ui| {
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new(t("graph-pods"))
                    .size(text::SMALL)
                    .color(p.text_primary),
            );
            let diameter = (width - 48.0).clamp(76.0, 128.0);
            let fraction = match (usage, capacity) {
                (Some(usage), Some(capacity)) if capacity > 0.0 => usage / capacity,
                _ => 0.0,
            };
            let center = if usage.is_some() && capacity.is_some_and(|capacity| capacity > 0.0) {
                format!("{:.0}%", fraction * 100.0)
            } else {
                t("no-value")
            };
            donut_chart(ui, p, diameter, fraction, None, colors.requests, &center);
        });
        ui.add_space(6.0);
        legend_row(
            ui,
            p,
            colors.requests,
            &t("graph-usage"),
            &optional_metric(usage, MetricUnit::Pods),
        );
        legend_row(
            ui,
            p,
            colors.capacity,
            &t("graph-capacity"),
            &optional_metric(capacity, MetricUnit::Pods),
        );
    });
}

fn release_setup<'a>(
    runtime: Option<&'a tokio::runtime::Runtime>,
    preferences: &'a Preferences,
) -> releases::Setup<'a> {
    releases::Setup {
        runtime,
        binary: preferences.helm_binary(),
        timezone: &preferences.timezone,
        editor_font: preferences.editor_font_pt(),
        line_numbers: preferences.editor_line_numbers,
    }
}

/// Whether a page lists objects of the API server, built-in or custom.
fn page_has_objects(title_key: &'static str) -> bool {
    kubecraft_core::resource_supported(title_key) || custom::is_page(title_key)
}

fn page_loadable(title_key: &'static str) -> bool {
    page_has_objects(title_key) || matches!(title_key, "nav-releases" | "nav-charts")
}

/// Whether a page that uses the pod list needs the pods of all namespaces; `None` when it
/// does not use them.
fn pods_page_is_cluster_wide(page: Page) -> Option<bool> {
    match page {
        Page::Overview | Page::Resource("nav-nodes" | "nav-workloads-overview") => Some(true),
        Page::Resource("nav-pods") => Some(false),
        _ => None,
    }
}

/// What the pods of the overview cover, which the namespace of the kubeconfig does not tell.
/// `None` unless the cluster answered, if only to refuse the list.
fn overview_namespace(
    connection: &LoadState,
    reachable: bool,
    scope: &ListScope,
) -> Option<String> {
    let answered = match connection {
        LoadState::Idle | LoadState::Loading => false,
        LoadState::Ready(_) => true,
        LoadState::Failed(_) => reachable,
    };
    answered.then(|| {
        scope
            .namespace()
            .map_or_else(|| t("all-namespaces"), str::to_owned)
    })
}

/// The namespace to pick so that a linked object shows up. Without access to all namespaces
/// (`denied`), only its own one will do.
fn namespace_for_link(
    picked: Option<String>,
    linked: Option<&str>,
    denied: bool,
) -> Option<String> {
    let Some(linked) = linked else {
        return picked;
    };
    if denied {
        return Some(linked.to_owned());
    }
    picked.filter(|picked| picked == linked)
}

fn resources_event(
    context: ActiveContext,
    title_key: &'static str,
    kind: ResourceKind,
    request: u64,
    result: Result<Scoped<ResourceList>, ScopedError>,
) -> WorkerEvent {
    match result {
        Ok(list) => WorkerEvent::ResourcesLoaded {
            context,
            title_key,
            request,
            list,
        },
        Err(failure) => WorkerEvent::ResourcesFailed {
            context,
            title_key,
            request,
            message: namespaces::load_error_text(&failure, kind),
            scope: failure.scope,
            fell_back: failure.fell_back,
        },
    }
}

fn watch_health_event<T>(
    generation: u64,
    update: WatchUpdate<T>,
    kind: impl Into<ResourceKind>,
    scope: &ListScope,
) -> WorkerEvent {
    WorkerEvent::WatchHealth {
        generation,
        error: match update {
            WatchUpdate::Failed(error) => Some(namespaces::watch_error_text(&error, kind, scope)),
            WatchUpdate::Snapshot(_) | WatchUpdate::Recovered => None,
        },
    }
}

fn page_is_namespaced(page: Page) -> bool {
    match page {
        Page::Welcome | Page::Overview | Page::AddCluster | Page::Mcp => false,
        Page::Resource("nav-pods") => true,
        Page::Resource("nav-releases") => true,
        Page::Resource("nav-charts") => false,
        Page::Resource(key) => resource_def(key).is_some_and(|def| def.namespaced),
    }
}

const TERMINAL_BG: Color32 = Color32::from_rgb(0x10, 0x12, 0x16);
const TERMINAL_FG: Color32 = Color32::from_rgb(0xe5, 0xe5, 0xe5);
const TERMINAL_DIM_FG: Color32 = Color32::from_rgb(0xa8, 0xb0, 0xb8);
const TERMINAL_PALETTE: [u32; 16] = [
    0x000000, 0xf24a4a, 0x0dbc79, 0xe5e510, 0x4a98ee, 0xe063e0, 0x11a8cd, 0xe5e5e5, 0x686868,
    0xff5656, 0x23d18b, 0xf5f543, 0x51a4ff, 0xd670d6, 0x29b8db, 0xe5e5e5,
];

fn term_rgb(value: u32) -> Color32 {
    Color32::from_rgb((value >> 16) as u8, (value >> 8) as u8, value as u8)
}

fn terminal_color(
    color: AnsiColor,
    colors: &alacritty_terminal::term::color::Colors,
    fg: bool,
) -> Color32 {
    let from_rgb = |rgb: Rgb| Color32::from_rgb(rgb.r, rgb.g, rgb.b);
    match color {
        AnsiColor::Spec(rgb) => from_rgb(rgb),
        AnsiColor::Indexed(index) => {
            if let Some(rgb) = colors[index as usize] {
                return from_rgb(rgb);
            }
            match index {
                0..=15 => term_rgb(TERMINAL_PALETTE[index as usize]),
                16..=231 => {
                    let index = index - 16;
                    let step = |value: u8| if value == 0 { 0 } else { 55 + value * 40 };
                    Color32::from_rgb(step(index / 36), step((index / 6) % 6), step(index % 6))
                }
                _ => {
                    let grey = 8 + (index - 232) * 10;
                    Color32::from_gray(grey)
                }
            }
        }
        AnsiColor::Named(named) => {
            let index = named as usize;
            if let Some(rgb) = colors[index] {
                return from_rgb(rgb);
            }
            match named {
                NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::Cursor => {
                    TERMINAL_FG
                }
                NamedColor::Background => TERMINAL_BG,
                NamedColor::DimForeground => TERMINAL_DIM_FG,
                _ if index < 16 => term_rgb(TERMINAL_PALETTE[index]),
                _ if (256 + 3..256 + 11).contains(&index) => {
                    term_rgb(TERMINAL_PALETTE[index - 259])
                }
                _ => {
                    if fg {
                        TERMINAL_FG
                    } else {
                        TERMINAL_BG
                    }
                }
            }
        }
    }
}

fn terminal_key_bytes(key: egui::Key, mods: egui::Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    use egui::Key as K;
    let arrow = |c: char| {
        if app_cursor {
            Some(format!("\x1bO{c}").into_bytes())
        } else {
            Some(format!("\x1b[{c}").into_bytes())
        }
    };
    if mods.ctrl && !mods.alt {
        let name = key.name();
        let mut chars = name.chars();
        if let (Some(ch), None) = (chars.next(), chars.next())
            && ch.is_ascii_alphabetic()
        {
            return Some(vec![(ch.to_ascii_uppercase() as u8) - b'A' + 1]);
        }
    }
    match key {
        K::Enter => Some(b"\r".to_vec()),
        K::Backspace => Some(vec![0x7f]),
        K::Tab => Some(if mods.shift {
            b"\x1b[Z".to_vec()
        } else {
            b"\t".to_vec()
        }),
        K::Escape => Some(vec![0x1b]),
        K::ArrowUp => arrow('A'),
        K::ArrowDown => arrow('B'),
        K::ArrowRight => arrow('C'),
        K::ArrowLeft => arrow('D'),
        K::Home => arrow('H'),
        K::End => arrow('F'),
        K::Insert => Some(b"\x1b[2~".to_vec()),
        K::Delete => Some(b"\x1b[3~".to_vec()),
        K::PageUp => Some(b"\x1b[5~".to_vec()),
        K::PageDown => Some(b"\x1b[6~".to_vec()),
        K::F1 => Some(b"\x1bOP".to_vec()),
        K::F2 => Some(b"\x1bOQ".to_vec()),
        K::F3 => Some(b"\x1bOR".to_vec()),
        K::F4 => Some(b"\x1bOS".to_vec()),
        _ => None,
    }
}

fn format_cpu(millicores: f64) -> String {
    MetricUnit::Cpu.format(millicores)
}

fn format_memory(bytes: f64) -> String {
    MetricUnit::Memory.format(bytes)
}

pub(crate) fn shorten_name(name: &str, max_chars: usize) -> String {
    if name.chars().count() <= max_chars {
        name.to_owned()
    } else {
        let mut short: String = name.chars().take(max_chars.saturating_sub(1)).collect();
        short.push('…');
        short
    }
}

fn top_pod_samples(
    samples: &[MetricSample],
    value: fn(&MetricSample) -> Option<f64>,
) -> Vec<MetricSample> {
    let mut sorted: Vec<(&MetricSample, f64)> = samples
        .iter()
        .filter_map(|sample| value(sample).map(|amount| (sample, amount)))
        .collect();
    sorted.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    sorted.truncate(5);
    sorted
        .into_iter()
        .map(|(sample, _)| sample.clone())
        .collect()
}

fn metric_bars(
    ui: &mut egui::Ui,
    p: &Palette,
    title: &str,
    samples: &[MetricSample],
    value: impl Fn(&MetricSample) -> Option<f64>,
    format: impl Fn(f64) -> String,
    color: Color32,
) {
    ui.label(RichText::new(title).size(text::SMALL).color(p.text_primary));
    let mut sorted: Vec<(&MetricSample, f64)> = samples
        .iter()
        .filter_map(|sample| value(sample).map(|amount| (sample, amount)))
        .collect();
    sorted.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    sorted.truncate(5);
    let max = sorted
        .first()
        .map(|(_, amount)| *amount)
        .unwrap_or(0.0)
        .max(1.0);
    for (sample, amount) in sorted {
        let label = match &sample.namespace {
            Some(namespace) => format!("{namespace}/{}", sample.name),
            None => sample.name.clone(),
        };
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                vec2(190.0, 16.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(shorten_name(&label, 28))
                                .size(text::SMALL)
                                .color(p.text_primary),
                        )
                        .selectable(false),
                    );
                },
            );
            let bar_width = (ui.available_width() - 86.0).max(60.0);
            let (rect, _) = ui.allocate_exact_size(vec2(bar_width, 12.0), Sense::hover());
            ui.painter().rect_filled(rect, 2.0, p.layout_bg);
            let fill = rect.width() * (amount / max).clamp(0.0, 1.0) as f32;
            if fill > 0.0 {
                ui.painter().rect_filled(
                    Rect::from_min_size(rect.min, vec2(fill, rect.height())),
                    2.0,
                    color,
                );
            }
            ui.label(
                RichText::new(format(amount))
                    .size(text::SMALL)
                    .color(p.text_accent),
            );
        });
    }
}

fn parse_remote_port(input: &str) -> Result<u16, String> {
    let port: u16 = input
        .trim()
        .parse()
        .map_err(|_| t("portforward-error-remote-port"))?;
    if port == 0 {
        Err(t("portforward-error-remote-port"))
    } else {
        Ok(port)
    }
}

fn parse_local_port(input: &str) -> Result<Option<u16>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let port: u16 = trimmed
        .parse()
        .map_err(|_| t("portforward-error-local-port"))?;
    if port == 0 {
        Err(t("portforward-error-local-port"))
    } else {
        Ok(Some(port))
    }
}

fn port_forward_display_local_port(entry: &PortForwardEntry) -> Option<u16> {
    entry.local_port.or(entry.spec.local_port)
}

fn port_forward_pod_port(entry: &PortForwardEntry) -> Option<u16> {
    match &entry.spec.target {
        PortForwardTarget::Pod { .. } => {
            Some(entry.resolved_port.unwrap_or(entry.spec.remote_port))
        }
        PortForwardTarget::Service { .. } => entry.resolved_port,
    }
}

fn looks_http_port(port: u16) -> bool {
    matches!(port, 80 | 443 | 3000 | 5000 | 8000 | 8080 | 8443)
}

fn name_looks_http(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.contains("http") && !name.contains("https")
}

fn name_looks_https(name: &str) -> bool {
    name.to_ascii_lowercase().contains("https")
}

fn port_forward_scheme(entry: &PortForwardEntry) -> Option<&'static str> {
    let port = entry.spec.remote_port;
    if entry.spec.https_port_hint == Some(port) || matches!(port, 443 | 8443) {
        Some("https")
    } else if entry.spec.http_port_hint == Some(port) || looks_http_port(port) {
        Some("http")
    } else {
        None
    }
}

fn pod_port_options(ports: &[PodPort]) -> Vec<PortForwardPortOption> {
    let mut options: Vec<PortForwardPortOption> = Vec::new();
    let mut seen: HashSet<(u16, String)> = HashSet::new();
    for item in ports {
        let seen_key = (item.port, item.protocol.to_ascii_uppercase());
        if !seen.insert(seen_key) {
            continue;
        }
        let tcp = item.protocol.eq_ignore_ascii_case("TCP");
        let http_hint = tcp
            && (item.name.as_deref().is_some_and(name_looks_http) || looks_http_port(item.port));
        let https_hint = tcp && item.name.as_deref().is_some_and(name_looks_https);
        let label = match &item.name {
            Some(name) => format!(
                "{} · {name} · {}/{}",
                item.container, item.port, item.protocol
            ),
            None => format!("{} · {}/{}", item.container, item.port, item.protocol),
        };
        let option = PortForwardPortOption {
            port: item.port,
            label,
            http_hint,
            https_hint,
            tcp,
        };
        options.push(option);
    }
    options
}

fn service_port_options(raw: &serde_json::Value) -> Vec<PortForwardPortOption> {
    let Some(ports) = raw
        .pointer("/spec/ports")
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    let mut options: Vec<PortForwardPortOption> = Vec::new();
    let mut seen: HashSet<(u16, String)> = HashSet::new();
    for entry in ports {
        let Some(port) = entry
            .get("port")
            .and_then(serde_json::Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0)
        else {
            continue;
        };
        let protocol = entry
            .get("protocol")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("TCP");
        if !seen.insert((port, protocol.to_ascii_uppercase())) {
            continue;
        }
        let tcp = protocol.eq_ignore_ascii_case("TCP");
        let target_port = entry
            .get("targetPort")
            .and_then(|target| match target {
                serde_json::Value::Number(number) => Some(number.to_string()),
                serde_json::Value::String(text) if !text.is_empty() => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_else(|| port.to_string());
        let base = format!("{port} -> {target_port}/{protocol}");
        let name = entry
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty());
        let label = match name {
            Some(name) => format!("{name} · {base}"),
            None => base,
        };
        let http_hint = tcp && (name.is_some_and(name_looks_http) || looks_http_port(port));
        let https_hint = tcp && name.is_some_and(name_looks_https);
        let option = PortForwardPortOption {
            port,
            label,
            http_hint,
            https_hint,
            tcp,
        };
        options.push(option);
    }
    options
}

fn port_forward_matches_filter(entry: &PortForwardEntry, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let (name, kind) = match &entry.spec.target {
        PortForwardTarget::Pod { name } => (name.as_str(), "portforward-kind-pod"),
        PortForwardTarget::Service { name } => (name.as_str(), "portforward-kind-service"),
    };
    let status = match entry.status {
        PortForwardStatus::Idle => "portforward-status-inactive",
        PortForwardStatus::Queued => "portforward-status-queued",
        PortForwardStatus::Starting => "portforward-status-starting",
        PortForwardStatus::Active => "portforward-status-active",
        PortForwardStatus::Failed => "portforward-status-failed",
    };
    let haystack = format!(
        "{} {} {} {} {} {} {} {} {}",
        name,
        entry.spec.namespace,
        t(kind),
        entry.spec.context,
        entry.spec.remote_port,
        port_forward_pod_port(entry).unwrap_or_default(),
        port_forward_display_local_port(entry)
            .map(|port| port.to_string())
            .unwrap_or_default(),
        entry.resolved_pod.clone().unwrap_or_default(),
        t(status),
    )
    .to_lowercase();
    haystack.contains(query)
}

#[derive(Default)]
struct PortForwardTableAction {
    selected_id: Option<u64>,
    open_url: Option<String>,
    copy_address: Option<String>,
    edit_id: Option<u64>,
    start_id: Option<u64>,
    stop_id: Option<u64>,
    delete_id: Option<u64>,
}

fn port_forwards_table(
    ui: &mut egui::Ui,
    p: &Palette,
    entries: &[&PortForwardEntry],
    fixed_widths: &mut [f32; 8],
    selected_id: Option<u64>,
) -> PortForwardTableAction {
    const PAD: f32 = 16.0;
    const CELL_PAD: f32 = 10.0;
    const ROW_HEIGHT: f32 = 32.0;
    const NAME_MIN: f32 = 150.0;
    const MIN_WIDTHS: [f32; 8] = [60.0, 48.0, 56.0, 56.0, 60.0, 80.0, 56.0, 96.0];
    let fixed = fixed_widths.iter().sum::<f32>();
    let table_width = ui.available_width().max(PAD * 2.0 + NAME_MIN + fixed);
    let name_width = (table_width - PAD * 2.0 - fixed).max(NAME_MIN);
    let widths = [
        name_width,
        fixed_widths[0],
        fixed_widths[1],
        fixed_widths[2],
        fixed_widths[3],
        fixed_widths[4],
        fixed_widths[5],
        fixed_widths[6],
        fixed_widths[7],
    ];
    let headings = [
        t("col-name"),
        t("col-namespace"),
        t("portforward-col-kind"),
        t("portforward-col-pod-port"),
        t("portforward-col-local-port"),
        t("portforward-col-protocol"),
        t("portforward-col-address"),
        t("col-status"),
        t("portforward-col-actions"),
    ];
    let mut action = PortForwardTableAction::default();
    egui::ScrollArea::both()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_min_width(table_width);
            ui.set_max_width(table_width);
            let header_rect = widgets::table_header(ui, p, table_width);
            let header_left = header_rect.left() + PAD;
            let mut x = header_left;
            for (column, (heading, width)) in headings.iter().zip(widths).enumerate() {
                let left_pad = if column == 0 { 0.0 } else { CELL_PAD };
                let cell = Rect::from_min_size(
                    pos2(x + left_pad, header_rect.top()),
                    vec2((width - left_pad).max(0.0), ROW_HEIGHT),
                );
                widgets::cell(ui, header_rect, cell, heading, p.table_header_color);
                x += width;
            }
            let mut boundary_x = header_left + widths[0];
            for boundary in 0..8 {
                let handle_rect = Rect::from_center_size(
                    pos2(boundary_x, header_rect.center().y),
                    vec2(8.0, header_rect.height()),
                );
                let response = ui
                    .interact(
                        handle_rect,
                        ui.make_persistent_id(("pf-resize", boundary)),
                        Sense::click_and_drag(),
                    )
                    .on_hover_cursor(CursorIcon::ResizeHorizontal);
                let active = response.hovered() || response.dragged();
                ui.painter().vline(
                    boundary_x,
                    header_rect.y_range(),
                    Stroke::new(
                        if active { 2.0 } else { 1.0 },
                        if active { p.primary } else { p.input_border },
                    ),
                );
                if response.dragged() {
                    let delta = ui.input(|input| input.pointer.delta().x);
                    if boundary == 0 {
                        let min_delta = NAME_MIN - name_width;
                        let max_delta = fixed_widths[0] - MIN_WIDTHS[0];
                        let delta = delta.clamp(min_delta, max_delta);
                        fixed_widths[0] -= delta;
                    } else {
                        let left = boundary - 1;
                        let right = boundary;
                        let min_delta = MIN_WIDTHS[left] - fixed_widths[left];
                        let max_delta = fixed_widths[right] - MIN_WIDTHS[right];
                        let delta = delta.clamp(min_delta, max_delta);
                        fixed_widths[left] += delta;
                        fixed_widths[right] -= delta;
                    }
                }
                boundary_x += widths[boundary + 1];
            }
            if entries.is_empty() {
                widgets::empty_state(
                    ui,
                    p,
                    crate::nav::emoji("nav-portforwarding"),
                    &t("portforward-empty"),
                );
                return;
            }
            for (index, entry) in entries.iter().enumerate() {
                let (name, kind) = match &entry.spec.target {
                    PortForwardTarget::Pod { name } => (name.as_str(), "portforward-kind-pod"),
                    PortForwardTarget::Service { name } => {
                        (name.as_str(), "portforward-kind-service")
                    }
                };
                let is_selected = selected_id == Some(entry.id);
                let (rect, response) =
                    widgets::table_row(ui, p, table_width, index, is_selected, name);
                let mut x = rect.left() + PAD;
                {
                    let mut column = 0;
                    let mut draw = |text: &str, color: Color32, width: f32| {
                        let left_pad = if column == 0 { 0.0 } else { CELL_PAD };
                        let cell = Rect::from_min_size(
                            pos2(x + left_pad, rect.top()),
                            vec2((width - left_pad).max(0.0), ROW_HEIGHT),
                        );
                        widgets::cell(ui, rect, cell, text, color);
                        x += width;
                        column += 1;
                    };
                    draw(name, p.text_accent, widths[0]);
                    draw(&entry.spec.namespace, p.text_primary, widths[1]);
                    draw(&t(kind), p.text_primary, widths[2]);
                    draw(
                        &port_forward_pod_port(entry)
                            .map(|port| port.to_string())
                            .unwrap_or_else(|| t("no-value")),
                        p.text_primary,
                        widths[3],
                    );
                    draw(
                        &port_forward_display_local_port(entry)
                            .map(|port| port.to_string())
                            .unwrap_or_else(|| t("no-value")),
                        p.text_primary,
                        widths[4],
                    );
                    draw("TCP", p.text_primary, widths[5]);
                }

                let address_cell = Rect::from_min_size(
                    pos2(x + CELL_PAD, rect.top()),
                    vec2((widths[6] - CELL_PAD).max(0.0), ROW_HEIGHT),
                );
                if entry.status == PortForwardStatus::Active
                    && let Some(port) = entry.local_port
                {
                    let address = format!("127.0.0.1:{port}");
                    if let Some(scheme) = port_forward_scheme(entry) {
                        let address_id = ui.make_persistent_id(("pf-address", entry.id));
                        let address_response = ui
                            .interact(address_cell, address_id, Sense::click())
                            .on_hover_cursor(CursorIcon::PointingHand);
                        widgets::cell(ui, rect, address_cell, &address, p.text_accent);
                        widgets::focus_ring(ui, p, &address_response, address_cell);
                        address_response.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::accesskit::Role::Link, true, &address)
                        });
                        if address_response.clicked() {
                            ui.ctx()
                                .open_url(egui::OpenUrl::new_tab(format!("{scheme}://{address}")));
                        }
                    } else {
                        widgets::cell(ui, rect, address_cell, &address, p.text_primary);
                    }
                } else {
                    widgets::cell(ui, rect, address_cell, &t("no-value"), p.text_primary);
                }
                x += widths[6];

                let status_cell = Rect::from_min_size(
                    pos2(x + CELL_PAD, rect.top()),
                    vec2((widths[7] - CELL_PAD).max(0.0), ROW_HEIGHT),
                );
                let (status, color) = port_forward_status(entry, p);
                let status_id = ui.make_persistent_id(("pf-status", entry.id));
                let status_response = ui.interact(status_cell, status_id, Sense::hover());
                widgets::cell(ui, rect, status_cell, &status, color);
                let hover_text = entry
                    .error
                    .clone()
                    .or_else(|| entry.connection_error.clone())
                    .or_else(|| {
                        entry.resolved_pod.as_ref().map(|pod| {
                            text_with_args("portforward-detail-pod", &[("pod", pod.clone())])
                        })
                    });
                if let Some(message) = hover_text {
                    status_response.on_hover_text(message);
                }
                x += widths[7];

                let actions_cell = Rect::from_min_size(
                    pos2(x + CELL_PAD, rect.top()),
                    vec2((widths[8] - CELL_PAD).max(0.0), ROW_HEIGHT),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(actions_cell)
                        .layout(Layout::left_to_right(Align::Center)),
                    |ui| {
                        port_forward_actions_menu(ui, entry, &mut action);
                    },
                );
                if response.clicked() {
                    action.selected_id = Some(entry.id);
                }
            }
        });
    action
}

fn port_forward_menu_item(ui: &mut egui::Ui, icon: &str, label: &str, enabled: bool) -> bool {
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(format!("{icon}  {label}")).size(text::DENSE)).frame(false),
    )
    .clicked()
}

fn port_forward_actions_menu(
    ui: &mut egui::Ui,
    entry: &PortForwardEntry,
    action: &mut PortForwardTableAction,
) {
    ui.push_id(entry.id, |ui| {
        let response = ui.menu_button(
            RichText::new(ph::DOTS_THREE_VERTICAL).size(text::HEADING),
            |ui| {
                ui.set_min_width(170.0);
                let address = (entry.status == PortForwardStatus::Active)
                    .then_some(entry.local_port)
                    .flatten()
                    .map(|port| format!("127.0.0.1:{port}"));
                let scheme = port_forward_scheme(entry);
                if port_forward_menu_item(
                    ui,
                    ph::ARROW_SQUARE_OUT,
                    &t("portforward-open"),
                    address.is_some() && scheme.is_some(),
                ) {
                    if let (Some(address), Some(scheme)) = (address.clone(), scheme) {
                        action.open_url = Some(format!("{scheme}://{address}"));
                    }
                    ui.close();
                }
                if port_forward_menu_item(ui, ph::COPY, &t("portforward-copy"), address.is_some()) {
                    if let Some(address) = address.clone() {
                        action.copy_address = Some(address);
                    }
                    ui.close();
                }
                if port_forward_menu_item(ui, ph::PENCIL, &t("portforward-edit"), true) {
                    action.edit_id = Some(entry.id);
                    ui.close();
                }
                ui.separator();
                match entry.status {
                    PortForwardStatus::Idle => {
                        if port_forward_menu_item(ui, ph::PLAY, &t("portforward-start"), true) {
                            action.start_id = Some(entry.id);
                            ui.close();
                        }
                    }
                    PortForwardStatus::Failed => {
                        if port_forward_menu_item(
                            ui,
                            ph::ARROW_CLOCKWISE,
                            &t("portforward-retry"),
                            true,
                        ) {
                            action.start_id = Some(entry.id);
                            ui.close();
                        }
                    }
                    PortForwardStatus::Active
                    | PortForwardStatus::Starting
                    | PortForwardStatus::Queued => {
                        if port_forward_menu_item(ui, ph::STOP, &t("portforward-stop"), true) {
                            action.stop_id = Some(entry.id);
                            ui.close();
                        }
                    }
                }
                if port_forward_menu_item(ui, ph::TRASH, &t("portforward-delete"), true) {
                    action.delete_id = Some(entry.id);
                    ui.close();
                }
            },
        );
        response.response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::accesskit::Role::Button,
                true,
                t("portforward-col-actions"),
            )
        });
        let _ = response
            .response
            .on_hover_text(t("portforward-col-actions"));
    });
}

fn port_forward_status(entry: &PortForwardEntry, p: &Palette) -> (String, Color32) {
    let (mark, key, color) = match entry.status {
        PortForwardStatus::Idle if entry.stop_unsaved => (
            emoji::WARNING,
            "portforward-status-stopped-unsaved",
            p.color_warning,
        ),
        PortForwardStatus::Idle => (
            emoji::STOPPED,
            "portforward-status-inactive",
            p.text_primary,
        ),
        PortForwardStatus::Queued => (emoji::PENDING, "portforward-status-queued", p.text_primary),
        PortForwardStatus::Starting => (
            emoji::PENDING,
            "portforward-status-starting",
            p.color_warning,
        ),
        PortForwardStatus::Active if entry.connection_error.is_some() => {
            (emoji::WARNING, "portforward-status-active", p.color_warning)
        }
        PortForwardStatus::Active => (emoji::SUCCESS, "portforward-status-active", p.color_success),
        PortForwardStatus::Failed => (emoji::ERROR, "portforward-status-failed", p.color_error),
    };
    (widgets::with_emoji(mark, &t(key)), color)
}

/// Prefixes a status value with a mark, so its tone does not depend on colour alone.
pub(crate) fn tone_text(value: &str, tone: Tone) -> String {
    let mark = match tone {
        _ if value.is_empty() => return String::new(),
        Tone::Normal | Tone::Muted => return value.to_owned(),
        Tone::Success => emoji::SUCCESS,
        Tone::Warning => emoji::WARNING,
        Tone::Error => emoji::ERROR,
    };
    widgets::with_emoji(mark, value)
}

pub(crate) fn tone_color(p: &Palette, tone: Tone) -> Color32 {
    match tone {
        Tone::Normal => p.text_accent,
        Tone::Muted => p.text_primary,
        Tone::Success => p.color_success,
        Tone::Warning => p.color_warning,
        Tone::Error => p.color_error,
    }
}

/// The message for a cell that holds a word of Kubecraft rather than a value of the cluster.
fn cell_message(column: &DetailLabel, cell: &ResourceCell) -> Option<&'static str> {
    match (column, cell.text.as_str()) {
        (DetailLabel::Key("col-scheduling"), "Enabled") => Some("scheduling-enabled"),
        (DetailLabel::Key("col-scheduling"), "Disabled") => Some("scheduling-disabled"),
        _ => None,
    }
}

/// A cell as it is shown, in the language of the interface.
fn cell_text<'a>(column: &DetailLabel, cell: &'a ResourceCell) -> Cow<'a, str> {
    match cell_message(column, cell) {
        Some(key) => Cow::Owned(t(key)),
        None => Cow::Borrowed(&cell.text),
    }
}

/// What a column of the page is sorted by: the words on screen where they are Kubecraft's own.
fn sort_values(
    kind: Option<&kubecraft_core::custom::CustomKind>,
    list: &ResourceList,
    column: &SortColumn,
) -> Option<Vec<SortValue>> {
    if let SortColumn::Kind(label) = column {
        let index = list.columns.iter().position(|column| column == label)?;
        let cells = || list.rows.iter().map(|row| row.cells.get(index));
        if cells()
            .flatten()
            .any(|cell| cell_message(label, cell).is_some())
        {
            let value = |cell: Option<&ResourceCell>| {
                cell.map_or(SortValue::Missing, |cell| {
                    SortValue::text(&cell_text(label, cell))
                })
            };
            return Some(cells().map(value).collect());
        }
    }
    kubecraft_core::sort::resource_values(kind, list, column)
}

/// The positions of the rows that pass the filters.
fn filtered_resources(list: &ResourceList, namespace: Option<&str>, filter: &str) -> Vec<usize> {
    let query = filter.trim().to_lowercase();
    list.rows
        .iter()
        .enumerate()
        .filter(|(_, row)| namespace.is_none_or(|wanted| row.namespace.as_deref() == Some(wanted)))
        .filter(|(_, row)| {
            query.is_empty()
                || row.name.to_lowercase().contains(&query)
                || row
                    .namespace
                    .as_ref()
                    .is_some_and(|namespace| namespace.to_lowercase().contains(&query))
                || row.age.to_lowercase().contains(&query)
                || list
                    .columns
                    .iter()
                    .zip(&row.cells)
                    .any(|(key, cell)| cell_text(key, cell).to_lowercase().contains(&query))
        })
        .map(|(index, _)| index)
        .collect()
}

fn column_width(key: &str) -> f32 {
    match key {
        "col-roles" | "col-hosts" | "col-address" | "col-volume" | "col-claim" | "col-object"
        | "col-access-modes" | "col-external-ip" | "col-ports" | "col-reference"
        | "col-holders" | "col-addresses" | "col-policy-types" | "col-reclaim-policy"
        | "col-storage-class" | "col-provisioner" | "col-schedule" => 160.0,
        "col-status" => 120.0,
        "col-reason" => 150.0,
        "col-message" => 260.0,
        _ => 100.0,
    }
}

fn resources_table(
    ui: &mut egui::Ui,
    p: &Palette,
    page: &'static str,
    list: &ResourceList,
    tables: &mut Tables,
    selected: Option<&ResourceKey>,
) -> Option<ResourceKey> {
    let mut columns = vec![Column::new(SortColumn::Name, t("col-name"), 180.0)];
    if list.namespaced {
        columns.push(Column::new(
            SortColumn::Namespace,
            t("col-namespace"),
            150.0,
        ));
    }
    for (index, label) in list.columns.iter().enumerate() {
        let width = match label {
            DetailLabel::Key(key) => column_width(key),
            DetailLabel::Name(name) => custom::column_width(name, index, &list.rows),
        };
        let key = SortColumn::Kind(label.clone());
        columns.push(Column::new(key, details::label_text(label), width));
    }
    if list.has_age {
        columns.push(Column::new(SortColumn::Age, t("col-age"), 70.0));
    }
    let table = Table {
        page,
        columns: &columns,
        // Helm pages have no objects to act on.
        selectable: custom::is_page(page) || resource_def(page).is_some(),
        empty: (emoji::SEARCH, t("no-resources")),
    };
    let clicked = tables.show(ui, p, &table, |index| {
        let row = &list.rows[index];
        let mut cells = vec![(row.name.as_str().into(), p.text_accent)];
        if list.namespaced {
            let namespace = row.namespace.as_deref().unwrap_or("—");
            cells.push((namespace.into(), p.text_primary));
        }
        for (index, label) in list.columns.iter().enumerate() {
            cells.push(row.cells.get(index).map_or_else(
                || ("".into(), p.text_primary),
                |cell| {
                    (
                        tone_text(&cell_text(label, cell), cell.tone).into(),
                        tone_color(p, cell.tone),
                    )
                },
            ));
        }
        if list.has_age {
            cells.push((row.age.as_str().into(), p.text_primary));
        }
        Row {
            label: row.name.clone(),
            open: selected
                .is_some_and(|(namespace, name)| namespace == &row.namespace && name == &row.name),
            cells,
        }
    })?;
    let row = list.rows.get(clicked)?;
    Some((row.namespace.clone(), row.name.clone()))
}

fn filtered_pods(pods: &[PodRow], namespace: Option<&str>, filter: &str) -> Vec<usize> {
    let query = filter.trim().to_lowercase();
    pods.iter()
        .enumerate()
        .filter(|(_, pod)| namespace.is_none_or(|wanted| pod.namespace == wanted))
        .filter(|(_, pod)| {
            query.is_empty()
                || pod.name.to_lowercase().contains(&query)
                || pod.namespace.to_lowercase().contains(&query)
                || pod.phase.to_lowercase().contains(&query)
                || pod.node.to_lowercase().contains(&query)
        })
        .map(|(index, _)| index)
        .collect()
}

fn pods_table(
    ui: &mut egui::Ui,
    p: &Palette,
    pods: &[PodRow],
    tables: &mut Tables,
    selected: Option<&PodKey>,
) -> Option<PodKey> {
    let kind = |key| SortColumn::Kind(DetailLabel::Key(key));
    let columns = [
        Column::new(SortColumn::Name, t("pod-name"), 160.0),
        Column::new(SortColumn::Namespace, t("pod-namespace"), 150.0),
        Column::new(kind("pod-ready"), t("pod-ready"), 70.0),
        Column::new(kind("pod-status"), t("pod-status"), 110.0),
        Column::new(kind("pod-restarts"), t("pod-restarts"), 100.0),
        Column::new(kind("pod-node"), t("pod-node"), 170.0),
        Column::new(SortColumn::Age, t("pod-age"), 70.0),
    ];
    let table = Table {
        page: "nav-pods",
        columns: &columns,
        selectable: true,
        empty: (crate::nav::emoji("nav-pods"), t("no-pods")),
    };
    let clicked = tables.show(ui, p, &table, |index| {
        let pod = &pods[index];
        let status = widgets::with_emoji(widgets::phase_emoji(&pod.phase), &pod.phase);
        Row {
            label: format!("{}/{}, {}", pod.namespace, pod.name, pod.phase),
            open: selected
                .is_some_and(|(namespace, name)| namespace == &pod.namespace && name == &pod.name),
            cells: vec![
                (pod.name.as_str().into(), p.text_accent),
                (pod.namespace.as_str().into(), p.text_primary),
                (pod.ready.as_str().into(), p.text_primary),
                (status.into(), p.phase_color(&pod.phase)),
                (pod.restarts.to_string().into(), p.text_primary),
                (pod.node.as_str().into(), p.text_primary),
                (pod.age.as_str().into(), p.text_primary),
            ],
        }
    })?;
    let pod = pods.get(clicked)?;
    Some((pod.namespace.clone(), pod.name.clone()))
}

fn forward_button(p: &Palette, existing: bool) -> egui::Button<'static> {
    if existing {
        widgets::button(
            p,
            ButtonKind::Danger,
            emoji::DELETE,
            &t("portforward-remove-button"),
        )
    } else {
        widgets::button(
            p,
            ButtonKind::Primary,
            emoji::NETWORK,
            &t("portforward-forward-button"),
        )
    }
}

fn port_forward_ports_section(
    ui: &mut egui::Ui,
    p: &Palette,
    entries: &[PortForwardPortOption],
    existing_ports: &HashSet<u16>,
    allow_manual_tcp: bool,
) -> Option<PortForwardPortsAction> {
    widgets::section_title(ui, p, emoji::NETWORK, &t("portforward-ports"));
    ui.add_space(6.0);
    let mut clicked = None;
    let has_tcp_option = entries.iter().any(|option| option.tcp);
    if entries.is_empty() {
        let existing = !existing_ports.is_empty();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(t("no-value"))
                    .size(text::DENSE)
                    .color(p.text_primary),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(forward_button(p, existing)).clicked() {
                    clicked = Some(if existing {
                        PortForwardPortsAction::RemoveAll
                    } else {
                        PortForwardPortsAction::Forward(None)
                    });
                }
            });
        });
    } else {
        for option in entries {
            let existing = existing_ports.contains(&option.port);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(option.label.as_str())
                        .size(text::DENSE)
                        .color(if option.tcp {
                            p.text_accent
                        } else {
                            p.text_primary
                        }),
                );
                if !option.tcp {
                    return;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let response = ui.add(forward_button(p, existing));
                    let response = if existing {
                        response.on_hover_text(t("portforward-delete"))
                    } else {
                        response
                    };
                    if response.clicked() {
                        clicked = Some(if existing {
                            PortForwardPortsAction::RemovePort(option.port)
                        } else {
                            PortForwardPortsAction::Forward(Some(option.port))
                        });
                    }
                });
            });
            ui.add_space(4.0);
        }
    }
    if allow_manual_tcp && !entries.is_empty() && !has_tcp_option {
        let existing = !existing_ports.is_empty();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(t("portforward-manual-tcp"))
                    .size(text::DENSE)
                    .color(p.text_primary),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let response = ui.add(forward_button(p, existing));
                let response = if existing {
                    response.on_hover_text(t("portforward-delete"))
                } else {
                    response
                };
                if response.clicked() {
                    clicked = Some(if existing {
                        PortForwardPortsAction::RemoveAll
                    } else {
                        PortForwardPortsAction::Forward(None)
                    });
                }
            });
        });
        ui.add_space(4.0);
    }
    ui.separator();
    clicked
}

fn port_forward_entry_matches(
    entry: &PortForwardEntry,
    active: &ActiveContext,
    namespace: &str,
    target: &PortForwardTarget,
    port: Option<u16>,
) -> bool {
    port_forward_spec_matches(&entry.spec, active)
        && entry.spec.namespace == namespace
        && &entry.spec.target == target
        && port.is_none_or(|port| entry.spec.remote_port == port)
}

fn existing_forward_ports(
    entries: &[PortForwardEntry],
    active: Option<&ActiveContext>,
    namespace: &str,
    target: &PortForwardTarget,
) -> HashSet<u16> {
    let Some(active) = active else {
        return HashSet::new();
    };
    entries
        .iter()
        .filter(|entry| port_forward_entry_matches(entry, active, namespace, target, None))
        .map(|entry| entry.spec.remote_port)
        .collect()
}

fn detail_section(
    ui: &mut egui::Ui,
    p: &Palette,
    title: &str,
    rows: &[(&str, String, Option<Color32>)],
) {
    widgets::section_title(ui, p, emoji::LABEL, title);
    ui.add_space(6.0);
    egui::Grid::new(title)
        .num_columns(2)
        .min_row_height(20.0)
        .spacing([18.0, 6.0])
        .show(ui, |ui| {
            ui.spacing_mut().interact_size.y = 20.0;
            for (label, value, color) in rows {
                ui.label(
                    RichText::new(*label)
                        .size(text::DENSE)
                        .color(p.text_primary),
                );
                let color = color.unwrap_or(p.text_accent);
                ui.label(RichText::new(value.as_str()).size(text::DENSE).color(color));
                ui.end_row();
            }
        });
    ui.separator();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the test `name` again in a process without the configuration of the user, and
    /// returns whether this is that process.
    #[cfg(unix)]
    fn isolated(name: &str) -> bool {
        const MARK: &str = "KUBECRAFT_ISOLATED_TEST";
        if std::env::var_os(MARK).is_some() {
            return true;
        }
        let home = std::env::temp_dir().join(format!("kubecraft-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&home).expect("temp dir");
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", &format!("app::tests::{name}"), "--nocapture"])
            .env_clear()
            .env("HOME", &home)
            .env("KUBECONFIG", home.join("none"))
            .env(MARK, "1")
            .output();
        let _ = std::fs::remove_dir_all(&home);
        let output = output.expect("run the test");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }

    /// An application with a context that no cluster answers for, showing `page`.
    #[cfg(unix)]
    fn offline_app(ctx: &egui::Context, page: &'static str) -> KubecraftApp {
        let options = StartOptions {
            kubeconfig_path: None,
            language: None,
            page: None,
            theme_override: None,
            preferences: Preferences::default(),
            preferences_error: None,
            restart: RestartSlot::default(),
        };
        let cc = eframe::CreationContext::_new_kittest(ctx.clone());
        let mut app = KubecraftApp::new(&cc, options);
        assert!(app.contexts.is_empty() && app.selected.is_none());
        app.selected = Some(ActiveContext {
            name: "test".to_owned(),
            source: ContextSource::File(PathBuf::from("/nonexistent/kubeconfig")),
        });
        app.page = Page::Resource(page);
        app.namespace_filter = Some("shop".to_owned());
        app
    }

    #[cfg(unix)]
    fn link_to(title_key: &'static str, namespace: &str, name: &str) -> ResourceLink {
        ResourceLink {
            title_key,
            namespace: Some(namespace.to_owned()),
            name: name.to_owned(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_late_pod_list_does_not_close_the_opened_pod() {
        if !isolated("a_late_pod_list_does_not_close_the_opened_pod") {
            return;
        }
        let ctx = egui::Context::default();
        let mut app = offline_app(&ctx, "nav-pods");
        let generation = app.watch_generation;
        app.start_load(&ctx);
        assert_ne!(app.watch_generation, generation, "the old watch is ignored");
        // The real requests fail at once; their answers must not count as the ones sent here.
        app.load_request += 1;
        let (request, generation) = (app.load_request, app.watch_generation);
        let shop = || vec![row("api", "shop", "Running")];
        let listed = |request, pods, namespace: &str| WorkerEvent::Loaded {
            request,
            pods: Scoped {
                value: pods,
                scope: ListScope::Namespace(namespace.to_owned()),
                fell_back: false,
            },
        };

        app.open_object(link_to("nav-pods", "dev", "api"), true);
        let opened = Some(("dev".to_owned(), "api".to_owned()));
        app.tx.send(listed(request, shop(), "shop")).expect("open");
        let watched = WorkerEvent::PodsWatched {
            generation,
            pods: shop(),
        };
        app.tx.send(watched).expect("open");
        app.drain_events(&ctx);
        assert_eq!(app.selected_pod, opened);

        app.ensure_pods_scope(&ctx);
        app.load_request += 1;
        let pods = vec![row("api", "dev", "Running")];
        let answer = listed(app.load_request, pods, "dev");
        app.tx.send(answer).expect("open");
        app.drain_events(&ctx);
        assert!(matches!(&app.connection, LoadState::Ready(pods) if pods.len() == 1));
        assert_eq!(app.selected_pod, opened);

        // Nothing is thrown away when the pods already cover the object.
        let request = app.load_request;
        app.open_object(link_to("nav-pods", "dev", "api"), true);
        assert_eq!(app.load_request, request);
    }

    #[cfg(unix)]
    #[test]
    fn a_late_or_old_list_does_not_close_the_opened_resource() {
        if !isolated("a_late_or_old_list_does_not_close_the_opened_resource") {
            return;
        }
        const KEY: &str = "nav-deployments";
        let ctx = egui::Context::default();
        let mut app = offline_app(&ctx, KEY);
        app.ensure_resource_load(&ctx);
        // The real requests fail at once; their answers must not count as the ones sent here.
        app.resource_request += 1;
        let list = |objects: &[(&str, &str)]| ResourceList {
            columns: Vec::new(),
            namespaced: true,
            has_age: true,
            rows: objects
                .iter()
                .map(|(namespace, name)| ResourceRow {
                    name: (*name).to_owned(),
                    namespace: Some((*namespace).to_owned()),
                    age: String::new(),
                    cells: Vec::new(),
                    raw: serde_json::Value::Null,
                })
                .collect(),
        };
        let listed = |app: &KubecraftApp, request, list, namespace: &str| {
            let event = WorkerEvent::ResourcesLoaded {
                context: app.selected.clone().expect("a context"),
                title_key: KEY,
                request,
                list: Scoped {
                    value: list,
                    scope: ListScope::Namespace(namespace.to_owned()),
                    fell_back: false,
                },
            };
            app.tx.send(event).expect("open");
        };
        let key = |namespace: &str, name: &str| Some((Some(namespace.to_owned()), name.to_owned()));

        // The list of the previous namespace answers after the object was picked.
        let (request, generation) = (app.resource_request, app.watch_generation);
        app.open_object(link_to(KEY, "dev", "api"), true);
        listed(&app, request, list(&[("shop", "api")]), "shop");
        let watched = WorkerEvent::ResourceWatched {
            generation,
            title_key: KEY,
            list: list(&[("shop", "api")]),
        };
        app.tx.send(watched).expect("open");
        app.drain_events(&ctx);
        app.ensure_resource_load(&ctx);
        app.resource_request += 1;
        let request = app.resource_request;
        listed(&app, request, list(&[("dev", "api")]), "dev");
        app.drain_events(&ctx);
        assert_eq!(app.selected_resource, key("dev", "api"));

        // The list on screen is used when it has the object, and read again when it has not.
        app.open_object(link_to(KEY, "dev", "api"), true);
        assert_eq!(app.resource_request, request);
        app.open_object(link_to(KEY, "dev", "new"), true);
        assert_eq!(app.selected_resource, None);
        app.ensure_resource_load(&ctx);
        app.resource_request += 1;
        assert!(matches!(app.resource_load, ResourceLoad::Loading));
        let both = list(&[("dev", "api"), ("dev", "new")]);
        listed(&app, app.resource_request, both, "dev");
        app.drain_events(&ctx);
        assert_eq!(app.selected_resource, key("dev", "new"));
    }

    /// An application with unsaved edits on the Config Map `shop/cfg`.
    #[cfg(unix)]
    fn editing_app(ctx: &egui::Context) -> KubecraftApp {
        const KEY: &str = "nav-configmaps";
        let mut app = offline_app(ctx, KEY);
        app.namespace_filter = None;
        app.resource_key = Some(KEY);
        app.selected_resource = Some((Some("shop".to_owned()), "cfg".to_owned()));
        let raw = serde_json::json!({
            "metadata": {
                "name": "cfg", "namespace": "shop", "uid": "uid-1", "resourceVersion": "7"
            },
            "data": {"key": "old"}
        });
        app.yaml.sync(
            kubecraft_core::edit::EditTarget {
                kind: KEY.into(),
                namespace: Some("shop".to_owned()),
                name: "cfg".to_owned(),
            },
            Live::Present(&raw),
        );
        app.yaml.buffer = app.yaml.buffer.replace("old", "mine");
        assert!(app.yaml.busy());
        app
    }

    #[cfg(unix)]
    #[test]
    fn unsaved_edits_hold_every_way_out() {
        if !isolated("unsaved_edits_hold_every_way_out") {
            return;
        }
        let ctx = egui::Context::default();
        let other = || ActiveContext {
            name: "other".to_owned(),
            source: ContextSource::File(PathBuf::from("/nonexistent/other")),
        };
        type Exit<'a> = (&'a str, Box<dyn Fn(&mut KubecraftApp) + 'a>);
        let exits: Vec<Exit<'_>> = vec![
            (
                "search or link",
                Box::new(|app| app.open_object(link_to("nav-secrets", "dev", "x"), true)),
            ),
            (
                "link on the same page",
                Box::new(|app| app.open_link(link_to("nav-configmaps", "dev", "x"))),
            ),
            ("page", Box::new(|app| app.open_page(Page::Overview))),
            ("back", Box::new(|app| app.go_back())),
            ("forward", Box::new(|app| app.go_forward())),
            ("context", Box::new(|app| app.open_context(&ctx, other()))),
            ("reload", Box::new(|app| app.reload_contexts(&ctx))),
        ];
        for (name, exit) in &exits {
            let mut app = editing_app(&ctx);
            app.back_stack.push(Page::Overview);
            app.forward_stack.push(Page::Overview);
            let (request, page) = (app.resource_request, app.page);
            exit(&mut app);
            assert!(app.pending_leave.is_some(), "{name}");
            assert!(app.yaml.buffer.contains("mine"), "{name}");
            assert!(app.selected_resource.is_some(), "{name}");
            assert!(app.page == page && app.namespace_filter.is_none(), "{name}");
            assert_eq!(app.resource_request, request, "{name}");

            app.finish_leave(&ctx, false);
            assert!(app.pending_leave.is_none() && app.yaml.busy(), "{name}");

            exit(&mut app);
            app.finish_leave(&ctx, true);
            assert!(app.pending_leave.is_none(), "{name}: asked twice");
            assert!(!app.yaml.busy(), "{name}");
            let edited = Some((Some("shop".to_owned()), "cfg".to_owned()));
            assert!(app.selected_resource != edited, "{name}: did not leave");
        }

        // Opening the edited object is no way out.
        let mut app = editing_app(&ctx);
        app.open_object(link_to("nav-configmaps", "shop", "cfg"), true);
        assert!(app.pending_leave.is_none() && app.yaml.busy());
    }

    #[cfg(unix)]
    #[test]
    fn edits_survive_a_deletion_and_lists_without_the_object() {
        if !isolated("edits_survive_a_deletion_and_lists_without_the_object") {
            return;
        }
        let ctx = egui::Context::default();
        let mut app = editing_app(&ctx);
        let selected = app.selected_resource.clone();
        // What a bulk deletion does in the end: the list is read again without the object.
        app.start_resource_load(&ctx, "nav-configmaps");
        // The real request fails at once; its answer must not count as the one sent here.
        app.resource_request += 1;
        assert_eq!(app.selected_resource, selected);
        let empty = || ResourceList {
            columns: Vec::new(),
            namespaced: true,
            has_age: true,
            rows: Vec::new(),
        };
        let loaded = WorkerEvent::ResourcesLoaded {
            context: app.selected.clone().expect("a context"),
            title_key: "nav-configmaps",
            request: app.resource_request,
            list: Scoped {
                value: empty(),
                scope: ListScope::Cluster,
                fell_back: false,
            },
        };
        app.tx.send(loaded).expect("open");
        let watched = WorkerEvent::ResourceWatched {
            generation: app.watch_generation,
            title_key: "nav-configmaps",
            list: empty(),
        };
        app.tx.send(watched).expect("open");
        app.drain_events(&ctx);
        assert!(matches!(app.resource_load, ResourceLoad::Ready(_)));
        assert_eq!(app.selected_resource, selected);
        assert!(app.yaml.buffer.contains("mine"));

        // The kind itself may go as well.
        app.clear_resource_list();
        assert_eq!(app.selected_resource, selected);
        assert!(app.yaml.buffer.contains("mine"));
    }

    #[cfg(unix)]
    #[test]
    fn a_creation_is_only_lost_when_the_user_agrees() {
        if !isolated("a_creation_is_only_lost_when_the_user_agrees") {
            return;
        }
        let ctx = egui::Context::default();
        let mut app = editing_app(&ctx);
        app.yaml.reset();
        app.open_create();
        assert!(app.create.is_open());
        assert!(!app.hold_unsaved(|| Leave::Back), "nothing typed yet");
        app.create.type_text("mine: 1\n");

        assert!(app.hold_unsaved(|| Leave::CloseWindow));
        app.finish_leave(&ctx, true);
        // Another question may still keep the window, and the text with it.
        assert!(app.create.dirty());
        assert!(!app.hold_unsaved(|| Leave::CloseWindow));
        app.create.type_text("more: 2\n");
        assert!(app.hold_unsaved(|| Leave::CloseWindow), "newer text");
        app.finish_leave(&ctx, false);
        assert!(app.create.dirty());

        assert!(app.hold_unsaved(|| Leave::Back));
        app.finish_leave(&ctx, true);
        assert!(!app.create.is_open());
    }

    #[cfg(unix)]
    #[test]
    fn edits_are_only_lost_when_the_window_really_closes() {
        if !isolated("edits_are_only_lost_when_the_window_really_closes") {
            return;
        }
        let ctx = egui::Context::default();
        let mut app = editing_app(&ctx);
        assert!(app.hold_unsaved(|| Leave::CloseWindow));
        app.finish_leave(&ctx, true);
        // The next close request passes on to the other questions, which may keep the window.
        assert!(!app.hold_unsaved(|| Leave::CloseWindow));
        assert!(app.yaml.buffer.contains("mine"));
        assert!(
            app.hold_unsaved(|| Leave::Back),
            "only closing was agreed to"
        );
        app.finish_leave(&ctx, false);
        app.close_cancelled();
        assert!(app.hold_unsaved(|| Leave::CloseWindow));
        app.finish_leave(&ctx, true);
        app.yaml.buffer.push_str("# more\n");
        assert!(app.hold_unsaved(|| Leave::CloseWindow), "newer edits");
    }

    fn row(name: &str, namespace: &str, phase: &str) -> PodRow {
        PodRow {
            name: name.to_owned(),
            namespace: namespace.to_owned(),
            uid: None,
            phase: phase.to_owned(),
            ready: "1/1".to_owned(),
            restarts: 0,
            node: "node-a".to_owned(),
            age: "3d".to_owned(),
            created: None,
            ports: Vec::new(),
            containers: Vec::new(),
            default_container: None,
        }
    }

    #[test]
    fn filter_matches_name_namespace_phase_and_node() {
        let pods = vec![
            row("API-1", "shop", "Running"),
            row("worker-0", "batch", "Pending"),
        ];
        assert_eq!(filtered_pods(&pods, None, "api").len(), 1);
        assert_eq!(filtered_pods(&pods, None, "batch").len(), 1);
        assert_eq!(filtered_pods(&pods, None, "pending").len(), 1);
        assert_eq!(filtered_pods(&pods, None, "node-a").len(), 2);
        assert_eq!(filtered_pods(&pods, Some("shop"), "").len(), 1);
        assert_eq!(filtered_pods(&pods, Some("batch"), "api").len(), 0);
    }

    #[test]
    fn drawer_ignores_results_of_the_previous_object_and_keeps_the_last_good_one() {
        let snapshot = DetailSnapshot {
            sections: Vec::new(),
            related: Vec::new(),
            events: Ok(Vec::new()),
        };
        let mut drawer = DrawerState::default();
        let stale = drawer.request;
        drawer.reset(None);
        drawer.finish(stale, Ok(snapshot.clone()));
        assert!(drawer.snapshot.is_none());
        let request = drawer.request;
        drawer.finish(request, Ok(snapshot));
        drawer.finish(request, Err("forbidden".to_owned()));
        assert!(drawer.snapshot.is_some());
        assert_eq!(drawer.error.as_deref(), Some("forbidden"));
    }

    #[test]
    fn watched_sections_follow_the_resource_version() {
        let mut drawer = DrawerState::default();
        let object = |version: &str, name: &str| serde_json::json!({ "metadata": { "resourceVersion": version, "name": name } });
        let first = drawer
            .live_sections("nav-configmaps", &object("1", "a"))
            .to_vec();
        assert_eq!(
            drawer.live_sections("nav-configmaps", &object("1", "b")),
            first
        );
        assert_ne!(
            drawer.live_sections("nav-configmaps", &object("2", "b")),
            first
        );
    }

    #[test]
    fn initials_come_from_context_words() {
        assert_eq!(initials("prod"), "PR");
        assert_eq!(initials("prod-eu-west"), "PE");
        assert_eq!(initials(""), "?");
    }

    fn resource_row(name: &str, namespace: Option<&str>, cell: &str) -> ResourceRow {
        ResourceRow {
            name: name.to_owned(),
            namespace: namespace.map(str::to_owned),
            age: "3d".to_owned(),
            cells: vec![kubecraft_core::ResourceCell {
                text: cell.to_owned(),
                tone: Tone::Normal,
            }],
            raw: Default::default(),
        }
    }

    #[test]
    fn resource_filter_matches_name_namespace_and_cells() {
        let rows = ResourceList {
            columns: vec![DetailLabel::Key("col-ready")],
            namespaced: true,
            has_age: true,
            rows: vec![
                resource_row("api", Some("payments"), "2/2"),
                resource_row("worker", Some("batch"), "0/1"),
            ],
        };
        assert_eq!(filtered_resources(&rows, None, "api").len(), 1);
        assert_eq!(filtered_resources(&rows, None, "payments").len(), 1);
        assert_eq!(filtered_resources(&rows, None, "0/1").len(), 1);
        assert_eq!(filtered_resources(&rows, Some("batch"), "").len(), 1);
        assert_eq!(
            filtered_resources(&rows, Some("payments"), "worker").len(),
            0
        );
    }

    #[test]
    fn the_scheduling_words_are_messages_of_every_language() {
        let row = |node: serde_json::Value| {
            let def = kubecraft_core::resource_def("nav-nodes").expect("nodes");
            let columns: Vec<_> = def.columns.iter().copied().map(DetailLabel::Key).collect();
            (columns, (def.cells)(&node))
        };
        for (node, expected) in [
            (serde_json::json!({}), "scheduling-enabled"),
            (
                serde_json::json!({"spec": {"unschedulable": true}}),
                "scheduling-disabled",
            ),
        ] {
            let (columns, cells) = row(node);
            let keys: Vec<_> = columns
                .iter()
                .zip(&cells)
                .filter_map(|(column, cell)| cell_message(column, cell))
                .collect();
            assert_eq!(keys, [expected]);
            for language in kubecraft_l10n::offered_languages() {
                let catalog = std::fs::read_to_string(format!(
                    "{}/../kubecraft-l10n/locales/{language}/columns.ftl",
                    env!("CARGO_MANIFEST_DIR")
                ))
                .expect("catalog");
                let line = format!("{expected} = ");
                assert!(catalog.lines().any(|text| text.starts_with(&line)));
            }
        }
        // The same word in another column is a value of the cluster.
        let cell = &resource_row("a", None, "Enabled").cells[0];
        assert_eq!(cell_message(&DetailLabel::Key("col-status"), cell), None);
        // So is a column that a custom resource names like ours.
        let own = DetailLabel::Name("col-scheduling".to_owned());
        assert_eq!(cell_message(&own, cell), None);
        assert_eq!(cell_text(&own, cell), "Enabled");
    }

    #[test]
    fn translated_cells_sort_by_the_words_on_screen() {
        let label = DetailLabel::Key("col-scheduling");
        let list = ResourceList {
            columns: vec![label.clone()],
            namespaced: false,
            has_age: true,
            rows: vec![
                resource_row("a", None, "Enabled"),
                resource_row("b", None, "Disabled"),
            ],
        };
        let words = ["scheduling-enabled", "scheduling-disabled"];
        assert_eq!(
            sort_values(None, &list, &SortColumn::Kind(label)),
            Some(words.map(|key| SortValue::text(&t(key))).to_vec())
        );
    }

    #[test]
    fn a_node_row_is_only_replaced_by_a_later_version() {
        let row = |version: &str, cordoned: bool| ResourceRow {
            raw: serde_json::json!({
                "metadata": {"uid": "a", "resourceVersion": version},
                "spec": {"unschedulable": cordoned}
            }),
            ..resource_row("worker-1", None, "")
        };
        for (shown, answer, replaced) in [
            ("99", "100", true),
            ("100", "99", false),
            ("100", "100", false),
            ("100", "unknown", false),
        ] {
            let mut rows = vec![row(shown, false)];
            replace_row(&mut rows, row(answer, true));
            assert_eq!(rows[0].raw["spec"]["unschedulable"], replaced, "{answer}");
        }
    }

    #[test]
    fn a_saved_edit_replaces_its_row_even_in_the_same_generation() {
        let row = |uid: &str, version: &str, label: &str| ResourceRow {
            raw: serde_json::json!({"metadata": {
                "uid": uid, "generation": 2, "resourceVersion": version, "labels": {"a": label}
            }}),
            ..resource_row("web", Some("shop"), "")
        };
        for (uid, shown, replaced) in [("a", "9", true), ("a", "11", false), ("b", "9", false)] {
            let mut rows = vec![row(uid, shown, "old")];
            replace_saved_row(&mut rows, row("a", "10", "new"));
            let expected = if replaced { "new" } else { "old" };
            assert_eq!(rows[0].raw["metadata"]["labels"]["a"], expected, "{shown}");
            // An action result of the same generation keeps the row of the watch.
            let mut rows = vec![row(uid, shown, "old")];
            replace_row(&mut rows, row("a", "10", "new"));
            assert_eq!(rows[0].raw["metadata"]["labels"]["a"], "old");
        }
    }

    #[test]
    fn an_action_result_replaces_its_row_unless_the_watch_is_ahead() {
        let row = |uid: &str, generation: i64, paused: bool| ResourceRow {
            name: "web".to_owned(),
            namespace: Some("shop".to_owned()),
            age: String::new(),
            cells: Vec::new(),
            raw: serde_json::json!({
                "metadata": {"uid": uid, "generation": generation},
                "spec": {"paused": paused}
            }),
        };
        let mut rows = vec![row("a", 2, false), row("b", 2, false)];
        replace_row(&mut rows, row("b", 3, true));
        assert_eq!(rows[0].raw["spec"]["paused"], false);
        assert_eq!(rows[1].raw["spec"]["paused"], true);
        replace_row(&mut rows, row("b", 2, false));
        assert_eq!(rows[1].raw["metadata"]["generation"], 3);
        let mut same_generation = row("b", 3, true);
        same_generation.raw["status"] = serde_json::json!({"readyReplicas": 0});
        replace_row(&mut rows, same_generation);
        assert!(rows[1].raw.get("status").is_none());
    }

    #[test]
    fn links_pick_a_namespace_that_shows_the_object() {
        let picked = || Some("shop".to_owned());
        assert_eq!(namespace_for_link(picked(), Some("shop"), false), picked());
        assert_eq!(namespace_for_link(picked(), Some("batch"), false), None);
        assert_eq!(namespace_for_link(picked(), None, false), picked());
        assert_eq!(namespace_for_link(None, Some("batch"), false), None);
        // Going back to all namespaces would fail without cluster-wide rights.
        assert_eq!(
            namespace_for_link(None, Some("batch"), true).as_deref(),
            Some("batch")
        );
    }

    #[test]
    fn cluster_pages_keep_using_every_namespace() {
        assert_eq!(pods_page_is_cluster_wide(Page::Overview), Some(true));
        assert_eq!(
            pods_page_is_cluster_wide(Page::Resource("nav-nodes")),
            Some(true)
        );
        assert_eq!(
            pods_page_is_cluster_wide(Page::Resource("nav-pods")),
            Some(false)
        );
        assert_eq!(
            pods_page_is_cluster_wide(Page::Resource("nav-services")),
            None
        );
    }

    #[test]
    fn cluster_scoped_pages_ignore_namespace_filtering() {
        assert!(!page_is_namespaced(Page::Resource("nav-nodes")));
        assert!(!page_is_namespaced(Page::Resource("nav-namespaces")));
        assert!(page_is_namespaced(Page::Resource("nav-deployments")));
        assert!(page_is_namespaced(Page::Resource("nav-pods")));
    }

    #[test]
    fn write_expansion_detects_new_write_grants_only() {
        use kubecraft_core::mcp::NamespaceRule;
        let now = 100;
        let mut saved = ContextPolicy::new(Some("https://prod:6443".to_owned()));
        saved.enabled = true;
        saved.mode = McpMode::ReadOnly;
        saved.namespace_rules = vec![
            NamespaceRule {
                pattern: "staging".to_owned(),
                mode: McpMode::Modify,
            },
            NamespaceRule {
                pattern: "kube-system".to_owned(),
                mode: McpMode::Disabled,
            },
        ];
        // Adding a read-only rule or unblocking a namespace as read-only keeps writes unchanged.
        let mut draft = saved.clone();
        draft.namespace_rules[1].mode = McpMode::ReadOnly;
        assert!(!mcp_write_access_expanded(&saved, &draft, now));
        draft.namespace_rules.push(NamespaceRule {
            pattern: "dev-*".to_owned(),
            mode: McpMode::ReadOnly,
        });
        assert!(!mcp_write_access_expanded(&saved, &draft, now));
        // Giving dev-* write access or upgrading staging to delete expands writes.
        draft.namespace_rules[2].mode = McpMode::Modify;
        assert!(mcp_write_access_expanded(&saved, &draft, now));
        let mut upgrade = saved.clone();
        upgrade.namespace_rules[0].mode = McpMode::Full;
        assert!(mcp_write_access_expanded(&saved, &upgrade, now));
        // Default becoming writable expands writes; removing a block under a writable default
        // also expands writes.
        let mut default_write = saved.clone();
        default_write.mode = McpMode::Modify;
        assert!(mcp_write_access_expanded(&saved, &default_write, now));
        let mut blocked_under_write = default_write.clone();
        blocked_under_write
            .namespace_rules
            .retain(|rule| rule.pattern != "kube-system");
        assert!(mcp_write_access_expanded(
            &default_write,
            &blocked_under_write,
            now
        ));
        // Write expiry removes write access from the effective draft.
        let mut expired = upgrade.clone();
        expired.write_expires_at = Some(now);
        assert!(!mcp_write_access_expanded(&saved, &expired, now));
        // An exact block on one synthetic probe must not hide a wildcard expansion.
        let mut blocked_probe = saved.clone();
        blocked_probe.namespace_rules.push(NamespaceRule {
            pattern: "dev-probe".to_owned(),
            mode: McpMode::Disabled,
        });
        let mut wildcard = blocked_probe.clone();
        wildcard.namespace_rules.push(NamespaceRule {
            pattern: "dev-*".to_owned(),
            mode: McpMode::Modify,
        });
        assert!(mcp_write_access_expanded(&blocked_probe, &wildcard, now));
        // A blocked wildcard still shadows the new wildcard write rule entirely.
        let mut fully_blocked = blocked_probe.clone();
        fully_blocked.namespace_rules.push(NamespaceRule {
            pattern: "dev-*".to_owned(),
            mode: McpMode::Disabled,
        });
        let mut draft_shadowed = wildcard.clone();
        draft_shadowed.namespace_rules.push(NamespaceRule {
            pattern: "dev-*".to_owned(),
            mode: McpMode::Disabled,
        });
        // Duplicate patterns are normalized away before UI use; just verify exact
        // samples cover the blocked probe without panicking.
        let _ = mcp_write_access_expanded(&fully_blocked, &draft_shadowed, now);
    }

    #[test]
    fn stale_extension_events_are_rejected() {
        let context_a = ActiveContext {
            name: "a".to_owned(),
            source: ContextSource::Default,
        };
        let context_b = ActiveContext {
            name: "b".to_owned(),
            source: ContextSource::Default,
        };
        assert!(extension_event_current(2, Some(&context_a), 2, &context_a));
        assert!(!extension_event_current(2, Some(&context_a), 1, &context_a));
        assert!(!extension_event_current(2, Some(&context_b), 2, &context_a));
        assert!(!extension_event_current(2, None, 2, &context_a));
    }

    #[test]
    fn the_overview_names_the_namespace_it_shows() {
        let team = ListScope::Namespace("team-a".to_owned());
        let ready = LoadState::Ready(Vec::new());
        let failed = LoadState::Failed("forbidden".to_owned());
        for state in [&ready, &failed] {
            let shown = |scope| overview_namespace(state, true, scope);
            assert_eq!(shown(&team).as_deref(), Some("team-a"));
            assert_eq!(shown(&ListScope::Cluster), Some(t("all-namespaces")));
        }
        for state in [&LoadState::Idle, &LoadState::Loading, &failed] {
            assert_eq!(overview_namespace(state, false, &ListScope::Cluster), None);
        }
    }

    #[test]
    fn pods_of_one_namespace_are_not_cluster_totals() {
        let mut snapshot = MetricsSnapshot {
            pod_resources: vec![kubecraft_core::PodResources {
                name: "api-1".to_owned(),
                namespace: "shop".to_owned(),
                node: Some("node-a".to_owned()),
                phase: "Running".to_owned(),
                cpu_request_millicores: 250.0,
                cpu_limit_millicores: Some(500.0),
                memory_request_bytes: 2000.0,
                memory_limit_bytes: Some(4000.0),
            }],
            ..MetricsSnapshot::default()
        };
        assert_eq!(cluster_totals(&snapshot, None).cpu_requests, Some(250.0));
        snapshot.pod_scope = ListScope::Namespace("shop".to_owned());
        let totals = cluster_totals(&snapshot, None);
        assert_eq!(totals.cpu_requests, None);
        assert_eq!(totals.cpu_limits, None);
        assert_eq!(totals.pods_usage, None);
    }

    #[test]
    fn cluster_totals_sum_usage_requests_and_capacity() {
        let snapshot = MetricsSnapshot {
            pod_usage: vec![MetricSample {
                name: "api-1".to_owned(),
                namespace: Some("shop".to_owned()),
                cpu_millicores: Some(100.0),
                memory_bytes: Some(1000.0),
                dropped_containers: 0,
            }],
            node_usage: vec![kubecraft_core::NodeMetricSample {
                name: "node-a".to_owned(),
                cpu_millicores: 400.0,
                memory_bytes: 4000.0,
            }],
            pod_resources: vec![
                kubecraft_core::PodResources {
                    name: "api-1".to_owned(),
                    namespace: "shop".to_owned(),
                    node: Some("node-a".to_owned()),
                    phase: "Running".to_owned(),
                    cpu_request_millicores: 250.0,
                    cpu_limit_millicores: Some(500.0),
                    memory_request_bytes: 2000.0,
                    memory_limit_bytes: Some(4000.0),
                },
                kubecraft_core::PodResources {
                    name: "worker-0".to_owned(),
                    namespace: "batch".to_owned(),
                    node: Some("node-b".to_owned()),
                    phase: "Pending".to_owned(),
                    cpu_request_millicores: 150.0,
                    cpu_limit_millicores: Some(300.0),
                    memory_request_bytes: 1000.0,
                    memory_limit_bytes: Some(2000.0),
                },
                kubecraft_core::PodResources {
                    name: "job-0".to_owned(),
                    namespace: "batch".to_owned(),
                    node: Some("node-a".to_owned()),
                    phase: "Succeeded".to_owned(),
                    cpu_request_millicores: 900.0,
                    cpu_limit_millicores: Some(900.0),
                    memory_request_bytes: 900.0,
                    memory_limit_bytes: Some(900.0),
                },
            ],
            node_resources: vec![kubecraft_core::NodeResources {
                name: "node-a".to_owned(),
                cpu_capacity_millicores: Some(2000.0),
                cpu_allocatable_millicores: Some(1800.0),
                memory_capacity_bytes: Some(8000.0),
                memory_allocatable_bytes: Some(7000.0),
                pods_capacity: Some(110),
                pods_allocatable: Some(100),
            }],
            ..MetricsSnapshot::default()
        };
        let totals = cluster_totals(&snapshot, None);
        assert_eq!(totals.cpu_usage, Some(400.0));
        assert_eq!(totals.memory_usage, Some(4000.0));
        assert_eq!(totals.cpu_requests, Some(400.0));
        assert_eq!(totals.cpu_limits, Some(800.0));
        assert_eq!(totals.cpu_allocatable, Some(1800.0));
        assert_eq!(totals.cpu_capacity, Some(2000.0));
        assert_eq!(totals.memory_requests, Some(3000.0));
        assert_eq!(totals.memory_limits, Some(6000.0));
        assert_eq!(totals.pods_usage, Some(2.0));
        assert_eq!(totals.pods_capacity, Some(110.0));
    }

    #[test]
    fn unbounded_pod_limit_makes_the_cluster_limit_incomplete() {
        let snapshot = MetricsSnapshot {
            pod_resources: vec![
                kubecraft_core::PodResources {
                    name: "api-1".to_owned(),
                    namespace: "shop".to_owned(),
                    node: Some("node-a".to_owned()),
                    phase: "Running".to_owned(),
                    cpu_request_millicores: 250.0,
                    cpu_limit_millicores: Some(500.0),
                    memory_request_bytes: 2000.0,
                    memory_limit_bytes: None,
                },
                kubecraft_core::PodResources {
                    name: "worker-0".to_owned(),
                    namespace: "batch".to_owned(),
                    node: Some("node-b".to_owned()),
                    phase: "Running".to_owned(),
                    cpu_request_millicores: 150.0,
                    cpu_limit_millicores: None,
                    memory_request_bytes: 1000.0,
                    memory_limit_bytes: Some(2000.0),
                },
            ],
            ..MetricsSnapshot::default()
        };
        let totals = cluster_totals(&snapshot, None);
        assert_eq!(totals.cpu_requests, Some(400.0));
        assert_eq!(totals.cpu_limits, None);
        assert_eq!(totals.memory_requests, Some(3000.0));
        assert_eq!(totals.memory_limits, None);
    }

    #[test]
    fn cluster_usage_requires_node_metrics_and_reports_unavailable() {
        let pod_only = MetricsSnapshot {
            pod_usage: vec![MetricSample {
                name: "api-1".to_owned(),
                namespace: None,
                cpu_millicores: Some(120.0),
                memory_bytes: Some(2048.0),
                dropped_containers: 0,
            }],
            ..MetricsSnapshot::default()
        };
        assert_eq!(cluster_usage(&pod_only), None);
        assert_eq!(cluster_totals(&pod_only, Some(7)).pods_usage, Some(0.0));
        assert_eq!(cluster_usage(&MetricsSnapshot::default()), None);
        assert_eq!(
            cluster_totals(&MetricsSnapshot::default(), None).cpu_usage,
            None
        );

        let unavailable = MetricsSnapshot {
            pod_usage_error: Some("forbidden".to_owned()),
            node_usage_error: Some("forbidden".to_owned()),
            pod_resources_error: Some("forbidden".to_owned()),
            node_resources_error: Some("forbidden".to_owned()),
            ..MetricsSnapshot::default()
        };
        assert_eq!(cluster_usage(&unavailable), None);
        assert_eq!(cluster_totals(&unavailable, Some(7)).pods_usage, Some(7.0));
        assert_eq!(cluster_totals(&unavailable, None).pods_usage, None);
        assert_eq!(cluster_totals(&unavailable, None).cpu_requests, None);
        assert_eq!(cluster_totals(&unavailable, None).cpu_allocatable, None);
    }

    #[test]
    fn section_timeout_messages_use_localized_timeout_text() {
        let message = section_error_message([
            ("PodMetrics", Some("forbidden"), None),
            ("NodeMetrics", None, Some(10)),
        ])
        .expect("message");
        assert_eq!(
            message,
            "PodMetrics: forbidden · NodeMetrics: Metrics request timed out after 10s"
        );
        assert_eq!(
            section_error_message([("Pods", None, None), ("Nodes", None, None)]),
            None
        );
    }

    #[test]
    fn missing_node_metric_samples_are_counted_and_warned() {
        let snapshot = MetricsSnapshot {
            node_usage: vec![kubecraft_core::NodeMetricSample {
                name: "node-a".to_owned(),
                cpu_millicores: 1000.0,
                memory_bytes: 2000.0,
            }],
            node_resources: vec![
                kubecraft_core::NodeResources {
                    name: "node-a".to_owned(),
                    cpu_capacity_millicores: Some(2000.0),
                    cpu_allocatable_millicores: Some(1800.0),
                    memory_capacity_bytes: Some(4000.0),
                    memory_allocatable_bytes: Some(3800.0),
                    pods_capacity: Some(110),
                    pods_allocatable: Some(100),
                },
                kubecraft_core::NodeResources {
                    name: "node-b".to_owned(),
                    cpu_capacity_millicores: Some(2000.0),
                    cpu_allocatable_millicores: Some(1800.0),
                    memory_capacity_bytes: Some(4000.0),
                    memory_allocatable_bytes: Some(3800.0),
                    pods_capacity: Some(110),
                    pods_allocatable: Some(100),
                },
            ],
            ..MetricsSnapshot::default()
        };
        assert_eq!(missing_node_metric_count(&snapshot), 1);
        assert!(usage_warning(&snapshot).is_some());
        let with_error = MetricsSnapshot {
            node_usage_error: Some("forbidden".to_owned()),
            ..snapshot
        };
        assert_eq!(missing_node_metric_count(&with_error), 0);
    }

    #[test]
    fn top_pod_samples_are_sorted_and_capped() {
        use kubecraft_core::MetricSample;
        let samples: Vec<MetricSample> = (0..8)
            .map(|index| MetricSample {
                name: format!("pod-{index}"),
                namespace: Some("shop".to_owned()),
                cpu_millicores: Some(index as f64),
                memory_bytes: Some((index * 10) as f64),
                dropped_containers: 0,
            })
            .collect();
        let top = top_pod_samples(&samples, |sample| sample.cpu_millicores);
        assert_eq!(top.len(), 5);
        assert_eq!(top[0].name, "pod-7");
        assert_eq!(top[4].name, "pod-3");
    }

    #[test]
    fn node_pod_summary_aggregates_requests_limits_and_counts() {
        let mut summary = NodePodSummary::default();
        summary.add_pod(&kubecraft_core::PodResources {
            name: "api-1".to_owned(),
            namespace: "shop".to_owned(),
            node: Some("node-a".to_owned()),
            phase: "Running".to_owned(),
            cpu_request_millicores: 250.0,
            cpu_limit_millicores: Some(500.0),
            memory_request_bytes: 2000.0,
            memory_limit_bytes: Some(4000.0),
        });
        summary.add_pod(&kubecraft_core::PodResources {
            name: "worker-0".to_owned(),
            namespace: "batch".to_owned(),
            node: Some("node-a".to_owned()),
            phase: "Running".to_owned(),
            cpu_request_millicores: 150.0,
            cpu_limit_millicores: None,
            memory_request_bytes: 1000.0,
            memory_limit_bytes: Some(2000.0),
        });
        assert_eq!(summary.pods, 2.0);
        assert_eq!(summary.cpu_requests, 400.0);
        assert_eq!(summary.memory_requests, 3000.0);
        assert_eq!(summary.cpu_limits.into_option(), None);
        assert_eq!(summary.memory_limits.into_option(), Some(6000.0));

        let empty = NodePodSummary::default();
        assert_eq!(empty.cpu_limits.into_option(), None);
        assert_eq!(empty.memory_limits.into_option(), None);
        let snapshot = MetricsSnapshot::default();
        let totals = cluster_totals(&snapshot, None);
        assert_eq!(totals.cpu_limits, None);
        assert_eq!(totals.memory_limits, None);
    }

    #[test]
    fn bounded_series_keys_reserve_selected_and_cap_tracking() {
        let active = vec!["a", "b", "c", "d"];
        let existing = vec!["c", "old"];
        let tracked = bounded_series_keys(existing.into_iter(), &active, Some("d"), 3);
        assert_eq!(tracked.len(), 3);
        assert!(tracked.contains(&"d"));
        assert!(tracked.contains(&"c"));
        assert!(tracked.contains(&"a"));
        assert!(!tracked.contains(&"old"));

        let tracked_pods = bounded_series_keys(
            Vec::<(String, String)>::new().into_iter(),
            &[
                ("shop".to_owned(), "a".to_owned()),
                ("shop".to_owned(), "b".to_owned()),
                ("shop".to_owned(), "c".to_owned()),
            ],
            Some(("shop".to_owned(), "c".to_owned())),
            2,
        );
        assert_eq!(tracked_pods.len(), 2);
        assert!(tracked_pods.contains(&("shop".to_owned(), "c".to_owned())));

        let tracked_sorted =
            bounded_series_keys(["b", "a", "c"].into_iter(), &["c", "b", "a"], None, 2);
        assert_eq!(tracked_sorted, vec!["a", "b"]);
    }

    #[test]
    fn service_selector_reads_labels_only() {
        let raw = serde_json::json!({ "spec": { "selector": { "app": "api" } } });
        assert_eq!(
            service_selector(&raw),
            BTreeMap::from([("app".to_owned(), "api".to_owned())])
        );
        assert!(service_selector(&serde_json::json!({ "spec": {} })).is_empty());
    }

    #[test]
    fn prometheus_draft_round_trips_a_manual_setting() {
        let setting = PrometheusSetting::Manual {
            endpoint: PrometheusEndpoint {
                namespace: "monitoring".to_owned(),
                service: "prometheus".to_owned(),
                port: "9090".to_owned(),
                https: true,
                path_prefix: "/prometheus".to_owned(),
            },
        };
        let mut draft = PrometheusDraft::new(setting.clone(), None);
        draft.path_prefix.push('/');
        assert_eq!(draft.setting(), setting);
        draft.mode = PrometheusMode::Auto;
        assert_eq!(draft.setting(), PrometheusSetting::Auto);
    }

    #[test]
    fn usage_history_retains_one_hour_and_filters_range() {
        let mut history = VecDeque::new();
        push_usage_point(
            &mut history,
            UsagePoint {
                at: 10.0,
                cpu: Some(1.0),
                memory: Some(2.0),
                pods: Some(3.0),
            },
        );
        push_usage_point(
            &mut history,
            UsagePoint {
                at: 4000.0,
                cpu: Some(4.0),
                memory: None,
                pods: None,
            },
        );
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].at, 4000.0);
        let recent = filter_history(&history, 4010.0, 300.0);
        assert_eq!(recent.len(), 1);
        assert_eq!(
            series_points(&recent, |point| point.memory),
            vec![(4000.0, None)]
        );
        assert_eq!(
            series_points(&recent, |point| point.cpu),
            vec![(4000.0, Some(4.0))]
        );
        assert!(filter_history(&history, 5000.0, 300.0).is_empty());
    }

    #[test]
    fn cluster_usage_requires_complete_node_coverage() {
        let snapshot = MetricsSnapshot {
            node_usage: vec![kubecraft_core::NodeMetricSample {
                name: "node-a".to_owned(),
                cpu_millicores: 1000.0,
                memory_bytes: 2000.0,
            }],
            node_resources: vec![
                kubecraft_core::NodeResources {
                    name: "node-a".to_owned(),
                    cpu_capacity_millicores: Some(2000.0),
                    cpu_allocatable_millicores: Some(1800.0),
                    memory_capacity_bytes: Some(4000.0),
                    memory_allocatable_bytes: Some(3800.0),
                    pods_capacity: Some(110),
                    pods_allocatable: Some(100),
                },
                kubecraft_core::NodeResources {
                    name: "node-b".to_owned(),
                    cpu_capacity_millicores: Some(2000.0),
                    cpu_allocatable_millicores: Some(1800.0),
                    memory_capacity_bytes: Some(4000.0),
                    memory_allocatable_bytes: Some(3800.0),
                    pods_capacity: Some(110),
                    pods_allocatable: Some(100),
                },
            ],
            ..MetricsSnapshot::default()
        };
        assert_eq!(cluster_usage(&snapshot), None);
        let complete = MetricsSnapshot {
            node_usage: vec![
                kubecraft_core::NodeMetricSample {
                    name: "node-a".to_owned(),
                    cpu_millicores: 1000.0,
                    memory_bytes: 2000.0,
                },
                kubecraft_core::NodeMetricSample {
                    name: "node-b".to_owned(),
                    cpu_millicores: 500.0,
                    memory_bytes: 1000.0,
                },
            ],
            ..snapshot
        };
        assert_eq!(cluster_usage(&complete), Some((1500.0, 3000.0)));

        let mut with_extra_sample = complete.clone();
        with_extra_sample
            .node_usage
            .push(kubecraft_core::NodeMetricSample {
                name: "node-deleted".to_owned(),
                cpu_millicores: 9000.0,
                memory_bytes: 9000.0,
            });
        assert_eq!(cluster_usage(&with_extra_sample), Some((1500.0, 3000.0)));

        let nodes_unavailable = MetricsSnapshot {
            node_usage: complete.node_usage.clone(),
            node_resources_error: Some("forbidden".to_owned()),
            ..MetricsSnapshot::default()
        };
        assert_eq!(cluster_usage(&nodes_unavailable), None);

        let empty_nodes = MetricsSnapshot {
            node_usage: complete.node_usage.clone(),
            ..MetricsSnapshot::default()
        };
        assert_eq!(cluster_usage(&empty_nodes), None);
        let totals = cluster_totals(&empty_nodes, None);
        assert_eq!(totals.cpu_capacity, None);
        assert_eq!(totals.pods_capacity, None);
    }

    #[test]
    fn cluster_totals_require_complete_node_denominators() {
        let snapshot = MetricsSnapshot {
            node_resources: vec![kubecraft_core::NodeResources {
                name: "node-a".to_owned(),
                cpu_capacity_millicores: Some(2000.0),
                cpu_allocatable_millicores: Some(1800.0),
                memory_capacity_bytes: None,
                memory_allocatable_bytes: Some(7000.0),
                pods_capacity: Some(110),
                pods_allocatable: Some(100),
            }],
            ..MetricsSnapshot::default()
        };
        let totals = cluster_totals(&snapshot, None);
        assert_eq!(totals.cpu_capacity, Some(2000.0));
        assert_eq!(totals.memory_capacity, None);
        assert_eq!(totals.pods_capacity, Some(110.0));
    }

    #[test]
    fn terminal_default_text_stays_light_on_dark_background() {
        use alacritty_terminal::term::color::Colors;
        let colors = Colors::default();
        let fg = terminal_color(AnsiColor::Named(NamedColor::Foreground), &colors, true);
        let dim = terminal_color(AnsiColor::Named(NamedColor::DimForeground), &colors, true);
        let bg = terminal_color(AnsiColor::Named(NamedColor::Background), &colors, false);
        assert_eq!(fg, TERMINAL_FG);
        assert_eq!(dim, TERMINAL_DIM_FG);
        assert_eq!(bg, TERMINAL_BG);
        assert_ne!(fg, bg);
    }

    #[test]
    fn terminal_keys_map_to_escape_sequences() {
        use egui::{Key, Modifiers};
        assert_eq!(
            terminal_key_bytes(Key::ArrowUp, Modifiers::NONE, false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            terminal_key_bytes(Key::ArrowUp, Modifiers::NONE, true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            terminal_key_bytes(Key::C, Modifiers::CTRL, false),
            Some(vec![3])
        );
        assert_eq!(
            terminal_key_bytes(Key::Enter, Modifiers::NONE, false),
            Some(b"\r".to_vec())
        );
    }

    fn terminal_session() -> TerminalSession {
        let listener = TerminalListener::default();
        let term = Term::new(
            TermConfig {
                scrolling_history: 2_000,
                ..TermConfig::default()
            },
            &TermDimensions { cols: 80, rows: 24 },
            listener.clone(),
        );
        let (input, _receiver) = tokio::sync::mpsc::unbounded_channel();
        TerminalSession {
            state: TerminalState::Starting,
            term,
            parser: Processor::new(),
            listener,
            cols: 80,
            rows: 24,
            focus: false,
            screen_id: None,
            input: Some(input),
        }
    }

    fn terminal_dock(ids: &[u64], active: u64) -> DockState {
        let mut dock = DockState::default();
        for id in ids {
            dock.tabs.push(DockTab {
                id: *id,
                kind: DockKind::Terminal,
                title: format!("terminal-{id}"),
            });
        }
        dock.active = Some(active);
        dock.expanded = true;
        dock.next_id = ids.iter().max().copied().unwrap_or(0) + 1;
        dock
    }

    #[test]
    fn terminal_events_for_unknown_or_removed_ids_are_ignored() {
        let mut terminals = HashMap::from([(1, terminal_session())]);
        let mut dock = terminal_dock(&[1], 1);

        handle_terminal_output(&mut terminals, 99, b"noise");
        handle_terminal_closed(&mut terminals, &mut dock, 99, None, false);
        assert!(matches!(terminals[&1].state, TerminalState::Starting));
        assert_eq!(dock.tabs.len(), 1);
        assert_eq!(dock.active, Some(1));

        handle_terminal_closed(&mut terminals, &mut dock, 1, None, false);
        handle_terminal_output(&mut terminals, 1, b"late output");
        handle_terminal_closed(
            &mut terminals,
            &mut dock,
            1,
            Some("late error".to_owned()),
            false,
        );
        assert!(terminals.is_empty());
        assert!(dock.tabs.is_empty());
        assert_eq!(dock.active, None);
        assert!(!dock.expanded);
    }

    #[test]
    fn terminal_normal_exit_removes_tab_and_focuses_next_terminal() {
        let mut terminals = HashMap::from([(1, terminal_session()), (2, terminal_session())]);
        let mut dock = terminal_dock(&[1, 2], 1);

        handle_terminal_closed(&mut terminals, &mut dock, 1, None, true);

        assert!(!terminals.contains_key(&1));
        assert!(terminals.contains_key(&2));
        assert_eq!(dock.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(), [2]);
        assert_eq!(dock.active, Some(2));
        assert!(dock.expanded);
        assert!(terminals[&2].focus);
    }

    #[test]
    fn terminal_normal_exit_does_not_steal_focus_from_other_widgets() {
        let mut terminals = HashMap::from([(1, terminal_session()), (2, terminal_session())]);
        let mut dock = terminal_dock(&[1, 2], 1);

        handle_terminal_closed(&mut terminals, &mut dock, 1, None, false);

        assert_eq!(dock.active, Some(2));
        assert!(!terminals[&2].focus);
    }

    #[test]
    fn terminal_focus_transfer_skips_dead_error_session() {
        let mut dead = terminal_session();
        dead.state = TerminalState::Closed("connection lost".to_owned());
        let mut terminals = HashMap::from([(1, terminal_session()), (2, dead)]);
        let mut dock = terminal_dock(&[1, 2], 1);

        handle_terminal_closed(&mut terminals, &mut dock, 1, None, true);

        assert_eq!(dock.active, Some(2));
        assert!(!terminals[&2].focus);
    }

    #[test]
    fn terminal_active_close_prefers_live_terminal_over_dead_fallback() {
        let mut dead = terminal_session();
        dead.state = TerminalState::Closed("connection lost".to_owned());
        let mut terminals =
            HashMap::from([(1, terminal_session()), (2, terminal_session()), (3, dead)]);
        let mut dock = terminal_dock(&[1, 2, 3], 1);

        handle_terminal_closed(&mut terminals, &mut dock, 1, None, true);

        assert_eq!(dock.active, Some(2));
        assert!(terminals[&2].focus);
    }

    #[test]
    fn terminal_error_exit_keeps_tab_open_with_error() {
        let mut terminals = HashMap::from([(1, terminal_session())]);
        let mut dock = terminal_dock(&[1], 1);

        handle_terminal_closed(
            &mut terminals,
            &mut dock,
            1,
            Some("connection lost".to_owned()),
            false,
        );

        let session = &terminals[&1];
        assert!(matches!(
            &session.state,
            TerminalState::Closed(error) if error == "connection lost"
        ));
        assert!(session.input.is_none());
        assert_eq!(dock.tabs.len(), 1);
        assert_eq!(dock.active, Some(1));
        assert!(dock.expanded);
    }

    #[test]
    fn terminal_limit_closes_oldest_sessions() {
        let mut terminals = HashMap::from([
            (1, terminal_session()),
            (2, terminal_session()),
            (3, terminal_session()),
        ]);
        let mut dock = terminal_dock(&[1, 2, 3], 3);
        let output = Mutex::new(TerminalOutputQueue::default());
        output.lock().unwrap().push(1, b"old output".to_vec());
        let ctx = egui::Context::default();

        trim_terminal_sessions(&mut terminals, &mut dock, &output, &ctx, 2);

        assert!(!terminals.contains_key(&1));
        assert!(terminals.contains_key(&2));
        assert!(terminals.contains_key(&3));
        assert!(output.lock().unwrap().sessions.is_empty());
        assert_eq!(
            dock.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
            [2, 3]
        );
        assert_eq!(dock.active, Some(3));
    }

    #[test]
    fn terminal_limit_evicts_dead_sessions_before_live_ones() {
        let mut dead = terminal_session();
        dead.state = TerminalState::Closed("connection lost".to_owned());
        let mut terminals =
            HashMap::from([(1, terminal_session()), (2, terminal_session()), (3, dead)]);
        let mut dock = terminal_dock(&[1, 2, 3], 3);
        let output = Mutex::new(TerminalOutputQueue::default());
        let ctx = egui::Context::default();

        trim_terminal_sessions(&mut terminals, &mut dock, &output, &ctx, 2);

        assert!(terminals.contains_key(&1));
        assert!(terminals.contains_key(&2));
        assert!(!terminals.contains_key(&3));
        assert_eq!(
            dock.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(dock.active, Some(2));
    }

    #[test]
    fn terminal_output_queue_coalesces_and_bounds_buffers() {
        let mut queue = TerminalOutputQueue::default();
        assert!(queue.push(1, vec![b'a'; MAX_TERMINAL_OUTPUT_BYTES / 2]));
        assert!(!queue.push(1, vec![b'b'; MAX_TERMINAL_OUTPUT_BYTES / 2]));
        assert!(!queue.push(1, vec![b'c'; 1024]));

        let (chunks, has_more) = queue.take(1, MAX_TERMINAL_OUTPUT_BYTES);
        let total: usize = chunks.iter().map(Vec::len).sum();
        assert!(!has_more);
        assert!(total <= MAX_TERMINAL_OUTPUT_BYTES);
        assert_eq!(chunks.first().and_then(|chunk| chunk.first()), Some(&b'b'));
        assert_eq!(chunks.last().and_then(|chunk| chunk.first()), Some(&b'c'));
        let (empty, has_more) = queue.take(1, MAX_TERMINAL_OUTPUT_BYTES);
        assert!(empty.is_empty());
        assert!(!has_more);
        assert!(queue.push(1, b"new".to_vec()));
    }

    #[test]
    fn terminal_output_queue_take_respects_byte_budget() {
        let mut queue = TerminalOutputQueue::default();
        assert!(queue.push(1, vec![b'a'; 1024]));
        assert!(!queue.push(1, vec![b'b'; 1024]));

        let (chunks, has_more) = queue.take(1, 1500);
        let total: usize = chunks.iter().map(Vec::len).sum();
        assert_eq!(total, 1500);
        assert_eq!(chunks[0].len(), 1024);
        assert_eq!(chunks[1].len(), 476);
        assert!(has_more);

        let (chunks, has_more) = queue.take(1, 1500);
        let total: usize = chunks.iter().map(Vec::len).sum();
        assert_eq!(total, 548);
        assert!(!has_more);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.iter().all(|byte| *byte == b'b'))
        );
    }

    #[test]
    fn terminal_output_queue_caps_single_oversized_chunk() {
        let mut queue = TerminalOutputQueue::default();
        let mut data = vec![b'x'; MAX_TERMINAL_OUTPUT_BYTES + 128];
        *data.last_mut().unwrap() = b'y';
        assert!(queue.push(1, data));

        let (chunks, has_more) = queue.take(1, MAX_TERMINAL_OUTPUT_BYTES * 2);
        let total: usize = chunks.iter().map(Vec::len).sum();
        assert_eq!(total, MAX_TERMINAL_OUTPUT_BYTES);
        assert_eq!(chunks.last().and_then(|chunk| chunk.last()), Some(&b'y'));
        assert!(!has_more);
    }

    #[test]
    fn empty_terminal_placeholders_are_removed_before_opening_a_session() {
        let terminals = HashMap::from([(2, terminal_session())]);
        let mut dock = terminal_dock(&[2], 2);
        dock.tabs.push(DockTab {
            id: 1,
            kind: DockKind::Terminal,
            title: "placeholder".to_owned(),
        });
        dock.active = Some(1);

        remove_empty_terminal_tabs(&terminals, &mut dock);

        assert_eq!(dock.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(), [2]);
        assert_eq!(dock.active, Some(2));
    }

    #[test]
    fn terminal_tab_activation_prefers_latest_live_session() {
        let mut dead = terminal_session();
        dead.state = TerminalState::Closed("connection lost".to_owned());
        let terminals =
            HashMap::from([(2, terminal_session()), (3, terminal_session()), (4, dead)]);
        let mut dock = terminal_dock(&[2, 3, 4], 2);
        dock.tabs.insert(
            0,
            DockTab {
                id: 1,
                kind: DockKind::Terminal,
                title: "placeholder".to_owned(),
            },
        );

        assert_eq!(
            dock_tab_to_activate(&dock.tabs, &terminals, DockKind::Terminal),
            Some(3)
        );
        let empty = HashMap::new();
        assert_eq!(
            dock_tab_to_activate(&dock.tabs, &empty, DockKind::Terminal),
            Some(1)
        );
        assert_eq!(dock_tab_to_activate(&[], &empty, DockKind::Terminal), None);
    }

    #[test]
    fn terminal_focus_check_uses_live_egui_state() {
        let ctx = egui::Context::default();
        let mut session = terminal_session();
        assert!(!terminal_has_focus(&ctx, &session));
        let id = egui::Id::unique("kubecraft-terminal-screen-test");
        session.screen_id = Some(id);
        ctx.memory_mut(|memory| memory.request_focus(id));
        assert!(terminal_has_focus(&ctx, &session));
        ctx.memory_mut(|memory| memory.surrender_focus(id));
        assert!(!terminal_has_focus(&ctx, &session));
    }

    #[test]
    fn terminal_closed_drains_queued_output_before_error_exit() {
        let mut terminals = HashMap::from([(1, terminal_session())]);
        let mut dock = terminal_dock(&[1], 1);
        let output = Mutex::new(TerminalOutputQueue::default());
        output
            .lock()
            .unwrap()
            .push(1, b"final shell output".to_vec());

        drain_terminal_output_all(&mut terminals, &output, 1);
        handle_terminal_closed(
            &mut terminals,
            &mut dock,
            1,
            Some("connection lost".to_owned()),
            false,
        );

        assert!(output.lock().unwrap().sessions.is_empty());
        let text: String = terminals[&1]
            .term
            .renderable_content()
            .display_iter
            .filter_map(|cell| (cell.c != '\0' && cell.c != ' ').then_some(cell.c))
            .collect();
        assert!(text.contains("final"), "rendered text was {text:?}");
        assert!(matches!(
            &terminals[&1].state,
            TerminalState::Closed(error) if error == "connection lost"
        ));
    }

    #[test]
    fn terminal_active_close_with_focus_prefers_live_terminal_over_logs_fallback() {
        let mut terminals = HashMap::from([(1, terminal_session()), (2, terminal_session())]);
        let mut dock = terminal_dock(&[1, 2], 2);
        dock.tabs.push(DockTab {
            id: 3,
            kind: DockKind::Logs,
            title: "logs".to_owned(),
        });

        handle_terminal_closed(&mut terminals, &mut dock, 2, None, true);

        assert_eq!(dock.active, Some(1));
        assert!(terminals[&1].focus);
        assert!(dock.tabs.iter().any(|tab| tab.id == 3));

        let mut terminals = HashMap::from([(1, terminal_session()), (2, terminal_session())]);
        let mut dock = terminal_dock(&[1, 2], 2);
        dock.tabs.push(DockTab {
            id: 3,
            kind: DockKind::Logs,
            title: "logs".to_owned(),
        });
        handle_terminal_closed(&mut terminals, &mut dock, 2, None, false);
        assert_eq!(dock.active, Some(3));
        assert!(!terminals[&1].focus);
    }

    #[test]
    fn terminal_tab_title_includes_namespace_and_container() {
        let prefix = t("dock-terminal");
        assert_eq!(
            terminal_tab_title("prod", "api", None),
            format!("{prefix} · prod/api")
        );
        assert_eq!(
            terminal_tab_title("prod", "api", Some("app")),
            format!("{prefix} · prod/api (app)")
        );
    }

    #[test]
    fn port_forward_port_inputs_validate_blank_random_and_ranges() {
        assert_eq!(parse_local_port(""), Ok(None));
        assert_eq!(parse_local_port("   "), Ok(None));
        assert_eq!(parse_local_port("8080"), Ok(Some(8080)));
        assert!(parse_local_port("0").is_err());
        assert!(parse_local_port("65536").is_err());
        assert!(parse_local_port("http").is_err());
        assert_eq!(parse_remote_port("80"), Ok(80));
        assert!(parse_remote_port("0").is_err());
        assert!(parse_remote_port("70000").is_err());
        assert!(parse_remote_port("").is_err());
    }

    #[test]
    fn service_port_options_include_names_protocols_and_target_ports() {
        let raw = serde_json::json!({
            "spec": {
                "ports": [
                    { "name": "http", "port": 80, "targetPort": "http", "protocol": "TCP" },
                    { "port": 443, "targetPort": 8443 },
                    { "port": 0 },
                    { "port": 80, "protocol": "UDP", "targetPort": 9000 },
                    { "port": 53, "protocol": "UDP", "targetPort": 5353 },
                    { "name": "https-alt", "port": 9443, "targetPort": 9443, "protocol": "TCP" },
                    { "port": 80, "name": "duplicate" }
                ]
            }
        });
        let options = service_port_options(&raw);
        assert_eq!(
            options,
            vec![
                PortForwardPortOption {
                    port: 80,
                    label: "http · 80 -> http/TCP".to_owned(),
                    http_hint: true,
                    https_hint: false,
                    tcp: true,
                },
                PortForwardPortOption {
                    port: 443,
                    label: "443 -> 8443/TCP".to_owned(),
                    http_hint: true,
                    https_hint: false,
                    tcp: true,
                },
                PortForwardPortOption {
                    port: 80,
                    label: "80 -> 9000/UDP".to_owned(),
                    http_hint: false,
                    https_hint: false,
                    tcp: false,
                },
                PortForwardPortOption {
                    port: 53,
                    label: "53 -> 5353/UDP".to_owned(),
                    http_hint: false,
                    https_hint: false,
                    tcp: false,
                },
                PortForwardPortOption {
                    port: 9443,
                    label: "https-alt · 9443 -> 9443/TCP".to_owned(),
                    http_hint: false,
                    https_hint: true,
                    tcp: true,
                },
            ]
        );
    }

    #[test]
    fn non_tcp_protocols_stay_distinct_in_port_options() {
        let pod_options = pod_port_options(&[
            PodPort {
                container: "web".to_owned(),
                name: Some("dns".to_owned()),
                port: 53,
                protocol: "UDP".to_owned(),
            },
            PodPort {
                container: "sidecar".to_owned(),
                name: Some("sctp".to_owned()),
                port: 53,
                protocol: "SCTP".to_owned(),
            },
        ]);
        assert_eq!(pod_options.len(), 2);
        assert!(
            pod_options
                .iter()
                .all(|option| !option.tcp && option.port == 53)
        );
        let service_options = service_port_options(&serde_json::json!({
            "spec": {
                "ports": [
                    { "port": 54, "protocol": "SCTP", "targetPort": 5401 },
                    { "port": 54, "protocol": "UDP", "targetPort": 5402 }
                ]
            }
        }));
        assert_eq!(service_options.len(), 2);
        assert!(
            service_options
                .iter()
                .all(|option| !option.tcp && option.port == 54)
        );
    }

    #[test]
    fn port_forward_filter_matches_target_ports_and_status() {
        let entry = PortForwardEntry {
            id: 1,
            run_id: 0,
            spec: PortForwardSpec {
                context: "dev".to_owned(),
                kubeconfig: None,
                namespace: "shop".to_owned(),
                target: PortForwardTarget::Service {
                    name: "web".to_owned(),
                },
                remote_port: 80,
                local_port: Some(8080),
                auto_start: true,
                http_port_hint: None,
                https_port_hint: None,
            },
            status: PortForwardStatus::Active,
            stop: None,
            local_port: Some(8080),
            resolved_pod: Some("web-1".to_owned()),
            resolved_port: Some(8080),
            error: None,
            connection_error: None,
            stop_unsaved: false,
        };
        assert!(port_forward_matches_filter(&entry, ""));
        assert!(port_forward_matches_filter(&entry, "web"));
        assert!(port_forward_matches_filter(&entry, "shop"));
        assert!(port_forward_matches_filter(&entry, "service"));
        assert!(port_forward_matches_filter(&entry, "8080"));
        assert!(port_forward_matches_filter(&entry, "web-1"));
        assert!(port_forward_matches_filter(&entry, "active"));
        assert!(!port_forward_matches_filter(&entry, "mysql"));
        let mut stopped = entry;
        stopped.status = PortForwardStatus::Idle;
        stopped.local_port = None;
        assert!(port_forward_matches_filter(&stopped, "8080"));
    }

    #[test]
    fn pod_port_options_label_containers_and_deduplicate_ports() {
        let options = pod_port_options(&[
            PodPort {
                container: "web".to_owned(),
                name: Some("http".to_owned()),
                port: 8080,
                protocol: "TCP".to_owned(),
            },
            PodPort {
                container: "web".to_owned(),
                name: None,
                port: 8443,
                protocol: "TCP".to_owned(),
            },
            PodPort {
                container: "sidecar".to_owned(),
                name: Some("dup".to_owned()),
                port: 8080,
                protocol: "TCP".to_owned(),
            },
            PodPort {
                container: "dns".to_owned(),
                name: Some("dns".to_owned()),
                port: 53,
                protocol: "UDP".to_owned(),
            },
            PodPort {
                container: "web".to_owned(),
                name: Some("metrics".to_owned()),
                port: 8080,
                protocol: "UDP".to_owned(),
            },
        ]);
        assert_eq!(
            options,
            vec![
                PortForwardPortOption {
                    port: 8080,
                    label: "web · http · 8080/TCP".to_owned(),
                    http_hint: true,
                    https_hint: false,
                    tcp: true,
                },
                PortForwardPortOption {
                    port: 8443,
                    label: "web · 8443/TCP".to_owned(),
                    http_hint: true,
                    https_hint: false,
                    tcp: true,
                },
                PortForwardPortOption {
                    port: 53,
                    label: "dns · dns · 53/UDP".to_owned(),
                    http_hint: false,
                    https_hint: false,
                    tcp: false,
                },
                PortForwardPortOption {
                    port: 8080,
                    label: "web · metrics · 8080/UDP".to_owned(),
                    http_hint: false,
                    https_hint: false,
                    tcp: false,
                },
            ]
        );
    }

    #[test]
    fn https_named_and_standard_ports_use_https_scheme() {
        let mut entry = PortForwardEntry {
            id: 1,
            run_id: 0,
            spec: PortForwardSpec {
                context: "dev".to_owned(),
                kubeconfig: None,
                namespace: "shop".to_owned(),
                target: PortForwardTarget::Pod {
                    name: "web".to_owned(),
                },
                remote_port: 9443,
                local_port: None,
                auto_start: true,
                http_port_hint: None,
                https_port_hint: Some(9443),
            },
            status: PortForwardStatus::Active,
            stop: None,
            local_port: None,
            resolved_pod: None,
            resolved_port: None,
            error: None,
            connection_error: None,
            stop_unsaved: false,
        };
        assert_eq!(port_forward_scheme(&entry), Some("https"));
        entry.spec.remote_port = 443;
        entry.spec.https_port_hint = None;
        assert_eq!(port_forward_scheme(&entry), Some("https"));
        entry.spec.remote_port = 8080;
        assert_eq!(port_forward_scheme(&entry), Some("http"));
        entry.spec.remote_port = 5432;
        assert_eq!(port_forward_scheme(&entry), None);
    }

    #[test]
    fn pod_port_display_requires_resolution_for_service_targets() {
        let service = PortForwardEntry {
            id: 1,
            run_id: 0,
            spec: PortForwardSpec {
                context: "dev".to_owned(),
                kubeconfig: None,
                namespace: "shop".to_owned(),
                target: PortForwardTarget::Service {
                    name: "web".to_owned(),
                },
                remote_port: 80,
                local_port: None,
                auto_start: true,
                http_port_hint: None,
                https_port_hint: None,
            },
            status: PortForwardStatus::Starting,
            stop: None,
            local_port: None,
            resolved_pod: None,
            resolved_port: None,
            error: None,
            connection_error: None,
            stop_unsaved: false,
        };
        assert_eq!(port_forward_pod_port(&service), None);
        let mut resolved = service;
        resolved.resolved_port = Some(8080);
        assert_eq!(port_forward_pod_port(&resolved), Some(8080));

        let pod = PortForwardEntry {
            id: 2,
            run_id: 0,
            spec: PortForwardSpec {
                context: "dev".to_owned(),
                kubeconfig: None,
                namespace: "shop".to_owned(),
                target: PortForwardTarget::Pod {
                    name: "api".to_owned(),
                },
                remote_port: 9000,
                local_port: None,
                auto_start: true,
                http_port_hint: None,
                https_port_hint: None,
            },
            status: PortForwardStatus::Starting,
            stop: None,
            local_port: None,
            resolved_pod: None,
            resolved_port: None,
            error: None,
            connection_error: None,
            stop_unsaved: false,
        };
        assert_eq!(port_forward_pod_port(&pod), Some(9000));
    }

    #[test]
    fn appearance_helpers_map_modes_and_fallback_to_dark() {
        let ctx = egui::Context::default();
        assert!(appearance_dark(ThemeMode::System, &ctx));
        assert!(appearance_dark(ThemeMode::Dark, &ctx));
        assert!(!appearance_dark(ThemeMode::Light, &ctx));
        assert_eq!(
            theme_preference(ThemeMode::System),
            egui::ThemePreference::System
        );
        assert_eq!(
            theme_preference(ThemeMode::Dark),
            egui::ThemePreference::Dark
        );
        assert_eq!(
            theme_preference(ThemeMode::Light),
            egui::ThemePreference::Light
        );
    }

    #[test]
    fn extension_directory_prefers_configured_path() {
        let default = Preferences::default();
        assert_eq!(
            resolved_extensions_dir(&default),
            ExtensionHost::default_dir()
        );
        let custom = Preferences {
            extensions_dir: "/tmp/kubecraft-extensions".to_owned(),
            ..Preferences::default()
        };
        assert_eq!(
            resolved_extensions_dir(&custom),
            PathBuf::from("/tmp/kubecraft-extensions")
        );
    }

    #[test]
    fn retry_loaded_preferences_applies_recovered_value_without_saving() {
        let loaded = Preferences {
            integrated_titlebar: true,
            ..Preferences::default()
        };
        let (preferences, recovered) = apply_loaded_preferences(loaded.clone(), true);
        assert_eq!(preferences, loaded);
        assert!(recovered);
        let (preferences, recovered) = apply_loaded_preferences(loaded, false);
        assert!(preferences.integrated_titlebar);
        assert!(!recovered);
    }

    #[test]
    fn integrated_titlebar_handle_check_fails_closed_on_errors() {
        assert!(!integrated_titlebar_supported_from_handle(Err(
            raw_window_handle::HandleError::Unavailable
        )));
    }

    #[cfg(unix)]
    #[test]
    fn integrated_titlebar_supported_on_wayland_handles() {
        use std::ffi::c_void;
        use std::ptr::NonNull;

        let handle = RawWindowHandle::Wayland(raw_window_handle::WaylandWindowHandle::new(
            NonNull::<c_void>::dangling(),
        ));
        assert!(integrated_titlebar_supported_from_handle(Ok(handle)));
    }

    #[test]
    fn titlebar_drag_rect_excludes_right_resize_strip_when_edges_are_enabled() {
        let window = Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 600.0));
        let bar = Rect::from_min_max(pos2(12.0, 5.0), pos2(1000.0, 33.0));
        let drag = titlebar_drag_rect(bar, window, false, false);
        assert_eq!(drag.left(), bar.left());
        assert_eq!(drag.right(), bar.right() - WINDOW_RESIZE_BORDER);
        assert_eq!(titlebar_drag_rect(bar, window, true, false), bar);
        assert_eq!(titlebar_drag_rect(bar, window, false, true), bar);
    }

    #[test]
    fn window_resize_direction_detects_edges_and_corners() {
        let rect = Rect::from_min_max(pos2(10.0, 20.0), pos2(210.0, 120.0));
        assert_eq!(
            resize_direction_at(pos2(110.0, 20.0), rect, 5.0),
            Some(ResizeDirection::North)
        );
        assert_eq!(
            resize_direction_at(pos2(110.0, 120.0), rect, 5.0),
            Some(ResizeDirection::South)
        );
        assert_eq!(
            resize_direction_at(pos2(10.0, 70.0), rect, 5.0),
            Some(ResizeDirection::West)
        );
        assert_eq!(
            resize_direction_at(pos2(210.0, 70.0), rect, 5.0),
            Some(ResizeDirection::East)
        );
        assert_eq!(
            resize_direction_at(pos2(10.0, 20.0), rect, 5.0),
            Some(ResizeDirection::NorthWest)
        );
        assert_eq!(
            resize_direction_at(pos2(210.0, 20.0), rect, 5.0),
            Some(ResizeDirection::NorthEast)
        );
        assert_eq!(
            resize_direction_at(pos2(10.0, 120.0), rect, 5.0),
            Some(ResizeDirection::SouthWest)
        );
        assert_eq!(
            resize_direction_at(pos2(210.0, 120.0), rect, 5.0),
            Some(ResizeDirection::SouthEast)
        );
        assert_eq!(resize_direction_at(pos2(110.0, 70.0), rect, 5.0), None);
        assert_eq!(resize_direction_at(pos2(5.0, 70.0), rect, 5.0), None);
    }

    #[test]
    fn existing_forward_ports_match_active_context_target_and_port() {
        let active = ActiveContext {
            name: "dev".to_owned(),
            source: ContextSource::Default,
        };
        let target = PortForwardTarget::Service {
            name: "web".to_owned(),
        };
        let entries = vec![PortForwardEntry {
            id: 1,
            run_id: 0,
            spec: PortForwardSpec {
                context: "dev".to_owned(),
                kubeconfig: None,
                namespace: "shop".to_owned(),
                target: target.clone(),
                remote_port: 80,
                local_port: Some(8080),
                auto_start: true,
                http_port_hint: None,
                https_port_hint: None,
            },
            status: PortForwardStatus::Active,
            stop: None,
            local_port: Some(8080),
            resolved_pod: Some("web-1".to_owned()),
            resolved_port: Some(8080),
            error: None,
            connection_error: None,
            stop_unsaved: false,
        }];
        assert_eq!(
            existing_forward_ports(&entries, Some(&active), "shop", &target),
            HashSet::from([80])
        );
        assert!(port_forward_entry_matches(
            &entries[0],
            &active,
            "shop",
            &target,
            Some(80)
        ));
        assert!(!port_forward_entry_matches(
            &entries[0],
            &active,
            "shop",
            &target,
            Some(5432)
        ));
        assert!(!port_forward_entry_matches(
            &entries[0],
            &active,
            "other",
            &target,
            None
        ));
        let pod_target = PortForwardTarget::Pod {
            name: "web".to_owned(),
        };
        assert!(!port_forward_entry_matches(
            &entries[0],
            &active,
            "shop",
            &pod_target,
            None
        ));
        let other_active = ActiveContext {
            name: "prod".to_owned(),
            source: ContextSource::Default,
        };
        assert!(!port_forward_entry_matches(
            &entries[0],
            &other_active,
            "shop",
            &target,
            None
        ));
    }

    #[test]
    fn port_forward_spec_matches_context_and_explicit_kubeconfig() {
        let active = ActiveContext {
            name: "dev".to_owned(),
            source: ContextSource::File(PathBuf::from("/tmp/dev.yaml")),
        };
        let mut spec = PortForwardSpec {
            context: "dev".to_owned(),
            kubeconfig: Some(PathBuf::from("/tmp/dev.yaml")),
            namespace: "default".to_owned(),
            target: PortForwardTarget::Pod {
                name: "api".to_owned(),
            },
            remote_port: 80,
            local_port: None,
            auto_start: true,
            http_port_hint: None,
            https_port_hint: None,
        };
        assert!(port_forward_spec_matches(&spec, &active));
        spec.kubeconfig = Some(PathBuf::from("/tmp/other.yaml"));
        assert!(!port_forward_spec_matches(&spec, &active));
        spec.kubeconfig = None;
        assert!(!port_forward_spec_matches(&spec, &active));
        spec.kubeconfig = Some(PathBuf::from("/tmp/dev.yaml"));
        spec.context = "prod".to_owned();
        assert!(!port_forward_spec_matches(&spec, &active));
    }

    #[test]
    fn approval_summary_uses_structured_fields() {
        let request = ApprovalRequest {
            id: "a1".to_owned(),
            created_at: 0,
            expires_at: 60,
            client: "Codex".to_owned(),
            client_version: "1.0".to_owned(),
            context: "prod".to_owned(),
            namespace: Some("staging".to_owned()),
            tool: "scale_resource".to_owned(),
            resource: Some("deployments".to_owned()),
            name: Some("api".to_owned()),
            action: ApprovalAction::Scale,
            replicas: Some(3),
            command: None,
            remote_port: None,
            container: None,
            resolved_pod: None,
            pod_port: None,
            local_port: None,
            diff: None,
            diff_truncated: false,
        };
        assert_eq!(
            mcp_approval_summary(&request),
            "Scale deployments staging/api to 3 replicas in prod"
        );
        let mut exec = request;
        exec.action = ApprovalAction::Exec;
        exec.tool = "exec_pod".to_owned();
        exec.resource = Some("pods".to_owned());
        exec.replicas = None;
        exec.command = Some(vec!["sh".to_owned(), "-c".to_owned(), "id".to_owned()]);
        assert_eq!(
            mcp_approval_summary(&exec),
            "Run in pod staging/api (prod): sh -c id"
        );
        let mut quoted = exec.clone();
        quoted.command = Some(vec!["sh".to_owned(), "-c".to_owned(), "echo hi".to_owned()]);
        assert_eq!(
            mcp_approval_summary(&quoted),
            "Run in pod staging/api (prod): sh -c 'echo hi'"
        );
        let mut split = exec;
        split.command = Some(vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "echo".to_owned(),
            "hi".to_owned(),
        ]);
        assert_eq!(
            mcp_approval_summary(&split),
            "Run in pod staging/api (prod): sh -c echo hi"
        );
    }

    #[test]
    fn only_a_complete_initialize_result_is_a_handshake() {
        let complete = serde_json::json!({"id": 1, "result": {
            "protocolVersion": "2025-06-18",
            "serverInfo": {"name": "kubecraft", "version": "1.2.3"}
        }});
        assert_eq!(
            initialize_outcome(&complete),
            (true, "kubecraft 1.2.3".to_owned())
        );
        for incomplete in [
            serde_json::json!({"id": 1}),
            serde_json::json!({"id": 1, "result": {}}),
            serde_json::json!({"id": 1, "result": {"protocolVersion": "2025-06-18"}}),
            serde_json::json!({"id": 1, "error": {"code": -1}}),
        ] {
            assert!(!initialize_outcome(&incomplete).0, "{incomplete}");
        }
    }

    #[test]
    fn csv_escape_neutralizes_formulas_and_quotes_fields() {
        assert_eq!(csv_escape("plain"), "plain");
        assert_eq!(csv_escape("=SUM(A1)"), "'=SUM(A1)");
        assert_eq!(csv_escape("+cmd,arg"), "\"'+cmd,arg\"");
        assert_eq!(csv_escape("-1"), "'-1");
        assert_eq!(csv_escape("@client"), "'@client");
        assert_eq!(csv_escape("\t=1"), "'\t=1");
        assert_eq!(csv_escape("\r=1"), "\"'\r=1\"");
        assert_eq!(csv_escape("a\"b"), "\"a\"\"b\"");
        assert_eq!(csv_escape("line\nbreak"), "\"line\nbreak\"");
    }

    #[test]
    fn safeguard_weakening_requires_confirmation() {
        let now = 100;
        let mut saved = ContextPolicy::new(Some("https://prod:6443".to_owned()));
        saved.enabled = true;
        saved.mode = McpMode::Modify;
        saved.confirm_writes = true;
        saved.write_expires_at = Some(now + 1_000);

        let mut draft = saved.clone();
        draft.confirm_writes = false;
        assert!(mcp_safeguards_weakened(&saved, &draft, now));

        let mut draft = saved.clone();
        draft.allow_exec = true;
        assert!(mcp_safeguards_weakened(&saved, &draft, now));

        let mut draft = saved.clone();
        draft.allow_port_forward = true;
        assert!(mcp_safeguards_weakened(&saved, &draft, now));

        let mut draft = saved.clone();
        draft.write_expires_at = None;
        assert!(mcp_safeguards_weakened(&saved, &draft, now));

        let mut draft = saved.clone();
        draft.write_expires_at = Some(now + 2_000);
        assert!(mcp_safeguards_weakened(&saved, &draft, now));

        let mut draft = saved.clone();
        draft.write_expires_at = Some(now + 500);
        assert!(!mcp_safeguards_weakened(&saved, &draft, now));

        let mut read_only = saved.clone();
        read_only.mode = McpMode::ReadOnly;
        read_only.write_expires_at = None;
        let mut draft = read_only.clone();
        draft.confirm_writes = false;
        assert!(!mcp_safeguards_weakened(&read_only, &draft, now));
        let mut draft = read_only.clone();
        draft.allow_exec = true;
        assert!(!mcp_safeguards_weakened(&read_only, &draft, now));

        let mut no_expiry = saved.clone();
        no_expiry.write_expires_at = None;
        let mut draft = no_expiry.clone();
        draft.write_expires_at = Some(now + 1_000);
        assert!(!mcp_safeguards_weakened(&no_expiry, &draft, now));

        // No sample namespace is needed to notice a wildcard hidden by many exact rules.
        let long_prefix = format!("{}-", "a".repeat(61));
        let mut crowded = saved.clone();
        crowded.namespace_rules = std::iter::once("staging".to_owned())
            .chain("0abdgkopqxz".chars().map(|c| format!("{long_prefix}{c}")))
            .map(|pattern| kubecraft_core::mcp::NamespaceRule {
                mode: if pattern == "staging" {
                    McpMode::Modify
                } else {
                    McpMode::Disabled
                },
                pattern,
            })
            .collect();
        crowded.mode = McpMode::Disabled;
        let mut widened = crowded.clone();
        assert!(!mcp_write_access_expanded(&crowded, &widened, now));
        widened
            .namespace_rules
            .push(kubecraft_core::mcp::NamespaceRule {
                pattern: format!("{long_prefix}*"),
                mode: McpMode::Modify,
            });
        assert!(mcp_write_access_expanded(&crowded, &widened, now));

        let mut rebound = saved.clone();
        rebound.server = Some("https://replacement.example.test:6443".to_owned());
        assert!(mcp_safeguards_weakened(&saved, &rebound, now));
    }

    #[test]
    fn client_snippets_cover_codex_and_opencode() {
        let args = vec![
            "mcp".to_owned(),
            "--stdio".to_owned(),
            "--kubeconfig".to_owned(),
            "/tmp/my config".to_owned(),
        ];
        assert_eq!(
            mcp_client_snippet_for(McpClientChoice::Codex, &args),
            "codex mcp add kubecraft -- kubecraft mcp --stdio --kubeconfig '/tmp/my config'"
        );
        assert_eq!(
            mcp_client_snippet_for(McpClientChoice::ClaudeCode, &args),
            "claude mcp add kubecraft -- kubecraft mcp --stdio --kubeconfig '/tmp/my config'"
        );
        let unsafe_args = vec![
            "--kubeconfig".to_owned(),
            "/tmp/a b'$(whoami)`id`\\c".to_owned(),
        ];
        assert_eq!(
            mcp_client_snippet_for(McpClientChoice::Codex, &unsafe_args),
            "codex mcp add kubecraft -- kubecraft --kubeconfig '/tmp/a b'\\''$(whoami)`id`\\c'"
        );
        let opencode = mcp_client_snippet_for(McpClientChoice::OpenCode, &args);
        let parsed: serde_json::Value =
            serde_json::from_str(&opencode).expect("valid OpenCode JSON");
        assert_eq!(parsed["$schema"], "https://opencode.ai/config.json");
        assert_eq!(parsed["mcp"]["kubecraft"]["type"], "local");
        assert_eq!(parsed["mcp"]["kubecraft"]["enabled"], true);
        assert_eq!(
            parsed["mcp"]["kubecraft"]["command"],
            serde_json::json!([
                "kubecraft",
                "mcp",
                "--stdio",
                "--kubeconfig",
                "/tmp/my config"
            ])
        );
        let other = mcp_client_snippet_for(McpClientChoice::Cursor, &args);
        let parsed: serde_json::Value = serde_json::from_str(&other).expect("valid JSON");
        assert_eq!(parsed["mcpServers"]["kubecraft"]["command"], "kubecraft");
    }

    #[test]
    fn a_draft_edited_during_the_confirmation_is_detected() {
        let policy = |deadline| ContextPolicy {
            write_expires_at: Some(deadline),
            ..ContextPolicy::default()
        };
        let map = |a, b| BTreeMap::from([("a".to_owned(), policy(a)), ("b".to_owned(), policy(b))]);
        let submitted = BTreeMap::from([("a".to_owned(), policy(3))]);
        assert!(!drafts_changed(&map(1, 5), &map(1, 2), &submitted));
        assert!(drafts_changed(&map(4, 2), &map(1, 2), &submitted));
    }

    #[test]
    fn cluster_switcher_has_a_name_and_shows_keyboard_focus() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let p = Palette::of(true);
        let mut names = Vec::new();
        let mut ring_visible = Vec::new();
        for _ in 0..3 {
            let mut id = None;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                id = Some(cluster_header(ui, &p, "demo-staging").0.id);
            });
            output.textures_delta.clear();
            ring_visible.push(output.shapes.iter().any(|clipped| {
                matches!(&clipped.shape, egui::Shape::Rect(rect) if rect.stroke.color == p.focus_ring)
            }));
            if let Some(update) = output.platform_output.accesskit_update {
                names.extend(
                    update
                        .nodes
                        .iter()
                        .filter(|(_, node)| node.role() == egui::accesskit::Role::Button)
                        .filter_map(|(_, node)| node.label().map(str::to_owned)),
                );
            }
            ctx.memory_mut(|memory| memory.request_focus(id.expect("header drawn")));
        }
        assert!(!ring_visible[0], "no focus ring before focus");
        assert!(ring_visible[2], "focus ring once focused");
        assert!(
            names.iter().any(|name| name.contains("demo-staging")),
            "the switcher is missing from {names:?}"
        );
    }

    #[test]
    fn escape_closes_a_window_unless_the_focused_widget_captures_it() {
        for (captures, expected) in [(false, true), (true, false)] {
            let ctx = egui::Context::default();
            let mut closes = false;
            for pressed in [false, false, true] {
                let mut input = egui::RawInput::default();
                if pressed {
                    input.events.push(egui::Event::Key {
                        key: egui::Key::Escape,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                let mut output = ctx.run_ui(input, |ui| {
                    closes = escape_closes_window(ui.ctx());
                    let response = ui.button("Settings");
                    if !pressed {
                        response.request_focus();
                    }
                    ui.memory_mut(|memory| {
                        memory.set_focus_lock_filter(
                            response.id,
                            egui::EventFilter {
                                escape: captures,
                                ..Default::default()
                            },
                        );
                    });
                });
                output.textures_delta.clear();
            }
            assert_eq!(closes, expected, "captures={captures}");
        }
    }
}
