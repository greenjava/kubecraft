use std::fmt;

/// An error from the Kubernetes back end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreError {
    /// The kubeconfig file could not be read or parsed.
    Kubeconfig(String),
    /// A client could not be built for the requested context.
    Connect(String),
    /// A Kubernetes API operation failed.
    ///
    /// This covers HTTP error responses, response decoding failures and client-side API
    /// operation errors; it is not by itself a reachability signal.
    Api(String),
    /// The API server refused the request because RBAC does not allow it.
    Forbidden(String),
    /// A Kubernetes API request could not complete because the server was unreachable.
    Unreachable(String),
    /// A local validation, request input or non-API operation error.
    Invalid(String),
    /// A log or exec stream failed while transferring data.
    Stream(String),
    /// An operation exceeded its deadline.
    Timeout(String),
    /// A custom kubeconfig could not be stored or listed.
    Store(String),
    /// Application preferences could not be stored or read.
    Preferences(String),
    /// One or more kubeconfig files could not be read while discovering MCP contexts.
    Contexts(String),
    /// A Helm command failed or helm is not installed.
    Helm(String),
    /// Kubecraft could not check for, download or install its own update.
    Update(String),
}

impl CoreError {
    /// Converts a kube client error, keeping transport failures distinguishable.
    ///
    /// HTTP responses ([`kube::Error::Api`]), response decoding and other kube client errors
    /// stay [`CoreError::Api`]; transport, TLS and other non-response failures become
    /// [`CoreError::Unreachable`]. `Api` is a broad operation error, not a guarantee that the
    /// API server answered.
    pub fn from_kube(error: kube::Error) -> Self {
        let message = match &error {
            // The server's sentence already names the user, verb, resource and namespace.
            kube::Error::Api(status) if status.code == 403 && !status.message.is_empty() => {
                status.message.clone()
            }
            _ => error.to_string(),
        };
        Self::from_kube_with(&error, message)
    }

    /// Converts a kube client error using a caller-formatted message.
    pub fn from_kube_with(error: &kube::Error, message: String) -> Self {
        match error {
            kube::Error::Api(status) if status.code == 403 => Self::Forbidden(message),
            // HTTP API errors and response decoding belong to API operations.
            kube::Error::Api(_) | kube::Error::SerdeError(_) | kube::Error::FromUtf8(_) => {
                Self::Api(message)
            }
            // Local request construction, configuration and discovery failures.
            kube::Error::HttpError(_)
            | kube::Error::BuildRequest(_)
            | kube::Error::ProxyProtocolUnsupported { .. }
            | kube::Error::ProxyProtocolDisabled { .. }
            | kube::Error::InferConfig(_)
            | kube::Error::InferKubeconfig(_)
            | kube::Error::Discovery(_)
            | kube::Error::Auth(_) => Self::Invalid(message),
            // Stream framing/protocol failures are not reachability failures.
            kube::Error::LinesCodecMaxLineLengthExceeded => Self::Stream(message),
            // Transport, TLS, connection upgrade and mid-stream I/O failures.
            kube::Error::HyperError(_)
            | kube::Error::Service(_)
            | kube::Error::ReadEvents(_)
            | kube::Error::RustlsTls(_)
            | kube::Error::TlsRequired
            | kube::Error::UpgradeConnection(_) => Self::Unreachable(message),
        }
    }

    /// Whether missing RBAC rights caused this error. Helm only reports them as text.
    pub fn is_forbidden(&self) -> bool {
        match self {
            Self::Forbidden(_) => true,
            Self::Helm(message) => message.contains(" is forbidden: "),
            _ => false,
        }
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Kubeconfig(message) => write!(f, "kubeconfig: {message}"),
            Self::Connect(message) => write!(f, "connection: {message}"),
            Self::Api(message) | Self::Forbidden(message) => {
                write!(f, "Kubernetes API: {message}")
            }
            Self::Unreachable(message) => write!(f, "Kubernetes API unreachable: {message}"),
            Self::Invalid(message) | Self::Timeout(message) => write!(f, "{message}"),
            Self::Stream(message) => write!(f, "stream: {message}"),
            Self::Store(message) => write!(f, "kubeconfig store: {message}"),
            Self::Preferences(message) => write!(f, "preferences: {message}"),
            Self::Contexts(message) => write!(f, "context discovery: {message}"),
            Self::Helm(message) => write!(f, "Helm: {message}"),
            Self::Update(message) => write!(f, "update: {message}"),
        }
    }
}

impl std::error::Error for CoreError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kube_api_errors_stay_api_errors_and_denials_are_recognized() {
        let error = |code: u16, reason: &str| {
            let status: kube::core::Status = serde_json::from_value(serde_json::json!({
                "status": "Failure",
                "message": "pods cannot be listed",
                "reason": reason,
                "code": code
            }))
            .expect("valid status");
            CoreError::from_kube(kube::Error::Api(Box::new(status)))
        };
        let missing = error(404, "NotFound");
        assert!(matches!(missing, CoreError::Api(_)));
        assert!(!missing.is_forbidden());
        let denied = error(403, "Forbidden");
        assert!(matches!(denied, CoreError::Forbidden(_)));
        assert!(denied.is_forbidden());
        assert_eq!(denied.to_string(), "Kubernetes API: pods cannot be listed");
        assert!(
            CoreError::Helm("secrets is forbidden: User \"dev\" cannot list".to_owned())
                .is_forbidden()
        );
    }

    #[test]
    fn kube_response_decoding_errors_stay_api_errors() {
        let parse_error = serde_json::from_str::<i32>("not json").expect_err("invalid json");
        let error = CoreError::from_kube(kube::Error::SerdeError(parse_error));
        assert!(matches!(error, CoreError::Api(_)));
    }

    #[test]
    fn kube_non_response_errors_are_unreachable() {
        let error = CoreError::from_kube(kube::Error::TlsRequired);
        assert!(matches!(error, CoreError::Unreachable(_)));
        assert!(error.to_string().contains("unreachable"));
    }

    #[test]
    fn kube_local_and_stream_errors_are_classified() {
        let local = CoreError::from_kube(kube::Error::ProxyProtocolDisabled {
            proxy_url: Box::new("127.0.0.1:80".parse().expect("valid uri")),
            protocol_feature: "socks5",
        });
        assert!(matches!(local, CoreError::Invalid(_)));
        let stream = CoreError::from_kube(kube::Error::LinesCodecMaxLineLengthExceeded);
        assert!(matches!(stream, CoreError::Stream(_)));
        let read = CoreError::from_kube(kube::Error::ReadEvents(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "broken pipe",
        )));
        assert!(matches!(read, CoreError::Unreachable(_)));
    }

    #[test]
    fn non_transport_errors_carry_neutral_messages() {
        assert_eq!(
            CoreError::Invalid("invalid YAML".to_owned()).to_string(),
            "invalid YAML"
        );
        assert_eq!(
            CoreError::Timeout("exec timed out".to_owned()).to_string(),
            "exec timed out"
        );
        assert_eq!(
            CoreError::Stream("broken pipe".to_owned()).to_string(),
            "stream: broken pipe"
        );
    }
}
