//! The search dialog: pages of the application and objects of any kind in the open context.
//! `kubecraft_core::search` reads and ranks the names; this module decides when to ask for
//! them, rejects late answers and says what could not be searched.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use egui::accesskit::Live;
use egui::text::{LayoutJob, TextWrapping};
use egui::{
    Align2, Color32, CursorIcon, Key, Modifiers, Rect, Role, Sense, WidgetInfo, pos2, vec2,
};
use egui_phosphor::regular as ph;
use kubecraft_core::search::{
    Hit, Hits, Issue, MAX_KINDS, MAX_NAMESPACES, MAX_OBJECTS, MAX_PER_KIND, Query, SearchIndex,
    SearchUpdate, built_in_kinds, kind_page, search_kinds,
};
use kubecraft_core::{ResourceKind, ResourceLink, resource_def};
use kubecraft_l10n::{text as t, text_with_args, text_with_args_and_numbers};
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::AbortHandle;

use crate::custom::CustomResources;
use crate::nav::{Page, sections};
use crate::theme::{Palette, radius, text};
use crate::widgets::{self, Level, emoji};

/// How long typing has to pause before the cluster is asked.
const DEBOUNCE: Duration = Duration::from_millis(300);
/// How often arriving names change the results.
const REFRESH: Duration = Duration::from_millis(150);
/// Most pages listed before the objects.
const MAX_PAGES: usize = 8;
/// Most kinds named in one line of the gaps.
const MAX_NAMED: usize = 12;
const WIDTH: f32 = 720.0;
const ROW_HEIGHT: f32 = 30.0;
/// Tallest content of the dialog, and the part of it below the results.
const HEIGHT: f32 = 620.0;
const FOOTER: f32 = 44.0;

/// The open context, as far as a search needs it.
pub struct Scope<'a> {
    pub runtime: Option<&'a Runtime>,
    pub context: Option<(&'a str, Option<PathBuf>)>,
    /// The cluster answered, so asking it about many kinds makes sense.
    pub reachable: bool,
    /// Where to look when listing all namespaces is refused.
    pub namespaces: Vec<String>,
    pub custom: &'a CustomResources,
}

/// What the user picked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    Page(Page),
    Object {
        link: ResourceLink,
        /// The kind may not be listed in all namespaces.
        limited: bool,
    },
}

/// A line of the results.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
    Page(Page),
    Object(Hit),
}

/// The requests of one search. Kinds can be added while it runs.
struct Run {
    kinds: UnboundedSender<ResourceKind>,
    task: AbortHandle,
}

impl Drop for Run {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What the request for kinds was based on.
#[derive(PartialEq)]
struct Plan {
    custom: u64,
    reachable: bool,
}

struct Dialog {
    text: String,
    query: Query,
    /// The field takes the keyboard focus when the dialog opens.
    focus: bool,
    /// When the text last changed, until the cluster may be asked about it.
    edited: Option<Instant>,
    planned: Option<Plan>,
    /// The kinds that can hold matches, and how many more there are.
    kinds: Vec<ResourceKind>,
    skipped: usize,
    pages: Vec<Page>,
    hits: Hits,
    /// Names arrived since the objects were ranked.
    outdated: bool,
    ranked: Instant,
    progress: Progress,
    /// `None` selects the first line, whatever arrives.
    selected: Option<Item>,
    scroll: bool,
}

pub struct GlobalSearch {
    tx: Sender<(u64, SearchUpdate)>,
    rx: Receiver<(u64, SearchUpdate)>,
    /// Identifies the current run; updates of older ones are ignored.
    generation: u64,
    run: Option<Run>,
    index: SearchIndex,
    /// The namespaces the index was read with.
    namespaces: Vec<String>,
    dialog: Option<Dialog>,
}

impl Default for GlobalSearch {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            generation: 0,
            run: None,
            index: SearchIndex::default(),
            namespaces: Vec::new(),
            dialog: None,
        }
    }
}

impl GlobalSearch {
    pub fn open(&mut self) {
        if self.dialog.is_none() {
            self.dialog = Some(Dialog::new());
        }
    }

    pub fn is_open(&self) -> bool {
        self.dialog.is_some()
    }

    /// Closes the dialog and cancels its requests. Kinds read to the end are kept for a while.
    fn close(&mut self) {
        self.dialog = None;
        self.cancel();
    }

    fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.run = None;
        self.index.drop_unfinished();
    }

    /// Forgets everything about the previous context.
    pub fn reset(&mut self) {
        self.close();
        self.index.clear();
    }

    /// Whether custom kinds have to be known.
    pub fn needs_custom_kinds(&self) -> bool {
        self.dialog
            .as_ref()
            .is_some_and(|dialog| dialog.edited.is_none() && !dialog.query.is_empty())
    }

    /// Applies what arrived since the last frame and asks for what is missing.
    pub fn poll<'a>(&mut self, ctx: &egui::Context, scope: impl FnOnce() -> Scope<'a>) {
        let mut arrived = false;
        while let Ok((generation, update)) = self.rx.try_recv() {
            if generation == self.generation {
                if matches!(update, SearchUpdate::Failed(_)) {
                    self.run = None;
                }
                self.index.apply(update);
                arrived = true;
            }
        }
        let now = Instant::now();
        let Some(dialog) = &mut self.dialog else {
            self.index.expire(now);
            return;
        };
        dialog.outdated |= arrived;
        let scope = scope();
        if scope.namespaces != self.namespaces {
            self.namespaces.clone_from(&scope.namespaces);
            self.cancel();
            self.index.drop_limited();
            self.replan();
        }
        self.request(ctx, &scope, now);
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        if dialog.outdated {
            let age = now.saturating_duration_since(dialog.ranked);
            if age >= REFRESH || !self.index.is_loading() {
                dialog.rank(&self.index, scope.custom, now);
            } else {
                ctx.request_repaint_after(REFRESH - age);
            }
        }
    }

    /// Makes the next frame ask again for the kinds that are missing.
    fn replan(&mut self) {
        if let Some(dialog) = &mut self.dialog {
            dialog.planned = None;
            dialog.outdated = true;
        }
    }

    /// Asks for the kinds of the query that are not known, once typing paused.
    fn request(&mut self, ctx: &egui::Context, scope: &Scope<'_>, now: Instant) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        if let Some(edited) = dialog.edited {
            let waited = now.saturating_duration_since(edited);
            if waited < DEBOUNCE {
                ctx.request_repaint_after(DEBOUNCE - waited);
                return;
            }
            dialog.edited = None;
            dialog.planned = None;
            self.index.expire(now);
        }
        let plan = Plan {
            custom: scope.custom.revision(),
            reachable: scope.reachable,
        };
        if dialog.planned.as_ref() == Some(&plan) {
            return;
        }
        dialog.select(scope.custom);
        dialog.outdated = true;
        dialog.planned = Some(plan);
        let (true, Some(runtime), Some((context, kubeconfig))) =
            (scope.reachable, scope.runtime, &scope.context)
        else {
            return;
        };
        let was_loading = self.index.is_loading();
        let mut missing = self.index.start(&dialog.kinds, now);
        if missing.is_empty() {
            return;
        }
        if was_loading && let Some(run) = &self.run {
            if missing
                .iter()
                .all(|kind| run.kinds.send(kind.clone()).is_ok())
            {
                return;
            }
            // The run just ended without an answer for its kinds, so the new one takes them.
            self.index.drop_unfinished();
            missing = self.index.start(&dialog.kinds, now);
        }
        // A new run knows how much room expired names left.
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let (kinds, wanted) = unbounded_channel();
        for kind in missing {
            let _ = kinds.send(kind);
        }
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        let task = runtime.spawn(search_kinds(
            kubeconfig.clone(),
            (*context).to_owned(),
            wanted,
            self.namespaces.clone(),
            self.index.room(),
            move |update| {
                let _ = tx.send((generation, update));
                repaint.request_repaint();
            },
        ));
        self.run = Some(Run {
            kinds,
            task: task.abort_handle(),
        });
    }

    /// Draws the dialog if it is open. Returns what to show once the user picked it.
    pub fn ui(
        &mut self,
        ctx: &egui::Context,
        p: &Palette,
        reachable: bool,
        custom: &CustomResources,
    ) -> Option<Choice> {
        let dialog = self.dialog.as_mut()?;
        let mut picked = None;
        let (mut close, mut again) = (false, false);
        let screen = ctx.content_rect().size();
        let escape = widgets::dialog(
            ctx,
            p,
            "search-dialog",
            emoji::SEARCH,
            &t("search-title"),
            WIDTH.min(screen.x - 64.0),
            |ui| {
                let top = ui.cursor().top();
                let entered = dialog.keys(ui);
                let before = dialog.text.clone();
                let field = widgets::search_field(
                    ui,
                    p,
                    field_id(),
                    &mut dialog.text,
                    &t("search-hint"),
                    None,
                    ui.available_width(),
                );
                if std::mem::take(&mut dialog.focus) {
                    field.request_focus();
                }
                if dialog.text != before {
                    dialog.edit(&self.index, custom);
                }
                ui.add_space(4.0);
                widgets::note(ui, p, &t("search-help"));
                ui.add_space(4.0);
                if !dialog.query.is_empty() {
                    again = dialog.status_ui(ui, p, reachable, custom);
                }
                // The results take what the status leaves, so the dialog keeps its size.
                let content = HEIGHT.min(screen.y - 130.0);
                let left = content - FOOTER - (ui.cursor().top() - top);
                picked = dialog.results_ui(ui, p, custom, left.max(3.0 * ROW_HEIGHT));
                if entered && dialog.item_count() > 0 {
                    picked = dialog.item(dialog.position());
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    widgets::note(ui, p, &t("search-keys"));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close = ui.button(t("search-close")).clicked();
                    });
                });
            },
        );
        if let Some(item) = picked {
            let choice = self.choice(item);
            self.close();
            return Some(choice);
        }
        if escape || close {
            self.close();
        } else if again {
            self.cancel();
            self.index.clear();
            self.replan();
            ctx.request_repaint();
        }
        None
    }

    fn choice(&self, item: Item) -> Choice {
        match item {
            Item::Page(page) => Choice::Page(page),
            Item::Object(hit) => Choice::Object {
                // Until the kind was read to the end, it is not known to be unlimited.
                limited: self
                    .index
                    .report(hit.page)
                    .is_none_or(|report| report.only_in.is_some()),
                link: ResourceLink {
                    title_key: hit.page,
                    namespace: hit.namespace,
                    name: hit.name,
                },
            },
        }
    }
}

fn field_id() -> egui::Id {
    egui::Id::unique("search-dialog-field")
}

impl Dialog {
    fn new() -> Self {
        Self {
            text: String::new(),
            query: Query::default(),
            focus: true,
            edited: None,
            planned: None,
            kinds: Vec::new(),
            skipped: 0,
            pages: Vec::new(),
            hits: Hits::default(),
            outdated: false,
            ranked: Instant::now(),
            progress: Progress::default(),
            selected: None,
            scroll: false,
        }
    }

    /// Answers the new text from the names that are known already.
    fn edit(&mut self, index: &SearchIndex, custom: &CustomResources) {
        let query = Query::parse(&self.text);
        if query == self.query {
            return;
        }
        let now = Instant::now();
        self.query = query;
        self.edited = Some(now);
        self.selected = None;
        self.scroll = true;
        self.select(custom);
        self.rank(index, custom, now);
    }

    /// Picks the kinds to search for the query.
    fn select(&mut self, custom: &CustomResources) {
        self.kinds.clear();
        self.skipped = 0;
        if self.query.is_empty() {
            return;
        }
        let mut kinds = built_in_kinds();
        kinds.extend(custom.kinds().iter().cloned().map(ResourceKind::Custom));
        self.kinds = self.query.select_kinds(&kinds);
        self.skipped = self.kinds.len().saturating_sub(MAX_KINDS);
        self.kinds.truncate(MAX_KINDS);
    }

    fn rank(&mut self, index: &SearchIndex, custom: &CustomResources, now: Instant) {
        self.outdated = false;
        self.ranked = now;
        self.pages = find_pages(&self.query, custom);
        self.hits = if self.query.is_empty() {
            Hits::default()
        } else {
            index.hits(&self.query, &self.kinds)
        };
        self.progress = Progress::of(index, &self.kinds, custom);
    }

    fn item_count(&self) -> usize {
        self.pages.len() + self.hits.hits.len()
    }

    fn item(&self, position: usize) -> Option<Item> {
        match self.pages.get(position) {
            Some(page) => Some(Item::Page(*page)),
            None => self
                .hits
                .hits
                .get(position - self.pages.len())
                .cloned()
                .map(Item::Object),
        }
    }

    /// Where the selected line is now. Lines move while names arrive.
    fn position(&self) -> usize {
        let position = match &self.selected {
            None => None,
            Some(Item::Page(page)) => self.pages.iter().position(|other| other == page),
            Some(Item::Object(hit)) => self
                .hits
                .hits
                .iter()
                .position(|other| other == hit)
                .map(|position| position + self.pages.len()),
        };
        position.unwrap_or_default()
    }

    /// Handles the keys that move the selection while the field keeps the focus. Returns
    /// whether the selected line is to be opened.
    fn keys(&mut self, ui: &mut egui::Ui) -> bool {
        const LINES: usize = 10;
        if !ui.memory(|memory| memory.has_focus(field_id())) {
            return false;
        }
        let pressed = |key| ui.input_mut(|input| input.consume_key(Modifiers::NONE, key));
        let last = self.item_count().saturating_sub(1);
        let mut position = self.position();
        let before = position;
        if pressed(Key::ArrowDown) {
            position += 1;
        }
        if pressed(Key::ArrowUp) {
            position = position.saturating_sub(1);
        }
        if pressed(Key::PageDown) {
            position += LINES;
        }
        if pressed(Key::PageUp) {
            position = position.saturating_sub(LINES);
        }
        position = position.min(last);
        if position != before {
            self.selected = self.item(position);
            self.scroll = true;
        }
        pressed(Key::Enter)
    }

    /// Says how far the search is and what it could not read. Returns whether to start again.
    fn status_ui(
        &self,
        ui: &mut egui::Ui,
        p: &Palette,
        reachable: bool,
        custom: &CustomResources,
    ) -> bool {
        if !reachable {
            widgets::message(ui, p, Level::Warning, &t("search-unreachable"));
            return false;
        }
        let waiting = self.edited.is_some() || custom.is_loading();
        let progress = &self.progress;
        let counts = [
            ("done", progress.done.to_string()),
            ("total", self.kinds.len().to_string()),
        ];
        let mut gaps = progress.gaps();
        if self.skipped > 0 {
            gaps.push(text_with_args(
                "search-gap-kinds",
                &[
                    ("count", self.skipped.to_string()),
                    ("max", MAX_KINDS.to_string()),
                ],
            ));
        }
        if !custom.is_loading() {
            gaps.extend(custom.gap());
        }
        let loading = waiting || progress.done < self.kinds.len();
        let mut again = false;
        ui.horizontal(|ui| {
            let status = if loading {
                ui.add(egui::Spinner::new().size(text::BODY).color(p.primary));
                widgets::note(ui, p, &text_with_args("search-running", &counts))
            } else if gaps.is_empty() {
                let total = [("total", self.kinds.len() as i64)];
                let label = text_with_args_and_numbers("search-complete", &[], &total);
                widgets::note(ui, p, &widgets::with_emoji(emoji::SUCCESS, &label))
            } else {
                let label = text_with_args("search-incomplete", &counts);
                widgets::message(ui, p, Level::Warning, &label)
            };
            // Progress would be read out for each kind, the end only once.
            if !loading {
                ui.ctx()
                    .accesskit_node_builder(status.id, |node| node.set_live(Live::Polite));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                again = widgets::icon_button(
                    ui,
                    p,
                    ph::ARROWS_CLOCKWISE,
                    &t("search-again"),
                    !loading,
                    false,
                )
                .clicked();
            });
        });
        if !gaps.is_empty() {
            egui::CollapsingHeader::new(egui::RichText::new(t("search-gaps")).size(text::SMALL))
                .id_salt("search-gaps")
                .default_open(true)
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("search-gaps-scroll")
                        .max_height(84.0)
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            for gap in &gaps {
                                widgets::note(ui, p, gap);
                            }
                        });
                });
        }
        ui.add_space(4.0);
        again
    }

    /// Lists the pages and objects. Returns the one that was clicked.
    fn results_ui(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        custom: &CustomResources,
        height: f32,
    ) -> Option<Item> {
        let count = self.item_count();
        let position = self.position();
        let scroll = std::mem::take(&mut self.scroll);
        let mut clicked = None;
        egui::ScrollArea::vertical()
            .id_salt("search-results")
            .max_height(height)
            .min_scrolled_height(height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if count == 0 && !self.query.is_empty() && self.edited.is_none() {
                    widgets::note(ui, p, &t("search-none"));
                }
                for index in 0..count {
                    let Some(item) = self.item(index) else {
                        break;
                    };
                    let line = Line::of(&item, custom);
                    let active = index == position;
                    let response = line.ui(ui, p, active, index, count);
                    if active {
                        if scroll {
                            response.scroll_to_me(None);
                        }
                        // The focus stays in the field; this names the selected line.
                        let id = response.id.accesskit_id();
                        ui.ctx().accesskit_node_builder(field_id(), |node| {
                            node.set_active_descendant(id);
                        });
                    }
                    if response.clicked() {
                        clicked = Some(item);
                    }
                }
                if self.hits.total > self.hits.hits.len() {
                    ui.add_space(6.0);
                    let counts = [
                        ("shown", self.hits.hits.len().to_string()),
                        ("total", self.hits.total.to_string()),
                    ];
                    widgets::note(ui, p, &text_with_args("search-more", &counts));
                }
            });
        clicked
    }
}

/// The texts of a line of the results.
struct Line {
    emoji: &'static str,
    name: String,
    kind: String,
    namespace: String,
    /// The whole line for screen readers, and as a tooltip when it does not fit.
    label: String,
}

impl Line {
    fn of(item: &Item, custom: &CustomResources) -> Self {
        match item {
            Item::Page(page) => {
                let key = page_key(*page);
                let name = custom.full_title(key);
                Self {
                    emoji: crate::nav::emoji(key),
                    kind: t("search-page"),
                    namespace: String::new(),
                    label: text_with_args("search-page-label", &[("page", name.clone())]),
                    name,
                }
            }
            Item::Object(hit) => {
                let kind = kind_title(hit.page, custom);
                let namespace = hit.namespace.clone().unwrap_or_default();
                let args = [
                    ("name", hit.name.clone()),
                    ("kind", kind.clone()),
                    ("namespace", namespace.clone()),
                ];
                let label = if namespace.is_empty() {
                    "search-cluster-object-label"
                } else {
                    "search-object-label"
                };
                Self {
                    emoji: crate::nav::emoji(hit.page),
                    name: hit.name.clone(),
                    kind,
                    namespace,
                    label: text_with_args(label, &args),
                }
            }
        }
    }

    fn ui(
        &self,
        ui: &mut egui::Ui,
        p: &Palette,
        active: bool,
        index: usize,
        count: usize,
    ) -> egui::Response {
        let size = vec2(ui.available_width(), ROW_HEIGHT);
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        let (fill, color, quiet) = if active {
            (p.primary_fill, p.text_on_primary, p.text_on_primary)
        } else if response.hovered() {
            (p.table_hover, p.text_accent, p.text_primary)
        } else {
            (Color32::TRANSPARENT, p.text_accent, p.text_secondary)
        };
        let mut cut = false;
        if ui.is_rect_visible(rect) {
            ui.painter().rect_filled(rect, radius::CONTROL, fill);
            ui.painter().text(
                pos2(rect.left() + 16.0, rect.center().y),
                Align2::CENTER_CENTER,
                self.emoji,
                widgets::font(text::BODY),
                color,
            );
            let inner = rect.width() - 40.0;
            let mut left = rect.left() + 32.0;
            for (value, share, size, color) in [
                (&self.name, 0.5, text::BODY, color),
                (&self.kind, 0.28, text::SMALL, quiet),
                (&self.namespace, 0.22, text::SMALL, quiet),
            ] {
                let cell =
                    Rect::from_min_size(pos2(left, rect.top()), vec2(inner * share, rect.height()));
                cut |= elided(ui, cell, value, size, color);
                left = cell.right();
            }
            widgets::focus_ring(ui, p, &response, rect);
        }
        response.widget_info(|| {
            WidgetInfo::selected(Role::ListBoxOption, true, active, self.label.as_str())
        });
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_position_in_set(index + 1);
            node.set_size_of_set(count);
        });
        let response = response.on_hover_cursor(CursorIcon::PointingHand);
        if cut {
            response.on_hover_text(&self.label)
        } else {
            response
        }
    }
}

/// Draws one line of text that ends with an ellipsis when it does not fit. Returns whether
/// it was cut.
fn elided(ui: &egui::Ui, cell: Rect, value: &str, size: f32, color: Color32) -> bool {
    let mut job = LayoutJob::simple_singleline(value.to_owned(), widgets::font(size), color);
    job.wrap = TextWrapping::truncate_at_width(cell.width() - 8.0);
    let galley = ui.painter().layout_job(job);
    let top = cell.center().y - galley.size().y * 0.5;
    let cut = galley.elided;
    ui.painter().galley(pos2(cell.left(), top), galley, color);
    cut
}

/// The title and emoji key of a page that the search offers.
fn page_key(page: Page) -> &'static str {
    match page {
        Page::Resource(key) => key,
        Page::Mcp => "nav-mcp",
        Page::Welcome | Page::Overview | Page::AddCluster => "nav-cluster",
    }
}

/// The singular name of a kind, with the group of a custom one.
fn kind_title(page: &'static str, custom: &CustomResources) -> String {
    match resource_def(page) {
        Some(def) => def.kind.to_owned(),
        None => custom.full_title(page),
    }
}

/// The pages whose title, section or kind matches. Filters only apply to objects.
fn find_pages(query: &Query, custom: &CustomResources) -> Vec<Page> {
    if query.words.is_empty() || !query.kinds.is_empty() || !query.namespaces.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for section in sections() {
        let title = t(section.title_key);
        if let Some(page) = section.page {
            found.extend(query.words_rank(&title, "").map(|rank| (rank, page)));
        }
        for item in &section.children {
            let label = t(item.title_key);
            let kind = resource_def(item.title_key).map_or("", |def| def.plural);
            let rank = query
                .words_rank(&label, &title)
                .or_else(|| query.words_rank(kind, ""));
            found.extend(rank.map(|rank| (rank, item.page)));
        }
    }
    for kind in custom.kinds() {
        let name = Cow::Owned::<str>(format!("{}.{}", kind.plural, kind.group));
        let rank = query.words_rank(&kind.kind, &name);
        found.extend(rank.map(|rank| (rank, Page::Resource(kind.page))));
    }
    // Stable, so equal matches keep the order of the menu.
    found.sort_by_key(|(rank, _)| *rank);
    found.truncate(MAX_PAGES);
    found.into_iter().map(|(_, page)| page).collect()
}

/// How far the kinds of a query are, and why objects may be missing.
#[derive(Debug, Default, PartialEq)]
struct Progress {
    done: usize,
    denied: Vec<String>,
    truncated: Vec<String>,
    /// Kinds by the namespaces that could be read.
    limited: Vec<(Vec<String>, Vec<String>)>,
    /// Kinds by error.
    failed: Vec<(String, Vec<String>)>,
    /// Refused kinds were not searched in every known namespace.
    namespaces_left: bool,
}

impl Progress {
    fn of(index: &SearchIndex, kinds: &[ResourceKind], custom: &CustomResources) -> Self {
        let mut progress = Self::default();
        for kind in kinds {
            let page = kind_page(kind);
            let Some(report) = index.report(page) else {
                continue;
            };
            progress.done += 1;
            progress.namespaces_left |= report.namespaces_left;
            let title = kind_title(page, custom);
            for issue in report.issues() {
                let title = title.clone();
                match issue {
                    Issue::Denied => progress.denied.push(title),
                    Issue::Truncated => progress.truncated.push(title),
                    Issue::Limited(namespaces) => group(&mut progress.limited, namespaces, title),
                    Issue::Failed(error) => group(&mut progress.failed, error, title),
                }
            }
        }
        progress
    }

    /// One sentence for each reason.
    fn gaps(&self) -> Vec<String> {
        let mut gaps = Vec::new();
        let mut add = |key: &str, kinds: &[String], details: &[(&str, String)]| {
            if !kinds.is_empty() {
                let mut args = vec![("kinds", named(kinds))];
                args.extend_from_slice(details);
                gaps.push(text_with_args(key, &args));
            }
        };
        for (error, kinds) in &self.failed {
            add("search-gap-failed", kinds, &[("error", error.clone())]);
        }
        add("search-gap-denied", &self.denied, &[]);
        for (namespaces, kinds) in &self.limited {
            add(
                "search-gap-limited",
                kinds,
                &[("namespaces", named(namespaces))],
            );
        }
        let limits = [
            ("max", MAX_PER_KIND.to_string()),
            ("all", MAX_OBJECTS.to_string()),
        ];
        add("search-gap-truncated", &self.truncated, &limits);
        if self.namespaces_left {
            let max = [("max", MAX_NAMESPACES.to_string())];
            gaps.push(text_with_args("search-gap-namespaces", &max));
        }
        gaps
    }
}

fn group<K: PartialEq>(groups: &mut Vec<(K, Vec<String>)>, key: K, title: String) {
    match groups.iter_mut().find(|(other, _)| *other == key) {
        Some((_, titles)) => titles.push(title),
        None => groups.push((key, vec![title])),
    }
}

/// The names as a list that stays readable when there are many.
fn named(names: &[String]) -> String {
    let shown = names[..names.len().min(MAX_NAMED)].join(", ");
    match names.len().saturating_sub(MAX_NAMED) {
        0 => shown,
        more => text_with_args(
            "search-names-more",
            &[("names", shown), ("count", more.to_string())],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubecraft_core::CoreError;
    use kubecraft_core::search::{EVENTS, Entry, KindReport};
    use std::collections::HashSet;

    fn entry(namespace: &str, name: &str) -> Entry {
        Entry {
            name: name.into(),
            namespace: (!namespace.is_empty()).then(|| namespace.into()),
        }
    }

    /// A search whose dialog shows `text`.
    fn typed(text: &str) -> (GlobalSearch, CustomResources) {
        let mut search = GlobalSearch::default();
        search.open();
        let custom = CustomResources::default();
        edit(&mut search, &custom, text);
        (search, custom)
    }

    fn edit(search: &mut GlobalSearch, custom: &CustomResources, text: &str) {
        let dialog = search.dialog.as_mut().expect("open");
        dialog.text = text.to_owned();
        dialog.edit(&search.index, custom);
    }

    /// Reads the kinds of the query as if a cluster answered with `found`.
    fn answer(search: &mut GlobalSearch, found: &[(&'static str, Entry)]) {
        let dialog = search.dialog.as_ref().expect("open");
        for kind in search.index.start(&dialog.kinds, Instant::now()) {
            let page = kind_page(&kind);
            for (_, entry) in found.iter().filter(|(other, _)| *other == page) {
                let update = SearchUpdate::Found(page, vec![entry.clone()]);
                search.tx.send((search.generation, update)).expect("open");
            }
            let update = SearchUpdate::Done(page, KindReport::default());
            search.tx.send((search.generation, update)).expect("open");
        }
    }

    fn scope<'a>(custom: &'a CustomResources, runtime: Option<&'a Runtime>) -> Scope<'a> {
        Scope {
            runtime,
            // No cluster listens there.
            context: Some(("test", Some(PathBuf::from("/nonexistent/kubeconfig")))),
            reachable: true,
            namespaces: Vec::new(),
            custom,
        }
    }

    fn hits(search: &GlobalSearch) -> Vec<&str> {
        let dialog = search.dialog.as_ref().expect("open");
        dialog
            .hits
            .hits
            .iter()
            .map(|hit| hit.name.as_str())
            .collect()
    }

    /// Draws one frame after `keys` were pressed. Returns the choice and the accessible labels.
    fn draw(
        ctx: &egui::Context,
        search: &mut GlobalSearch,
        custom: &CustomResources,
        keys: &[Key],
    ) -> (Option<Choice>, Vec<String>) {
        let mut choice = None;
        let input = egui::RawInput {
            events: keys
                .iter()
                .map(|key| egui::Event::Key {
                    key: *key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                })
                .collect(),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            choice = choice
                .take()
                .or_else(|| search.ui(ui.ctx(), &Palette::of(true), true, custom));
        });
        output.textures_delta.clear();
        let update = output.platform_output.accesskit_update.expect("a tree");
        let labels = update
            .nodes
            .iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
        (choice, labels)
    }

    fn context() -> egui::Context {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        ctx
    }

    #[test]
    fn late_answers_are_ignored() {
        let ctx = context();
        let (mut search, custom) = typed("api");
        search.index.start(&["nav-pods".into()], Instant::now());
        let late = search.generation;
        let found = || SearchUpdate::Found("nav-pods", vec![entry("shop", "api")]);

        // Another context, where the same kind is being read again.
        search.reset();
        assert!(!search.is_open(), "a context change closes the search");
        search.open();
        edit(&mut search, &custom, "api");
        search.index.start(&["nav-pods".into()], Instant::now());
        search.tx.send((late, found())).expect("open");
        search.poll(&ctx, || scope(&custom, None));
        assert!(hits(&search).is_empty());

        search.tx.send((search.generation, found())).expect("open");
        search.dialog.as_mut().expect("open").ranked -= REFRESH;
        search.poll(&ctx, || scope(&custom, None));
        assert_eq!(hits(&search), ["api"]);
    }

    #[test]
    fn the_cluster_is_asked_once_typing_pauses() {
        let ctx = context();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .expect("runtime");
        let mut search = GlobalSearch::default();
        search.open();
        let custom = CustomResources::default();
        search.poll(&ctx, || scope(&custom, Some(&runtime)));
        assert!(search.run.is_none(), "an open dialog alone asks nothing");
        edit(&mut search, &custom, "api kind:pod");
        search.poll(&ctx, || scope(&custom, Some(&runtime)));
        assert!(search.run.is_none() && !search.needs_custom_kinds());

        search.dialog.as_mut().expect("open").edited = Some(Instant::now() - DEBOUNCE);
        search.poll(&ctx, || Scope {
            reachable: false,
            ..scope(&custom, Some(&runtime))
        });
        assert!(search.run.is_none(), "the cluster does not answer");
        search.poll(&ctx, || scope(&custom, Some(&runtime)));
        assert!(search.run.is_some() && search.needs_custom_kinds());

        let generation = search.generation;
        search.close();
        assert!(search.run.is_none());
        assert_ne!(search.generation, generation);
        assert!(!search.index.is_loading(), "cancelled kinds are read again");
    }

    #[test]
    fn other_namespaces_keep_what_was_read_everywhere() {
        let ctx = context();
        let (mut search, custom) = typed("api kind:pod,svc");
        answer(&mut search, &[("nav-pods", entry("shop", "api"))]);
        let limited = KindReport {
            only_in: Some(vec!["shop".to_owned()]),
            ..KindReport::default()
        };
        let update = SearchUpdate::Done("nav-services", limited);
        search.tx.send((search.generation, update)).expect("open");
        search.poll(&ctx, || scope(&custom, None));
        search.dialog.as_mut().expect("open").edited = None;
        search.poll(&ctx, || Scope {
            namespaces: vec!["dev".to_owned()],
            ..scope(&custom, None)
        });
        assert!(search.index.report("nav-pods").is_some());
        assert!(search.index.report("nav-services").is_none());
        assert_eq!(hits(&search), ["api"]);
    }

    #[test]
    fn a_run_that_ended_leaves_no_kind_behind() {
        let ctx = context();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let (mut search, custom) = typed("api kind:pod");
        // A run that stopped while it read pods.
        search.index.start(&["nav-pods".into()], Instant::now());
        search.run = Some(Run {
            kinds: unbounded_channel().0,
            task: runtime.spawn(async {}).abort_handle(),
        });
        edit(&mut search, &custom, "api kind:pod,svc");
        search.dialog.as_mut().expect("open").edited = Some(Instant::now() - DEBOUNCE);
        search.poll(&ctx, || scope(&custom, Some(&runtime)));
        // Nothing listens there, so the new run fails for both.
        for _ in 0..200 {
            if !search.index.is_loading() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            search.poll(&ctx, || scope(&custom, Some(&runtime)));
        }
        for page in ["nav-pods", "nav-services"] {
            assert!(search.index.report(page).is_some(), "{page}");
        }
    }

    #[test]
    fn the_keyboard_picks_an_object() {
        let ctx = context();
        let (mut search, custom) = typed("api kind:pod,svc");
        answer(
            &mut search,
            &[
                ("nav-pods", entry("shop", "api-1")),
                ("nav-services", entry("shop", "api")),
            ],
        );
        search.poll(&ctx, || scope(&custom, None));
        assert_eq!(hits(&search), ["api", "api-1"]);

        // The first frame only measures the dialog.
        draw(&ctx, &mut search, &custom, &[]);
        let (_, labels) = draw(&ctx, &mut search, &custom, &[]);
        assert!(labels.contains(&"api-1, Pod, namespace shop".to_owned()));
        let (choice, _) = draw(&ctx, &mut search, &custom, &[Key::ArrowDown]);
        assert_eq!(choice, None);
        // A better match that arrives does not move the selection to another object.
        let better = SearchUpdate::Found("nav-pods", vec![entry("dev", "api")]);
        search.tx.send((search.generation, better)).expect("open");
        search.poll(&ctx, || scope(&custom, None));
        assert_eq!(hits(&search).len(), 3);
        let (choice, _) = draw(&ctx, &mut search, &custom, &[Key::Enter]);
        assert_eq!(
            choice,
            Some(Choice::Object {
                link: ResourceLink {
                    title_key: "nav-pods",
                    namespace: Some("shop".to_owned()),
                    name: "api-1".to_owned(),
                },
                limited: false,
            })
        );
        assert!(!search.is_open());
    }

    #[test]
    fn escape_closes_the_dialog() {
        let ctx = context();
        let (mut search, custom) = typed("api");
        draw(&ctx, &mut search, &custom, &[]);
        let (choice, _) = draw(&ctx, &mut search, &custom, &[Key::Escape]);
        assert_eq!(choice, None);
        assert!(!search.is_open());
    }

    #[test]
    fn pages_are_found_by_title_section_and_kind() {
        let custom = CustomResources::default();
        let find = |text: &str| find_pages(&Query::parse(text), &custom);
        assert_eq!(find("pods")[0], Page::Resource("nav-pods"));
        assert_eq!(find("config maps"), [Page::Resource("nav-configmaps")]);
        assert_eq!(find("configmaps"), [Page::Resource("nav-configmaps")]);
        assert!(find("storage").contains(&Page::Resource("nav-persistentvolumes")));
        assert!(find("pods kind:pod").is_empty());
        assert!(find("").is_empty());
        assert!(find("e").len() <= MAX_PAGES);
    }

    #[test]
    fn gaps_name_the_kinds_and_the_reason() {
        let custom = CustomResources::default();
        let mut index = SearchIndex::default();
        let kinds: Vec<ResourceKind> = [
            "nav-secrets",
            "nav-pods",
            "nav-services",
            "nav-jobs",
            "nav-nodes",
            EVENTS,
        ]
        .map(ResourceKind::from)
        .to_vec();
        index.start(&kinds, Instant::now());
        let limited = KindReport {
            only_in: Some(vec!["shop".to_owned()]),
            error: Some(CoreError::Forbidden("refused".to_owned())),
            truncated: false,
            namespaces_left: false,
        };
        for (page, report) in [
            (
                "nav-secrets",
                KindReport {
                    only_in: Some(Vec::new()),
                    namespaces_left: true,
                    ..limited.clone()
                },
            ),
            ("nav-pods", limited.clone()),
            ("nav-services", limited),
            (
                "nav-jobs",
                KindReport {
                    error: Some(CoreError::Timeout("too slow".to_owned())),
                    ..KindReport::default()
                },
            ),
            ("nav-nodes", KindReport::default()),
        ] {
            index.apply(SearchUpdate::Done(page, report));
        }
        let progress = Progress::of(&index, &kinds, &custom);
        assert_eq!(progress.done, 5, "events are still being read");
        assert_eq!(
            progress.gaps(),
            [
                "Could not be read (too slow): Job.",
                "No permission to list: Secret.",
                "Only searched in shop: Pod, Service.",
                "Kinds that cannot be listed everywhere are searched in at most 20 namespaces; \
                 the picked namespace comes first.",
            ]
        );
        let many: Vec<String> = (0..MAX_NAMED + 3).map(|index| index.to_string()).collect();
        assert!(named(&many).ends_with("11 and 3 more"));
    }

    #[test]
    fn every_message_is_in_both_catalogs() {
        let keys = |file: &'static str| -> HashSet<&str> {
            file.lines()
                .filter_map(|line| line.split_once(" =").map(|(key, _)| key))
                .collect()
        };
        let english = keys(include_str!("../../kubecraft-l10n/locales/en/search.ftl"));
        let french = keys(include_str!("../../kubecraft-l10n/locales/fr/search.ftl"));
        assert_eq!(english, french);
        let ids = [
            "search-dialog",
            "search-dialog-field",
            "search-gaps-scroll",
            "search-results",
        ];
        for word in include_str!("search.rs").split('"').filter(|word| {
            word.starts_with("search-") && word.chars().all(|c| c.is_ascii_lowercase() || c == '-')
        }) {
            assert!(
                word == "search-" || ids.contains(&word) || english.contains(word),
                "no message {word}"
            );
        }
    }
}
