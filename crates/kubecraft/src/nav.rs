//! Cluster sidebar navigation tree, mirroring the Freelens menu structure.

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
    /// Leading emoji; see [`emoji`].
    pub emoji: &'static str,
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

/// Shown for a page without an emoji of its own; a test keeps the menu free of it.
const FALLBACK_EMOJI: &str = "▫";

/// The emoji of a page or section, shown in the sidebar, page titles and details drawers.
pub fn emoji(title_key: &str) -> &'static str {
    match title_key {
        "nav-favorites" => "⭐",
        "nav-cluster" => "⎈",
        "nav-nodes" => "🖥",
        "nav-workloads" => "📚",
        "nav-workloads-overview" => "📊",
        "nav-pods" => "📦",
        "nav-deployments" => "🚀",
        "nav-daemonsets" => "🔁",
        "nav-statefulsets" => "💽",
        "nav-replicasets" => "📑",
        "nav-replicationcontrollers" => "🔃",
        "nav-jobs" => "🔨",
        "nav-cronjobs" => "⏰",
        "nav-config" => "⚙",
        "nav-configmaps" => "📝",
        "nav-secrets" => "🔑",
        "nav-resourcequotas" => "📏",
        "nav-limitranges" => "📐",
        "nav-hpa" => "📈",
        "nav-vpa" => "📶",
        "nav-pdb" => "🛡",
        "nav-priorityclasses" => "🏆",
        "nav-runtimeclasses" => "🏃",
        "nav-leases" => "📃",
        "nav-mutatingwebhooks" => "✏",
        "nav-validatingwebhooks" => "✅",
        "nav-mutatingadmissionpolicies" => "📜",
        "nav-mutatingadmissionpolicybindings" => "📎",
        "nav-validatingadmissionpolicies" => "📋",
        "nav-validatingadmissionpolicybindings" => "📌",
        "nav-network" => "🌐",
        "nav-services" => "🔀",
        "nav-endpoints" => "📍",
        "nav-endpointslices" => "🔖",
        "nav-ingresses" => "🚪",
        "nav-ingressclasses" => "🎫",
        "nav-networkpolicies" => "🚦",
        "nav-portforwarding" => "🚇",
        "nav-storage" => "💾",
        "nav-persistentvolumes" => "💿",
        "nav-persistentvolumeclaims" => "📀",
        "nav-storageclasses" => "🗄",
        "nav-volumeattachments" => "🔩",
        "nav-namespaces" => "📁",
        "nav-events" => "🔔",
        "nav-helm" => "⚓",
        "nav-charts" => "📖",
        "nav-releases" => "🎁",
        "nav-usermanagement" => "👥",
        "nav-serviceaccounts" => "👤",
        "nav-roles" => "🎭",
        "nav-rolebindings" => "📇",
        "nav-clusterroles" => "👑",
        "nav-clusterrolebindings" => "🏅",
        "nav-customresources" => "🔧",
        "nav-crd-definitions" => "📘",
        "nav-extensions" => "🔌",
        "nav-mcp" => "🔗",
        key if crate::custom::is_page(key) => "🔸",
        _ => FALLBACK_EMOJI,
    }
}

/// The sidebar menu, matching the Freelens cluster view categories and items.
pub fn sections() -> Vec<NavSection> {
    vec![
        NavSection {
            id: "favorites",
            title_key: "nav-favorites",
            emoji: emoji("nav-favorites"),
            page: Some(Page::Resource("nav-favorites")),
            children: Vec::new(),
        },
        NavSection {
            id: "cluster",
            title_key: "nav-cluster",
            emoji: emoji("nav-cluster"),
            page: Some(Page::Overview),
            children: Vec::new(),
        },
        NavSection {
            id: "nodes",
            title_key: "nav-nodes",
            emoji: emoji("nav-nodes"),
            page: Some(Page::Resource("nav-nodes")),
            children: Vec::new(),
        },
        NavSection {
            id: "workloads",
            title_key: "nav-workloads",
            emoji: emoji("nav-workloads"),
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
            emoji: emoji("nav-config"),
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
            emoji: emoji("nav-network"),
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
            emoji: emoji("nav-storage"),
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
            emoji: emoji("nav-namespaces"),
            page: Some(Page::Resource("nav-namespaces")),
            children: Vec::new(),
        },
        NavSection {
            id: "events",
            title_key: "nav-events",
            emoji: emoji("nav-events"),
            page: Some(Page::Resource("nav-events")),
            children: Vec::new(),
        },
        NavSection {
            id: "helm",
            title_key: "nav-helm",
            emoji: emoji("nav-helm"),
            page: None,
            children: vec![child("nav-charts"), child("nav-releases")],
        },
        NavSection {
            id: "user-management",
            title_key: "nav-usermanagement",
            emoji: emoji("nav-usermanagement"),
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
            emoji: emoji("nav-customresources"),
            page: None,
            children: vec![child("nav-crd-definitions")],
        },
        NavSection {
            id: "extensions",
            title_key: "nav-extensions",
            emoji: emoji("nav-extensions"),
            page: Some(Page::Resource("nav-extensions")),
            children: Vec::new(),
        },
        NavSection {
            id: "mcp",
            title_key: "nav-mcp",
            emoji: emoji("nav-mcp"),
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
            "nav-crd-definitions" => Some(crate::custom::SECTION),
            key if crate::custom::is_page(key) => Some(crate::custom::SECTION),
            _ => None,
        },
        Page::Welcome | Page::AddCluster => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_menu_entry_has_its_own_emoji() {
        let mut seen = std::collections::HashMap::new();
        for section in sections() {
            let keys = std::iter::once(section.title_key)
                .chain(section.children.iter().map(|item| item.title_key));
            for key in keys {
                let value = emoji(key);
                assert_ne!(value, FALLBACK_EMOJI, "{key} has no emoji");
                if let Some(other) = seen.insert(value, key) {
                    panic!("{key} and {other} share {value}");
                }
            }
        }
    }
}
