//! Extension contract and active WebAssembly host for Kubecraft.
//!
//! Extensions live in `<config>/extensions/<name>/` as an `extension.toml` manifest and an
//! `extension.wasm` module. The host runs modules in the pure-Rust Wasmi interpreter with
//! fuel metering and no imports, using the small JSON ABI described in `docs/EXTENSIONS.md`.
//! The manifest's capability list is validated now and enforced when host imports are added.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use wasmi::{Caller, Config, Engine, Extern, Instance, Linker, Memory, Module, Store};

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

/// Cluster data snapshots supplied to a render call, keyed by resource plural
/// (`pods`, `services`, ...). Keys must also be allowed by the manifest's read capability.
#[derive(Clone, Debug, Default)]
pub struct HostAccess {
    resources: BTreeMap<String, String>,
    log_results: BTreeMap<String, Result<String, String>>,
    exec_results: BTreeMap<String, Result<String, String>>,
}

impl HostAccess {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_resources(resources: BTreeMap<String, String>) -> Self {
        Self {
            resources,
            ..Self::default()
        }
    }

    pub fn with_resource(mut self, kind: impl Into<String>, json: impl Into<String>) -> Self {
        self.resources.insert(kind.into(), json.into());
        self
    }

    /// Stores the result of a pending log request for the next render pass.
    pub fn insert_log_result(&mut self, request: &HostRequest, result: Result<String, String>) {
        if let HostRequest::Logs(request) = request {
            self.log_results.insert(log_key(request), result);
        }
    }

    /// Stores the result of a pending exec request for the next render pass.
    pub fn insert_exec_result(&mut self, request: &HostRequest, result: Result<String, String>) {
        if let HostRequest::Exec(request) = request {
            self.exec_results.insert(exec_key(request), result);
        }
    }
}

/// A request from an extension for async host data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostRequest {
    Logs(LogsRequest),
    Exec(ExecRequest),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogsRequest {
    pub namespace: String,
    pub pod: String,
    #[serde(default)]
    pub container: Option<String>,
    #[serde(default)]
    pub tail: Option<i64>,
}

impl LogsRequest {
    fn normalize(&mut self) {
        self.container = self
            .container
            .take()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        self.tail = Some(self.tail.unwrap_or(DEFAULT_LOG_TAIL).clamp(1, MAX_LOG_TAIL));
    }

    fn valid(&self) -> bool {
        !self.namespace.trim().is_empty()
            && !self.pod.trim().is_empty()
            && self.namespace.len() <= 253
            && self.pod.len() <= 253
            && self
                .container
                .as_ref()
                .is_none_or(|value| value.len() <= 253)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRequest {
    pub namespace: String,
    pub pod: String,
    #[serde(default)]
    pub container: Option<String>,
    pub command: Vec<String>,
}

impl ExecRequest {
    fn normalize(&mut self) {
        self.container = self
            .container
            .take()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
    }

    fn valid(&self) -> bool {
        !self.namespace.trim().is_empty()
            && !self.pod.trim().is_empty()
            && self.namespace.len() <= 253
            && self.pod.len() <= 253
            && self
                .container
                .as_ref()
                .is_none_or(|value| value.len() <= 253)
            && !self.command.is_empty()
            && self.command.len() <= 32
            && self
                .command
                .iter()
                .all(|argument| argument.len() <= 1024 && !argument.contains('\0'))
            && self.command.iter().map(String::len).sum::<usize>() <= 8192
    }
}

fn log_key(request: &LogsRequest) -> String {
    serde_json::to_string(request).unwrap_or_default()
}

fn exec_key(request: &ExecRequest) -> String {
    serde_json::to_string(request).unwrap_or_default()
}

/// The result of rendering an extension command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderOutput {
    pub nodes: Vec<UiNode>,
    pub logs: Vec<String>,
    pub pending: Vec<HostRequest>,
}

#[derive(Clone, Debug)]
struct HostState {
    capabilities: Capabilities,
    access: HostAccess,
    logs: Vec<String>,
    pending: Vec<HostRequest>,
}

impl HostState {
    fn new(capabilities: Capabilities, access: HostAccess) -> Self {
        Self {
            capabilities,
            access,
            logs: Vec::new(),
            pending: Vec::new(),
        }
    }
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
const MAX_PENDING_REQUESTS: usize = 4;
const MAX_LOG_TAIL: i64 = 1000;
const DEFAULT_LOG_TAIL: i64 = 200;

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
        self.instantiate(
            &wasm,
            HostState::new(manifest.capabilities.clone(), HostAccess::default()),
        )?;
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

    fn instantiate(
        &self,
        wasm: &[u8],
        state: HostState,
    ) -> Result<(Store<HostState>, Instance, Memory), String> {
        let module = Module::new(&self.engine, wasm).map_err(|error| error.to_string())?;
        let mut store = Store::new(&self.engine, state);
        store
            .set_fuel(FUEL_PER_CALL)
            .map_err(|error| error.to_string())?;
        let mut linker = Linker::new(&self.engine);
        linker
            .func_wrap(
                "kubecraft",
                "read",
                |mut caller: Caller<'_, HostState>,
                 kind_ptr: i32,
                 kind_len: i32,
                 out_ptr: i32,
                 out_cap: i32|
                 -> i32 {
                    host_read(&mut caller, kind_ptr, kind_len, out_ptr, out_cap)
                },
            )
            .map_err(|error| error.to_string())?;
        linker
            .func_wrap(
                "kubecraft",
                "log",
                |mut caller: Caller<'_, HostState>, level: i32, ptr: i32, len: i32| {
                    host_log(&mut caller, level, ptr, len);
                },
            )
            .map_err(|error| error.to_string())?;
        linker
            .func_wrap(
                "kubecraft",
                "logs",
                |mut caller: Caller<'_, HostState>,
                 req_ptr: i32,
                 req_len: i32,
                 out_ptr: i32,
                 out_cap: i32|
                 -> i32 {
                    host_logs(&mut caller, req_ptr, req_len, out_ptr, out_cap)
                },
            )
            .map_err(|error| error.to_string())?;
        linker
            .func_wrap(
                "kubecraft",
                "exec",
                |mut caller: Caller<'_, HostState>,
                 req_ptr: i32,
                 req_len: i32,
                 out_ptr: i32,
                 out_cap: i32|
                 -> i32 {
                    host_exec(&mut caller, req_ptr, req_len, out_ptr, out_cap)
                },
            )
            .map_err(|error| error.to_string())?;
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
            let (mut store, instance, memory) = self.instantiate(
                &extension.wasm,
                HostState::new(
                    extension.manifest.capabilities.clone(),
                    HostAccess::default(),
                ),
            )?;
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

    /// Capability names requested by an extension's manifest.
    pub fn read_capabilities(&self, extension_id: &str) -> Option<Vec<String>> {
        self.extensions
            .iter()
            .find(|extension| extension.manifest.id == extension_id)
            .map(|extension| extension.manifest.capabilities.read.clone())
    }

    /// Runs a command's exported view, optionally with a button action id.
    pub fn render(
        &self,
        extension_id: &str,
        command_id: &str,
        action: Option<&str>,
    ) -> Result<Vec<UiNode>, String> {
        self.render_with_access(extension_id, command_id, action, &HostAccess::default())
            .map(|output| output.nodes)
    }

    /// Runs a command's exported view with capability-checked cluster data.
    pub fn render_with_access(
        &self,
        extension_id: &str,
        command_id: &str,
        action: Option<&str>,
        access: &HostAccess,
    ) -> Result<RenderOutput, String> {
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
        let (mut store, instance, memory) = self.instantiate(
            &extension.wasm,
            HostState::new(extension.manifest.capabilities.clone(), access.clone()),
        )?;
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
        let logs = store.data().logs.clone();
        let pending = store.data().pending.clone();
        let nodes = parse_view_text(&text)?;
        Ok(RenderOutput {
            nodes,
            logs,
            pending,
        })
    }
}

fn host_read(
    caller: &mut Caller<'_, HostState>,
    kind_ptr: i32,
    kind_len: i32,
    out_ptr: i32,
    out_cap: i32,
) -> i32 {
    let Some(memory) = caller_memory(caller) else {
        return -3;
    };
    let Some(kind) = read_guest_bytes(&memory, caller, kind_ptr, kind_len) else {
        return -3;
    };
    let Ok(kind) = String::from_utf8(kind) else {
        return -3;
    };
    let response = {
        let state = caller.data();
        if !state.capabilities.allows_read(&kind) {
            return -1;
        }
        match state.access.resources.get(&kind) {
            Some(response) => response.clone(),
            None => return -2,
        }
    };
    if out_ptr < 0 || out_cap < 0 {
        return -3;
    }
    if (out_cap as usize) < response.len() {
        return -4;
    }
    if memory
        .write(caller, out_ptr as usize, response.as_bytes())
        .is_err()
    {
        return -3;
    }
    response.len() as i32
}

fn host_logs(
    caller: &mut Caller<'_, HostState>,
    req_ptr: i32,
    req_len: i32,
    out_ptr: i32,
    out_cap: i32,
) -> i32 {
    let Some(memory) = caller_memory(caller) else {
        return -3;
    };
    let Some(bytes) = read_guest_request(&memory, caller, req_ptr, req_len) else {
        return -3;
    };
    let Ok(mut request) = serde_json::from_slice::<LogsRequest>(&bytes) else {
        return -3;
    };
    request.normalize();
    if !request.valid() {
        return -3;
    }
    let key = log_key(&request);
    let cached = {
        let state = caller.data();
        if !state.capabilities.logs {
            return -1;
        }
        state.access.log_results.get(&key).cloned()
    };
    if let Some(result) = cached {
        return match result {
            Ok(text) => write_guest_text(&memory, caller, out_ptr, out_cap, text.as_bytes()),
            Err(_) => -6,
        };
    }
    let request = HostRequest::Logs(request);
    let pending = &mut caller.data_mut().pending;
    if pending.contains(&request) {
        return -5;
    }
    if pending.len() >= MAX_PENDING_REQUESTS {
        return -7;
    }
    pending.push(request);
    -5
}

fn host_exec(
    caller: &mut Caller<'_, HostState>,
    req_ptr: i32,
    req_len: i32,
    out_ptr: i32,
    out_cap: i32,
) -> i32 {
    let Some(memory) = caller_memory(caller) else {
        return -3;
    };
    let Some(bytes) = read_guest_request(&memory, caller, req_ptr, req_len) else {
        return -3;
    };
    let Ok(mut request) = serde_json::from_slice::<ExecRequest>(&bytes) else {
        return -3;
    };
    request.normalize();
    if !request.valid() {
        return -3;
    }
    let key = exec_key(&request);
    let cached = {
        let state = caller.data();
        if !state.capabilities.exec {
            return -1;
        }
        state.access.exec_results.get(&key).cloned()
    };
    if let Some(result) = cached {
        return match result {
            Ok(text) => write_guest_text(&memory, caller, out_ptr, out_cap, text.as_bytes()),
            Err(_) => -6,
        };
    }
    let request = HostRequest::Exec(request);
    let pending = &mut caller.data_mut().pending;
    if pending.contains(&request) {
        return -5;
    }
    if pending.len() >= MAX_PENDING_REQUESTS {
        return -7;
    }
    pending.push(request);
    -5
}

fn write_guest_text(
    memory: &Memory,
    caller: &mut Caller<'_, HostState>,
    out_ptr: i32,
    out_cap: i32,
    bytes: &[u8],
) -> i32 {
    if out_ptr < 0 || out_cap < 0 {
        return -3;
    }
    if (out_cap as usize) < bytes.len() {
        return -4;
    }
    if memory.write(caller, out_ptr as usize, bytes).is_err() {
        return -3;
    }
    bytes.len() as i32
}

fn host_log(caller: &mut Caller<'_, HostState>, level: i32, ptr: i32, len: i32) {
    let Some(memory) = caller_memory(caller) else {
        return;
    };
    let Some(bytes) = read_guest_bytes(&memory, caller, ptr, len) else {
        return;
    };
    let label = match level {
        0 => "debug",
        1 => "info",
        2 => "warn",
        3 => "error",
        _ => "log",
    };
    let message = String::from_utf8_lossy(&bytes).into_owned();
    caller.data_mut().logs.push(format!("[{label}] {message}"));
}

fn caller_memory(caller: &Caller<'_, HostState>) -> Option<Memory> {
    match caller.get_export("memory")? {
        Extern::Memory(memory) => Some(memory),
        _ => None,
    }
}

fn read_guest_request(
    memory: &Memory,
    caller: &Caller<'_, HostState>,
    ptr: i32,
    len: i32,
) -> Option<Vec<u8>> {
    let len = usize::try_from(len).ok()?;
    if len > MAX_INPUT_BYTES {
        return None;
    }
    read_guest_bytes(memory, caller, ptr, i32::try_from(len).ok()?)
}

fn read_guest_bytes(
    memory: &Memory,
    caller: &Caller<'_, HostState>,
    ptr: i32,
    len: i32,
) -> Option<Vec<u8>> {
    let ptr = usize::try_from(ptr).ok()?;
    let len = usize::try_from(len).ok()?;
    if len > MAX_OUTPUT_BYTES {
        return None;
    }
    let end = ptr.checked_add(len)?;
    memory.data(caller).get(ptr..end).map(<[u8]>::to_vec)
}

fn unpack(packed: i64) -> (u32, u32) {
    let bits = packed as u64;
    (bits as u32, (bits >> 32) as u32)
}

fn read_guest<T>(memory: &Memory, store: &Store<T>, ptr: u32, len: u32) -> Result<String, String> {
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

    fn host_wat(manifest_read: &str) -> String {
        let commands = r#"[{"id":"probe","title":"Probe"}]"#;
        let allowed = r#"{"nodes":[{"kind":"text","text":"allowed"}]}"#;
        let denied = r#"{"nodes":[{"kind":"text","text":"denied"}]}"#;
        let cpack = ((commands.len() as u64) << 32) | 1024;
        let apack = ((allowed.len() as u64) << 32) | 4000;
        let dpack = ((denied.len() as u64) << 32) | 5000;
        let _ = manifest_read;
        format!(
            r#"(module
                (import "kubecraft" "read" (func $read (param i32 i32 i32 i32) (result i32)))
                (import "kubecraft" "log" (func $log (param i32 i32 i32)))
                (memory (export "memory") 1)
                (data (i32.const 1024) "{commands}")
                (data (i32.const 3000) "hello")
                (data (i32.const 3500) "pods")
                (data (i32.const 4000) "{allowed}")
                (data (i32.const 5000) "{denied}")
                (func (export "kubecraft_alloc") (param i32) (result i32) i32.const 8192)
                (func (export "kubecraft_commands") (result i64) i64.const {cpack})
                (func (export "kubecraft_render") (param i32 i32) (result i64)
                    i32.const 1 i32.const 3000 i32.const 5 call $log
                    i32.const 3500 i32.const 4 i32.const 8192 i32.const 4096 call $read
                    i32.const 0 i32.gt_s
                    if (result i64) i64.const {apack} else i64.const {dpack} end))"#,
            commands = wat_escape(commands),
            allowed = wat_escape(allowed),
            denied = wat_escape(denied),
        )
    }

    fn install_host_extension(root: &Path, name: &str, manifest: &str) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).expect("dir");
        fs::write(dir.join("extension.toml"), manifest).expect("manifest");
        fs::write(dir.join("extension.wat"), host_wat("")).expect("wat");
    }

    #[test]
    fn host_imports_check_capabilities_and_capture_logs() {
        let allowed_manifest = VALID.replace(
            "kubecraft.example.pod-inspector",
            "kubecraft.example.host-allowed",
        );
        let allowed_root = tempfile::tempdir().expect("temp dir");
        install_host_extension(allowed_root.path(), "allowed", &allowed_manifest);
        let host = ExtensionHost::load(allowed_root.path().to_path_buf());
        assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
        let access = HostAccess::default().with_resource("pods", "[]");
        let output = host
            .render_with_access(
                "kubecraft.example.host-allowed",
                "probe",
                Some("refresh"),
                &access,
            )
            .expect("renders");
        assert_eq!(output.nodes, vec![UiNode::Text("allowed".to_owned())]);
        assert_eq!(output.logs, vec!["[info] hello"]);
        // Same module with no snapshot sees -2 and renders the denied branch.
        let denied = host
            .render_with_access(
                "kubecraft.example.host-allowed",
                "probe",
                None,
                &HostAccess::default(),
            )
            .expect("renders");
        assert_eq!(denied.nodes, vec![UiNode::Text("denied".to_owned())]);
    }

    #[test]
    fn host_imports_deny_unlisted_capabilities() {
        let manifest = VALID
            .replace(
                "kubecraft.example.pod-inspector",
                "kubecraft.example.host-denied",
            )
            .replace(r#"read = ["pods", "namespaces"]"#, "read = []");
        let root = tempfile::tempdir().expect("temp dir");
        install_host_extension(root.path(), "denied", &manifest);
        let host = ExtensionHost::load(root.path().to_path_buf());
        assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
        let access = HostAccess::default().with_resource("pods", "[]");
        let output = host
            .render_with_access("kubecraft.example.host-denied", "probe", None, &access)
            .expect("renders");
        assert_eq!(output.nodes, vec![UiNode::Text("denied".to_owned())]);
    }

    #[test]
    fn shipped_hello_extension_loads_and_logs() {
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let host = ExtensionHost::load(examples);
        assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
        assert_eq!(host.commands().len(), 1);
        assert_eq!(host.commands()[0].id, "hello");
        let output = host
            .render("kubecraft.example.hello", "hello", None)
            .expect("renders");
        assert!(output.iter().any(|node| matches!(node, UiNode::Heading(_))));
        let with_access = host
            .render_with_access(
                "kubecraft.example.hello",
                "hello",
                None,
                &HostAccess::default(),
            )
            .expect("renders");
        assert_eq!(with_access.logs, vec!["[info] hello from extension"]);
    }

    fn host_data_wat() -> String {
        let commands = r#"[{"id":"probe","title":"Probe"}]"#;
        let allowed = r#"{"nodes":[{"kind":"text","text":"allowed"}]}"#;
        let denied = r#"{"nodes":[{"kind":"text","text":"denied"}]}"#;
        let logs_req = r#"{"namespace":"payments","pod":"api","tail":5}"#;
        let exec_req = r#"{"namespace":"payments","pod":"api","command":["echo","hi"]}"#;
        let cpack = ((commands.len() as u64) << 32) | 1024;
        let apack = ((allowed.len() as u64) << 32) | 4000;
        let dpack = ((denied.len() as u64) << 32) | 5000;
        let lp = 3500;
        let ll = logs_req.len();
        let ep = 3700;
        let el = exec_req.len();
        format!(
            r#"(module
                (import "kubecraft" "logs" (func $logs (param i32 i32 i32 i32) (result i32)))
                (import "kubecraft" "exec" (func $exec (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                (data (i32.const 1024) "{commands}")
                (data (i32.const 3500) "{logs_req}")
                (data (i32.const 3700) "{exec_req}")
                (data (i32.const 4000) "{allowed}")
                (data (i32.const 5000) "{denied}")
                (func (export "kubecraft_alloc") (param i32) (result i32) i32.const 8192)
                (func (export "kubecraft_commands") (result i64) i64.const {cpack})
                (func (export "kubecraft_render") (param i32 i32) (result i64)
                    i32.const {lp} i32.const {ll} i32.const 8192 i32.const 4096 call $logs
                    i32.const 0 i32.gt_s
                    i32.const {ep} i32.const {el} i32.const 8192 i32.const 4096 call $exec
                    i32.const 0 i32.gt_s
                    i32.and
                    if (result i64) i64.const {apack} else i64.const {dpack} end))"#,
            commands = wat_escape(commands),
            logs_req = wat_escape(logs_req),
            exec_req = wat_escape(exec_req),
            allowed = wat_escape(allowed),
            denied = wat_escape(denied),
        )
    }

    fn install_data_extension(root: &Path, name: &str, manifest: &str) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).expect("dir");
        fs::write(dir.join("extension.toml"), manifest).expect("manifest");
        fs::write(dir.join("extension.wat"), host_data_wat()).expect("wat");
    }

    #[test]
    fn logs_and_exec_requests_are_pending_then_cached() {
        let manifest = VALID
            .replace(
                "kubecraft.example.pod-inspector",
                "kubecraft.example.data-host",
            )
            .replace("logs = true", "logs = true\nexec = true");
        let root = tempfile::tempdir().expect("temp dir");
        install_data_extension(root.path(), "data-host", &manifest);
        let host = ExtensionHost::load(root.path().to_path_buf());
        assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
        let logs_request = HostRequest::Logs(LogsRequest {
            namespace: "payments".to_owned(),
            pod: "api".to_owned(),
            container: None,
            tail: Some(5),
        });
        let exec_request = HostRequest::Exec(ExecRequest {
            namespace: "payments".to_owned(),
            pod: "api".to_owned(),
            container: None,
            command: vec!["echo".to_owned(), "hi".to_owned()],
        });
        let pending = host
            .render_with_access(
                "kubecraft.example.data-host",
                "probe",
                None,
                &HostAccess::default(),
            )
            .expect("renders");
        assert_eq!(pending.nodes, vec![UiNode::Text("denied".to_owned())]);
        assert_eq!(
            pending.pending,
            vec![logs_request.clone(), exec_request.clone()]
        );
        let mut access = HostAccess::default();
        access.insert_log_result(&logs_request, Ok("line one".to_owned()));
        access.insert_exec_result(&exec_request, Ok("hi".to_owned()));
        let ready = host
            .render_with_access("kubecraft.example.data-host", "probe", None, &access)
            .expect("renders");
        assert_eq!(ready.nodes, vec![UiNode::Text("allowed".to_owned())]);
        assert!(ready.pending.is_empty());
    }

    fn single_import_wat(import: &str, request: &str) -> String {
        let commands = r#"[{"id":"probe","title":"Probe"}]"#;
        let allowed = r#"{"nodes":[{"kind":"text","text":"allowed"}]}"#;
        let denied = r#"{"nodes":[{"kind":"text","text":"denied"}]}"#;
        let cpack = ((commands.len() as u64) << 32) | 1024;
        let apack = ((allowed.len() as u64) << 32) | 4000;
        let dpack = ((denied.len() as u64) << 32) | 5000;
        format!(
            r#"(module
                (import "kubecraft" "{import}" (func $call (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                (data (i32.const 1024) "{commands}")
                (data (i32.const 3500) "{request}")
                (data (i32.const 4000) "{allowed}")
                (data (i32.const 5000) "{denied}")
                (func (export "kubecraft_alloc") (param i32) (result i32) i32.const 8192)
                (func (export "kubecraft_commands") (result i64) i64.const {cpack})
                (func (export "kubecraft_render") (param i32 i32) (result i64)
                    i32.const 3500 i32.const {rlen} i32.const 8192 i32.const 4096 call $call
                    i32.const 0 i32.gt_s
                    if (result i64) i64.const {apack} else i64.const {dpack} end))"#,
            import = import,
            commands = wat_escape(commands),
            request = wat_escape(request),
            rlen = request.len(),
            allowed = wat_escape(allowed),
            denied = wat_escape(denied),
        )
    }

    fn duplicate_data_wat() -> String {
        let commands = r#"[{"id":"probe","title":"Probe"}]"#;
        let denied = r#"{"nodes":[{"kind":"text","text":"denied"}]}"#;
        let logs_req = r#"{"namespace":"payments","pod":"api","tail":5}"#;
        let exec_req = r#"{"namespace":"payments","pod":"api","command":["echo","hi"]}"#;
        let cpack = ((commands.len() as u64) << 32) | 1024;
        let dpack = ((denied.len() as u64) << 32) | 5000;
        format!(
            r#"(module
                (import "kubecraft" "logs" (func $logs (param i32 i32 i32 i32) (result i32)))
                (import "kubecraft" "exec" (func $exec (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 1)
                (data (i32.const 1024) "{commands}")
                (data (i32.const 3500) "{logs_req}")
                (data (i32.const 3700) "{exec_req}")
                (data (i32.const 5000) "{denied}")
                (func (export "kubecraft_alloc") (param i32) (result i32) i32.const 8192)
                (func (export "kubecraft_commands") (result i64) i64.const {cpack})
                (func (export "kubecraft_render") (param i32 i32) (result i64)
                    i32.const 3500 i32.const {ll} i32.const 8192 i32.const 4096 call $logs
                    drop
                    i32.const 3500 i32.const {ll} i32.const 8192 i32.const 4096 call $logs
                    drop
                    i32.const 3700 i32.const {el} i32.const 8192 i32.const 4096 call $exec
                    drop
                    i32.const 3700 i32.const {el} i32.const 8192 i32.const 4096 call $exec
                    drop
                    i64.const {dpack}))"#,
            commands = wat_escape(commands),
            logs_req = wat_escape(logs_req),
            exec_req = wat_escape(exec_req),
            denied = wat_escape(denied),
            ll = logs_req.len(),
            el = exec_req.len(),
        )
    }

    fn oversized_request_wat(logs_req: &str, exec_req: &str) -> String {
        fn padded(request: &str) -> String {
            let mut padded = request.to_owned();
            padded.push_str(&" ".repeat(MAX_INPUT_BYTES + 1 - request.len()));
            padded
        }
        let logs_req = padded(logs_req);
        let exec_req = padded(exec_req);
        let commands = r#"[{"id":"probe","title":"Probe"}]"#;
        let allowed = r#"{"nodes":[{"kind":"text","text":"allowed"}]}"#;
        let denied = r#"{"nodes":[{"kind":"text","text":"denied"}]}"#;
        let cpack = ((commands.len() as u64) << 32) | 1024;
        let apack = ((allowed.len() as u64) << 32) | 140000;
        let dpack = ((denied.len() as u64) << 32) | 142000;
        format!(
            r#"(module
                (import "kubecraft" "logs" (func $logs (param i32 i32 i32 i32) (result i32)))
                (import "kubecraft" "exec" (func $exec (param i32 i32 i32 i32) (result i32)))
                (memory (export "memory") 3)
                (data (i32.const 1024) "{commands}")
                (data (i32.const 4096) "{logs_req}")
                (data (i32.const 70000) "{exec_req}")
                (data (i32.const 140000) "{allowed}")
                (data (i32.const 142000) "{denied}")
                (func (export "kubecraft_alloc") (param i32) (result i32) i32.const 150000)
                (func (export "kubecraft_commands") (result i64) i64.const {cpack})
                (func (export "kubecraft_render") (param i32 i32) (result i64)
                    i32.const 4096 i32.const {ll} i32.const 150000 i32.const 4096 call $logs
                    i32.const -3 i32.eq
                    i32.const 70000 i32.const {el} i32.const 150000 i32.const 4096 call $exec
                    i32.const -3 i32.eq
                    i32.and
                    if (result i64) i64.const {apack} else i64.const {dpack} end))"#,
            commands = wat_escape(commands),
            logs_req = wat_escape(&logs_req),
            exec_req = wat_escape(&exec_req),
            allowed = wat_escape(allowed),
            denied = wat_escape(denied),
            ll = logs_req.len(),
            el = exec_req.len(),
        )
    }

    fn install_wat_extension(root: &Path, name: &str, manifest: &str, wat: &str) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).expect("dir");
        fs::write(dir.join("extension.toml"), manifest).expect("manifest");
        fs::write(dir.join("extension.wat"), wat).expect("wat");
    }

    fn logs_request() -> HostRequest {
        HostRequest::Logs(LogsRequest {
            namespace: "payments".to_owned(),
            pod: "api".to_owned(),
            container: None,
            tail: Some(5),
        })
    }

    fn exec_request() -> HostRequest {
        HostRequest::Exec(ExecRequest {
            namespace: "payments".to_owned(),
            pod: "api".to_owned(),
            container: None,
            command: vec!["echo".to_owned(), "hi".to_owned()],
        })
    }

    #[test]
    fn logs_and_exec_require_manifest_capabilities() {
        let cases = [
            (
                "logs",
                "kubecraft.example.logs-denied",
                r#"{"namespace":"payments","pod":"api","tail":5}"#,
                logs_request(),
            ),
            (
                "exec",
                "kubecraft.example.exec-denied",
                r#"{"namespace":"payments","pod":"api","command":["echo","hi"]}"#,
                exec_request(),
            ),
        ];
        for (import, id, request_json, request) in cases {
            let manifest = VALID
                .replace("kubecraft.example.pod-inspector", id)
                .replace("logs = true", "logs = false\nexec = false");
            let root = tempfile::tempdir().expect("temp dir");
            install_wat_extension(
                root.path(),
                id,
                &manifest,
                &single_import_wat(import, request_json),
            );
            let host = ExtensionHost::load(root.path().to_path_buf());
            assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
            let mut access = HostAccess::default();
            match &request {
                HostRequest::Logs(_) => {
                    access.insert_log_result(&request, Ok("line one".to_owned()))
                }
                HostRequest::Exec(_) => access.insert_exec_result(&request, Ok("hi".to_owned())),
            }
            let denied = host
                .render_with_access(id, "probe", None, &access)
                .expect("renders");
            assert_eq!(denied.nodes, vec![UiNode::Text("denied".to_owned())]);
            assert!(denied.pending.is_empty());
        }
    }

    #[test]
    fn duplicate_pending_requests_are_coalesced() {
        let manifest = VALID
            .replace(
                "kubecraft.example.pod-inspector",
                "kubecraft.example.data-duplicate",
            )
            .replace("logs = true", "logs = true\nexec = true");
        let root = tempfile::tempdir().expect("temp dir");
        install_wat_extension(
            root.path(),
            "data-duplicate",
            &manifest,
            &duplicate_data_wat(),
        );
        let host = ExtensionHost::load(root.path().to_path_buf());
        assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
        let output = host
            .render_with_access(
                "kubecraft.example.data-duplicate",
                "probe",
                None,
                &HostAccess::default(),
            )
            .expect("renders");
        assert_eq!(output.pending, vec![logs_request(), exec_request()]);
    }

    #[test]
    fn oversized_logs_and_exec_requests_are_rejected() {
        let manifest = VALID
            .replace(
                "kubecraft.example.pod-inspector",
                "kubecraft.example.data-oversized",
            )
            .replace("logs = true", "logs = true\nexec = true");
        let root = tempfile::tempdir().expect("temp dir");
        install_wat_extension(
            root.path(),
            "data-oversized",
            &manifest,
            &oversized_request_wat(
                r#"{"namespace":"payments","pod":"api","tail":5}"#,
                r#"{"namespace":"payments","pod":"api","command":["echo","hi"]}"#,
            ),
        );
        let host = ExtensionHost::load(root.path().to_path_buf());
        assert!(host.errors().is_empty(), "errors: {:?}", host.errors());
        let output = host
            .render_with_access(
                "kubecraft.example.data-oversized",
                "probe",
                None,
                &HostAccess::default(),
            )
            .expect("renders");
        assert_eq!(output.nodes, vec![UiNode::Text("allowed".to_owned())]);
        assert!(output.pending.is_empty());
    }
}
