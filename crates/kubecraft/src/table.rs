//! The resource tables: what pods and other resources share of sorting, selection and drawing.
//!
//! Rows are filtered and sorted once, when the list, the filter or the sort changes, and the
//! result is kept as positions in the list. Frames in between only draw it.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;

use egui::accesskit::{Role, SortDirection};
use egui::{Color32, CursorIcon, Rect, Sense, WidgetInfo, pos2, vec2};
use egui_phosphor::regular as ph;
use kubecraft_core::bulk::ObjectId;
use kubecraft_core::sort::{SortColumn, SortValue, sort_order};
use kubecraft_core::{PodRow, ResourceRow};
use kubecraft_l10n::{text as t, text_with_args, text_with_args_and_numbers};

use crate::nav::Page;
use crate::theme::{Palette, text};
use crate::widgets::{self, TABLE_ROW};

/// Space left and right of the cells.
const PAD: f32 = 16.0;
/// Width of the column of checkboxes.
const CHECK: f32 = 28.0;
/// Up to this many rows are all drawn, so that screen readers find them. Of a longer list only
/// the visible rows are, with some around them for the keyboard to move to.
const DRAW_ALL: usize = 200;
const AROUND: usize = 4;

/// A row that can be selected.
pub trait Identified {
    fn id(&self) -> ObjectId;
}

impl Identified for PodRow {
    fn id(&self) -> ObjectId {
        ObjectId {
            namespace: Some(self.namespace.clone()),
            name: self.name.clone(),
            uid: self.uid.clone(),
        }
    }
}

impl Identified for ResourceRow {
    fn id(&self) -> ObjectId {
        ObjectId {
            namespace: self.namespace.clone(),
            name: self.name.clone(),
            uid: self.uid().map(str::to_owned),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Sort {
    column: SortColumn,
    descending: bool,
}

/// Where the selection was made; it does not outlive any of these.
#[derive(Clone, Debug, PartialEq)]
pub struct Scope {
    /// The context and the kubeconfig it comes from.
    pub context: Option<(String, Option<PathBuf>)>,
    pub page: Page,
    pub namespace: Option<String>,
}

/// What the rows on screen were made from.
#[derive(Clone, Debug, PartialEq)]
struct ViewKey {
    page: &'static str,
    revision: u64,
    namespace: Option<String>,
    query: String,
    sort: Option<Sort>,
}

/// The rows on screen.
#[derive(Default)]
struct View {
    key: Option<ViewKey>,
    /// Positions in the list.
    order: Vec<usize>,
    /// The objects of these rows, and whether each is selected.
    ids: Vec<ObjectId>,
    marked: Vec<bool>,
}

#[derive(Default)]
pub struct Tables {
    scope: Option<Scope>,
    /// By page, for as long as the application runs.
    sorts: HashMap<&'static str, Sort>,
    /// Counts the lists that arrived.
    revision: u64,
    view: View,
    selected: HashSet<ObjectId>,
    /// The row that Shift extends the selection from.
    anchor: Option<ObjectId>,
}

/// A selected object: its position in the list, and whether the filter hides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selected {
    pub row: usize,
    pub hidden: bool,
}

pub struct Column {
    pub key: SortColumn,
    pub heading: String,
    pub width: f32,
}

impl Column {
    pub fn new(key: SortColumn, heading: String, width: f32) -> Self {
        Self {
            key,
            heading,
            width,
        }
    }
}

/// How a table looks. The first column takes the width that the others leave.
pub struct Table<'a> {
    pub page: &'static str,
    pub columns: &'a [Column],
    pub selectable: bool,
    /// Emoji and text shown without rows.
    pub empty: (&'a str, String),
}

/// One row, as its page words it.
pub struct Row<'a> {
    /// Names the row for screen readers.
    pub label: String,
    /// Whether its details are open.
    pub open: bool,
    pub cells: Vec<(Cow<'a, str>, Color32)>,
}

impl Tables {
    /// Follows what is open, and clears the selection when that changed. Returns whether the
    /// context did.
    pub fn sync(&mut self, scope: Scope) -> bool {
        if self.scope.as_ref() == Some(&scope) {
            return false;
        }
        let context_changed = self
            .scope
            .as_ref()
            .is_some_and(|previous| previous.context != scope.context);
        self.scope = Some(scope);
        self.clear_selection();
        context_changed
    }

    /// Notes that a list changed.
    pub fn list_changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// Empties the table while its list is not there. The selection waits for the next one.
    pub fn no_list(&mut self) {
        self.view = View::default();
    }

    /// Filters and sorts `rows` if anything changed since the last call. `filter` returns the
    /// positions of the rows to show, in order; `values` what a column is sorted by.
    pub fn refresh<R: Identified>(
        &mut self,
        page: &'static str,
        rows: &[R],
        (namespace, query): (Option<&str>, &str),
        filter: impl FnOnce() -> Vec<usize>,
        values: impl FnOnce(&SortColumn) -> Option<Vec<SortValue>>,
    ) {
        let key = ViewKey {
            page,
            revision: self.revision,
            namespace: namespace.map(str::to_owned),
            query: query.to_owned(),
            sort: self.sorts.get(page).cloned(),
        };
        if self.view.key.as_ref() == Some(&key) {
            return;
        }
        let same_list = self
            .view
            .key
            .as_ref()
            .is_some_and(|old| old.page == page && old.revision == key.revision);
        if !same_list && !self.selected.is_empty() {
            let listed: HashSet<ObjectId> = rows.iter().map(Identified::id).collect();
            self.selected.retain(|id| listed.contains(id));
        }
        // Lists arrive sorted by namespace and name, which equal values keep.
        let mut order = filter();
        if let Some(sort) = &key.sort
            && let Some(values) = values(&sort.column)
        {
            sort_order(&mut order, &values, sort.descending);
        }
        self.view = View {
            ids: order
                .iter()
                .filter_map(|index| rows.get(*index))
                .map(Identified::id)
                .collect(),
            key: Some(key),
            order,
            marked: Vec::new(),
        };
        self.mark();
    }

    fn mark(&mut self) {
        self.view.marked = self
            .view
            .ids
            .iter()
            .map(|id| self.selected.contains(id))
            .collect();
    }

    /// How many rows pass the filter.
    pub fn shown(&self) -> usize {
        self.view.order.len()
    }

    pub fn selected_count(&self) -> usize {
        self.selected.len()
    }

    /// How many selected objects the filter hides.
    pub fn hidden_count(&self) -> usize {
        self.selected.len().saturating_sub(self.marked_count())
    }

    fn marked_count(&self) -> usize {
        self.view.marked.iter().filter(|marked| **marked).count()
    }

    /// The selected objects in the order of the table, then those the filter hides.
    pub fn selection<R: Identified>(&self, rows: &[R]) -> Vec<Selected> {
        // Asks each row who it is, as positions alone could belong to an older list.
        let picked = |row: usize| {
            rows.get(row)
                .is_some_and(|object| self.selected.contains(&object.id()))
        };
        let shown = self
            .view
            .order
            .iter()
            .filter(|row| picked(**row))
            .map(|row| Selected {
                row: *row,
                hidden: false,
            });
        let visible: HashSet<usize> = self.view.order.iter().copied().collect();
        let hidden = (0..rows.len())
            .filter(|row| !visible.contains(row) && picked(*row))
            .map(|row| Selected { row, hidden: true });
        shown.chain(hidden).collect()
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
        self.anchor = None;
        self.view.marked.fill(false);
    }

    /// Removes objects from the selection, such as those an action is done with.
    pub fn deselect<'a>(&mut self, ids: impl IntoIterator<Item = &'a ObjectId>) {
        for id in ids {
            self.selected.remove(id);
        }
        self.mark();
    }

    fn set(&mut self, rows: Range<usize>, selected: bool) {
        for id in self.view.ids.get(rows).unwrap_or_default() {
            if selected {
                self.selected.insert(id.clone());
            } else {
                self.selected.remove(id);
            }
        }
        self.mark();
    }

    /// Toggles the row at `index` of the table. With `range`, every row from the last toggled
    /// one to this one gets the same state.
    fn toggle(&mut self, index: usize, range: bool) {
        let (Some(id), Some(marked)) = (
            self.view.ids.get(index).cloned(),
            self.view.marked.get(index).copied(),
        ) else {
            return;
        };
        let from = self
            .anchor
            .as_ref()
            .filter(|_| range)
            .and_then(|anchor| self.view.ids.iter().position(|id| id == anchor))
            .unwrap_or(index);
        self.set(from.min(index)..from.max(index) + 1, !marked);
        self.anchor = Some(id);
    }

    /// Selects every row that passes the filter, or none of them if all were.
    fn toggle_shown(&mut self) {
        let all = self.marked_count() == self.shown();
        self.set(0..self.shown(), !all);
        self.anchor = None;
    }

    /// Ascending, then descending, then the default order.
    fn cycle_sort(&mut self, page: &'static str, column: &SortColumn) {
        let next = match self.direction(page, column) {
            None => Some(false),
            Some(false) => Some(true),
            Some(true) => None,
        };
        match next {
            Some(descending) => {
                self.sorts.insert(
                    page,
                    Sort {
                        column: column.clone(),
                        descending,
                    },
                );
            }
            None => {
                self.sorts.remove(page);
            }
        }
    }

    /// Whether `page` is sorted by `column`, and if so whether it is descending.
    fn direction(&self, page: &str, column: &SortColumn) -> Option<bool> {
        self.sorts
            .get(page)
            .filter(|sort| sort.column == *column)
            .map(|sort| sort.descending)
    }

    /// Draws the table. `row` words the row at a position of the list. Returns the position of
    /// the row to open.
    pub fn show<'a>(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        table: &Table<'_>,
        row: impl Fn(usize) -> Row<'a>,
    ) -> Option<usize> {
        let start = PAD + if table.selectable { CHECK } else { 0.0 };
        let wanted: f32 = table.columns.iter().map(|column| column.width).sum();
        let width = ui.available_width().max(start + wanted + PAD);
        let spare = width - start - wanted - PAD;
        let widths: Vec<f32> = table
            .columns
            .iter()
            .enumerate()
            .map(|(index, column)| column.width + if index == 0 { spare } else { 0.0 })
            .collect();
        let mut opened = None;
        egui::ScrollArea::both()
            .auto_shrink([false, false])
            .show_viewport(ui, |ui, viewport| {
                ui.set_min_width(width);
                ui.set_max_width(width);
                let header = widgets::table_header(ui, p, width);
                if table.selectable {
                    self.select_all_ui(ui, p, header);
                }
                self.headings_ui(ui, p, table, header, start, &widths);

                if self.view.order.is_empty() {
                    widgets::empty_state(ui, p, table.empty.0, &table.empty.1);
                    return;
                }
                let rows = self.view.order.len();
                let drawn = drawn_rows(rows, viewport.min.y - TABLE_ROW, viewport.height());
                ui.add_space(drawn.start as f32 * TABLE_ROW);
                for index in drawn.clone() {
                    let position = self.view.order[index];
                    let content = row(position);
                    let id = (&self.view.ids[index].namespace, &self.view.ids[index].name);
                    // Named after the object, so that the focus follows it when rows move.
                    let (open, toggle) = ui
                        .push_id(id, |ui| {
                            let (rect, response) = widgets::table_row(
                                ui,
                                p,
                                width,
                                index,
                                content.open,
                                &content.label,
                            );
                            let mut x = rect.left() + start;
                            for ((value, color), width) in content.cells.iter().zip(&widths) {
                                let cell = Rect::from_min_size(
                                    pos2(x, rect.top()),
                                    vec2(*width, rect.height()),
                                );
                                widgets::cell(ui, rect, cell, value, *color);
                                x += width;
                            }
                            let modifiers = ui.input(|input| input.modifiers);
                            let picking =
                                table.selectable && (modifiers.shift || modifiers.command);
                            let checked = table.selectable
                                && check_ui(
                                    ui,
                                    p,
                                    rect,
                                    Check::of(self.view.marked[index]),
                                    &text_with_args(
                                        "table-select-row",
                                        &[("name", content.label.clone())],
                                    ),
                                );
                            let clicked = response.clicked();
                            (
                                clicked && !picking,
                                (checked || (clicked && picking)).then_some(modifiers.shift),
                            )
                        })
                        .inner;
                    if open {
                        opened = Some(position);
                    }
                    if let Some(range) = toggle {
                        self.toggle(index, range);
                    }
                }
                ui.add_space((rows - drawn.end) as f32 * TABLE_ROW);
            });
        opened
    }

    fn select_all_ui(&mut self, ui: &mut egui::Ui, p: &Palette, header: Rect) {
        let (marked, shown) = (self.marked_count(), self.shown());
        if shown == 0 {
            return;
        }
        let state = match marked {
            0 => Check::Off,
            _ if marked == shown => Check::On,
            _ => Check::Partial,
        };
        let label = text_with_args_and_numbers("table-select-all", &[], &[("count", shown as i64)]);
        if check_ui(ui, p, header, state, &label) {
            self.toggle_shown();
        }
    }

    fn headings_ui(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        table: &Table<'_>,
        header: Rect,
        start: f32,
        widths: &[f32],
    ) {
        let mut x = header.left() + start;
        for (index, (column, width)) in table.columns.iter().zip(widths).enumerate() {
            let cell = Rect::from_min_size(pos2(x, header.top()), vec2(*width, header.height()));
            let direction = self.direction(table.page, &column.key);
            if heading_ui(ui, p, header, cell, (index, &column.heading), direction) {
                self.cycle_sort(table.page, &column.key);
                // The rows were sorted before this frame.
                ui.ctx().request_repaint();
            }
            x += width;
        }
    }
}

/// The rows to draw of `rows` when the list is scrolled by `top`.
fn drawn_rows(rows: usize, top: f32, height: f32) -> Range<usize> {
    if rows <= DRAW_ALL {
        return 0..rows;
    }
    let first = (top.max(0.0) / TABLE_ROW) as usize;
    let visible = (height / TABLE_ROW).ceil() as usize + 1;
    let start = first.saturating_sub(AROUND).min(rows);
    start..(first + visible + AROUND).min(rows)
}

/// One heading, which sorts its column. Returns whether it was activated.
fn heading_ui(
    ui: &mut egui::Ui,
    p: &Palette,
    header: Rect,
    cell: Rect,
    (index, heading): (usize, &str),
    descending: Option<bool>,
) -> bool {
    let response = ui
        .interact(
            cell.intersect(header),
            ui.scope_id().with(("sort", index, heading)),
            Sense::click(),
        )
        .on_hover_cursor(CursorIcon::PointingHand);
    let args = [("column", heading.to_owned())];
    let (name, hint) = match descending {
        None => (heading.to_owned(), "table-sort-ascending"),
        Some(false) => (
            text_with_args("table-sorted-ascending", &args),
            "table-sort-descending",
        ),
        Some(true) => (
            text_with_args("table-sorted-descending", &args),
            "table-sort-default",
        ),
    };
    response.widget_info(|| WidgetInfo::labeled(Role::ColumnHeader, true, &name));
    if let Some(descending) = descending {
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_sort_direction(if descending {
                SortDirection::Descending
            } else {
                SortDirection::Ascending
            });
        });
    }
    let color = if descending.is_some() || response.hovered() || response.has_focus() {
        p.text_accent
    } else {
        p.table_header_color
    };
    let mark = descending.map(|descending| {
        if descending {
            ph::CARET_DOWN
        } else {
            ph::CARET_UP
        }
    });
    const MARK: f32 = 16.0;
    let mut label = cell.with_max_x(cell.right() - 6.0);
    if let Some(mark) = mark {
        let width = ui
            .painter()
            .layout_no_wrap(heading.to_owned(), widgets::font(text::DENSE), color)
            .size()
            .x;
        // Next to the heading, or over the end of one that does not fit.
        label.max.x = (cell.left() + width).min(label.right() - MARK);
        let place = Rect::from_min_max(
            pos2(label.right() + 3.0, cell.top()),
            pos2(label.right() + MARK, cell.bottom()),
        );
        widgets::cell(ui, header, place, mark, color);
    }
    widgets::cell(ui, header, label, heading, color);
    widgets::focus_ring(ui, p, &response, cell.expand2(vec2(4.0, -3.0)));
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    response.on_hover_text(t(hint)).clicked()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    Off,
    On,
    Partial,
}

impl Check {
    fn of(on: bool) -> Self {
        if on { Self::On } else { Self::Off }
    }
}

/// The checkbox at the start of `row`. Returns whether it was activated.
fn check_ui(ui: &mut egui::Ui, p: &Palette, row: Rect, state: Check, label: &str) -> bool {
    let target = Rect::from_min_size(row.left_top(), vec2(PAD + CHECK - 6.0, row.height()));
    let response = ui
        .interact(target, ui.scope_id().with("check"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    response.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, state != Check::Off, label));
    if state == Check::Partial {
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_toggled(egui::accesskit::Toggled::Mixed);
        });
    }
    let (mark, color) = match state {
        Check::Off => (ph::SQUARE, p.text_secondary),
        Check::On => (ph::CHECK_SQUARE, p.primary),
        Check::Partial => (ph::MINUS_SQUARE, p.primary),
    };
    let color = if response.hovered() {
        p.text_accent
    } else {
        color
    };
    ui.painter().text(
        pos2(row.left() + PAD, row.center().y),
        egui::Align2::LEFT_CENTER,
        mark,
        widgets::font(text::TITLE),
        color,
    );
    widgets::focus_ring(ui, p, &response, target.shrink(3.0));
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    response.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubecraft_core::DetailLabel;

    const PAGE: &str = "nav-pods";

    fn pod(name: &str, uid: &str, restarts: i32) -> PodRow {
        PodRow {
            name: name.to_owned(),
            namespace: "shop".to_owned(),
            uid: Some(uid.to_owned()),
            phase: "Running".to_owned(),
            ready: "1/1".to_owned(),
            restarts,
            node: String::new(),
            age: String::new(),
            created: None,
            ports: Vec::new(),
            containers: Vec::new(),
            default_container: None,
        }
    }

    fn pods() -> Vec<PodRow> {
        vec![
            pod("a", "1", 10),
            pod("b", "2", 9),
            pod("c", "3", 9),
            pod("d", "4", 0),
        ]
    }

    fn refresh(tables: &mut Tables, pods: &[PodRow], query: &str) {
        tables.refresh(
            PAGE,
            pods,
            (None, query),
            || {
                (0..pods.len())
                    .filter(|index| query.is_empty() || query.contains(&pods[*index].name))
                    .collect()
            },
            |column| kubecraft_core::sort::pod_values(pods, column),
        );
    }

    fn names(tables: &Tables) -> String {
        tables.view.ids.iter().map(|id| id.name.as_str()).collect()
    }

    fn selected(tables: &Tables, pods: &[PodRow]) -> String {
        tables
            .selection(pods)
            .iter()
            .map(|selected| {
                let name = &pods[selected.row].name;
                if selected.hidden {
                    name.to_uppercase()
                } else {
                    name.clone()
                }
            })
            .collect()
    }

    fn restarts() -> SortColumn {
        SortColumn::Kind(DetailLabel::Key("pod-restarts"))
    }

    fn scope(page: Page) -> Scope {
        Scope {
            context: Some(("test".to_owned(), None)),
            page,
            namespace: None,
        }
    }

    #[test]
    fn a_heading_cycles_through_both_directions_and_the_default_order() {
        let pods = pods();
        let mut tables = Tables::default();
        let mut seen = Vec::new();
        for _ in 0..4 {
            refresh(&mut tables, &pods, "");
            seen.push(names(&tables));
            tables.cycle_sort(PAGE, &restarts());
        }
        // Equal values stay in the order of their names, both ways.
        assert_eq!(seen, ["abcd", "dbca", "abcd", "abcd"]);
        // Another column starts again, and other pages keep their own sort.
        tables.cycle_sort(PAGE, &SortColumn::Name);
        assert_eq!(tables.direction(PAGE, &SortColumn::Name), Some(false));
        assert_eq!(tables.direction(PAGE, &restarts()), None);
        assert_eq!(tables.direction("nav-jobs", &SortColumn::Name), None);
    }

    #[test]
    fn rows_are_only_sorted_again_after_a_change() {
        let pods = pods();
        let mut tables = Tables::default();
        tables.cycle_sort(PAGE, &restarts());
        refresh(&mut tables, &pods, "");
        tables.refresh(
            PAGE,
            &pods,
            (None, ""),
            || panic!("filtered again"),
            |_| panic!("sorted again"),
        );
        tables.list_changed();
        let mut sorted = false;
        tables.refresh(
            PAGE,
            &pods,
            (None, ""),
            || vec![0],
            |_| {
                sorted = true;
                None
            },
        );
        assert!(sorted);
        // A column that is gone leaves the default order.
        assert_eq!(names(&tables), "a");
    }

    #[test]
    fn the_selection_follows_objects_through_updates() {
        let mut pods = pods();
        let mut tables = Tables::default();
        refresh(&mut tables, &pods, "");
        tables.toggle_shown();
        assert_eq!(selected(&tables, &pods), "abcd");
        // `a` is deleted, `b` recreated under its name, and a pod appears before the others.
        pods.remove(0);
        pods[0].uid = Some("20".to_owned());
        pods.insert(0, pod("0", "5", 1));
        tables.list_changed();
        refresh(&mut tables, &pods, "");
        assert_eq!(selected(&tables, &pods), "cd");
        // Loading the list again does not lose it either.
        tables.no_list();
        assert_eq!(tables.shown(), 0);
        refresh(&mut tables, &pods, "");
        assert_eq!(selected(&tables, &pods), "cd");
    }

    #[test]
    fn a_list_that_changed_unnoticed_never_yields_an_object_that_was_not_picked() {
        let mut pods = pods();
        let mut tables = Tables::default();
        refresh(&mut tables, &pods, "");
        tables.toggle(1, false);
        // Without `list_changed`, the position of `b` now belongs to `c`.
        pods.remove(0);
        assert_eq!(selected(&tables, &pods), "b");
        pods.remove(0);
        assert_eq!(selected(&tables, &pods), "");
    }

    #[test]
    fn select_all_and_ranges_only_touch_the_rows_shown() {
        let pods = pods();
        let mut tables = Tables::default();
        refresh(&mut tables, &pods, "");
        tables.toggle(0, false);
        refresh(&mut tables, &pods, "bd");
        assert_eq!(tables.hidden_count(), 1);
        tables.toggle_shown();
        assert_eq!(selected(&tables, &pods), "bdA");
        tables.toggle_shown();
        assert_eq!(selected(&tables, &pods), "A");

        refresh(&mut tables, &pods, "");
        tables.clear_selection();
        // In the order on screen: d b c a.
        tables.cycle_sort(PAGE, &restarts());
        refresh(&mut tables, &pods, "");
        tables.toggle(2, false);
        tables.toggle(0, true);
        assert_eq!(selected(&tables, &pods), "dbc");
        tables.toggle(1, true);
        assert_eq!(selected(&tables, &pods), "c");
        // The anchor is hidden, so only the row itself changes.
        refresh(&mut tables, &pods, "ac");
        tables.toggle(1, true);
        assert_eq!(selected(&tables, &pods), "ca");
    }

    #[test]
    fn the_selection_ends_with_its_context_page_and_namespace() {
        let pods = pods();
        let mut tables = Tables::default();
        let page = Page::Resource(PAGE);
        tables.sync(scope(page));
        let changes = [
            (scope(Page::Overview), false),
            (
                Scope {
                    namespace: Some("shop".to_owned()),
                    ..scope(page)
                },
                false,
            ),
            (
                Scope {
                    context: Some(("test".to_owned(), Some("other".into()))),
                    ..scope(page)
                },
                true,
            ),
        ];
        for (next, context_changed) in changes {
            tables.sync(scope(page));
            refresh(&mut tables, &pods, "");
            tables.toggle(0, false);
            assert!(!tables.sync(scope(page)));
            assert_eq!(tables.selected_count(), 1);
            assert_eq!(tables.sync(next), context_changed);
            assert_eq!(tables.selected_count(), 0);
        }
    }

    #[test]
    fn long_lists_only_draw_what_is_near() {
        assert_eq!(drawn_rows(DRAW_ALL, 0.0, 320.0), 0..DRAW_ALL);
        assert_eq!(drawn_rows(5_000, -TABLE_ROW, 320.0), 0..15);
        assert_eq!(drawn_rows(5_000, 100.0 * TABLE_ROW, 320.0), 96..115);
        assert_eq!(drawn_rows(5_000, 1e9, 320.0), 5_000..5_000);
    }

    /// Draws the pods with these events and returns the accessible names with their state.
    fn frame(
        ctx: &egui::Context,
        tables: &mut Tables,
        pods: &[PodRow],
        events: Vec<egui::Event>,
        modifiers: egui::Modifiers,
    ) -> Vec<(egui::accesskit::NodeId, String, Option<SortDirection>)> {
        refresh(tables, pods, "");
        let columns = [
            Column::new(SortColumn::Name, "Name".to_owned(), 160.0),
            Column::new(restarts(), "Restarts".to_owned(), 80.0),
        ];
        let input = egui::RawInput {
            events: std::iter::once(egui::Event::ModifiersChanged(modifiers))
                .chain(events)
                .collect(),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            tables.show(
                ui,
                &Palette::of(true),
                &Table {
                    page: PAGE,
                    columns: &columns,
                    selectable: true,
                    empty: ("🔍", String::new()),
                },
                |index| Row {
                    label: pods[index].name.clone(),
                    open: false,
                    cells: Vec::new(),
                },
            );
        });
        output.textures_delta.clear();
        output
            .platform_output
            .accesskit_update
            .map(|update| {
                update
                    .nodes
                    .iter()
                    .filter_map(|(id, node)| {
                        Some((*id, node.label()?.to_owned(), node.sort_direction()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Focuses the control called `name` and presses Space.
    fn press(
        ctx: &egui::Context,
        tables: &mut Tables,
        pods: &[PodRow],
        name: &str,
        modifiers: egui::Modifiers,
    ) {
        let nodes = frame(ctx, tables, pods, Vec::new(), egui::Modifiers::NONE);
        let (id, ..) = nodes
            .iter()
            .find(|(_, label, _)| label == name)
            .unwrap_or_else(|| panic!("{name} is missing from {nodes:?}"));
        let focus = egui::Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
            action: egui::accesskit::Action::Focus,
            target_tree: egui::accesskit::TreeId::ROOT,
            target_node: *id,
            data: None,
        });
        frame(ctx, tables, pods, vec![focus], egui::Modifiers::NONE);
        let space = egui::Event::Key {
            key: egui::Key::Space,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        frame(ctx, tables, pods, vec![space], modifiers);
    }

    #[test]
    fn headings_and_checkboxes_work_from_the_keyboard_and_say_their_state() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let pods = pods();
        let mut tables = Tables::default();
        let none = egui::Modifiers::NONE;
        press(&ctx, &mut tables, &pods, "Restarts", none);
        let nodes = frame(&ctx, &mut tables, &pods, Vec::new(), none);
        let sorted = text_with_args(
            "table-sorted-ascending",
            &[("column", "Restarts".to_owned())],
        );
        assert!(
            nodes.iter().any(|(_, label, direction)| *label == sorted
                && *direction == Some(SortDirection::Ascending)),
            "{nodes:?}"
        );
        assert_eq!(names(&tables), "dbca");

        let select = |name: &str| text_with_args("table-select-row", &[("name", name.to_owned())]);
        press(&ctx, &mut tables, &pods, &select("d"), none);
        press(
            &ctx,
            &mut tables,
            &pods,
            &select("c"),
            egui::Modifiers::SHIFT,
        );
        assert_eq!(selected(&tables, &pods), "dbc");
    }
}
