//! Which namespaces a list, a watch or a metrics request covers.
//!
//! Credentials often have rights in a few namespaces only, so every namespaced request takes
//! a [`ListScope`]. A [`ScopeRequest`] adds the fallback used when the API server refuses to
//! list a kind in all namespaces. Nothing here depends on a built-in kind: [`namespaced_api`]
//! and [`with_fallback`] work for any [`ApiResource`], custom resources included.

use std::future::Future;

use kube::Client;
use kube::api::{Api, ApiResource, DynamicObject};
use kube::discovery::Scope;

use crate::error::CoreError;

/// The namespace Kubernetes uses when a kubeconfig context does not name one.
pub const DEFAULT_NAMESPACE: &str = "default";

/// The namespaces one request covers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ListScope {
    /// Every namespace, or the whole cluster for cluster-scoped kinds.
    #[default]
    Cluster,
    /// One namespace.
    Namespace(String),
}

impl ListScope {
    /// The namespace of a namespaced scope.
    pub fn namespace(&self) -> Option<&str> {
        match self {
            Self::Cluster => None,
            Self::Namespace(namespace) => Some(namespace),
        }
    }
}

/// What the user asked to see, and where to look when that is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeRequest {
    /// The namespace the user picked; `None` asks for all of them.
    pub selected: Option<String>,
    /// The namespace to use when listing all of them is forbidden.
    pub fallback: String,
}

impl ScopeRequest {
    /// Builds a request falling back to the namespace of the kubeconfig context, or to
    /// `default` when it has none.
    pub fn new(selected: Option<String>, context_namespace: Option<&str>) -> Self {
        let fallback = context_namespace
            .map(str::trim)
            .filter(|namespace| !namespace.is_empty())
            .unwrap_or(DEFAULT_NAMESPACE)
            .to_owned();
        Self { selected, fallback }
    }

    /// The scope to try first. Cluster-scoped kinds ignore the picked namespace.
    pub fn first(&self, namespaced: bool) -> ListScope {
        match &self.selected {
            Some(namespace) if namespaced => ListScope::Namespace(namespace.clone()),
            _ => ListScope::Cluster,
        }
    }

    /// The scope to try after `tried` failed, if another one makes sense. Only a refused
    /// cluster-wide request for a namespaced kind has one; a namespace the user picked is
    /// never silently replaced.
    pub fn after_error(
        &self,
        namespaced: bool,
        tried: &ListScope,
        error: &CoreError,
    ) -> Option<ListScope> {
        (namespaced && *tried == ListScope::Cluster && error.is_forbidden())
            .then(|| ListScope::Namespace(self.fallback.clone()))
    }
}

/// A result with the scope that produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scoped<T> {
    pub value: T,
    pub scope: ListScope,
    /// Listing all namespaces was refused, so `scope` is the fallback namespace.
    pub fell_back: bool,
}

/// A failure with the last scope that was tried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedError {
    pub error: CoreError,
    pub scope: ListScope,
    /// Listing all namespaces was refused before the fallback failed as well.
    pub fell_back: bool,
}

/// Runs `list` for the requested scope, then for the fallback namespace when listing all
/// namespaces is forbidden.
pub async fn with_fallback<T, F>(
    request: &ScopeRequest,
    namespaced: bool,
    mut list: impl FnMut(ListScope) -> F,
) -> Result<Scoped<T>, ScopedError>
where
    F: Future<Output = Result<T, CoreError>>,
{
    let mut scope = request.first(namespaced);
    let mut fell_back = false;
    loop {
        match list(scope.clone()).await {
            Ok(value) => {
                return Ok(Scoped {
                    value,
                    scope,
                    fell_back,
                });
            }
            Err(error) => match request.after_error(namespaced, &scope, &error) {
                Some(next) => {
                    scope = next;
                    fell_back = true;
                }
                None => {
                    return Err(ScopedError {
                        error,
                        scope,
                        fell_back,
                    });
                }
            },
        }
    }
}

/// An API handle for any kind, limited to `scope`. A cluster-scoped kind ignores it.
pub fn namespaced_api(
    client: Client,
    resource: &ApiResource,
    namespaced: bool,
    scope: &ListScope,
) -> Api<DynamicObject> {
    if !namespaced {
        return Api::dynamic(client, resource, &Scope::Cluster);
    }
    let api = Api::dynamic(client, resource, &Scope::Namespaced);
    match scope.namespace() {
        Some(namespace) => api.constrain(namespace),
        None => api,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(selected: Option<&str>) -> ScopeRequest {
        ScopeRequest::new(selected.map(str::to_owned), Some("team-a"))
    }

    fn forbidden() -> CoreError {
        CoreError::Forbidden("pods is forbidden".to_owned())
    }

    fn namespace(name: &str) -> ListScope {
        ListScope::Namespace(name.to_owned())
    }

    /// Answers each scope with `answer` and records the scopes that were tried.
    async fn run(
        request: &ScopeRequest,
        namespaced: bool,
        answer: impl Fn(&ListScope) -> Result<(), CoreError>,
    ) -> (Result<Scoped<()>, ScopedError>, Vec<ListScope>) {
        let mut tried = Vec::new();
        let result = with_fallback(request, namespaced, |scope| {
            let result = answer(&scope);
            tried.push(scope);
            async move { result }
        })
        .await;
        (result, tried)
    }

    #[test]
    fn the_picked_namespace_only_limits_namespaced_kinds() {
        assert_eq!(request(Some("shop")).first(true), namespace("shop"));
        assert_eq!(request(Some("shop")).first(false), ListScope::Cluster);
        assert_eq!(request(None).first(true), ListScope::Cluster);
    }

    #[test]
    fn the_fallback_is_the_context_namespace_or_default() {
        assert_eq!(request(None).fallback, "team-a");
        assert_eq!(ScopeRequest::new(None, None).fallback, "default");
        assert_eq!(ScopeRequest::new(None, Some("  ")).fallback, "default");
    }

    #[tokio::test]
    async fn a_forbidden_cluster_list_falls_back_once() {
        let (result, tried) = run(&request(None), true, |scope| match scope {
            ListScope::Cluster => Err(forbidden()),
            ListScope::Namespace(_) => Ok(()),
        })
        .await;
        let scoped = result.expect("the fallback answers");
        assert_eq!(scoped.scope, namespace("team-a"));
        assert!(scoped.fell_back);
        assert_eq!(tried, [ListScope::Cluster, namespace("team-a")]);

        let (result, tried) = run(&request(None), true, |_| Err(forbidden())).await;
        let failure = result.expect_err("both scopes are refused");
        assert_eq!(failure.scope, namespace("team-a"));
        assert!(failure.fell_back);
        assert_eq!(tried.len(), 2);
    }

    #[tokio::test]
    async fn nothing_else_falls_back() {
        // A namespace the user picked.
        let (result, tried) = run(&request(Some("shop")), true, |_| Err(forbidden())).await;
        assert!(!result.expect_err("refused").fell_back);
        assert_eq!(tried, [namespace("shop")]);
        // A cluster-scoped kind.
        let (result, tried) = run(&request(None), false, |_| Err(forbidden())).await;
        assert_eq!(result.expect_err("refused").scope, ListScope::Cluster);
        assert_eq!(tried, [ListScope::Cluster]);
        // Another failure.
        let (result, tried) = run(&request(None), true, |_| {
            Err(CoreError::Unreachable("down".to_owned()))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(tried, [ListScope::Cluster]);
    }
}
