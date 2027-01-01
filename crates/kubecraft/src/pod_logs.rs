//! The Pod logs dock panel: container choice, live follow, search and saving.
//!
//! Each stream writes into a bounded buffer of its own. Replacing the stream drops that buffer,
//! so late output of an old pod, container or context never reaches the panel.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use egui::{Color32, FontId, Key, RichText, TextFormat, vec2};
use egui_phosphor::regular as ph;
use kubecraft_core::containers::{ContainerKind, PodContainer};
use kubecraft_core::logs::{
    LogBuffer, LogLine, LogStreamError, LogStreamEvent, LogStreamRequest, MAX_BUFFER_BYTES,
    MAX_BUFFER_LINES, stream_pod_logs,
};
use tokio::runtime::Runtime;

use crate::ansi::{AnsiStyle, ansi_log_job, ansi_plain_text, highlight};
use crate::theme::{Palette, text};
use crate::widgets::{self, Level, emoji, icon_button};

const ROW_HEIGHT: f32 = 16.0;
/// Groups the output of a chatty container into few repaints.
const REPAINT_DELAY: Duration = Duration::from_millis(100);
const MATCH_TEXT: Color32 = Color32::BLACK;
const MATCH_BG: Color32 = Color32::from_rgb(0xff, 0xe0, 0x66);
const CURRENT_MATCH_BG: Color32 = Color32::from_rgb(0xff, 0xa0, 0x40);

fn t(key: &str) -> String {
    kubecraft_l10n::text(key)
}

/// The container name, with its kind when it is not a regular one.
pub fn container_label(container: &PodContainer) -> String {
    let key = match container.kind {
        ContainerKind::Regular => return container.name.clone(),
        ContainerKind::Init => "container-init",
        ContainerKind::Ephemeral => "container-ephemeral",
    };
    kubecraft_l10n::text_with_args(key, &[("name", container.name.clone())])
}

/// The menu of a terminal button for a pod with several containers; returns the chosen one.
pub fn terminal_menu(button: &egui::Response, containers: &[PodContainer]) -> Option<String> {
    let mut chosen = None;
    egui::Popup::menu(button).show(|ui| {
        for container in containers {
            let item = egui::Button::new(container_label(container));
            if ui
                .add_enabled(container.running, item)
                .on_disabled_hover_text(t("container-not-running"))
                .clicked()
            {
                chosen = Some(container.name.clone());
                ui.close();
            }
        }
    });
    chosen
}

/// The pod whose logs are shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogTarget {
    pub kubeconfig: Option<PathBuf>,
    pub context: String,
    pub namespace: String,
    pub pod: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Status {
    Connecting,
    Streaming,
    Ended,
    NoPrevious,
    Failed(String),
}

impl Status {
    fn is_running(&self) -> bool {
        matches!(self, Self::Connecting | Self::Streaming)
    }
}

/// What the stream task hands to the panel.
struct Shared {
    buffer: LogBuffer,
    containers: Option<(Vec<PodContainer>, Option<String>)>,
    status: Status,
    /// Nothing is drawn from this stream for now, so it need not ask for repaints.
    paused: bool,
}

struct Stream {
    shared: Arc<Mutex<Shared>>,
    task: tokio::task::AbortHandle,
}

impl Stream {
    fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
        shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Row {
    line: LogLine,
    /// The text without control sequences, when it has any.
    plain: Option<String>,
    /// Colours still active from the lines before.
    style: AnsiStyle,
}

impl Row {
    fn size(&self) -> usize {
        self.line.size() + self.plain.as_ref().map_or(0, String::len)
    }

    fn plain(&self) -> &str {
        self.plain.as_deref().unwrap_or(&self.line.text)
    }

    fn shown_timestamp(&self, timestamps: bool) -> Option<&str> {
        self.line.timestamp.as_deref().filter(|_| timestamps)
    }

    fn displayed(&self, timestamps: bool) -> String {
        match self.shown_timestamp(timestamps) {
            Some(timestamp) => format!("{timestamp} {}", self.plain()),
            None => self.plain().to_owned(),
        }
    }
}

/// The lines on screen and the search in them.
#[derive(Default)]
struct LogView {
    rows: VecDeque<Row>,
    bytes: usize,
    /// Number of lines dropped from the front; identifies rows while they move.
    dropped: u64,
    style: AnsiStyle,
    /// Most characters in one line, for the horizontal scroll range.
    longest: usize,
    timestamps: bool,
    query: String,
    /// Matching lines, as row number plus `dropped`.
    matches: VecDeque<u64>,
    current: Option<u64>,
}

impl LogView {
    fn clear(&mut self) {
        *self = Self {
            timestamps: self.timestamps,
            query: std::mem::take(&mut self.query),
            ..Self::default()
        };
    }

    fn append(&mut self, lines: impl IntoIterator<Item = LogLine>) {
        for line in lines {
            let style = self.style;
            let plain = line
                .text
                .contains('\u{1b}')
                .then(|| ansi_plain_text(&line.text, &mut self.style));
            let row = Row { line, plain, style };
            let displayed = row.displayed(self.timestamps);
            self.longest = self.longest.max(displayed.chars().count());
            if !find_matches(&displayed, &self.query).is_empty() {
                self.matches
                    .push_back(self.dropped + self.rows.len() as u64);
            }
            self.bytes += row.size();
            self.rows.push_back(row);
            while self.rows.len() > MAX_BUFFER_LINES || self.bytes > MAX_BUFFER_BYTES {
                let Some(row) = self.rows.pop_front() else {
                    break;
                };
                self.bytes -= row.size();
                self.dropped += 1;
            }
        }
        while self.matches.front().is_some_and(|id| *id < self.dropped) {
            self.matches.pop_front();
        }
        self.current = self.current.filter(|id| *id >= self.dropped);
    }

    /// Searches every line again after the query or the displayed text changed.
    fn rescan(&mut self) {
        self.matches.clear();
        self.current = None;
        self.longest = 0;
        for (index, row) in self.rows.iter().enumerate() {
            let displayed = row.displayed(self.timestamps);
            self.longest = self.longest.max(displayed.chars().count());
            if !find_matches(&displayed, &self.query).is_empty() {
                self.matches.push_back(self.dropped + index as u64);
            }
        }
    }

    /// Selects the next or previous matching line, wrapping around, and returns its row.
    fn step(&mut self, forward: bool) -> Option<usize> {
        let count = self.matches.len();
        if count == 0 {
            return None;
        }
        let index = match self.current {
            None if forward => 0,
            None => count - 1,
            Some(current) => {
                let index = self.matches.partition_point(|id| *id < current);
                (if forward {
                    index + 1
                } else {
                    index + count - 1
                }) % count
            }
        };
        let id = self.matches[index];
        self.current = Some(id);
        Some((id - self.dropped) as usize)
    }

    /// The position of the selected match, counted from 1.
    fn current_number(&self) -> usize {
        self.current.map_or(0, |current| {
            self.matches.partition_point(|id| *id <= current)
        })
    }

    fn displayed_text(&self) -> String {
        let mut text = String::with_capacity(self.bytes);
        for row in &self.rows {
            if let Some(timestamp) = row.shown_timestamp(self.timestamps) {
                let _ = write!(text, "{timestamp} ");
            }
            text.push_str(row.plain());
            text.push('\n');
        }
        text
    }

    fn row_job(&self, index: usize, p: &Palette) -> egui::text::LayoutJob {
        let Some(row) = self.rows.get(index) else {
            return egui::text::LayoutJob::default();
        };
        let text = ansi_log_job(&row.line.text, row.style, p.text_accent, p.dock_info_bg);
        let mut job = egui::text::LayoutJob {
            wrap: text.wrap.clone(),
            ..Default::default()
        };
        if let Some(timestamp) = row.shown_timestamp(self.timestamps) {
            let format = TextFormat::simple(FontId::monospace(12.0), p.text_secondary);
            job.append(&format!("{timestamp} "), 0.0, format);
        }
        for section in text.sections {
            let range = section.byte_range.start.0..section.byte_range.end.0;
            job.append(&text.text[range], 0.0, section.format);
        }
        let current = self.current == Some(self.dropped + index as u64);
        let found = find_matches(&job.text, &self.query);
        highlight(
            &mut job,
            &found,
            MATCH_TEXT,
            if current { CURRENT_MATCH_BG } else { MATCH_BG },
        );
        for section in &mut job.sections {
            // Fallback fonts may be taller; every row must have the same height.
            section.format.line_height = Some(ROW_HEIGHT);
        }
        job
    }
}

/// Byte ranges of the occurrences of `query` in `text`, ignoring case.
fn find_matches(text: &str, query: &str) -> Vec<Range<usize>> {
    let needle: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let mut matches = Vec::new();
    if needle.is_empty() {
        return matches;
    }
    let mut start = 0;
    while let Some(first) = text[start..].chars().next() {
        match match_len(&text[start..], &needle) {
            Some(length) => {
                matches.push(start..start + length);
                start += length;
            }
            None => start += first.len_utf8(),
        }
    }
    matches
}

/// Length of the prefix of `text` that equals the lower-case `needle`.
fn match_len(text: &str, needle: &[char]) -> Option<usize> {
    let mut matched = 0;
    for (index, ch) in text.char_indices() {
        if matched == needle.len() {
            return Some(index);
        }
        for lower in ch.to_lowercase() {
            if needle.get(matched) != Some(&lower) {
                return None;
            }
            matched += 1;
        }
    }
    (matched == needle.len()).then_some(text.len())
}

#[derive(Default)]
struct Clicks {
    container: Option<String>,
    previous: bool,
    pause: bool,
    reload: bool,
    timestamps: bool,
    search: bool,
    step: Option<bool>,
    copy: bool,
    save: bool,
}

pub struct PodLogs {
    target: Option<LogTarget>,
    container: Option<String>,
    containers: Vec<PodContainer>,
    previous: bool,
    paused: bool,
    stream: Option<Stream>,
    /// The stream was stopped because the panel went out of view.
    suspended: bool,
    shown: bool,
    status: Status,
    view: LogView,
    /// Counts streams, so that each starts scrolled to its end.
    generation: u64,
    offset: f32,
    at_end: bool,
    jump: Option<usize>,
    saving: Option<Receiver<Result<PathBuf, String>>>,
    saved: Option<Result<PathBuf, String>>,
}

impl Default for PodLogs {
    fn default() -> Self {
        Self {
            target: None,
            container: None,
            containers: Vec::new(),
            previous: false,
            paused: false,
            stream: None,
            suspended: false,
            shown: false,
            status: Status::Ended,
            view: LogView::default(),
            generation: 0,
            offset: 0.0,
            at_end: true,
            jump: None,
            saving: None,
            saved: None,
        }
    }
}

impl PodLogs {
    /// Shows the default container of another pod.
    pub fn open(&mut self, ctx: &egui::Context, runtime: Option<&Runtime>, target: LogTarget) {
        self.clear();
        self.target = Some(target);
        self.start(ctx, runtime);
    }

    /// Stops the stream and forgets the pod, for example when the context changes.
    pub fn clear(&mut self) {
        let mut view = std::mem::take(&mut self.view);
        view.clear();
        *self = Self {
            generation: self.generation,
            view,
            ..Self::default()
        };
    }

    /// Call once per frame after the panel had its chance to draw: a hidden panel stops its
    /// stream and opens it again when it is next drawn.
    pub fn end_frame(&mut self) {
        if !std::mem::take(&mut self.shown) && self.stream.is_some() && self.status.is_running() {
            self.receive();
            if self.status.is_running() {
                self.stream = None;
                self.suspended = true;
            }
        }
    }

    fn start(&mut self, ctx: &egui::Context, runtime: Option<&Runtime>) {
        self.stream = None;
        let (Some(target), Some(runtime)) = (self.target.clone(), runtime) else {
            return;
        };
        self.view.clear();
        self.paused = false;
        self.suspended = false;
        self.saved = None;
        self.jump = None;
        self.at_end = true;
        self.generation += 1;
        self.status = Status::Connecting;
        let request = LogStreamRequest {
            kubeconfig: target.kubeconfig,
            context: target.context,
            namespace: target.namespace,
            pod: target.pod,
            container: self.container.clone(),
            previous: self.previous,
        };
        let shared = Arc::new(Mutex::new(Shared {
            buffer: LogBuffer::default(),
            containers: None,
            status: Status::Connecting,
            paused: false,
        }));
        let writer = Arc::clone(&shared);
        let ctx = ctx.clone();
        let task = runtime.spawn(async move {
            let result = stream_pod_logs(request, |event| {
                let mut shared = Stream::lock(&writer);
                match event {
                    LogStreamEvent::Containers {
                        containers,
                        selected,
                    } => shared.containers = Some((containers, selected)),
                    LogStreamEvent::Data(data) => {
                        shared.status = Status::Streaming;
                        shared.buffer.push(&data);
                    }
                }
                if !shared.paused {
                    ctx.request_repaint_after(REPAINT_DELAY);
                }
            })
            .await;
            let mut shared = Stream::lock(&writer);
            shared.buffer.finish();
            shared.status = match result {
                Ok(()) => Status::Ended,
                Err(LogStreamError::NoPrevious) => Status::NoPrevious,
                Err(LogStreamError::Core(error)) => Status::Failed(error.to_string()),
            };
            drop(shared);
            ctx.request_repaint();
        });
        self.stream = Some(Stream {
            shared,
            task: task.abort_handle(),
        });
    }

    /// Takes over what the stream produced. While paused, lines wait in its bounded buffer.
    fn receive(&mut self) {
        let Some(stream) = &self.stream else {
            return;
        };
        let mut shared = Stream::lock(&stream.shared);
        shared.paused = self.paused;
        if let Some((containers, selected)) = shared.containers.take() {
            self.containers = containers;
            self.container = selected;
        }
        self.status = shared.status.clone();
        if self.paused {
            return;
        }
        let lines = shared.buffer.take();
        drop(shared);
        let dropped = self.view.dropped;
        self.view.append(lines);
        if !self.at_end {
            // Keep the lines being read in place while older ones go away.
            self.offset -= (self.view.dropped - dropped) as f32 * ROW_HEIGHT;
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, p: &Palette, runtime: Option<&Runtime>) {
        self.shown = true;
        if self.target.is_none() {
            widgets::empty_state(ui, p, emoji::LOGS, &t("logs-hint"));
            return;
        }
        if self.suspended && !self.paused {
            self.start(ui.ctx(), runtime);
        }
        let old_offset = self.offset;
        self.receive();
        if let Some(result) = self
            .saving
            .as_ref()
            .and_then(|saving| saving.try_recv().ok())
        {
            self.saving = None;
            self.saved = Some(result);
        }

        let mut clicks = Clicks::default();
        self.toolbar(ui, p, &mut clicks);
        if let Some(result) = &self.saved {
            match result {
                Ok(path) => {
                    let path = path.display().to_string();
                    widgets::note(
                        ui,
                        p,
                        &kubecraft_l10n::text_with_args("logs-saved", &[("path", path)]),
                    );
                }
                Err(error) => {
                    let error = [("error", error.clone())];
                    let message = kubecraft_l10n::text_with_args("logs-save-failed", &error);
                    widgets::message(ui, p, Level::Error, &message);
                }
            }
        }
        match &self.status {
            Status::Failed(message)
                if crate::app::error_banner(ui, p, &t("error-logs-title"), message) =>
            {
                clicks.reload = true;
            }
            Status::NoPrevious => {
                let name = self.container.clone().unwrap_or_default();
                let message =
                    kubecraft_l10n::text_with_args("logs-no-previous", &[("container", name)]);
                widgets::empty_state(ui, p, emoji::LOGS, &message);
            }
            Status::Connecting => widgets::loading(ui, p, &t("loading-logs")),
            Status::Ended if self.view.rows.is_empty() => {
                widgets::empty_state(ui, p, emoji::LOGS, &t("logs-empty"));
            }
            _ => {}
        }
        self.apply(ui.ctx(), runtime, clicks);
        if !self.view.rows.is_empty() {
            self.lines(ui, p, self.offset != old_offset);
        }
    }

    fn apply(&mut self, ctx: &egui::Context, runtime: Option<&Runtime>, clicks: Clicks) {
        if clicks.timestamps {
            self.view.timestamps = !self.view.timestamps;
        }
        if clicks.timestamps || clicks.search {
            self.view.rescan();
        }
        if let Some(forward) = clicks.step
            && let Some(row) = self.view.step(forward)
        {
            self.jump = Some(row);
        }
        if clicks.copy {
            ctx.copy_text(self.view.displayed_text());
        }
        if clicks.save {
            self.save(ctx, runtime);
        }
        if clicks.pause {
            self.paused = !self.paused;
            ctx.request_repaint();
        }
        if let Some(container) = clicks.container {
            self.container = Some(container);
            self.start(ctx, runtime);
        } else if clicks.previous {
            self.previous = !self.previous;
            self.start(ctx, runtime);
        } else if clicks.reload {
            self.start(ctx, runtime);
        }
    }

    fn save(&mut self, ctx: &egui::Context, runtime: Option<&Runtime>) {
        let (Some(target), Some(runtime)) = (&self.target, runtime) else {
            return;
        };
        let name = log_file_name(&target.pod, self.container.as_deref(), self.previous);
        let Some(path) = rfd::FileDialog::new().set_file_name(name).save_file() else {
            return;
        };
        let text = self.view.displayed_text();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        runtime.spawn_blocking(move || {
            let result = std::fs::write(&path, text).map_err(|error| error.to_string());
            let _ = tx.send(result.map(|()| path));
            ctx.request_repaint();
        });
        self.saved = None;
        self.saving = Some(rx);
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, p: &Palette, clicks: &mut Clicks) {
        ui.horizontal_wrapped(|ui| {
            // A text that does not fit moves to the next row as a whole.
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            let current = self
                .containers
                .iter()
                .find(|container| self.container.as_ref() == Some(&container.name))
                .map(container_label)
                .or_else(|| self.container.clone())
                .unwrap_or_else(|| t("logs-container"));
            ui.add_enabled_ui(!self.containers.is_empty(), |ui| {
                ui.menu_button(format!("{current}  {}", ph::CARET_DOWN), |ui| {
                    for container in &self.containers {
                        let picked = self.container.as_ref() == Some(&container.name);
                        if widgets::menu_choice(ui, &container_label(container), picked) && !picked
                        {
                            clicks.container = Some(container.name.clone());
                        }
                    }
                })
                .response
                .on_hover_text(t("logs-container"));
            });
            let (icon, tip) = if self.paused {
                (ph::PLAY, t("logs-resume"))
            } else {
                (ph::PAUSE, t("logs-pause"))
            };
            let can_pause = self.paused || (!self.previous && self.status.is_running());
            clicks.pause = icon_button(ui, p, icon, &tip, can_pause, self.paused).clicked();
            clicks.reload =
                icon_button(ui, p, ph::ARROW_CLOCKWISE, &t("refresh-logs"), true, false).clicked();
            let mut previous = self.previous;
            clicks.previous = ui
                .checkbox(&mut previous, t("logs-previous"))
                .on_hover_text(t("logs-previous-help"))
                .changed();
            let mut timestamps = self.view.timestamps;
            clicks.timestamps = ui.checkbox(&mut timestamps, t("logs-timestamps")).changed();

            let id = egui::Id::unique("pod-logs-search");
            let hint = t("logs-search");
            let field = widgets::search_field(ui, p, id, &mut self.view.query, &hint, None, 200.0);
            clicks.search = field.changed();
            if field.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter)) {
                clicks.step = Some(!ui.input(|input| input.modifiers.shift));
                field.request_focus();
            }
            let found = !self.view.matches.is_empty();
            if icon_button(ui, p, ph::CARET_UP, &t("logs-match-previous"), found, false).clicked() {
                clicks.step = Some(false);
            }
            if icon_button(ui, p, ph::CARET_DOWN, &t("logs-match-next"), found, false).clicked() {
                clicks.step = Some(true);
            }
            if !self.view.query.is_empty() {
                let numbers = [
                    ("current", self.view.current_number() as i64),
                    ("count", self.view.matches.len() as i64),
                ];
                widgets::note(
                    ui,
                    p,
                    &kubecraft_l10n::text_with_args_and_numbers("logs-matches", &[], &numbers),
                );
            }

            let any = !self.view.rows.is_empty();
            clicks.copy = icon_button(ui, p, ph::COPY, &t("logs-copy"), any, false).clicked();
            let can_save = any && self.saving.is_none();
            clicks.save =
                icon_button(ui, p, ph::FLOPPY_DISK, &t("logs-save"), can_save, false).clicked();

            let key = match self.status {
                _ if self.paused => "logs-status-paused",
                Status::Streaming if !self.previous => "logs-status-live",
                Status::Ended => "logs-status-ended",
                _ => return,
            };
            let count = [("count", self.view.rows.len() as i64)];
            let lines = if self.view.dropped > 0 {
                "logs-lines-truncated"
            } else {
                "logs-lines"
            };
            ui.label(
                RichText::new(t(key))
                    .size(text::SMALL)
                    .color(p.text_primary),
            );
            widgets::note(
                ui,
                p,
                &kubecraft_l10n::text_with_args_and_numbers(lines, &[], &count),
            );
        });
    }

    fn lines(&mut self, ui: &mut egui::Ui, p: &Palette, moved: bool) {
        let font = FontId::monospace(12.0);
        let glyph = ui.fonts_mut(|fonts| fonts.glyph_width(&font, 'M'));
        let width = self.view.longest as f32 * glyph;
        let mut area = egui::ScrollArea::both()
            .id_salt(("pod-logs", self.generation))
            .auto_shrink([false, false]);
        if let Some(row) = self.jump.take() {
            let middle = (ui.available_height() - ROW_HEIGHT) * 0.5;
            area = area.vertical_scroll_offset((row as f32 * ROW_HEIGHT - middle).max(0.0));
        } else if moved {
            area = area.vertical_scroll_offset(self.offset.max(0.0));
        } else {
            area = area.stick_to_bottom(true);
        }
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let view = &self.view;
        let output = area.show_rows(ui, ROW_HEIGHT, view.rows.len(), |ui, rows| {
            ui.set_min_width(width);
            for index in rows {
                ui.add(
                    egui::Label::new(view.row_job(index, p))
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(true),
                );
            }
        });
        self.offset = output.state.clamped_offset().y;
        self.at_end =
            self.offset + output.inner_rect.height() >= output.content_size.y - ROW_HEIGHT * 0.5;
    }
}

fn log_file_name(pod: &str, container: Option<&str>, previous: bool) -> String {
    let mut name = pod.to_owned();
    if let Some(container) = container {
        name.push('-');
        name.push_str(container);
    }
    if previous {
        name.push_str("-previous");
    }
    name + ".log"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str) -> LogLine {
        LogLine {
            timestamp: Some("2026-01-02T03:04:05Z".to_owned()),
            text: text.to_owned(),
        }
    }

    fn view(query: &str, lines: &[&str]) -> LogView {
        let mut view = LogView {
            query: query.to_owned(),
            ..LogView::default()
        };
        view.append(lines.iter().map(|text| line(text)));
        view
    }

    #[test]
    fn search_ignores_case_and_returns_byte_ranges() {
        assert_eq!(find_matches("Error: no ERROR", "error"), vec![0..5, 10..15]);
        assert_eq!(find_matches("aaaa", "aa"), vec![0..2, 2..4]);
        assert_eq!(
            find_matches("caf\u{c9} caf\u{e9}", "\u{c9}"),
            vec![3..5, 9..11]
        );
        // A capital dotted I is two characters in lower case; half of it is no match.
        assert!(find_matches("\u{130}", "i").is_empty());
        assert_eq!(find_matches("\u{130}x", "\u{130}"), vec![0..2]);
        assert!(find_matches("text", "").is_empty());
        assert!(find_matches("te", "text").is_empty());
    }

    #[test]
    fn search_sees_coloured_text_as_displayed() {
        let mut view = view("warning", &["\u{1b}[33mwarn\u{1b}[1ming", "fine"]);
        assert_eq!(view.matches, [0]);
        assert_eq!(view.displayed_text(), "warning\nfine\n");
        let p = Palette::of(true);
        let job = view.row_job(0, &p);
        assert!(
            job.sections
                .iter()
                .all(|section| section.format.background == MATCH_BG)
        );
        view.query = "2026".to_owned();
        view.rescan();
        assert!(view.matches.is_empty(), "hidden timestamps do not match");
        view.timestamps = true;
        view.rescan();
        assert_eq!(view.matches, [0, 1]);
        assert!(
            view.displayed_text()
                .starts_with("2026-01-02T03:04:05Z warning\n")
        );
    }

    #[test]
    fn stepping_wraps_around_the_matching_lines() {
        let mut view = view("x", &["x", "-", "x x", "x"]);
        assert_eq!(view.current_number(), 0);
        let forward: Vec<_> = (0..4).filter_map(|_| view.step(true)).collect();
        assert_eq!(forward, [0, 2, 3, 0]);
        assert_eq!(view.step(false), Some(3));
        assert_eq!(view.current_number(), 3);
        view.query = "absent".to_owned();
        view.rescan();
        assert_eq!(view.step(true), None);
    }

    #[test]
    fn view_drops_old_lines_and_their_matches() {
        let mut view = view("first", &["first", "\u{1b}[31mred"]);
        view.step(true);
        view.append((0..MAX_BUFFER_LINES - 1).map(|_| line("more")));
        assert_eq!(view.rows.len(), MAX_BUFFER_LINES);
        assert_eq!(view.dropped, 1);
        assert!(view.matches.is_empty() && view.current.is_none());
        assert_ne!(view.rows[1].style, AnsiStyle::default(), "red carries over");

        let long = "x".repeat(1024 * 1024);
        view.append((0..6).map(|_| line(&long)));
        assert!(view.bytes <= MAX_BUFFER_BYTES);
        assert_eq!(view.bytes, view.rows.iter().map(Row::size).sum::<usize>());
    }

    fn attach(panel: &mut PodLogs, runtime: &Runtime) -> Arc<Mutex<Shared>> {
        let shared = Arc::new(Mutex::new(Shared {
            buffer: LogBuffer::default(),
            containers: None,
            status: Status::Streaming,
            paused: false,
        }));
        panel.stream = Some(Stream {
            shared: Arc::clone(&shared),
            task: runtime.spawn(std::future::pending::<()>()).abort_handle(),
        });
        panel.status = Status::Streaming;
        shared
    }

    #[test]
    fn pausing_keeps_lines_until_resume() {
        let runtime = Runtime::new().expect("runtime");
        let mut panel = PodLogs::default();
        let shared = attach(&mut panel, &runtime);
        panel.paused = true;
        Stream::lock(&shared).buffer.push(b"waiting\n");
        panel.receive();
        assert!(panel.view.rows.is_empty());
        panel.paused = false;
        panel.receive();
        assert_eq!(panel.view.displayed_text(), "waiting\n");
    }

    #[test]
    fn hidden_or_cleared_panels_stop_their_stream() {
        let runtime = Runtime::new().expect("runtime");
        let mut panel = PodLogs::default();
        let shared = attach(&mut panel, &runtime);
        panel.shown = true;
        panel.end_frame();
        assert!(panel.stream.is_some());
        panel.end_frame();
        assert!(panel.stream.is_none() && panel.suspended);
        // Output that arrives late has nowhere to go.
        Stream::lock(&shared).buffer.push(b"stale\n");
        panel.receive();
        assert!(panel.view.rows.is_empty());

        let shared = attach(&mut panel, &runtime);
        panel.clear();
        Stream::lock(&shared).buffer.push(b"stale\n");
        panel.receive();
        assert!(panel.stream.is_none() && !panel.suspended && panel.view.rows.is_empty());
    }

    #[test]
    fn resuming_after_the_panel_was_hidden_opens_the_stream_again() {
        let runtime = Runtime::new().expect("runtime");
        let ctx = egui::Context::default();
        let mut panel = PodLogs {
            target: Some(LogTarget {
                kubeconfig: Some(PathBuf::from("/missing/kubeconfig")),
                context: "test".to_owned(),
                namespace: "shop".to_owned(),
                pod: "web".to_owned(),
            }),
            ..PodLogs::default()
        };
        attach(&mut panel, &runtime);
        panel.paused = true;
        panel.end_frame();
        assert!(panel.stream.is_none() && panel.suspended);

        let draw = |panel: &mut PodLogs| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                panel.ui(ui, &Palette::of(true), Some(&runtime));
            });
            output.textures_delta.clear();
            panel.end_frame();
        };
        draw(&mut panel);
        assert!(panel.stream.is_none(), "still paused");
        let resume = Clicks {
            pause: true,
            ..Clicks::default()
        };
        panel.apply(&ctx, Some(&runtime), resume);
        assert!(
            ctx.has_requested_repaint(),
            "the next frame comes by itself"
        );
        draw(&mut panel);
        assert!(panel.stream.is_some() && !panel.suspended && !panel.paused);
    }

    #[test]
    fn finished_streams_are_not_reopened_when_hidden() {
        let runtime = Runtime::new().expect("runtime");
        let mut panel = PodLogs::default();
        let shared = attach(&mut panel, &runtime);
        Stream::lock(&shared).status = Status::Ended;
        panel.end_frame();
        assert!(!panel.suspended);
        assert_eq!(panel.status, Status::Ended);
    }

    #[test]
    fn file_name_tells_the_container_and_instance() {
        assert_eq!(log_file_name("web-1", Some("app"), false), "web-1-app.log");
        assert_eq!(log_file_name("web-1", None, true), "web-1-previous.log");
    }
}
