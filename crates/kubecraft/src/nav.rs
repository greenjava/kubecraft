//! Cluster sidebar navigation tree, mirroring the Freelens menu structure.

use egui_phosphor::regular as ph;

/// A page shown in the main content area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Welcome,
    Overview,
    AddCluster,
    /// Access policy page of the Model Context Protocol server.
    Mcp,
    /// A resource view; the value is the localization key of the page title.
    Resource(&'static str),
}

/// One entry of an expandable sidebar section.
#[derive(Clone, Copy, Debug)]
pub struct NavItem {
    pub title_key: &'static str,
    pub page: Page,
}

/// A top-level sidebar entry: either a page or an expandable group of pages.
#[derive(Clone, Debug)]
pub struct NavSection {
    pub id: &'static str,
    pub title_key: &'static str,
    pub icon: &'static str,
    pub page: Option<Page>,
    pub children: Vec<NavItem>,
}

impl NavSection {
    /// Whether this section itself is the active page.
    pub fn is_active(&self, page: Page) -> bool {
        self.page == Some(page)
    }
}

fn child(title_key: &'static str) -> NavItem {
    NavItem {
        title_key,
        page: Page::Resource(title_key),
    }
}

/// The sidebar menu, matching the Freelens cluster view categories and items.
pub fn sections() -> Vec<NavSection> {
    vec![
        NavSection {
            id: "favorites",
            title_key: "nav-favorites",
            icon: ph::STAR,
            page: Some(Page::Resource("nav-favorites")),
            children: Vec::new(),
        },
        NavSection {
            id: "cluster",
            title_key: "nav-cluster",
            icon: ph::CUBE,
            page: Some(Page::Overview),
            children: Vec::new(),
        },
        NavSection {
            id: "nodes",
            title_key: "nav-nodes",
            icon: ph::HARD_DRIVES,
            page: Some(Page::Resource("nav-nodes")),
            children: Vec::new(),
        },
        NavSection {
            id: "workloads",
            title_key: "nav-workloads",
            icon: ph::STACK,
            page: None,
            children: vec![
                child("nav-workloads-overview"),
                child("nav-pods"),
                child("nav-deployments"),
                child("nav-daemonsets"),
                child("nav-statefulsets"),
                child("nav-replicasets"),
                child("nav-replicationcontrollers"),
                child("nav-jobs"),
                child("nav-cronjobs"),
            ],
        },
        NavSection {
            id: "config",
            title_key: "nav-config",
            icon: ph::SLIDERS,
            page: None,
            children: vec![
                child("nav-configmaps"),
                child("nav-secrets"),
                child("nav-resourcequotas"),
                child("nav-limitranges"),
                child("nav-hpa"),
                child("nav-vpa"),
                child("nav-pdb"),
                child("nav-priorityclasses"),
                child("nav-runtimeclasses"),
                child("nav-leases"),
                child("nav-mutatingwebhooks"),
                child("nav-validatingwebhooks"),
                child("nav-mutatingadmissionpolicies"),
                child("nav-mutatingadmissionpolicybindings"),
                child("nav-validatingadmissionpolicies"),
                child("nav-validatingadmissionpolicybindings"),
            ],
        },
        NavSection {
            id: "network",
            title_key: "nav-network",
            icon: ph::GLOBE,
            page: None,
            children: vec![
                child("nav-services"),
                child("nav-endpoints"),
                child("nav-endpointslices"),
                child("nav-ingresses"),
                child("nav-ingressclasses"),
                child("nav-networkpolicies"),
                child("nav-portforwarding"),
            ],
        },
        NavSection {
            id: "storage",
            title_key: "nav-storage",
            icon: ph::DATABASE,
            page: None,
            children: vec![
                child("nav-persistentvolumes"),
                child("nav-persistentvolumeclaims"),
                child("nav-storageclasses"),
                child("nav-volumeattachments"),
            ],
        },
        NavSection {
            id: "namespaces",
            title_key: "nav-namespaces",
            icon: ph::FOLDER,
            page: Some(Page::Resource("nav-namespaces")),
            children: Vec::new(),
        },
        NavSection {
            id: "events",
            title_key: "nav-events",
            icon: ph::LIGHTNING,
            page: Some(Page::Resource("nav-events")),
            children: Vec::new(),
        },
        NavSection {
            id: "helm",
            title_key: "nav-helm",
            icon: ph::PACKAGE,
            page: None,
            children: vec![child("nav-charts"), child("nav-releases")],
        },
        NavSection {
            id: "user-management",
            title_key: "nav-usermanagement",
            icon: ph::USERS,
            page: None,
            children: vec![
                child("nav-serviceaccounts"),
                child("nav-roles"),
                child("nav-rolebindings"),
                child("nav-clusterroles"),
                child("nav-clusterrolebindings"),
            ],
        },
        NavSection {
            id: "custom-resources",
            title_key: "nav-customresources",
            icon: ph::PUZZLE_PIECE,
            page: None,
            children: vec![child("nav-crd-definitions")],
        },
        NavSection {
            id: "extensions",
            title_key: "nav-extensions",
            icon: ph::PLUG,
            page: Some(Page::Resource("nav-extensions")),
            children: Vec::new(),
        },
        NavSection {
            id: "mcp",
            title_key: "nav-mcp",
            icon: ph::PLUGS,
            page: Some(Page::Mcp),
            children: Vec::new(),
        },
    ]
}

/// The section that owns the given page, so it can be expanded automatically.
pub fn section_for_page(page: Page) -> Option<&'static str> {
    match page {
        Page::Overview => Some("cluster"),
        Page::Mcp => Some("mcp"),
        Page::Resource(key) => match key {
            "nav-pods"
            | "nav-workloads-overview"
            | "nav-deployments"
            | "nav-daemonsets"
            | "nav-statefulsets"
            | "nav-replicasets"
            | "nav-replicationcontrollers"
            | "nav-jobs"
            | "nav-cronjobs" => Some("workloads"),
            "nav-configmaps"
            | "nav-secrets"
            | "nav-resourcequotas"
            | "nav-limitranges"
            | "nav-hpa"
            | "nav-vpa"
            | "nav-pdb"
            | "nav-priorityclasses"
            | "nav-runtimeclasses"
            | "nav-leases"
            | "nav-mutatingwebhooks"
            | "nav-validatingwebhooks"
            | "nav-mutatingadmissionpolicies"
            | "nav-mutatingadmissionpolicybindings"
            | "nav-validatingadmissionpolicies"
            | "nav-validatingadmissionpolicybindings" => Some("config"),
            "nav-services"
            | "nav-endpoints"
            | "nav-endpointslices"
            | "nav-ingresses"
            | "nav-ingressclasses"
            | "nav-networkpolicies"
            | "nav-portforwarding" => Some("network"),
            "nav-persistentvolumes"
            | "nav-persistentvolumeclaims"
            | "nav-storageclasses"
            | "nav-volumeattachments" => Some("storage"),
            "nav-charts" | "nav-releases" => Some("helm"),
            "nav-serviceaccounts"
            | "nav-roles"
            | "nav-rolebindings"
            | "nav-clusterroles"
            | "nav-clusterrolebindings" => Some("user-management"),
            "nav-crd-definitions" => Some("custom-resources"),
            _ => None,
        },
        Page::Welcome | Page::AddCluster => None,
    }
}
