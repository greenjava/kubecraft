//! Extension contract for Kubecraft.
//!
//! Extensions are WebAssembly components (see `wit/kubecraft-extension.wit`) described by an
//! `extension.toml` manifest. The manifest declares which cluster capabilities the host may
//! grant. This crate currently defines and validates the manifest format; the WebAssembly
//! runtime and host bridge arrive with the extension host milestone.

use std::fmt;

use serde::Deserialize;

/// The manifest API version this Kubecraft release understands.
pub const MANIFEST_API_VERSION: u32 = 1;

/// Parsed `extension.toml`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Reverse-DNS or simple lowercase identifier, unique in the installation.
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// Semantic version of the extension.
    pub version: String,
    /// Manifest format version; must equal [`MANIFEST_API_VERSION`].
    pub api_version: u32,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub capabilities: Capabilities,
}

/// Cluster and host capabilities an extension requests. Nothing is granted unless listed.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    /// Resource kinds the extension may read, for example `pods` or `deployments.apps`.
    #[serde(default)]
    pub read: Vec<String>,
    /// Resource kinds the extension may modify.
    #[serde(default)]
    pub write: Vec<String>,
    /// Whether the extension may read pod logs.
    #[serde(default)]
    pub logs: bool,
    /// Whether the extension may run commands in containers.
    #[serde(default)]
    pub exec: bool,
}

impl Capabilities {
    /// Whether `kind` may be read according to this request.
    pub fn allows_read(&self, kind: &str) -> bool {
        self.read
            .iter()
            .any(|pattern| pattern == "*" || pattern.eq_ignore_ascii_case(kind))
    }
}

/// Why a manifest was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestError {
    Syntax(String),
    UnsupportedApiVersion { found: u32, supported: u32 },
    InvalidField { field: &'static str, reason: String },
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(message) => write!(f, "invalid extension manifest: {message}"),
            Self::UnsupportedApiVersion { found, supported } => {
                write!(
                    f,
                    "unsupported manifest api_version {found} (this build supports {supported})"
                )
            }
            Self::InvalidField { field, reason } => {
                write!(f, "invalid manifest field `{field}`: {reason}")
            }
        }
    }
}

impl std::error::Error for ManifestError {}

/// Parses and validates an `extension.toml` document.
pub fn parse_manifest(source: &str) -> Result<Manifest, ManifestError> {
    let manifest: Manifest =
        toml::from_str(source).map_err(|error| ManifestError::Syntax(error.to_string()))?;
    validate(&manifest)?;
    Ok(manifest)
}

/// Checks the invariants a manifest must satisfy before the host loads it.
pub fn validate(manifest: &Manifest) -> Result<(), ManifestError> {
    if manifest.api_version != MANIFEST_API_VERSION {
        return Err(ManifestError::UnsupportedApiVersion {
            found: manifest.api_version,
            supported: MANIFEST_API_VERSION,
        });
    }
    if !valid_id(&manifest.id) {
        return Err(ManifestError::InvalidField {
            field: "id",
            reason:
                "use lowercase ASCII letters, digits, `-` and `.`, starting with a letter or digit"
                    .to_owned(),
        });
    }
    if manifest.name.trim().is_empty() {
        return Err(ManifestError::InvalidField {
            field: "name",
            reason: "must not be empty".to_owned(),
        });
    }
    if !valid_version(&manifest.version) {
        return Err(ManifestError::InvalidField {
            field: "version",
            reason: "expected major.minor.patch with optional pre-release or build suffix"
                .to_owned(),
        });
    }
    for (field, patterns) in [
        ("capabilities.read", &manifest.capabilities.read),
        ("capabilities.write", &manifest.capabilities.write),
    ] {
        for pattern in patterns {
            if pattern.trim().is_empty() || pattern.chars().any(char::is_whitespace) {
                return Err(ManifestError::InvalidField {
                    field,
                    reason: format!("`{pattern}` is not a resource pattern"),
                });
            }
        }
    }
    Ok(())
}

fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '.')
        && !id.contains("..")
}

fn valid_version(version: &str) -> bool {
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit()))
        && !version.starts_with('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"
id = "kubecraft.example.pod-inspector"
name = "Pod Inspector"
version = "0.1.0"
api_version = 1

[capabilities]
read = ["pods", "namespaces"]
logs = true
"#;

    #[test]
    fn valid_manifest_parses() {
        let manifest = parse_manifest(VALID).expect("manifest");
        assert_eq!(manifest.id, "kubecraft.example.pod-inspector");
        assert!(manifest.capabilities.allows_read("pods"));
        assert!(!manifest.capabilities.allows_read("secrets"));
        assert!(manifest.capabilities.logs);
        assert!(!manifest.capabilities.exec);
    }

    #[test]
    fn unsupported_api_version_is_refused() {
        let source = VALID.replace("api_version = 1", "api_version = 2");
        assert_eq!(
            parse_manifest(&source),
            Err(ManifestError::UnsupportedApiVersion {
                found: 2,
                supported: 1
            })
        );
    }

    #[test]
    fn bad_id_is_refused() {
        let source = VALID.replace("kubecraft.example.pod-inspector", "Kubecraft/Evil");
        assert!(matches!(
            parse_manifest(&source),
            Err(ManifestError::InvalidField { field: "id", .. })
        ));
    }

    #[test]
    fn unknown_fields_are_refused() {
        let source = format!("{VALID}\nunknown = true\n");
        assert!(matches!(
            parse_manifest(&source),
            Err(ManifestError::Syntax(_))
        ));
    }

    #[test]
    fn wildcard_read_capability_allows_any_kind() {
        let manifest = parse_manifest(&VALID.replace(r#"["pods", "namespaces"]"#, r#"["*"]"#))
            .expect("manifest");
        assert!(manifest.capabilities.allows_read("secrets"));
    }
}
