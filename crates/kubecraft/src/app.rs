//! Kubecraft's main window, reproducing the Freelens workspace layout: top navigation
//! bar, cluster sidebar, resource pages, details drawer, bottom dock and status bar.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};

use egui::{
    Align, Align2, Color32, CursorIcon, FontFamily, FontId, Frame, Layout, Margin, Rect, RichText,
    Sense, Stroke, pos2, vec2,
};
use egui_phosphor::regular as ph;
use kubecraft_core::{ContextInfo, Inventory, PodRow};

use crate::nav::{Page, section_for_page, sections};
use crate::theme::{self, Palette};

fn t(key: &str) -> String {
    kubecraft_l10n::text(key)
}

/// Options passed from the command line.
pub struct StartOptions {
    pub kubeconfig_path: Option<PathBuf>,
    pub language: Option<String>,
    pub page: Option<String>,
    pub dark: bool,
}

impl Default for StartOptions {
    fn default() -> Self {
        Self {
            kubeconfig_path: None,
            language: None,
            page: None,
            dark: true,
        }
    }
}

enum WorkerEvent {
    Loaded { context: String, pods: Vec<PodRow> },
    Failed { context: String, message: String },
}

enum LoadState {
    Idle,
    Loading,
    Ready(Vec<PodRow>),
    Failed(String),
}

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

type PodKey = (String, String);

pub struct KubecraftApp {
    runtime: Option<tokio::runtime::Runtime>,
    runtime_error: Option<String>,
    tx: Sender<WorkerEvent>,
    rx: Receiver<WorkerEvent>,
    kubeconfig_path: Option<PathBuf>,
    inventory: Inventory,
    inventory_error: Option<String>,
    selected: Option<String>,
    connection: LoadState,
    page: Page,
    expanded: HashSet<String>,
    sidebar_filter: String,
    pod_filter: String,
    namespace_filter: Option<String>,
    selected_pod: Option<PodKey>,
    dark: bool,
    cluster_menu_open: bool,
    dock: DockState,
}

impl KubecraftApp {
    pub fn new(cc: &eframe::CreationContext<'_>, options: StartOptions) -> Self {
        let mut fonts = egui::FontDefinitions::default();
        egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
        cc.egui_ctx.set_fonts(fonts);
        theme::apply(&cc.egui_ctx, options.dark);

        let (inventory, inventory_error) = match &options.kubeconfig_path {
            Some(path) => kubecraft_core::load_inventory_from(path),
            None => kubecraft_core::load_inventory(),
        }
        .map_or_else(
            |error| (Inventory::default(), Some(error.to_string())),
            |inventory| (inventory, None),
        );
        let selected = inventory.current_context.clone().or_else(|| {
            inventory
                .contexts
                .first()
                .map(|context| context.name.clone())
        });
        let (tx, rx) = mpsc::channel();
        let (runtime, runtime_error) = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => (Some(runtime), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let page = match options.page.as_deref() {
            Some("welcome") => Page::Welcome,
            Some("pods") if selected.is_some() => Page::Resource("nav-pods"),
            Some("overview") if selected.is_some() => Page::Overview,
            _ if selected.is_some() => Page::Overview,
            _ => Page::Welcome,
        };
        let mut expanded = HashSet::new();
        expanded.insert("workloads".to_owned());
        let mut app = Self {
            runtime,
            runtime_error,
            tx,
            rx,
            kubeconfig_path: options.kubeconfig_path,
            inventory,
            inventory_error,
            selected,
            connection: LoadState::Idle,
            page,
            expanded,
            sidebar_filter: String::new(),
            pod_filter: String::new(),
            namespace_filter: None,
            selected_pod: None,
            dark: options.dark,
            cluster_menu_open: false,
            dock: DockState::default(),
        };
        if app.selected.is_some() {
            app.start_load(&cc.egui_ctx);
        }
        app
    }

    fn reload_inventory(&mut self) {
        let result = match &self.kubeconfig_path {
            Some(path) => kubecraft_core::load_inventory_from(path),
            None => kubecraft_core::load_inventory(),
        };
        match result {
            Ok(inventory) => {
                self.inventory = inventory;
                self.inventory_error = None;
                let still_valid = self
                    .selected
                    .as_deref()
                    .is_some_and(|name| self.inventory.context(name).is_some());
                if !still_valid {
                    self.selected = self
                        .inventory
                        .current_context
                        .clone()
                        .or_else(|| self.inventory.contexts.first().map(|c| c.name.clone()));
                }
            }
            Err(error) => self.inventory_error = Some(error.to_string()),
        }
    }

    fn open_context(&mut self, ctx: &egui::Context, name: String) {
        self.cluster_menu_open = false;
        let already_ready = self.selected.as_deref() == Some(name.as_str())
            && matches!(self.connection, LoadState::Ready(_));
        if already_ready {
            self.page = Page::Overview;
            self.selected_pod = None;
            return;
        }
        self.selected = Some(name);
        self.connection = LoadState::Idle;
        self.selected_pod = None;
        self.namespace_filter = None;
        self.pod_filter.clear();
        self.page = Page::Overview;
        self.start_load(ctx);
    }

    fn start_load(&mut self, ctx: &egui::Context) {
        let Some(context) = self.selected.clone() else {
            return;
        };
        let Some(runtime) = self.runtime.as_ref() else {
            return;
        };
        let tx = self.tx.clone();
        let path = self.kubeconfig_path.clone();
        let repaint = ctx.clone();
        self.connection = LoadState::Loading;
        runtime.spawn(async move {
            let result = match path.as_deref() {
                Some(path) => kubecraft_core::fetch_pods_from(path, &context).await,
                None => kubecraft_core::fetch_pods(&context).await,
            };
            let event = match result {
                Ok(pods) => WorkerEvent::Loaded { context, pods },
                Err(error) => WorkerEvent::Failed {
                    context,
                    message: error.to_string(),
                },
            };
            let _ = tx.send(event);
            repaint.request_repaint();
        });
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                WorkerEvent::Loaded { context, pods } => {
                    if self.selected.as_deref() == Some(context.as_str()) {
                        if let Some((namespace, name)) = &self.selected_pod
                            && !pods
                                .iter()
                                .any(|pod| &pod.namespace == namespace && &pod.name == name)
                        {
                            self.selected_pod = None;
                        }
                        if let Some(namespace) = &self.namespace_filter
                            && !pods.iter().any(|pod| &pod.namespace == namespace)
                        {
                            self.namespace_filter = None;
                        }
                        self.connection = LoadState::Ready(pods);
                    }
                }
                WorkerEvent::Failed { context, message } => {
                    if self.selected.as_deref() == Some(context.as_str()) {
                        self.connection = LoadState::Failed(message);
                        self.selected_pod = None;
                    }
                }
            }
        }
    }

    fn open_page(&mut self, page: Page) {
        if self.page != page {
            self.selected_pod = None;
        }
        self.page = page;
        if let Some(section) = section_for_page(page) {
            self.expanded.insert(section.to_owned());
        }
        self.cluster_menu_open = false;
    }

    fn selected_context(&self) -> Option<&ContextInfo> {
        self.selected
            .as_deref()
            .and_then(|name| self.inventory.context(name))
    }

    // ---------------------------------------------------------------- top bar

    fn top_bar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let mut navigate = None;
        let mut toggle_theme = false;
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
            let _ = icon_button(ui, p, ph::ARROW_LEFT, &t("back-tooltip"), false, false);
            let _ = icon_button(ui, p, ph::ARROW_RIGHT, &t("forward-tooltip"), false, false);
            if let Some(error) = &self.runtime_error {
                ui.label(RichText::new(error).size(12.0).color(p.color_soft_error));
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let icon = if self.dark { ph::SUN } else { ph::MOON };
                let label = if self.dark {
                    t("theme-light")
                } else {
                    t("theme-dark")
                };
                if icon_button(ui, p, icon, &label, true, false).clicked() {
                    toggle_theme = true;
                }
            });
        });
        if let Some(page) = navigate {
            self.open_page(page);
        }
        if toggle_theme {
            self.dark = !self.dark;
            theme::apply(ui.ctx(), self.dark);
        }
    }

    // ------------------------------------------------------------- status bar

    fn status_bar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let (icon, status_key) = match &self.connection {
            LoadState::Idle => (ph::CIRCLE, "status-idle"),
            LoadState::Loading => (ph::CIRCLE, "status-loading"),
            LoadState::Ready(_) => (ph::CHECK_CIRCLE, "status-ready"),
            LoadState::Failed(_) => (ph::WARNING, "status-failed"),
        };
        ui.horizontal_centered(|ui| {
            ui.label(
                RichText::new(format!("{icon}  {}", t(status_key)))
                    .size(12.0)
                    .color(p.text_on_primary),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let right = match &self.selected {
                    Some(name) if self.page != Page::Welcome => {
                        format!("{}  •  {name}", t("app-version"))
                    }
                    _ => t("app-version"),
                };
                ui.label(RichText::new(right).size(12.0).color(p.text_on_primary));
            });
        });
    }

    // ---------------------------------------------------------------- sidebar

    fn sidebar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let name = self.selected.clone().unwrap_or_else(|| t("app-title"));
        let (header_response, header_rect) = cluster_header(ui, p, &name);
        if header_response.clicked() {
            self.cluster_menu_open = !self.cluster_menu_open;
        }
        if self.cluster_menu_open {
            self.cluster_menu(ui, p, header_rect);
        }

        sidebar_search(ui, p, &mut self.sidebar_filter);

        let filter = self.sidebar_filter.trim().to_lowercase();
        let sections = sections();
        let mut clicked_page = None;
        let mut toggled_section = None;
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
                        let response =
                            nav_row(ui, p, Some(section.icon), &title, active, false, 0.0, None);
                        if response.clicked()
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
                    if !filter.is_empty() && !title_matches && matching_children.is_empty() {
                        continue;
                    }
                    let expanded = if filter.is_empty() {
                        self.expanded.contains(section.id)
                    } else {
                        true
                    };
                    let response = nav_row(
                        ui,
                        p,
                        Some(section.icon),
                        &title,
                        false,
                        true,
                        0.0,
                        Some(expanded),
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
                            let response =
                                nav_row(ui, p, None, &t(item.title_key), active, false, 8.0, None);
                            if response.clicked() {
                                clicked_page = Some(item.page);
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
        if let Some(page) = clicked_page {
            self.open_page(page);
        }
    }

    fn cluster_menu(&mut self, ui: &mut egui::Ui, p: &Palette, header_rect: Rect) {
        let contexts = self.inventory.contexts.clone();
        let selected = self.selected.clone();
        let mut chosen = None;
        let mut refresh = false;
        let menu_pos = pos2(header_rect.left(), header_rect.bottom() + 2.0);
        let area = egui::Area::new(egui::Id::unique("cluster-menu"))
            .order(egui::Order::Foreground)
            .fixed_pos(menu_pos)
            .show(ui.ctx(), |ui| {
                Frame::new()
                    .fill(p.cluster_menu_bg)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(3.0)
                    .inner_margin(6)
                    .show(ui, |ui| {
                        ui.set_width(250.0);
                        ui.label(
                            RichText::new(t("cluster-menu-contexts"))
                                .size(11.0)
                                .color(p.text_primary),
                        );
                        ui.add_space(4.0);
                        if let Some(error) = &self.inventory_error {
                            ui.label(RichText::new(error).size(12.0).color(p.color_soft_error));
                        }
                        for context in &contexts {
                            let active = selected.as_deref() == Some(context.name.as_str());
                            if menu_item(
                                ui,
                                p,
                                ph::CUBE,
                                &context.name,
                                Some(context.server.as_deref().unwrap_or(&context.cluster)),
                                active,
                            )
                            .clicked()
                            {
                                chosen = Some(context.name.clone());
                            }
                        }
                        ui.add_space(4.0);
                        ui.separator();
                        if menu_item(
                            ui,
                            p,
                            ph::ARROW_CLOCKWISE,
                            &t("cluster-menu-refresh"),
                            None,
                            false,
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
        if let Some(name) = chosen {
            self.open_context(ui.ctx(), name);
        } else if refresh {
            self.cluster_menu_open = false;
            self.reload_inventory();
        }
    }

    // ------------------------------------------------------------- main pages

    fn page_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        match self.page {
            Page::Welcome => self.welcome_ui(ui, p),
            Page::Overview => self.overview_ui(ui, p),
            Page::Resource("nav-pods") => self.pods_page_ui(ui, p),
            Page::Resource(title_key) => self.placeholder_ui(ui, p, title_key),
        }
    }

    fn welcome_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let contexts = self.inventory.contexts.clone();
        let inventory_error = self.inventory_error.clone();
        let mut opened = None;
        let mut refresh = false;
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
                    ph::CUBE,
                    FontId::new(54.0, FontFamily::Proportional),
                    p.primary,
                );
                ui.add_space(14.0);
                ui.label(
                    RichText::new(t("welcome-title"))
                        .size(24.0)
                        .strong()
                        .color(p.text_accent),
                );
                ui.add_space(8.0);
                ui.allocate_ui_with_layout(
                    vec2(460.0, 0.0),
                    Layout::top_down(Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new(t("welcome-body"))
                                .size(14.0)
                                .color(p.text_secondary),
                        );
                    },
                );
                ui.add_space(22.0);
                if let Some(error) = inventory_error {
                    ui.label(RichText::new(t("welcome-kubeconfig-error")).color(p.color_error));
                    ui.label(RichText::new(error).size(12.0).color(p.text_primary));
                } else if contexts.is_empty() {
                    ui.label(RichText::new(t("welcome-no-contexts")).color(p.text_primary));
                } else {
                    ui.allocate_ui_with_layout(
                        vec2(480.0, 0.0),
                        Layout::top_down(Align::LEFT),
                        |ui| {
                            for context in &contexts {
                                if welcome_context_row(ui, p, context).clicked() {
                                    opened = Some(context.name.clone());
                                }
                                ui.add_space(7.0);
                            }
                        },
                    );
                }
                ui.add_space(10.0);
                if ui.button(t("refresh-contexts")).clicked() {
                    refresh = true;
                }
            });
        });
        if let Some(name) = opened {
            self.open_context(ui.ctx(), name);
        } else if refresh {
            self.reload_inventory();
        }
    }

    fn overview_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let mut start = false;
        let mut open_pods = false;
        Frame::new()
            .fill(p.main_bg)
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                ui.label(
                    RichText::new(t("overview-title"))
                        .size(20.0)
                        .strong()
                        .color(p.text_accent),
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
                            context
                                .namespace
                                .clone()
                                .unwrap_or_else(|| "All".to_owned()),
                        ),
                    ];
                    info_strip(ui, p, &facts);
                }
                ui.add_space(16.0);

                let failure = match &self.connection {
                    LoadState::Failed(message) => Some(message.clone()),
                    _ => None,
                };
                if let Some(message) = failure {
                    Frame::new()
                        .fill(p.content_bg)
                        .corner_radius(4.0)
                        .inner_margin(16)
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(t("error-title"))
                                    .strong()
                                    .color(p.color_soft_error),
                            );
                            ui.label(RichText::new(message).color(p.text_primary));
                            ui.add_space(8.0);
                            if ui.button(t("retry")).clicked() {
                                start = true;
                            }
                        });
                } else if matches!(self.connection, LoadState::Loading) {
                    Frame::new()
                        .fill(p.content_bg)
                        .corner_radius(4.0)
                        .inner_margin(32)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new(t("connecting")).color(p.text_primary));
                            });
                        });
                } else if matches!(self.connection, LoadState::Idle) {
                    Frame::new()
                        .fill(p.content_bg)
                        .corner_radius(4.0)
                        .inner_margin(16)
                        .show(ui, |ui| {
                            ui.label(RichText::new(t("pods-idle-hint")).color(p.text_primary));
                            ui.add_space(8.0);
                            if ui.button(t("connect-load-pods")).clicked() {
                                start = true;
                            }
                        });
                } else if self.overview_cards(ui, p) {
                    open_pods = true;
                }
            });
        if open_pods {
            self.open_page(Page::Resource("nav-pods"));
        }
        if start {
            self.start_load(ui.ctx());
        }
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
            card(ui, p, width, &t("overview-pods-card"), |ui| {
                ui.label(
                    RichText::new(total.to_string())
                        .size(28.0)
                        .strong()
                        .color(p.text_accent),
                );
                ui.add_space(4.0);
                for (label_key, count, color) in [
                    ("overview-running", running, p.color_success),
                    ("overview-pending", pending, p.color_warning),
                    ("overview-failed", failed, p.color_error),
                    ("overview-other", other, p.text_primary),
                ] {
                    ui.horizontal(|ui| {
                        let (dot, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 4.0, color);
                        ui.label(
                            RichText::new(format!("{} {count}", t(label_key)))
                                .size(13.0)
                                .color(p.text_primary),
                        );
                    });
                }
            });
            card(ui, p, width, &t("overview-namespaces-card"), |ui| {
                ui.label(
                    RichText::new(namespaces.len().to_string())
                        .size(28.0)
                        .strong()
                        .color(p.text_accent),
                );
                ui.add_space(4.0);
                if namespaces.is_empty() {
                    ui.label(RichText::new(t("no-value")).color(p.text_primary));
                } else {
                    for namespace in namespaces.iter().take(4) {
                        ui.label(RichText::new(*namespace).size(13.0).color(p.text_primary));
                    }
                }
            });
            let context = self.selected_context();
            card(ui, p, width, &t("overview-cluster-card"), |ui| {
                if let Some(context) = context {
                    ui.label(
                        RichText::new(context.name.as_str())
                            .size(18.0)
                            .strong()
                            .color(p.text_accent),
                    );
                    ui.label(
                        RichText::new(context.server.as_deref().unwrap_or("—"))
                            .size(13.0)
                            .color(p.text_primary),
                    );
                    ui.label(
                        RichText::new(format!("{}: {}", t("cluster-label"), context.cluster))
                            .size(13.0)
                            .color(p.text_secondary),
                    );
                }
                ui.add_space(8.0);
                if ui.button(t("overview-view-pods")).clicked() {
                    open_pods = true;
                }
            });
        });

        ui.add_space(16.0);
        Frame::new()
            .fill(p.content_bg)
            .corner_radius(4.0)
            .inner_margin(16)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new(t("overview-failing-pods"))
                        .size(14.0)
                        .strong()
                        .color(p.text_accent),
                );
                ui.add_space(6.0);
                let attention: Vec<&PodRow> = pods
                    .iter()
                    .filter(|pod| pod.phase != "Running" && pod.phase != "Succeeded")
                    .take(6)
                    .collect();
                if attention.is_empty() {
                    ui.label(RichText::new(t("overview-no-issues")).color(p.text_primary));
                } else {
                    for pod in attention {
                        ui.horizontal(|ui| {
                            let color = p.phase_color(&pod.phase);
                            let (dot, _) = ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                            ui.painter().circle_filled(dot.center(), 4.0, color);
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

    fn pods_page_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let mut start = false;
        Frame::new()
            .fill(p.main_bg)
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                Frame::new()
                    .fill(p.content_bg)
                    .corner_radius(3.0)
                    .inner_margin(Margin::same(0))
                    .show(ui, |ui| {
                        ui.set_min_size(ui.available_size());
                        self.pods_toolbar(ui, p);

                        let failure = match &self.connection {
                            LoadState::Failed(message) => Some(message.clone()),
                            _ => None,
                        };
                        if let Some(message) = failure {
                            Frame::new().inner_margin(16).show(ui, |ui| {
                                ui.label(
                                    RichText::new(t("error-title"))
                                        .strong()
                                        .color(p.color_soft_error),
                                );
                                ui.label(RichText::new(message).color(p.text_primary));
                                ui.add_space(8.0);
                                if ui.button(t("retry")).clicked() {
                                    start = true;
                                }
                            });
                        } else if matches!(self.connection, LoadState::Loading) {
                            Frame::new().inner_margin(32).show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        RichText::new(t("loading-pods")).color(p.text_primary),
                                    );
                                });
                            });
                        } else if matches!(self.connection, LoadState::Idle) {
                            Frame::new().inner_margin(16).show(ui, |ui| {
                                ui.label(RichText::new(t("pods-idle-hint")).color(p.text_primary));
                                ui.add_space(8.0);
                                if ui.button(t("connect-load-pods")).clicked() {
                                    start = true;
                                }
                            });
                        } else {
                            let clicked = {
                                let LoadState::Ready(pods) = &self.connection else {
                                    return;
                                };
                                let filtered = filtered_pods(
                                    pods,
                                    self.namespace_filter.as_deref(),
                                    &self.pod_filter,
                                );
                                pods_table(ui, p, &filtered, self.selected_pod.as_ref())
                            };
                            if clicked.is_some() {
                                self.selected_pod = clicked;
                            }
                        }
                    });
            });
        if start {
            self.start_load(ui.ctx());
        }
    }

    fn pods_toolbar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let namespaces = self.available_namespaces();
        let count = match &self.connection {
            LoadState::Ready(pods) => {
                filtered_pods(pods, self.namespace_filter.as_deref(), &self.pod_filter).len()
            }
            _ => 0,
        };
        Frame::new()
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let current = self
                        .namespace_filter
                        .clone()
                        .unwrap_or_else(|| t("all-namespaces"));
                    ui.menu_button(format!("{current}  {}", ph::CARET_DOWN), |ui| {
                        ui.set_min_width(200.0);
                        if ui.button(t("all-namespaces")).clicked() {
                            self.namespace_filter = None;
                            ui.close();
                        }
                        for namespace in &namespaces {
                            if ui.button(namespace).clicked() {
                                self.namespace_filter = Some(namespace.clone());
                                ui.close();
                            }
                        }
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        Frame::new()
                            .fill(p.input_bg)
                            .stroke(Stroke::new(1.0, p.input_border))
                            .corner_radius(3.0)
                            .inner_margin(Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(ph::MAGNIFYING_GLASS)
                                            .size(14.0)
                                            .color(p.text_primary),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.pod_filter)
                                            .frame(Frame::NONE)
                                            .desired_width(220.0)
                                            .hint_text(t("search-pods-placeholder")),
                                    );
                                });
                            });
                        ui.label(
                            RichText::new(format!("{count} {}", t("items-label")))
                                .size(12.0)
                                .color(p.text_primary),
                        );
                    });
                });
            });
    }

    fn available_namespaces(&self) -> Vec<String> {
        let LoadState::Ready(pods) = &self.connection else {
            return Vec::new();
        };
        let mut namespaces: Vec<String> = pods.iter().map(|pod| pod.namespace.clone()).collect();
        namespaces.sort();
        namespaces.dedup();
        namespaces
    }

    fn placeholder_ui(&mut self, ui: &mut egui::Ui, p: &Palette, title_key: &str) {
        Frame::new()
            .fill(p.main_bg)
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                Frame::new()
                    .fill(p.content_bg)
                    .corner_radius(3.0)
                    .inner_margin(16)
                    .show(ui, |ui| {
                        ui.set_min_size(ui.available_size());
                        ui.label(
                            RichText::new(t(title_key))
                                .size(18.0)
                                .strong()
                                .color(p.text_accent),
                        );
                        ui.add_space(12.0);
                        ui.separator();
                        ui.add_space(40.0);
                        ui.vertical_centered(|ui| {
                            let (icon_rect, _) =
                                ui.allocate_exact_size(vec2(72.0, 72.0), Sense::hover());
                            ui.painter()
                                .circle_filled(icon_rect.center(), 34.0, p.layout_bg);
                            ui.painter().text(
                                icon_rect.center(),
                                Align2::CENTER_CENTER,
                                ph::CUBE,
                                FontId::new(28.0, FontFamily::Proportional),
                                p.primary,
                            );
                            ui.add_space(14.0);
                            ui.label(
                                RichText::new(t("not-implemented-title"))
                                    .size(18.0)
                                    .strong()
                                    .color(p.text_accent),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(t("not-implemented-body")).color(p.text_primary),
                            );
                        });
                    });
            });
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
        Frame::new()
            .fill(p.content_bg)
            .inner_margin(Margin::same(0))
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                Frame::new()
                    .inner_margin(Margin::symmetric(16, 12))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(ph::CUBE).size(20.0).color(p.primary));
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(selected.1.as_str())
                                        .strong()
                                        .color(p.text_accent),
                                );
                                ui.label(
                                    RichText::new(format!("{} · {}", t("pod-name"), selected.0))
                                        .size(11.0)
                                        .color(p.text_primary),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .add(
                                        egui::Button::new(RichText::new(ph::X).size(16.0))
                                            .frame(false),
                                    )
                                    .on_hover_text(t("close-details"))
                                    .clicked()
                                {
                                    close = true;
                                }
                                ui.label(
                                    RichText::new(t("logs-action"))
                                        .size(12.0)
                                        .color(p.color_info),
                                );
                                ui.label(
                                    RichText::new(t("edit-resource"))
                                        .size(12.0)
                                        .color(p.color_info),
                                );
                            });
                        });
                    });
                Frame::new()
                    .fill(p.layout_tabs_bg)
                    .inner_margin(Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(t("pod-details"))
                                .size(13.0)
                                .strong()
                                .color(p.text_accent),
                        );
                    });
                egui::ScrollArea::vertical().show(ui, |ui| {
                    Frame::new().inner_margin(Margin::same(16)).show(ui, |ui| {
                        if let Some(pod) = &pod {
                            let none = t("no-value");
                            detail_section(
                                ui,
                                p,
                                &t("pod-details-metadata"),
                                &[
                                    (&t("pod-name"), pod.name.clone(), None),
                                    (&t("pod-namespace"), pod.namespace.clone(), None),
                                    (
                                        &t("pod-node"),
                                        if pod.node.is_empty() {
                                            none.clone()
                                        } else {
                                            pod.node.clone()
                                        },
                                        None,
                                    ),
                                    (&t("pod-created-label"), pod.age.clone(), None),
                                ],
                            );
                            ui.add_space(16.0);
                            detail_section(
                                ui,
                                p,
                                &t("pod-details-status"),
                                &[
                                    (
                                        &t("pod-status"),
                                        pod.phase.clone(),
                                        Some(p.phase_color(&pod.phase)),
                                    ),
                                    (&t("pod-ready"), pod.ready.clone(), None),
                                    (&t("pod-restarts"), pod.restarts.to_string(), None),
                                ],
                            );
                        } else {
                            ui.label(RichText::new(t("no-value")).color(p.text_primary));
                        }
                    });
                });
            });
        if close {
            self.selected_pod = None;
        }
    }

    // ------------------------------------------------------------------- dock

    fn dock_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let mut add_kind = None;
        let mut select_tab = None;
        let mut close_tab = None;
        let mut toggle_expanded = false;
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), 32.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.add_space(8.0);
                ui.menu_button(RichText::new(ph::PLUS).size(15.0), |ui| {
                    if ui
                        .button(format!("{}  {}", ph::TERMINAL_WINDOW, t("dock-terminal")))
                        .clicked()
                    {
                        add_kind = Some(DockKind::Terminal);
                        ui.close();
                    }
                    if ui
                        .button(format!("{}  {}", ph::LIST, t("dock-pod-logs")))
                        .clicked()
                    {
                        add_kind = Some(DockKind::Logs);
                        ui.close();
                    }
                });
                for tab in &self.dock.tabs {
                    let active = self.dock.active == Some(tab.id);
                    let (response, close_clicked) = dock_tab(ui, p, tab, active);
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
            self.open_dock_tab(kind);
        }
        if let Some(id) = select_tab {
            self.dock.active = Some(id);
            self.dock.expanded = true;
        }
        if let Some(id) = close_tab {
            self.close_dock_tab(id);
        }
        if toggle_expanded {
            self.dock.expanded = !self.dock.expanded;
        }

        if self.dock.expanded
            && let Some(tab) = self
                .dock
                .active
                .and_then(|id| self.dock.tabs.iter().find(|tab| tab.id == id))
        {
            let message = match tab.kind {
                DockKind::Terminal => t("dock-terminal-placeholder"),
                DockKind::Logs => t("dock-logs-placeholder"),
            };
            Frame::new()
                .fill(p.dock_info_bg)
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.set_min_size(vec2(ui.available_width(), 150.0));
                    ui.vertical_centered(|ui| {
                        ui.add_space(56.0);
                        ui.label(RichText::new(message).color(p.text_primary));
                    });
                });
        }
    }

    fn open_dock_tab(&mut self, kind: DockKind) {
        self.dock.expanded = true;
        if let Some(existing) = self.dock.tabs.iter().find(|tab| tab.kind == kind) {
            self.dock.active = Some(existing.id);
            return;
        }
        let title = match kind {
            DockKind::Terminal => t("dock-terminal"),
            DockKind::Logs => t("dock-pod-logs"),
        };
        let id = self.dock.next_id;
        self.dock.next_id += 1;
        self.dock.tabs.push(DockTab { id, kind, title });
        self.dock.active = Some(id);
    }

    fn close_dock_tab(&mut self, id: u64) {
        self.dock.tabs.retain(|tab| tab.id != id);
        if self.dock.active == Some(id) {
            self.dock.active = self.dock.tabs.last().map(|tab| tab.id);
        }
        if self.dock.tabs.is_empty() {
            self.dock.expanded = false;
        }
    }
}

impl eframe::App for KubecraftApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_events();
        let p = Palette::of(self.dark);
        let status_fill = if matches!(self.connection, LoadState::Failed(_)) {
            p.color_error
        } else {
            p.primary
        };

        egui::Panel::top("top-bar")
            .frame(
                Frame::new()
                    .fill(p.layout_bg)
                    .inner_margin(Margin::symmetric(12, 5)),
            )
            .show(ui, |ui| self.top_bar(ui, &p));

        egui::Panel::bottom("status-bar")
            .frame(
                Frame::new()
                    .fill(status_fill)
                    .inner_margin(Margin::symmetric(8, 2)),
            )
            .show(ui, |ui| self.status_bar(ui, &p));

        if self.page == Page::Welcome {
            egui::CentralPanel::default()
                .frame(Frame::new().fill(p.main_bg).inner_margin(Margin::same(0)))
                .show(ui, |ui| self.welcome_ui(ui, &p));
            return;
        }

        egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(238.0)
            .min_size(190.0)
            .max_size(360.0)
            .frame(
                Frame::new()
                    .fill(p.sidebar_bg)
                    .inner_margin(Margin::same(0)),
            )
            .show(ui, |ui| self.sidebar(ui, &p));

        let dock_open = self.dock.expanded && self.dock.active.is_some();
        egui::Panel::bottom("dock")
            .resizable(dock_open)
            .default_size(if dock_open { 220.0 } else { 32.0 })
            .min_size(32.0)
            .max_size(520.0)
            .frame(
                Frame::new()
                    .fill(p.dock_head_bg)
                    .inner_margin(Margin::same(0)),
            )
            .show(ui, |ui| self.dock_ui(ui, &p));

        let details_open = self.page == Page::Resource("nav-pods") && self.selected_pod.is_some();
        if details_open {
            egui::Panel::right("pod-details")
                .resizable(true)
                .default_size(380.0)
                .min_size(280.0)
                .max_size(580.0)
                .frame(
                    Frame::new()
                        .fill(p.content_bg)
                        .inner_margin(Margin::same(0)),
                )
                .show(ui, |ui| self.details(ui, &p));
        }

        egui::CentralPanel::default()
            .frame(Frame::new().fill(p.main_bg).inner_margin(Margin::same(0)))
            .show(ui, |ui| self.page_ui(ui, &p));
    }
}

// ------------------------------------------------------------------ widgets

fn icon_button(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: &str,
    tooltip: &str,
    enabled: bool,
    active: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(28.0, 28.0),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let hovered = enabled && response.hovered();
    let bg = if active || hovered {
        p.sidebar_item_hover
    } else {
        Color32::TRANSPARENT
    };
    if bg.a() > 0 {
        ui.painter().rect_filled(rect, 3.0, bg);
    }
    let color = if !enabled {
        p.border
    } else if active || hovered {
        p.text_accent
    } else {
        p.text_primary
    };
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        icon,
        FontId::new(17.0, FontFamily::Proportional),
        color,
    );
    let response = response.on_hover_cursor(if enabled {
        CursorIcon::PointingHand
    } else {
        CursorIcon::Default
    });
    response.on_hover_text(tooltip)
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
        FontId::new(13.0, FontFamily::Proportional),
        Color32::WHITE,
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
        FontId::new(15.0, FontFamily::Proportional),
        p.text_accent,
    );
    ui.painter().text(
        pos2(rect.right() - 16.0, rect.center().y),
        Align2::CENTER_CENTER,
        ph::CARET_DOWN,
        FontId::new(14.0, FontFamily::Proportional),
        p.text_primary,
    );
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

fn sidebar_search(ui: &mut egui::Ui, p: &Palette, query: &mut String) {
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        ui.add_space(8.0);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width() - 8.0, 30.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                Frame::new()
                    .fill(p.input_bg)
                    .stroke(Stroke::new(1.0, p.input_border))
                    .corner_radius(3.0)
                    .inner_margin(Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(ph::MAGNIFYING_GLASS)
                                    .size(14.0)
                                    .color(p.text_primary),
                            );
                            let width = (ui.available_width() - 48.0).max(40.0);
                            ui.add(
                                egui::TextEdit::singleline(query)
                                    .frame(Frame::NONE)
                                    .desired_width(width)
                                    .hint_text(t("search-placeholder")),
                            );
                            ui.label(RichText::new("Ctrl+K").size(11.0).color(p.text_primary));
                        });
                    });
            },
        );
    });
    ui.add_space(6.0);
}

#[allow(clippy::too_many_arguments)]
fn nav_row(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: Option<&str>,
    label: &str,
    active: bool,
    expandable: bool,
    indent: f32,
    expanded: Option<bool>,
) -> egui::Response {
    let width = ui.available_width();
    let height = if icon.is_some() { 32.0 } else { 28.0 };
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let bg = if active {
        p.primary
    } else if response.hovered() {
        p.sidebar_item_hover
    } else {
        Color32::TRANSPARENT
    };
    if bg.a() > 0 {
        ui.painter().rect_filled(rect, 0.0, bg);
    }
    let color = if active {
        p.sidebar_active_text
    } else if response.hovered() {
        p.text_accent
    } else {
        p.text_primary
    };
    let left = rect.left() + 10.0 + indent;
    if let Some(icon) = icon {
        ui.painter().text(
            pos2(left + 9.0, rect.center().y),
            Align2::CENTER_CENTER,
            icon,
            FontId::new(16.0, FontFamily::Proportional),
            if active { color } else { p.text_primary },
        );
    }
    let text_x = if icon.is_some() {
        left + 30.0
    } else {
        left + 10.0
    };
    let clip = Rect::from_min_max(
        pos2(rect.left(), rect.top()),
        pos2(rect.right() - 28.0, rect.bottom()),
    );
    ui.painter().with_clip_rect(clip).text(
        pos2(text_x, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::new(
            if icon.is_some() { 14.0 } else { 13.5 },
            FontFamily::Proportional,
        ),
        color,
    );
    if expandable {
        let caret = if expanded.unwrap_or(false) {
            ph::CARET_UP
        } else {
            ph::CARET_DOWN
        };
        ui.painter().text(
            pos2(rect.right() - 16.0, rect.center().y),
            Align2::CENTER_CENTER,
            caret,
            FontId::new(13.0, FontFamily::Proportional),
            if active { color } else { p.text_primary },
        );
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

fn menu_item(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: &str,
    label: &str,
    subtitle: Option<&str>,
    active: bool,
) -> egui::Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, 34.0), Sense::click());
    let bg = if active {
        p.primary
    } else if response.hovered() {
        p.sidebar_item_hover
    } else {
        Color32::TRANSPARENT
    };
    if bg.a() > 0 {
        ui.painter().rect_filled(rect, 2.0, bg);
    }
    let fg = if active {
        p.sidebar_active_text
    } else {
        p.text_accent
    };
    ui.painter().text(
        pos2(rect.left() + 16.0, rect.center().y),
        Align2::CENTER_CENTER,
        icon,
        FontId::new(14.0, FontFamily::Proportional),
        fg,
    );
    let label_clip = Rect::from_min_max(
        pos2(rect.left() + 30.0, rect.top()),
        pos2(rect.right() - 6.0, rect.top() + 19.0),
    );
    ui.painter().with_clip_rect(label_clip).text(
        pos2(rect.left() + 30.0, rect.top() + 11.0),
        Align2::LEFT_CENTER,
        label,
        FontId::new(13.5, FontFamily::Proportional),
        fg,
    );
    if let Some(subtitle) = subtitle {
        let clip = Rect::from_min_max(
            pos2(rect.left() + 30.0, rect.top() + 16.0),
            pos2(rect.right() - 6.0, rect.bottom()),
        );
        ui.painter().with_clip_rect(clip).text(
            pos2(rect.left() + 30.0, rect.top() + 25.0),
            Align2::LEFT_CENTER,
            subtitle,
            FontId::new(11.0, FontFamily::Proportional),
            if active {
                p.text_on_primary
            } else {
                p.text_primary
            },
        );
    }
    response.on_hover_cursor(CursorIcon::PointingHand)
}

fn welcome_context_row(ui: &mut egui::Ui, p: &Palette, context: &ContextInfo) -> egui::Response {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(vec2(width, 52.0), Sense::click());
    let bg = if response.hovered() {
        p.sidebar_item_hover
    } else {
        p.layout_bg
    };
    ui.painter().rect_filled(rect, 4.0, bg);
    ui.painter().text(
        pos2(rect.left() + 18.0, rect.center().y),
        Align2::CENTER_CENTER,
        ph::CUBE,
        FontId::new(17.0, FontFamily::Proportional),
        p.primary,
    );
    let clip = Rect::from_min_max(
        pos2(rect.left() + 38.0, rect.top()),
        pos2(rect.right() - 30.0, rect.bottom()),
    );
    let painter = ui.painter().with_clip_rect(clip);
    painter.text(
        pos2(rect.left() + 38.0, rect.top() + 18.0),
        Align2::LEFT_CENTER,
        context.name.as_str(),
        FontId::new(14.5, FontFamily::Proportional),
        p.text_accent,
    );
    let subtitle = context
        .server
        .as_deref()
        .unwrap_or(context.cluster.as_str());
    painter.text(
        pos2(rect.left() + 38.0, rect.top() + 36.0),
        Align2::LEFT_CENTER,
        subtitle,
        FontId::new(11.5, FontFamily::Proportional),
        p.text_primary,
    );
    ui.painter().text(
        pos2(rect.right() - 16.0, rect.center().y),
        Align2::CENTER_CENTER,
        ph::CARET_RIGHT,
        FontId::new(14.0, FontFamily::Proportional),
        p.text_primary,
    );
    response.on_hover_cursor(CursorIcon::PointingHand)
}

fn info_strip(ui: &mut egui::Ui, p: &Palette, facts: &[(&str, String)]) {
    Frame::new()
        .fill(p.content_bg)
        .corner_radius(4.0)
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(32.0, 8.0);
                for (label_key, value) in facts {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(RichText::new(t(label_key)).size(11.0).color(p.text_primary));
                        ui.label(
                            RichText::new(value.as_str())
                                .size(13.0)
                                .strong()
                                .color(p.text_accent),
                        );
                    });
                }
            });
        });
}

fn card(ui: &mut egui::Ui, p: &Palette, width: f32, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(vec2(width, 216.0), Layout::top_down(Align::LEFT), |ui| {
        Frame::new()
            .fill(p.content_bg)
            .corner_radius(4.0)
            .inner_margin(16)
            .show(ui, |ui| {
                ui.set_min_size(vec2((width - 32.0).max(100.0), 184.0));
                ui.label(RichText::new(title).size(13.0).color(p.text_primary));
                ui.add_space(4.0);
                add(ui);
            });
    });
}

fn filtered_pods<'a>(pods: &'a [PodRow], namespace: Option<&str>, filter: &str) -> Vec<&'a PodRow> {
    let query = filter.trim().to_lowercase();
    pods.iter()
        .filter(|pod| namespace.is_none_or(|wanted| pod.namespace == wanted))
        .filter(|pod| {
            query.is_empty()
                || pod.name.to_lowercase().contains(&query)
                || pod.namespace.to_lowercase().contains(&query)
                || pod.phase.to_lowercase().contains(&query)
                || pod.node.to_lowercase().contains(&query)
        })
        .collect()
}

fn pods_table(
    ui: &mut egui::Ui,
    p: &Palette,
    pods: &[&PodRow],
    selected: Option<&PodKey>,
) -> Option<PodKey> {
    const PAD: f32 = 16.0;
    const MIN_TABLE_WIDTH: f32 = 900.0;
    let widths = [170.0_f32, 70.0, 110.0, 80.0, 170.0, 70.0];
    let table_width = ui.available_width().max(MIN_TABLE_WIDTH);
    let name_width = (table_width - PAD * 2.0 - widths.iter().sum::<f32>()).max(160.0);
    let column_widths = [
        name_width, widths[0], widths[1], widths[2], widths[3], widths[4], widths[5],
    ];
    let headings = [
        t("pod-name"),
        t("pod-namespace"),
        t("pod-ready"),
        t("pod-status"),
        t("pod-restarts"),
        t("pod-node"),
        t("pod-age"),
    ];

    let mut clicked = None;
    egui::ScrollArea::both()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_min_width(table_width);
            ui.set_max_width(table_width);

            let (header_rect, _) = ui.allocate_exact_size(vec2(table_width, 32.0), Sense::hover());
            ui.painter()
                .rect_filled(header_rect, 0.0, p.table_header_bg);
            {
                let mut x = header_rect.left() + PAD;
                for (heading, width) in headings.iter().zip(column_widths) {
                    let cell = Rect::from_min_size(
                        pos2(x, header_rect.top()),
                        vec2(width, header_rect.height()),
                    );
                    draw_cell(
                        ui,
                        header_rect,
                        cell,
                        heading,
                        p.table_header_color,
                        13.0,
                        Align2::LEFT_CENTER,
                    );
                    x += width;
                }
            }

            if pods.is_empty() {
                ui.add_space(40.0);
                ui.vertical_centered_justified(|ui| {
                    ui.label(RichText::new(t("no-pods")).color(p.text_primary));
                });
                return;
            }

            for (index, pod) in pods.iter().enumerate() {
                let is_selected = selected.is_some_and(|(namespace, name)| {
                    namespace == &pod.namespace && name == &pod.name
                });
                let (rect, response) =
                    ui.allocate_exact_size(vec2(table_width, 32.0), Sense::click());
                let bg = if is_selected || response.hovered() {
                    p.table_selected
                } else if index % 2 == 1 {
                    p.table_stripe
                } else {
                    p.content_bg
                };
                ui.painter().rect_filled(rect, 0.0, bg);
                if is_selected {
                    ui.painter().rect_filled(
                        Rect::from_min_size(rect.left_top(), vec2(4.0, rect.height())),
                        0.0,
                        p.primary,
                    );
                }
                let name_color = if is_selected {
                    p.table_header_color
                } else {
                    p.text_accent
                };
                let mut x = rect.left() + PAD;
                let restarts = pod.restarts.to_string();
                let cells = [
                    pod.name.as_str(),
                    pod.namespace.as_str(),
                    pod.ready.as_str(),
                    pod.phase.as_str(),
                    restarts.as_str(),
                    pod.node.as_str(),
                    pod.age.as_str(),
                ];
                for (column, cell_text) in cells.iter().enumerate() {
                    let width = column_widths[column];
                    let cell = Rect::from_min_size(pos2(x, rect.top()), vec2(width, rect.height()));
                    if column == 3 {
                        let color = p.phase_color(&pod.phase);
                        let dot = pos2(cell.left() + 5.0, cell.center().y);
                        ui.painter().circle_filled(dot, 4.0, color);
                        let text_cell =
                            Rect::from_min_max(pos2(cell.left() + 16.0, cell.top()), cell.max);
                        draw_cell(
                            ui,
                            rect,
                            text_cell,
                            cell_text,
                            color,
                            13.0,
                            Align2::LEFT_CENTER,
                        );
                    } else {
                        let color = if column == 0 {
                            name_color
                        } else {
                            p.text_primary
                        };
                        draw_cell(ui, rect, cell, cell_text, color, 13.0, Align2::LEFT_CENTER);
                    }
                    x += width;
                }
                if response.clicked() {
                    clicked = Some((pod.namespace.clone(), pod.name.clone()));
                }
            }
        });
    clicked
}

fn draw_cell(
    ui: &egui::Ui,
    row_rect: Rect,
    cell: Rect,
    text: &str,
    color: Color32,
    size: f32,
    align: Align2,
) {
    let clip = cell.intersect(row_rect).intersect(ui.clip_rect());
    if clip.width() <= 0.0 {
        return;
    }
    let pos = match align {
        Align2::LEFT_CENTER => pos2(cell.left(), cell.center().y),
        Align2::RIGHT_CENTER => pos2(cell.right(), cell.center().y),
        _ => cell.center(),
    };
    ui.painter().with_clip_rect(clip).text(
        pos,
        align,
        text,
        FontId::new(size, FontFamily::Proportional),
        color,
    );
}

fn detail_section(
    ui: &mut egui::Ui,
    p: &Palette,
    title: &str,
    rows: &[(&str, String, Option<Color32>)],
) {
    ui.label(
        RichText::new(title)
            .size(12.0)
            .strong()
            .color(p.text_primary),
    );
    ui.add_space(6.0);
    egui::Grid::new(title)
        .num_columns(2)
        .spacing([18.0, 8.0])
        .show(ui, |ui| {
            for (label, value, color) in rows {
                ui.label(RichText::new(*label).size(13.0).color(p.text_primary));
                let color = color.unwrap_or(p.text_accent);
                ui.label(RichText::new(value.as_str()).size(13.0).color(color));
                ui.end_row();
            }
        });
    ui.separator();
}

fn dock_tab(ui: &mut egui::Ui, p: &Palette, tab: &DockTab, active: bool) -> (egui::Response, bool) {
    let (rect, response) = ui.allocate_exact_size(vec2(150.0, 28.0), Sense::click());
    let bg = if active {
        p.table_selected
    } else if response.hovered() {
        p.sidebar_item_hover
    } else {
        Color32::TRANSPARENT
    };
    if bg.a() > 0 {
        ui.painter().rect_filled(rect, 2.0, bg);
    }
    let color = if active {
        p.text_accent
    } else {
        p.text_primary
    };
    let icon = match tab.kind {
        DockKind::Terminal => ph::TERMINAL_WINDOW,
        DockKind::Logs => ph::LIST,
    };
    ui.painter().text(
        pos2(rect.left() + 12.0, rect.center().y),
        Align2::CENTER_CENTER,
        icon,
        FontId::new(13.0, FontFamily::Proportional),
        color,
    );
    let text_clip = Rect::from_min_max(
        pos2(rect.left() + 24.0, rect.top()),
        pos2(rect.right() - 26.0, rect.bottom()),
    );
    ui.painter().with_clip_rect(text_clip).text(
        pos2(rect.left() + 24.0, rect.center().y),
        Align2::LEFT_CENTER,
        tab.title.as_str(),
        FontId::new(12.5, FontFamily::Proportional),
        color,
    );
    ui.painter().text(
        pos2(rect.right() - 13.0, rect.center().y),
        Align2::CENTER_CENTER,
        ph::X,
        FontId::new(11.0, FontFamily::Proportional),
        color,
    );
    let close_clicked = response.clicked()
        && response
            .interact_pointer_pos()
            .is_some_and(|pos| pos.x > rect.right() - 24.0);
    (
        response.on_hover_cursor(CursorIcon::PointingHand),
        close_clicked,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, namespace: &str, phase: &str) -> PodRow {
        PodRow {
            name: name.to_owned(),
            namespace: namespace.to_owned(),
            phase: phase.to_owned(),
            ready: "1/1".to_owned(),
            restarts: 0,
            node: "node-a".to_owned(),
            age: "3d".to_owned(),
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
    fn initials_come_from_context_words() {
        assert_eq!(initials("prod"), "PR");
        assert_eq!(initials("prod-eu-west"), "PE");
        assert_eq!(initials(""), "?");
    }
}
