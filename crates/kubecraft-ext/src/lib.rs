//! Extension contract and active WebAssembly host for Kubecraft.
//!
//! Extensions live in `<config>/extensions/<name>/` as an `extension.toml` manifest and an
//! `extension.wasm` module. The host runs modules in the pure-Rust Wasmi interpreter with
//! fuel metering and no imports, using the small JSON ABI described in `docs/EXTENSIONS.md`.
//! The manifest's capability list is validated now and enforced when host imports are added.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::Deserialize;
use serde_json::Value;
use wasmi::{Config, Engine, Instance, Linker, Memory, Module, Store};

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

// ------------------------------------------------------------------ host ABI

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionCommand {
    pub extension_id: String,
    pub id: String,
    pub title: String,
    pub description: Option<String>,
}

/// Declarative view node rendered by Kubecraft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiNode {
    Heading(String),
    Text(String),
    Badge(String),
    Button {
        id: String,
        label: String,
    },
    Table {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
}

#[derive(Debug, Deserialize)]
struct RawCommand {
    id: String,
    title: String,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawColumn {
    title: String,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RawNode {
    Heading {
        text: String,
    },
    Text {
        text: String,
    },
    Badge {
        text: String,
    },
    Button {
        id: String,
        text: String,
    },
    Table {
        columns: Vec<RawColumn>,
        rows: Vec<Vec<String>>,
    },
}

#[derive(Clone, Debug)]
struct LoadedExtension {
    manifest: Manifest,
    dir_name: String,
    wasm: Vec<u8>,
}

/// Loaded extensions and per-extension errors.
pub struct ExtensionHost {
    dir: PathBuf,
    engine: Engine,
    extensions: Vec<LoadedExtension>,
    errors: Vec<String>,
    commands: Vec<ExtensionCommand>,
}

const WASM_FILE: &str = "extension.wasm";
const WAT_FILE: &str = "extension.wat";
const MANIFEST_FILE: &str = "extension.toml";
const MAX_OUTPUT_BYTES: usize = 1 << 20;
const MAX_INPUT_BYTES: usize = 64 << 10;
const FUEL_PER_CALL: u64 = 2_000_000;

impl ExtensionHost {
    /// Directory scanned by default: `$KUBECRAFT_EXTENSIONS_DIR` or `<config>/extensions`.
    pub fn default_dir() -> PathBuf {
        if let Some(path) = std::env::var_os("KUBECRAFT_EXTENSIONS_DIR") {
            return PathBuf::from(path);
        }
        ProjectDirs::from("app", "kubecraft", "Kubecraft")
            .map(|dirs| dirs.config_dir().join("extensions"))
            .unwrap_or_else(|| PathBuf::from("extensions"))
    }

    /// Loads every extension under `dir`; failing extensions are reported in [`Self::errors`].
    pub fn load(dir: PathBuf) -> Self {
        let mut config = Config::default();
        config.consume_fuel(true);
        let engine = Engine::new(&config);
        let mut host = Self {
            dir,
            engine,
            extensions: Vec::new(),
            errors: Vec::new(),
            commands: Vec::new(),
        };
        host.scan();
        host
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn errors(&self) -> &[String] {
        &self.errors
    }

    pub fn commands(&self) -> &[ExtensionCommand] {
        &self.commands
    }

    fn scan(&mut self) {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                self.errors.push(format!("{}: {error}", self.dir.display()));
                return;
            }
        };
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        dirs.sort();
        for dir in dirs {
            match self.load_one(&dir) {
                Ok(extension) => {
                    for command in self.read_commands(&extension) {
                        self.commands.push(command);
                    }
                    self.extensions.push(extension);
                }
                Err(error) => {
                    let name = dir
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| dir.display().to_string());
                    self.errors.push(format!("{name}: {error}"));
                }
            }
        }
    }

    fn load_one(&self, dir: &Path) -> Result<LoadedExtension, String> {
        let manifest_text = fs::read_to_string(dir.join(MANIFEST_FILE))
            .map_err(|error| format!("could not read {MANIFEST_FILE}: {error}"))?;
        let manifest = parse_manifest(&manifest_text).map_err(|error| error.to_string())?;
        let wasm = match fs::read(dir.join(WASM_FILE)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::read(dir.join(WAT_FILE))
                    .map_err(|error| format!("could not read {WASM_FILE} or {WAT_FILE}: {error}"))?
            }
            Err(error) => return Err(format!("could not read {WASM_FILE}: {error}")),
        };
        // Validate the module and its ABI before accepting the extension.
        self.instantiate(&wasm)?;
        let dir_name = dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        Ok(LoadedExtension {
            manifest,
            dir_name,
            wasm,
        })
    }

    fn instantiate(&self, wasm: &[u8]) -> Result<(Store<()>, Instance, Memory), String> {
        let module = Module::new(&self.engine, wasm).map_err(|error| error.to_string())?;
        let mut store = Store::new(&self.engine, ());
        store
            .set_fuel(FUEL_PER_CALL)
            .map_err(|error| error.to_string())?;
        let linker = Linker::new(&self.engine);
        let instance = linker
            .instantiate_and_start(&mut store, &module)
            .map_err(|error| error.to_string())?;
        let memory = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| "module does not export `memory`".to_owned())?;
        instance
            .get_typed_func::<(i32, i32), i64>(&store, "kubecraft_render")
            .map_err(|_| "module does not export `kubecraft_render(i32, i32) -> i64`".to_owned())?;
        instance
            .get_typed_func::<i32, i32>(&store, "kubecraft_alloc")
            .map_err(|_| "module does not export `kubecraft_alloc(i32) -> i32`".to_owned())?;
        Ok((store, instance, memory))
    }

    fn read_commands(&mut self, extension: &LoadedExtension) -> Vec<ExtensionCommand> {
        let result = (|| -> Result<Vec<RawCommand>, String> {
            let (mut store, instance, memory) = self.instantiate(&extension.wasm)?;
            let func = instance
                .get_typed_func::<(), i64>(&store, "kubecraft_commands")
                .map_err(|_| "module does not export `kubecraft_commands() -> i64`".to_owned())?;
            let packed = func
                .call(&mut store, ())
                .map_err(|error| error.to_string())?;
            let (ptr, len) = unpack(packed);
            let text = read_guest(&memory, &store, ptr, len)?;
            parse_commands_text(&text)
        })();
        match result {
            Ok(commands) => commands
                .into_iter()
                .map(|command| ExtensionCommand {
                    extension_id: extension.manifest.id.clone(),
                    id: command.id,
                    title: command.title,
                    description: command.description,
                })
                .collect(),
            Err(error) => {
                self.errors.push(format!("{}: {error}", extension.dir_name));
                Vec::new()
            }
        }
    }

    /// Runs a command's exported view, optionally with a button action id.
    pub fn render(
        &self,
        extension_id: &str,
        command_id: &str,
        action: Option<&str>,
    ) -> Result<Vec<UiNode>, String> {
        let extension = self
            .extensions
            .iter()
            .find(|extension| extension.manifest.id == extension_id)
            .ok_or_else(|| format!("extension `{extension_id}` is not loaded"))?;
        let request = serde_json::json!({ "command": command_id, "action": action });
        let request = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
        if request.len() > MAX_INPUT_BYTES {
            return Err("render request is too large".to_owned());
        }
        let (mut store, instance, memory) = self.instantiate(&extension.wasm)?;
        let alloc = instance
            .get_typed_func::<i32, i32>(&store, "kubecraft_alloc")
            .map_err(|error| error.to_string())?;
        let ptr = alloc
            .call(&mut store, request.len() as i32)
            .map_err(|error| error.to_string())?;
        if ptr < 0 {
            return Err("kubecraft_alloc returned a negative pointer".to_owned());
        }
        memory
            .write(&mut store, ptr as usize, &request)
            .map_err(|error| error.to_string())?;
        let render = instance
            .get_typed_func::<(i32, i32), i64>(&store, "kubecraft_render")
            .map_err(|error| error.to_string())?;
        store
            .set_fuel(FUEL_PER_CALL)
            .map_err(|error| error.to_string())?;
        let packed = render
            .call(&mut store, (ptr, request.len() as i32))
            .map_err(|error| error.to_string())?;
        let (ptr, len) = unpack(packed);
        let text = read_guest(&memory, &store, ptr, len)?;
        parse_view_text(&text)
    }
}

fn unpack(packed: i64) -> (u32, u32) {
    let bits = packed as u64;
    (bits as u32, (bits >> 32) as u32)
}

fn read_guest(memory: &Memory, store: &Store<()>, ptr: u32, len: u32) -> Result<String, String> {
    let len = len as usize;
    if len > MAX_OUTPUT_BYTES {
        return Err(format!("extension output exceeds {MAX_OUTPUT_BYTES} bytes"));
    }
    let start = ptr as usize;
    let end = start
        .checked_add(len)
        .ok_or_else(|| "guest pointer overflow".to_owned())?;
    let data = memory.data(store);
    let slice = data
        .get(start..end)
        .ok_or_else(|| "guest output is outside linear memory".to_owned())?;
    String::from_utf8(slice.to_vec()).map_err(|error| format!("invalid UTF-8 output: {error}"))
}

fn parse_commands_text(text: &str) -> Result<Vec<RawCommand>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|error| format!("invalid commands JSON: {error}"))?;
    let items = match &value {
        Value::Array(_) => value,
        Value::Object(map) => map
            .get("commands")
            .cloned()
            .ok_or_else(|| "commands JSON must be an array or {\"commands\": [...]}".to_owned())?,
        _ => return Err("commands JSON must be an array".to_owned()),
    };
    let commands: Vec<RawCommand> =
        serde_json::from_value(items).map_err(|error| format!("invalid command entry: {error}"))?;
    for command in &commands {
        if command.id.trim().is_empty() || command.title.trim().is_empty() {
            return Err("command id and title must not be empty".to_owned());
        }
    }
    Ok(commands)
}

fn parse_view_text(text: &str) -> Result<Vec<UiNode>, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|error| format!("invalid view JSON: {error}"))?;
    let nodes_value = match &value {
        Value::Array(_) => value.clone(),
        Value::Object(map) => map
            .get("nodes")
            .cloned()
            .ok_or_else(|| "view JSON must be an array or {\"nodes\": [...]}".to_owned())?,
        _ => return Err("view JSON must be an array or object".to_owned()),
    };
    let raw: Vec<RawNode> = serde_json::from_value(nodes_value)
        .map_err(|error| format!("invalid view node: {error}"))?;
    Ok(raw
        .into_iter()
        .map(|node| match node {
            RawNode::Heading { text } => UiNode::Heading(text),
            RawNode::Text { text } => UiNode::Text(text),
            RawNode::Badge { text } => UiNode::Badge(text),
            RawNode::Button { id, text } => UiNode::Button { id, label: text },
            RawNode::Table { columns, rows } => UiNode::Table {
                columns: columns.into_iter().map(|column| column.title).collect(),
                rows,
            },
        })
        .collect())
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

    fn wat_escape(text: &str) -> String {
        text.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
    }

    fn demo_wat(commands: &str, view: &str) -> String {
        let commands_packed = ((commands.len() as u64) << 32) | 1024;
        let view_packed = ((view.len() as u64) << 32) | 2048;
        format!(
            r#"(module
                (memory (export "memory") 1)
                (data (i32.const 1024) "{commands}")
                (data (i32.const 2048) "{view}")
                (func (export "kubecraft_alloc") (param i32) (result i32) i32.const 8192)
                (func (export "kubecraft_commands") (result i64) i64.const {commands_packed})
                (func (export "kubecraft_render") (param i32 i32) (result i64) i64.const {view_packed}))"#,
            commands = wat_escape(commands),
            view = wat_escape(view),
        )
    }

    #[test]
    fn loads_wasm_extension_and_renders_declarative_view() {
        let root = tempfile::tempdir().expect("temp dir");
        let ext_dir = root.path().join("hello");
        fs::create_dir_all(&ext_dir).expect("extension dir");
        let manifest = VALID.replace("kubecraft.example.pod-inspector", "kubecraft.example.hello");
        fs::write(ext_dir.join("extension.toml"), manifest).expect("manifest");
        let commands = r#"[{"id":"hello","title":"Hello from Wasm","description":"Demo command"}]"#;
        let view = r#"{"nodes":[
            {"kind":"heading","text":"Hello from Wasm"},
            {"kind":"text","text":"Rendered from a WebAssembly module."},
            {"kind":"badge","text":"wasm"},
            {"kind":"table","columns":[{"title":"Pod"},{"title":"State"}],"rows":[["api-1","Running"]]},
            {"kind":"button","id":"refresh","text":"Reload"}
        ]}"#;
        fs::write(ext_dir.join("extension.wasm"), demo_wat(commands, view)).expect("wasm");
        let host = ExtensionHost::load(root.path().to_path_buf());
        assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
        assert_eq!(host.commands().len(), 1);
        assert_eq!(host.commands()[0].id, "hello");
        assert_eq!(host.commands()[0].extension_id, "kubecraft.example.hello");
        let nodes = host
            .render("kubecraft.example.hello", "hello", None)
            .expect("renders");
        assert_eq!(nodes[0], UiNode::Heading("Hello from Wasm".to_owned()));
        assert_eq!(nodes[2], UiNode::Badge("wasm".to_owned()));
        assert_eq!(
            nodes[3],
            UiNode::Table {
                columns: vec!["Pod".to_owned(), "State".to_owned()],
                rows: vec![vec!["api-1".to_owned(), "Running".to_owned()]],
            }
        );
        assert_eq!(
            nodes[4],
            UiNode::Button {
                id: "refresh".to_owned(),
                label: "Reload".to_owned()
            }
        );
    }

    #[test]
    fn broken_extension_is_reported_and_skipped() {
        let root = tempfile::tempdir().expect("temp dir");
        let broken = root.path().join("broken");
        fs::create_dir_all(&broken).expect("dir");
        fs::write(broken.join("extension.toml"), "not a manifest").expect("write");
        let host = ExtensionHost::load(root.path().to_path_buf());
        assert_eq!(host.errors().len(), 1);
        assert!(host.commands().is_empty());
    }
}
