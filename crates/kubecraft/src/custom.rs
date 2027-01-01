//! Custom resources in the sidebar and as pages. `kubecraft_core::custom` finds the kinds of
//! the cluster; this module follows them for the open context, words what is missing and
//! gives the rest of the application the [`ResourceKind`] behind a page.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use egui::{Frame, RichText, vec2};
use kubecraft_core::custom::{
    CustomKind, CustomKinds, ResourceKind, instances_page, parse_page_key, stored_page_key,
    watch_custom_kinds,
};
use kubecraft_core::watch::WatchUpdate;
use kubecraft_core::{CoreError, ListScope, ResourceRow};
use kubecraft_l10n::{text as t, text_with_args};
use tokio::runtime::Runtime;

use crate::namespaces;
use crate::nav::Page;
use crate::theme::{Palette, text};
use crate::widgets::{self, ButtonKind, Level, emoji};

/// The sidebar section that holds the kinds.
pub const SECTION: &str = "custom-resources";
const DEFINITIONS: &str = "nav-crd-definitions";
const GROUP_EMOJI: &str = "📂";
/// Most kinds the sidebar lists for a search.
const MAX_MATCHES: usize = 100;
/// Height of a child row of the sidebar.
const ROW_HEIGHT: f32 = 28.0;
/// Space left of the kinds of a group.
const INDENT: f32 = 12.0;

/// Whether `page` lists the instances of a custom resource.
pub fn is_page(page: &str) -> bool {
    parse_page_key(page).is_some()
}

type Update = WatchUpdate<CustomKinds>;

/// A kind and the name of its group, as the sidebar lists them.
struct Group {
    name: String,
    kinds: Vec<Arc<CustomKind>>,
}

/// What a custom page needs after the kinds of the cluster changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageState {
    /// The loaded list still fits the kind.
    Current,
    /// The kind is new or changed, so its list has to be loaded.
    Stale,
    /// The cluster has no such kind, or it is not known yet.
    Missing,
}

/// What was clicked in the sidebar.
#[derive(Default)]
pub struct SidebarClick {
    pub page: Option<Page>,
    pub favorite: Option<String>,
}

pub struct CustomResources {
    tx: Sender<(u64, Update)>,
    rx: Receiver<(u64, Update)>,
    /// Identifies the current watch; events of older ones are ignored.
    generation: u64,
    stop: Option<tokio::sync::watch::Sender<bool>>,
    /// `None` until the cluster answered.
    found: Option<CustomKinds>,
    groups: Vec<Group>,
    by_page: HashMap<&'static str, Arc<CustomKind>>,
    /// Counts the changes of the kinds.
    revision: u64,
    /// Why the definitions are not followed.
    error: Option<String>,
    /// The kind that the list on screen was requested with.
    loaded: Option<Arc<CustomKind>>,
    open_groups: HashSet<String>,
    /// The page whose group was opened, so that it can be closed again.
    revealed: Option<&'static str>,
}

impl Default for CustomResources {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            generation: 0,
            stop: None,
            found: None,
            groups: Vec::new(),
            by_page: HashMap::new(),
            revision: 0,
            error: None,
            loaded: None,
            open_groups: HashSet::new(),
            revealed: None,
        }
    }
}

impl CustomResources {
    /// Forgets the kinds of the previous context and stops following them.
    pub fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        // Dropping the sender stops the watch.
        self.stop = None;
        self.found = None;
        self.revision = self.revision.wrapping_add(1);
        self.groups.clear();
        self.by_page.clear();
        self.error = None;
        self.loaded = None;
        self.open_groups.clear();
        self.revealed = None;
    }

    /// Follows the kinds of a context from now on, if that has not started yet.
    pub fn ensure(
        &mut self,
        ctx: &egui::Context,
        runtime: Option<&Runtime>,
        context: &str,
        kubeconfig: Option<PathBuf>,
    ) {
        let (None, Some(runtime)) = (&self.stop, runtime) else {
            return;
        };
        let (stop, stopped) = tokio::sync::watch::channel(false);
        self.stop = Some(stop);
        let generation = self.generation;
        let tx = self.tx.clone();
        let repaint = ctx.clone();
        runtime.spawn(watch_custom_kinds(
            kubeconfig,
            context.to_owned(),
            stopped,
            move |update| {
                let _ = tx.send((generation, update));
                repaint.request_repaint();
            },
        ));
    }

    /// Applies what the watch sent since the last frame.
    pub fn poll(&mut self) {
        while let Ok((generation, update)) = self.rx.try_recv() {
            if generation == self.generation {
                self.apply(update);
            }
        }
    }

    fn apply(&mut self, update: Update) {
        match update {
            WatchUpdate::Snapshot(found) => {
                // Kinds found through the API groups come with the error that explains them.
                if !found.from_api_groups {
                    self.error = None;
                }
                if self.found.as_ref() == Some(&found) {
                    return;
                }
                self.by_page = found
                    .kinds
                    .iter()
                    .map(|kind| (kind.page, Arc::clone(kind)))
                    .collect();
                self.groups.clear();
                for kind in &found.kinds {
                    match self.groups.last_mut() {
                        Some(group) if group.name == kind.group => {
                            group.kinds.push(Arc::clone(kind));
                        }
                        _ => self.groups.push(Group {
                            name: kind.group.clone(),
                            kinds: vec![Arc::clone(kind)],
                        }),
                    }
                }
                self.found = Some(found);
                self.revision = self.revision.wrapping_add(1);
            }
            WatchUpdate::Failed(error) => self.error = Some(error_text(&error)),
            WatchUpdate::Recovered => self.error = None,
        }
    }

    /// The kind behind a page; `None` for a custom one that the cluster does not have.
    pub fn kind(&self, page: &'static str) -> Option<ResourceKind> {
        if is_page(page) {
            self.by_page.get(page).cloned().map(ResourceKind::Custom)
        } else {
            Some(ResourceKind::BuiltIn(page))
        }
    }

    /// The title of any page. An unknown custom kind is named like `kubectl` does.
    pub fn title(&self, page: &str) -> String {
        match (self.by_page.get(page), parse_page_key(page)) {
            (Some(kind), _) => kind.kind.clone(),
            (None, Some((group, plural))) => format!("{plural}.{group}"),
            (None, None) => t(page),
        }
    }

    /// The title of a page among pages of other groups.
    pub fn full_title(&self, page: &str) -> String {
        match self.by_page.get(page) {
            Some(kind) => text_with_args(
                "custom-kind-in-group",
                &[("kind", kind.kind.clone()), ("group", kind.group.clone())],
            ),
            None => self.title(page),
        }
    }

    /// Lets the next visit of a page open its group again, should it be closed meanwhile.
    pub fn page_changed(&mut self) {
        self.revealed = None;
    }

    /// Remembers the kind that a list is requested with.
    pub fn loading(&mut self, kind: &ResourceKind) {
        self.loaded = match kind {
            ResourceKind::BuiltIn(_) => None,
            ResourceKind::Custom(kind) => Some(Arc::clone(kind)),
        };
    }

    /// The custom kind that the list on screen was requested with.
    pub fn loaded_kind(&self) -> Option<&CustomKind> {
        self.loaded.as_deref()
    }

    pub fn page_state(&self, page: &str) -> PageState {
        match (self.by_page.get(page), &self.loaded) {
            (None, _) => PageState::Missing,
            (Some(kind), Some(loaded)) if kind == loaded => PageState::Current,
            _ => PageState::Stale,
        }
    }

    /// Whether the sidebar has kinds for `filter`.
    pub fn matches(&self, filter: &str) -> bool {
        self.groups
            .iter()
            .any(|group| group.kinds.iter().any(|kind| kind_matches(kind, filter)))
    }

    /// Draws the kinds below the definitions in the sidebar, or the ones that match
    /// `filter` if it is not empty.
    pub fn sidebar_ui(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        filter: &str,
        page: Page,
        favorites: &[String],
    ) -> SidebarClick {
        let mut click = SidebarClick::default();
        if let Page::Resource(key) = page
            && self.revealed != Some(key)
            && let Some(kind) = self.by_page.get(key)
        {
            self.open_groups.insert(kind.group.clone());
            self.revealed = Some(key);
        }
        if filter.is_empty() {
            self.notices_ui(ui, p);
        }
        let mut toggled = None;
        let mut shown = 0;
        let mut hidden = 0;
        for group in &self.groups {
            if !filter.is_empty() {
                for kind in &group.kinds {
                    if !kind_matches(kind, filter) {
                        continue;
                    }
                    if shown < MAX_MATCHES {
                        kind_row(
                            ui,
                            p,
                            kind,
                            &self.full_title(kind.page),
                            page,
                            favorites,
                            &mut click,
                        );
                        shown += 1;
                    } else {
                        hidden += 1;
                    }
                }
                continue;
            }
            let open = self.open_groups.contains(&group.name);
            let (response, _) = widgets::nav_row(
                ui,
                p,
                widgets::NavRow {
                    emoji: GROUP_EMOJI,
                    label: &group.name,
                    active: false,
                    child: true,
                    expanded: Some(open),
                    favorite: None,
                },
            );
            if response.on_hover_text(&group.name).clicked() {
                toggled = Some(group.name.clone());
            }
            if open {
                for kind in &group.kinds {
                    ui.horizontal(|ui| {
                        ui.add_space(INDENT);
                        kind_row(ui, p, kind, &kind.kind, page, favorites, &mut click);
                    });
                }
            }
        }
        if hidden > 0 {
            padded_note(
                ui,
                p,
                &text_with_args("custom-more-matches", &[("count", hidden.to_string())]),
            );
        }
        if let Some(group) = toggled
            && !self.open_groups.remove(&group)
        {
            self.open_groups.insert(group);
        }
        click
    }

    /// The known kinds, sorted by group.
    pub fn kinds(&self) -> &[Arc<CustomKind>] {
        self.found.as_ref().map_or(&[], |found| &found.kinds)
    }

    /// A number that changes with the kinds.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether the cluster has not answered yet.
    pub fn is_loading(&self) -> bool {
        self.found.is_none() && self.error.is_none()
    }

    /// Why kinds are missing or incomplete, if they are.
    pub fn gap(&self) -> Option<String> {
        let found = self.found.as_ref();
        let (key, count) = match (found, self.error.as_deref()) {
            (None, None) => ("custom-loading", 0),
            (None, Some(_)) => ("custom-failed", 0),
            (Some(found), _) if found.from_api_groups => ("custom-limited", 0),
            (Some(_), Some(_)) => ("custom-interrupted", 0),
            (Some(found), None) if found.truncated => ("custom-truncated", found.kinds.len()),
            _ => return None,
        };
        Some(text_with_args(key, &[("count", count.to_string())]))
    }

    /// Says in the sidebar why kinds are missing or incomplete.
    fn notices_ui(&self, ui: &mut egui::Ui, p: &Palette) {
        let none = || {
            let empty = self.found.as_ref()?.kinds.is_empty();
            empty.then(|| t("custom-none"))
        };
        let Some(notice) = self.gap().or_else(none) else {
            return;
        };
        let response = padded_note(ui, p, &notice);
        if let Some(error) = &self.error {
            response.on_hover_text(error);
        }
    }

    /// The page of a kind that the cluster does not have, or not yet. Returns whether to
    /// look for it again.
    pub fn missing_ui(&self, ui: &mut egui::Ui, p: &Palette, page: &str) -> bool {
        let mut retry = false;
        widgets::page_frame(p).show(ui, |ui| {
            widgets::card_frame(p).show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                widgets::page_title(ui, p, crate::nav::emoji(page), &self.title(page));
                ui.add_space(12.0);
                let args = [("resource", self.title(page))];
                let (level, title, detail) = match (&self.found, &self.error) {
                    (None, None) => {
                        widgets::loading(ui, p, &t("custom-loading"));
                        return;
                    }
                    (None, Some(error)) => (Level::Error, t("custom-failed"), error.clone()),
                    (Some(_), _) => (
                        Level::Warning,
                        text_with_args("custom-absent-title", &args),
                        text_with_args("custom-absent-body", &args),
                    ),
                };
                retry = widgets::banner(ui, p, level, &title, &detail, |ui| {
                    ui.add_space(8.0);
                    ui.add(widgets::button(
                        p,
                        ButtonKind::Default,
                        emoji::REFRESH,
                        &t("retry"),
                    ))
                    .clicked()
                });
            });
        });
        retry
    }
}

/// Whether a kind answers a search in lower case.
fn kind_matches(kind: &CustomKind, filter: &str) -> bool {
    kind.group.contains(filter)
        || kind.plural.contains(filter)
        || kind.kind.to_lowercase().contains(filter)
}

/// The width of the column `index` that a custom resource names, for what it holds.
pub fn column_width(name: &str, index: usize, rows: &[ResourceRow]) -> f32 {
    // Enough rows to fit usual values without reading a long list in every frame.
    const SAMPLE: usize = 200;
    let longest = rows
        .iter()
        .take(SAMPLE)
        .filter_map(|row| row.cells.get(index))
        .map(|cell| cell.text.chars().count())
        .fold(name.chars().count(), usize::max);
    (longest as f32 * 7.5 + 28.0).clamp(90.0, 260.0)
}

fn error_text(error: &CoreError) -> String {
    namespaces::watch_error_text(error, DEFINITIONS, &ListScope::Cluster)
}

fn kind_row(
    ui: &mut egui::Ui,
    p: &Palette,
    kind: &CustomKind,
    label: &str,
    page: Page,
    favorites: &[String],
    click: &mut SidebarClick,
) {
    // Some clusters have hundreds of kinds in one group.
    let size = vec2(ui.available_width(), ROW_HEIGHT);
    if !ui.is_rect_visible(egui::Rect::from_min_size(ui.cursor().min, size).expand(ROW_HEIGHT)) {
        ui.allocate_space(size);
        return;
    }
    let favorite = favorites.iter().any(|key| key == kind.page);
    let pin_label = crate::app::pin_label(label, favorite);
    let (response, pinned) = widgets::nav_row(
        ui,
        p,
        widgets::NavRow {
            emoji: crate::nav::emoji(kind.page),
            label,
            active: page == Page::Resource(kind.page),
            child: true,
            expanded: None,
            favorite: Some((favorite, pin_label.as_str())),
        },
    );
    if pinned {
        click.favorite = Some(kind.page.to_owned());
    } else if response
        .on_hover_text(format!("{}.{}/{}", kind.plural, kind.group, kind.version))
        .clicked()
    {
        click.page = Some(Page::Resource(kind.page));
    }
}

/// The YAML an editor was filled with, to notice that the kind is read in another version since.
#[derive(Default)]
pub struct LoadedYaml {
    api_version: String,
    text: String,
}

impl LoadedYaml {
    /// Fills `buffer` with the YAML of an object.
    pub fn load(raw: Option<&serde_json::Value>, buffer: &mut String) -> Self {
        *buffer = raw.map(kubecraft_core::yaml_for_raw).unwrap_or_default();
        Self {
            api_version: raw.map(api_version).unwrap_or_default().to_owned(),
            text: buffer.clone(),
        }
    }

    /// Follows the version of the object as long as `buffer` has no edits. Otherwise returns
    /// whether they were made for another version.
    pub fn follow(&mut self, raw: &serde_json::Value, buffer: &mut String) -> bool {
        if self.api_version == api_version(raw) {
            return false;
        }
        let edited = *buffer != self.text;
        if !edited {
            *self = Self::load(Some(raw), buffer);
        }
        edited
    }

    /// Says that the edits were made for another version. Returns whether to drop them.
    pub fn version_notice(&self, ui: &mut egui::Ui, p: &Palette, raw: &serde_json::Value) -> bool {
        let args = [
            ("edited", self.api_version.clone()),
            ("current", api_version(raw).to_owned()),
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
        reload
    }
}

fn api_version(raw: &serde_json::Value) -> &str {
    raw.get("apiVersion")
        .and_then(|version| version.as_str())
        .unwrap_or_default()
}

fn padded_note(ui: &mut egui::Ui, p: &Palette, label: &str) -> egui::Response {
    Frame::new()
        .inner_margin(egui::Margin {
            left: 28,
            right: 12,
            top: 4,
            bottom: 6,
        })
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(label)
                        .size(text::SMALL)
                        .color(p.text_secondary),
                )
                .wrap(),
            )
        })
        .inner
}

/// The favorites that are custom resources, as pages.
pub fn favorite_page(key: &str) -> Option<&'static str> {
    stored_page_key(key)
}

/// The button from a definition to its instances. Returns the page to open.
pub fn instances_button(
    ui: &mut egui::Ui,
    p: &Palette,
    definition: &serde_json::Value,
) -> Option<Page> {
    let page = instances_page(definition)?;
    let clicked = ui
        .add(widgets::button(
            p,
            ButtonKind::Primary,
            crate::nav::emoji(page),
            &t("custom-show-instances"),
        ))
        .clicked();
    ui.add_space(16.0);
    clicked.then_some(Page::Resource(page))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kind(group: &str, plural: &str, version: &str) -> Arc<CustomKind> {
        let definition = json!({
            "spec": {
                "group": group, "scope": "Namespaced",
                "names": { "kind": plural.to_uppercase(), "plural": plural },
                "versions": [{ "name": version, "served": true, "storage": true }]
            }
        });
        Arc::new(CustomKind::from_definition(&definition).expect("a served kind"))
    }

    fn found(kinds: &[&Arc<CustomKind>], from_api_groups: bool) -> Update {
        WatchUpdate::Snapshot(CustomKinds {
            kinds: kinds.iter().map(|kind| Arc::clone(kind)).collect(),
            truncated: false,
            from_api_groups,
        })
    }

    #[test]
    fn a_page_follows_its_definition() {
        let mut custom = CustomResources::default();
        let first = kind("a.test", "widgets", "v1");
        let page = first.page;
        assert_eq!(custom.page_state(page), PageState::Missing);
        assert_eq!(custom.kind(page), None);
        assert_eq!(custom.title(page), "widgets.a.test");

        custom.apply(found(&[&first], false));
        assert_eq!(custom.page_state(page), PageState::Stale);
        assert_eq!(custom.title(page), "WIDGETS");
        let requested = custom.kind(page).expect("known");
        custom.loading(&requested);
        assert_eq!(custom.page_state(page), PageState::Current);

        // Another kind does not concern the page; another version does.
        let other = kind("b.test", "gadgets", "v1");
        custom.apply(found(&[&first, &other], false));
        assert_eq!(custom.page_state(page), PageState::Current);
        let second = kind("a.test", "widgets", "v2");
        custom.apply(found(&[&second, &other], false));
        assert_eq!(custom.page_state(page), PageState::Stale);

        custom.apply(found(&[&other], false));
        assert_eq!(custom.page_state(page), PageState::Missing);
    }

    #[test]
    fn a_context_change_forgets_kinds_and_late_answers() {
        let mut custom = CustomResources::default();
        let widgets = kind("a.test", "widgets", "v1");
        custom
            .tx
            .send((custom.generation, found(&[&widgets], false)))
            .expect("open");
        custom.poll();
        assert!(custom.kind(widgets.page).is_some());
        let late = custom.generation;
        custom.reset();
        custom
            .tx
            .send((late, found(&[&widgets], false)))
            .expect("open");
        custom.poll();
        assert_eq!(custom.kind(widgets.page), None);
        // The page itself keeps its name for favorites and navigation.
        assert_eq!(favorite_page(widgets.page), Some(widgets.page));
        assert_eq!(custom.kind("nav-pods"), Some("nav-pods".into()));
    }

    #[test]
    fn kinds_are_grouped_and_searched() {
        let mut custom = CustomResources::default();
        let kinds = [
            kind("a.test", "gadgets", "v1"),
            kind("a.test", "widgets", "v1"),
            kind("b.test", "widgets", "v1"),
        ];
        custom.apply(found(&kinds.each_ref(), false));
        let groups: Vec<(&str, usize)> = custom
            .groups
            .iter()
            .map(|group| (group.name.as_str(), group.kinds.len()))
            .collect();
        assert_eq!(groups, [("a.test", 2), ("b.test", 1)]);
        for filter in ["gadg", "b.te", "widgets"] {
            assert!(custom.matches(filter), "{filter}");
        }
        assert!(!custom.matches("pods"));
        assert_eq!(custom.full_title(kinds[2].page), "WIDGETS (b.test)");
    }

    #[test]
    fn kinds_of_the_api_groups_keep_the_reason() {
        let mut custom = CustomResources::default();
        let denied = || WatchUpdate::Failed(CoreError::Forbidden("refused".to_owned()));
        let widgets = kind("a.test", "widgets", "v1");
        custom.apply(denied());
        custom.apply(found(&[&widgets], true));
        let error = custom.error.clone().expect("still limited");
        assert!(error.contains("customresourcedefinitions.apiextensions.k8s.io"));
        custom.apply(found(&[&widgets], false));
        assert_eq!(custom.error, None);
    }

    #[test]
    fn the_sidebar_draws_groups_and_matches() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut custom = CustomResources::default();
        let widgets = kind("a.test", "widgets", "v1");
        let gadgets = kind("b.test", "gadgets", "v1");
        custom.apply(found(&[&widgets, &gadgets], false));
        let mut labels = |filter: &str, page: Page| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                custom.sidebar_ui(ui, &Palette::of(true), filter, page, &[]);
            });
            output.textures_delta.clear();
            let update = output.platform_output.accesskit_update.expect("a tree");
            update
                .nodes
                .iter()
                .filter_map(|(_, node)| node.label().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let has = |labels: &[String], wanted: &str| labels.iter().any(|label| label == wanted);

        let closed = labels("", Page::Overview);
        assert!(has(&closed, "a.test") && has(&closed, "b.test"));
        assert!(!has(&closed, "WIDGETS"));
        // Opening a page, from a favorite for example, reveals it.
        let opened = labels("", Page::Resource(widgets.page));
        assert!(has(&opened, "WIDGETS") && !has(&opened, "GADGETS"));
        let searched = labels("gadg", Page::Overview);
        assert!(has(&searched, "GADGETS (b.test)") && !has(&searched, "a.test"));
    }

    #[test]
    fn a_group_closed_by_hand_opens_again_with_the_next_visit() {
        let ctx = egui::Context::default();
        let mut custom = CustomResources::default();
        let widgets = kind("a.test", "widgets", "v1");
        custom.apply(found(&[&widgets], false));
        let draw = |custom: &mut CustomResources, page: Page| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                custom.sidebar_ui(ui, &Palette::of(true), "", page, &[]);
            });
            output.textures_delta.clear();
            custom.open_groups.contains("a.test")
        };
        let page = Page::Resource(widgets.page);
        assert!(draw(&mut custom, page));
        custom.open_groups.clear();
        assert!(!draw(&mut custom, page), "stays closed on the same page");
        // The sidebar may not even draw the kinds while another page is open.
        custom.page_changed();
        custom.page_changed();
        assert!(draw(&mut custom, page));
    }

    #[test]
    fn the_editor_follows_the_version_but_keeps_edits() {
        let object = |version: &str, column: &str| {
            json!({ "apiVersion": format!("a.test/{version}"), "kind": "Widget",
                    "metadata": { "name": "web" }, "spec": { "a": column } })
        };
        let mut buffer = String::new();
        let mut loaded = LoadedYaml::load(Some(&object("v1", "x")), &mut buffer);
        // The object changes all the time; only its version matters.
        assert!(!loaded.follow(&object("v1", "y"), &mut buffer));
        assert!(buffer.contains("a.test/v1") && buffer.contains("a: x"));
        assert!(!loaded.follow(&object("v2", "y"), &mut buffer));
        assert!(buffer.contains("a.test/v2") && buffer.contains("a: y"));

        buffer.push_str("# mine\n");
        assert!(!loaded.follow(&object("v2", "z"), &mut buffer));
        assert!(loaded.follow(&object("v3", "z"), &mut buffer));
        assert!(buffer.contains("a.test/v2") && buffer.contains("# mine"));
        loaded = LoadedYaml::load(Some(&object("v3", "z")), &mut buffer);
        assert!(!loaded.follow(&object("v3", "z"), &mut buffer));
        assert!(buffer.contains("a.test/v3") && !buffer.contains("# mine"));
    }

    #[test]
    fn every_message_is_in_both_catalogs() {
        let keys = |file: &'static str| -> HashSet<&str> {
            file.lines()
                .filter_map(|line| line.split_once(" =").map(|(key, _)| key))
                .collect()
        };
        let english = keys(include_str!("../../kubecraft-l10n/locales/en/custom.ftl"));
        let french = keys(include_str!("../../kubecraft-l10n/locales/fr/custom.ftl"));
        assert_eq!(english, french);
        let code = include_str!("custom.rs");
        for word in code.split('"').filter(|word| {
            word.starts_with("custom-")
                && word.len() > 7
                && word.chars().all(|c| c.is_ascii_lowercase() || c == '-')
        }) {
            assert!(
                word == SECTION || english.contains(word),
                "no message {word}"
            );
        }
    }
}
