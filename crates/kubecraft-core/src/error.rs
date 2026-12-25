use std::fmt;

/// An error from the Kubernetes back end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreError {
    /// The kubeconfig file could not be read or parsed.
    Kubeconfig(String),
    /// A client could not be built for the requested context.
    Connect(String),
    /// A Kubernetes API request failed.
    Api(String),
    /// A custom kubeconfig could not be stored or listed.
    Store(String),
    /// One or more kubeconfig files could not be read while discovering MCP contexts.
    Contexts(String),
    /// A Helm command failed or helm is not installed.
    Helm(String),
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kubeconfig(message) => write!(f, "kubeconfig: {message}"),
            Self::Connect(message) => write!(f, "connection: {message}"),
            Self::Api(message) => write!(f, "Kubernetes API: {message}"),
            Self::Store(message) => write!(f, "kubeconfig store: {message}"),
            Self::Contexts(message) => write!(f, "context discovery: {message}"),
            Self::Helm(message) => write!(f, "Helm: {message}"),
        }
    }
}

impl std::error::Error for CoreError {}
