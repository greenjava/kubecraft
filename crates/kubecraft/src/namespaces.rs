//! The namespaces shown in the workspace: which ones a context offers, what each loaded list
//! covers, and what to tell the user when RBAC refuses a request.

use std::path::Path;
use std::time::{Duration, Instant};

use egui::RichText;
use egui_phosphor::regular as ph;
use kubecraft_core::namespaces::{
    MAX_NAMESPACES, is_valid_namespace, load_namespaces, save_namespaces,
};
use kubecraft_core::{CoreError, ListScope, ResourceKind, ScopeRequest, ScopedError};
use kubecraft_l10n::{text as t, text_with_args};

use crate::theme::{Palette, text};
use crate::widgets::{self, ButtonKind, Level, emoji, icon_button};

/// How long to wait before asking again for a namespace list that failed without a refusal.
const LIST_RETRY: Duration = Duration::from_secs(30);

/// What one loaded list was asked for and what it covers.
#[derive(Default)]
pub struct ListStatus {
    request: Option<ScopeRequest>,
    scope: ListScope,
    fell_back: bool,
}

impl ListStatus {
    pub fn started(request: ScopeRequest) -> Self {
        Self {
            request: Some(request),
            ..Self::default()
        }
    }

    /// Records the scope that answered, or the last one that failed.
    pub fn finished(&mut self, scope: ListScope, fell_back: bool) {
        self.scope = scope;
        self.fell_back = fell_back;
    }

    pub fn scope(&self) -> &ListScope {
        &self.scope
    }

    /// The namespace shown because listing all of them was refused.
    pub fn fallback(&self) -> Option<&str> {
        self.scope.namespace().filter(|_| self.fell_back)
    }

    /// Whether `wanted` needs another request. The fallback only matters once it was used.
    pub fn is_stale(&self, wanted: &ScopeRequest) -> bool {
        self.request.as_ref().is_some_and(|request| {
            request.selected != wanted.selected
                || (self.fell_back && request.fallback != wanted.fallback)
        })
    }
}

enum NamespaceList {
    Idle,
    Loading,
    Ready(Vec<String>),
    /// RBAC refuses the list; only a refresh asks again.
    Refused,
    /// The list failed for another reason. It is asked again at this time, or is being asked
    /// again when there is none.
    Failed(Option<Instant>),
}

struct Draft {
    name: String,
    error: Option<String>,
    /// The field takes the keyboard focus when the dialog opens.
    focus: bool,
}

/// The namespaces of the open context.
pub struct Namespaces {
    /// What the pod list of the connection covers.
    pub pods: ListStatus,
    /// What the list of the resource page covers.
    pub resources: ListStatus,
    /// Why live updates are interrupted.
    pub watch_error: Option<String>,
    list: NamespaceList,
    /// Identifies the namespace list whose result is still wanted.
    request: u64,
    remembered: Vec<String>,
    store_error: Option<String>,
    draft: Option<Draft>,
}

impl Default for Namespaces {
    fn default() -> Self {
        Self {
            pods: ListStatus::default(),
            resources: ListStatus::default(),
            watch_error: None,
            list: NamespaceList::Idle,
            request: 0,
            remembered: Vec::new(),
            store_error: None,
            draft: None,
        }
    }
}

impl Namespaces {
    /// Forgets the previous context and reads what was remembered for the new one.
    pub fn open_context(&mut self, context: &str, kubeconfig: Option<&Path>) {
        self.open_with(load_namespaces(context, kubeconfig));
    }

    fn open_with(&mut self, remembered: Result<Vec<String>, CoreError>) {
        let (remembered, store_error) = match remembered {
            Ok(namespaces) => (namespaces, None),
            Err(error) => (Vec::new(), Some(error.to_string())),
        };
        *self = Self {
            request: self.request.wrapping_add(1),
            remembered,
            store_error,
            ..Self::default()
        };
    }

    /// The number of a namespace list request to start now, if one is needed.
    pub fn begin_list(&mut self, now: Instant) -> Option<u64> {
        match &mut self.list {
            NamespaceList::Idle => self.list = NamespaceList::Loading,
            // The menu keeps offering to type a namespace meanwhile.
            NamespaceList::Failed(retry) if retry.is_some_and(|retry| retry <= now) => {
                *retry = None;
            }
            _ => return None,
        }
        self.request = self.request.wrapping_add(1);
        Some(self.request)
    }

    /// Stores a namespace list, unless the context changed since it was requested.
    pub fn finish_list(
        &mut self,
        request: u64,
        result: Result<Vec<String>, CoreError>,
        now: Instant,
    ) {
        if request == self.request {
            self.list = match result {
                Ok(namespaces) => NamespaceList::Ready(namespaces),
                Err(error) if error.is_forbidden() => NamespaceList::Refused,
                Err(_) => NamespaceList::Failed(Some(now + LIST_RETRY)),
            };
        }
    }

    /// Reads the namespace list again at the next opportunity.
    pub fn refresh_list(&mut self) {
        if !matches!(self.list, NamespaceList::Loading) {
            self.list = NamespaceList::Idle;
        }
    }

    /// Whether the credentials look limited to some namespaces.
    pub fn is_limited(&self) -> bool {
        matches!(self.list, NamespaceList::Refused)
            || self.pods.fallback().is_some()
            || self.resources.fallback().is_some()
    }

    /// Up to `max` namespaces to look in when a kind cannot be listed in all of them: `first`,
    /// then the typed ones, then those of the cluster.
    pub fn candidates(&self, first: String, max: usize) -> Vec<String> {
        let listed: &[String] = match &self.list {
            NamespaceList::Ready(namespaces) => namespaces,
            _ => &[],
        };
        let mut candidates = vec![first];
        for namespace in self.remembered.iter().chain(listed) {
            if candidates.len() >= max {
                break;
            }
            if !candidates.contains(namespace) {
                candidates.push(namespace.clone());
            }
        }
        candidates
    }

    /// Every known namespace, with those of the `loaded` objects.
    pub fn known<'a>(&'a self, loaded: impl Iterator<Item = &'a str>) -> Vec<String> {
        let listed: &[String] = match &self.list {
            NamespaceList::Ready(namespaces) => namespaces,
            _ => &[],
        };
        let mut known: Vec<String> = listed
            .iter()
            .chain(&self.remembered)
            .map(String::as_str)
            .chain(loaded)
            .map(str::to_owned)
            .collect();
        known.sort();
        known.dedup();
        known
    }

    /// The menu that picks the namespace. `status` is that of the list next to it.
    pub fn menu<'a>(
        &mut self,
        ui: &mut egui::Ui,
        selected: &mut Option<String>,
        fallback: Option<&str>,
        loaded: impl Iterator<Item = &'a str>,
    ) {
        let current = selected
            .clone()
            .or_else(|| fallback.map(str::to_owned))
            .unwrap_or_else(|| t("all-namespaces"));
        let caption = widgets::with_emoji(
            crate::nav::emoji("nav-namespaces"),
            &format!(
                "{}  {}",
                crate::app::shorten_name(&current, 24),
                ph::CARET_DOWN
            ),
        );
        let loaded: Vec<&str> = loaded.collect();
        ui.menu_button(caption, |ui| {
            ui.set_min_width(200.0);
            if widgets::menu_choice(ui, &t("all-namespaces"), selected.is_none()) {
                *selected = None;
            }
            egui::ScrollArea::vertical()
                .max_height(360.0)
                .show(ui, |ui| {
                    for namespace in self.known(loaded.iter().copied()) {
                        let picked = selected.as_ref() == Some(&namespace);
                        if widgets::menu_choice(ui, &namespace, picked) {
                            *selected = Some(namespace);
                        }
                    }
                });
            if matches!(self.list, NamespaceList::Refused | NamespaceList::Failed(_)) {
                ui.separator();
                if widgets::menu_choice(
                    ui,
                    &widgets::with_emoji(emoji::ADD, &t("namespace-add")),
                    false,
                ) {
                    self.draft = Some(Draft {
                        name: String::new(),
                        error: self.store_error.clone(),
                        focus: true,
                    });
                }
            }
        });
    }

    /// The dialog that adds and forgets namespaces of `context`. Returns the one to show.
    pub fn dialog(
        &mut self,
        ctx: &egui::Context,
        p: &Palette,
        context: &str,
        kubeconfig: Option<&Path>,
    ) -> Option<String> {
        let mut draft = self.draft.take()?;
        let mut forget = None;
        let (mut add, mut cancel) = (false, false);
        let escape = widgets::dialog(
            ctx,
            p,
            "namespace-dialog",
            crate::nav::emoji("nav-namespaces"),
            &t("namespace-add-title"),
            420.0,
            |ui| {
                widgets::note(ui, p, &t("namespace-add-help"));
                ui.add_space(8.0);
                let label = ui.label(t("namespace-filter"));
                let field = ui
                    .add(egui::TextEdit::singleline(&mut draft.name).desired_width(f32::INFINITY))
                    .labelled_by(label.id);
                if std::mem::take(&mut draft.focus) {
                    field.request_focus();
                }
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if !self.remembered.is_empty() {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(t("namespace-remembered"))
                            .size(text::SMALL)
                            .color(p.text_secondary),
                    );
                    egui::ScrollArea::vertical()
                        .max_height(160.0)
                        .show(ui, |ui| {
                            for namespace in &self.remembered {
                                ui.horizontal(|ui| {
                                    let tooltip = text_with_args(
                                        "namespace-forget",
                                        &[("namespace", namespace.clone())],
                                    );
                                    if icon_button(ui, p, ph::TRASH, &tooltip, true, false)
                                        .clicked()
                                    {
                                        forget = Some(namespace.clone());
                                    }
                                    ui.label(RichText::new(namespace).color(p.text_primary));
                                });
                            }
                        });
                }
                if let Some(error) = &draft.error {
                    ui.add_space(4.0);
                    widgets::message(ui, p, Level::Error, error);
                }
                (add, cancel) = widgets::dialog_actions(
                    ui,
                    widgets::button(p, ButtonKind::Primary, emoji::ADD, &t("namespace-add-show")),
                    &t("cancel"),
                );
                add |= enter;
            },
        );
        if cancel || escape {
            return None;
        }
        let save = |namespaces: &[String]| save_namespaces(context, kubeconfig, namespaces);
        if let Some(namespace) = forget {
            draft.error = self.forget(&namespace, save).err();
        } else if add {
            match self.remember(&draft.name, save) {
                Ok(namespace) => return Some(namespace),
                Err(error) => draft.error = Some(error),
            }
        }
        self.draft = Some(draft);
        None
    }

    fn remember(
        &mut self,
        name: &str,
        save: impl FnOnce(&[String]) -> Result<(), CoreError>,
    ) -> Result<String, String> {
        let name = name.trim();
        if !is_valid_namespace(name) {
            return Err(t("namespace-invalid"));
        }
        let mut namespaces = self.remembered.clone();
        if !namespaces.iter().any(|known| known == name) {
            if namespaces.len() >= MAX_NAMESPACES {
                return Err(text_with_args(
                    "namespace-too-many",
                    &[("count", MAX_NAMESPACES.to_string())],
                ));
            }
            namespaces.push(name.to_owned());
            namespaces.sort();
            self.store(namespaces, save)?;
        }
        Ok(name.to_owned())
    }

    fn forget(
        &mut self,
        name: &str,
        save: impl FnOnce(&[String]) -> Result<(), CoreError>,
    ) -> Result<(), String> {
        let mut namespaces = self.remembered.clone();
        namespaces.retain(|known| known != name);
        self.store(namespaces, save)
    }

    fn store(
        &mut self,
        namespaces: Vec<String>,
        save: impl FnOnce(&[String]) -> Result<(), CoreError>,
    ) -> Result<(), String> {
        save(&namespaces).map_err(|error| error.to_string())?;
        self.remembered = namespaces;
        self.store_error = None;
        Ok(())
    }
}

/// An error followed by the missing rights when RBAC caused it.
fn with_rbac_hint(error: &CoreError, kind: &ResourceKind, scope: &ListScope, verb: &str) -> String {
    if !error.is_forbidden() {
        return error.to_string();
    }
    let (key, namespace) = match scope {
        ListScope::Namespace(namespace) => ("rbac-denied-namespace", namespace.as_str()),
        ListScope::Cluster if kind.namespaced() => ("rbac-denied-all-namespaces", ""),
        ListScope::Cluster => ("rbac-denied-cluster", ""),
    };
    let hint = text_with_args(
        key,
        &[
            ("resource", kind.rbac_resource()),
            ("namespace", namespace.to_owned()),
            ("verb", verb.to_owned()),
        ],
    );
    format!("{error}\n{hint}")
}

/// Why a page could not be loaded, with the rights to ask for when RBAC refused it.
pub fn load_error_text(failure: &ScopedError, kind: impl Into<ResourceKind>) -> String {
    with_rbac_hint(&failure.error, &kind.into(), &failure.scope, "list")
}

/// Why the live updates of a page stopped, with the rights to ask for.
pub fn watch_error_text(
    error: &CoreError,
    kind: impl Into<ResourceKind>,
    scope: &ListScope,
) -> String {
    // A watch lists first. The API server names the verb that it refused.
    let verb = if error.to_string().contains(" cannot list resource ") {
        "list"
    } else {
        "watch"
    };
    with_rbac_hint(error, &kind.into(), scope, verb)
}

/// Explains above a list that it covers one namespace only because the rest is refused.
/// `actions` adds what belongs to the explanation, such as the namespace menu.
pub fn fallback_notice(
    ui: &mut egui::Ui,
    p: &Palette,
    namespace: &str,
    kind: impl Into<ResourceKind>,
    actions: impl FnOnce(&mut egui::Ui),
) {
    let args = [
        ("namespace", namespace.to_owned()),
        ("resource", kind.into().rbac_resource()),
    ];
    widgets::banner(
        ui,
        p,
        Level::Warning,
        &text_with_args("scope-fallback-title", &args),
        &text_with_args("scope-fallback-body", &args),
        actions,
    );
}

/// Says above a list that it no longer follows the cluster.
pub fn watch_notice(ui: &mut egui::Ui, p: &Palette, message: &str) {
    widgets::banner(
        ui,
        p,
        Level::Warning,
        &t("watch-error-title"),
        message,
        |_| {},
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(selected: Option<&str>, fallback: &str) -> ScopeRequest {
        ScopeRequest::new(selected.map(str::to_owned), Some(fallback))
    }

    fn namespace(name: &str) -> ListScope {
        ListScope::Namespace(name.to_owned())
    }

    #[test]
    fn a_list_is_reloaded_only_when_its_scope_changes() {
        assert!(!ListStatus::default().is_stale(&request(Some("shop"), "default")));

        let mut all = ListStatus::started(request(None, "default"));
        all.finished(ListScope::Cluster, false);
        assert!(!all.is_stale(&request(None, "default")));
        assert!(!all.is_stale(&request(None, "shop")));
        assert!(all.is_stale(&request(Some("shop"), "default")));
        assert_eq!(all.fallback(), None);

        let mut denied = ListStatus::started(request(None, "default"));
        denied.finished(namespace("default"), true);
        assert_eq!(denied.fallback(), Some("default"));
        assert!(!denied.is_stale(&request(None, "default")));
        assert!(denied.is_stale(&request(None, "shop")));
    }

    #[test]
    fn a_search_looks_in_the_picked_then_typed_then_listed_namespaces() {
        let mut namespaces = Namespaces {
            remembered: vec!["batch".to_owned(), "shop".to_owned()],
            ..Namespaces::default()
        };
        let candidates = |namespaces: &Namespaces, max| namespaces.candidates("shop".into(), max);
        assert_eq!(candidates(&namespaces, 9), ["shop", "batch"]);
        let listed = ["api", "batch", "web"].map(str::to_owned).to_vec();
        namespaces.list = NamespaceList::Ready(listed);
        assert_eq!(candidates(&namespaces, 9), ["shop", "batch", "api", "web"]);
        assert_eq!(candidates(&namespaces, 3), ["shop", "batch", "api"]);
    }

    #[test]
    fn stale_namespace_lists_are_ignored() {
        let now = Instant::now();
        let mut namespaces = Namespaces::default();
        let old = namespaces.begin_list(now).expect("first request");
        assert!(namespaces.begin_list(now).is_none());
        namespaces.open_with(Ok(vec!["typed".to_owned()]));
        namespaces.finish_list(old, Ok(vec!["other-context".to_owned()]), now);
        assert_eq!(namespaces.known(std::iter::empty()), ["typed"]);
        assert!(!namespaces.is_limited());

        let current = namespaces.begin_list(now).expect("new request");
        namespaces.finish_list(
            current,
            Ok(vec!["shop".to_owned(), "batch".to_owned()]),
            now,
        );
        assert_eq!(
            namespaces.known(["shop", "loaded"].into_iter()),
            ["batch", "loaded", "shop", "typed"]
        );

        namespaces.refresh_list();
        let refused = namespaces.begin_list(now).expect("refresh");
        namespaces.finish_list(refused, Err(CoreError::Forbidden("no".to_owned())), now);
        assert!(namespaces.is_limited());
    }

    #[test]
    fn a_failed_namespace_list_is_asked_again_but_a_refused_one_is_not() {
        let now = Instant::now();
        let later = now + LIST_RETRY;
        let down = || Err(CoreError::Unreachable("down".to_owned()));
        let mut namespaces = Namespaces::default();
        let first = namespaces.begin_list(now).expect("first request");
        namespaces.finish_list(first, down(), now);
        // An outage says nothing about the rights of the user.
        assert!(!namespaces.is_limited());
        assert!(namespaces.begin_list(now).is_none());
        let second = namespaces.begin_list(later).expect("retry");
        assert!(namespaces.begin_list(later).is_none());

        // A refresh replaces the retry that has not answered yet.
        namespaces.refresh_list();
        let third = namespaces.begin_list(later).expect("refresh");
        namespaces.finish_list(second, down(), later);
        namespaces.finish_list(third, Ok(vec!["shop".to_owned()]), later);
        assert_eq!(namespaces.known(std::iter::empty()), ["shop"]);

        namespaces.refresh_list();
        let refused = namespaces.begin_list(later).expect("refresh");
        namespaces.finish_list(refused, Err(CoreError::Forbidden("no".to_owned())), later);
        assert!(namespaces.begin_list(later + LIST_RETRY * 2).is_none());
        namespaces.refresh_list();
        assert!(namespaces.begin_list(later).is_some());
    }

    #[test]
    fn typed_namespaces_are_checked_and_saved_before_use() {
        let mut namespaces = Namespaces::default();
        assert!(namespaces.remember("Not Valid", |_| Ok(())).is_err());
        let failed = namespaces.remember("shop", |_| Err(CoreError::Store("full".to_owned())));
        assert!(failed.is_err());
        assert!(namespaces.remembered.is_empty());

        let mut saved = Vec::new();
        let added = namespaces.remember(" shop ", |names| {
            saved = names.to_vec();
            Ok(())
        });
        assert_eq!(added.as_deref(), Ok("shop"));
        assert_eq!(saved, ["shop"]);
        namespaces.forget("shop", |_| Ok(())).expect("forget");
        assert!(namespaces.remembered.is_empty());
    }

    #[test]
    fn denials_name_the_missing_rights() {
        let denied = |scope| ScopedError {
            error: CoreError::Forbidden("refused".to_owned()),
            scope,
            fell_back: false,
        };
        let text = load_error_text(&denied(namespace("shop")), "nav-deployments");
        assert!(text.contains("refused"));
        assert!(text.contains("kubectl auth can-i list deployments.apps -n shop"));
        let text = load_error_text(&denied(ListScope::Cluster), "nav-nodes");
        assert!(text.contains("kubectl auth can-i list nodes"));
        assert!(!text.contains("namespaces"));
        let text = watch_error_text(
            &CoreError::Forbidden("refused".to_owned()),
            "nav-pods",
            &ListScope::Cluster,
        );
        assert!(text.contains("kubectl auth can-i watch pods --all-namespaces"));
        for verb in ["list", "watch"] {
            let refused = CoreError::Forbidden(format!(
                "pods is forbidden: User \"dev\" cannot {verb} resource \"pods\" in API group \"\""
            ));
            let text = watch_error_text(&refused, "nav-pods", &ListScope::Cluster);
            assert!(text.contains(&format!("kubectl auth can-i {verb} pods")));
        }
        let text = load_error_text(&denied(namespace("shop")), "nav-releases");
        assert!(text.contains("can-i list secrets -n shop"));
        // Other failures are left alone.
        let down = CoreError::Unreachable("down".to_owned());
        assert_eq!(
            watch_error_text(&down, "nav-pods", &ListScope::Cluster),
            down.to_string()
        );
    }
}
