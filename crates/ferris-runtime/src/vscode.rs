//! Runs VS Code extensions on the RSCode extension host.
//!
//! The host executable (`bootstrap-exthost.js`) is started on Bun, connects
//! back over a Unix socket, and speaks the upstream `PersistentProtocol`
//! handshake and RPC messages. The extension is listed in the init data and
//! activated through `ExtHostExtensionService.$activate`; contributed commands
//! are invoked through `ExtHostCommands.$executeContributedCommand`.

mod edits;
mod frame;
mod protocol;
mod rpc;
mod secrets;
mod surface;
mod workbench;
mod workspace;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ferris_core::manifest::Manifest;
use ferris_core::types::{ContributionId, ExtensionError, RuntimeKind};
use ferris_core::vscode_package::{VscodeCommand, VscodePackageJson};
use serde_json::{Map, Value, json};

use crate::contract::{CallContext, Runtime, ToolDescriptor};
use frame::{Frame, FrameReader, FrameType, encode_frame};
use rpc::{Arg, Message, Reply};
use secrets::SecretState;
use workbench::ContextKeys;

const MESSAGE_INITIALIZED: u8 = 1;
const MESSAGE_READY: u8 = 2;
const MESSAGE_TERMINATE: u8 = 3;

const PROXY_MAIN_THREAD_AUTHENTICATION: u8 = 1;
const PROXY_MAIN_THREAD_COMMANDS: u8 = 10;
const PROXY_MAIN_THREAD_CONFIGURATION: u8 = 12;
const PROXY_MAIN_THREAD_CONSOLE: u8 = 13;
const PROXY_MAIN_THREAD_ERRORS: u8 = 23;
const PROXY_MAIN_THREAD_LOGGER: u8 = 28;
const PROXY_MAIN_THREAD_STORAGE: u8 = 38;
const PROXY_MAIN_THREAD_EXTENSION_SERVICE: u8 = 54;
const PROXY_MAIN_THREAD_WINDOW: u8 = 59;

/// A runtime for VS Code extensions, backed by the RSCode extension host.
pub struct VscodeRuntime {
    inner: Arc<Inner>,
}

struct Inner {
    id: String,
    id_lower: String,
    root: PathBuf,
    description: Value,
    activation_events: Vec<String>,
    workspace: Option<PathBuf>,
    data_root: PathBuf,
    defaults: Value,
    host: VscodeHost,
    tools: Vec<ToolDescriptor>,
    command_names: BTreeMap<String, String>,
    log: Arc<Mutex<VecDeque<String>>>,
    seen: Arc<Mutex<BTreeSet<(u8, String)>>>,
    session: Mutex<Option<Session>>,
    stopped: AtomicBool,
}

impl VscodeRuntime {
    /// Build a runtime for one installed VS Code extension.
    pub fn new(
        manifest: &Manifest,
        root: &Path,
        data_root: &Path,
        workspace: Option<PathBuf>,
    ) -> Result<Self, ExtensionError> {
        if manifest.runtime.kind != RuntimeKind::Vscode {
            return Err(ExtensionError::Manifest {
                path: root.join("package.json"),
                message: "the VS Code runtime needs a package with runtime kind vscode".into(),
            });
        }
        let package = VscodePackageJson::load(root)?;
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let host = VscodeHost::resolve(&root)?;
        let entry = manifest
            .runtime
            .entry
            .clone()
            .unwrap_or_else(|| "extension.js".into());
        if !root.join(&entry).is_file() {
            return Err(ExtensionError::Manifest {
                path: root.join("package.json"),
                message: format!("main entry {entry} does not exist"),
            });
        }
        let raw: Value = serde_json::from_slice(
            &std::fs::read(root.join("package.json")).map_err(|source| ExtensionError::Io {
                path: root.join("package.json"),
                source,
            })?,
        )
        .map_err(|error| ExtensionError::Json {
            path: root.join("package.json"),
            message: error.to_string(),
        })?;
        let description = extension_description(raw, package.id()?.as_str(), &root);
        let activation_events = read_activation_events(package.id()?.as_str(), &description);
        let defaults = configuration_defaults(&description);
        let workspace = workspace.map(|path| std::fs::canonicalize(&path).unwrap_or(path));
        let (tools, command_names) = command_tools(&package.commands());
        let id = package.id()?.as_str().to_string();
        let id_lower = id.to_lowercase();
        std::fs::create_dir_all(data_root).map_err(|source| ExtensionError::Io {
            path: data_root.to_path_buf(),
            source,
        })?;
        let inner = Inner {
            id,
            id_lower,
            root,
            description,
            activation_events,
            workspace,
            data_root: data_root.to_path_buf(),
            host,
            tools,
            command_names,
            defaults,
            log: Arc::new(Mutex::new(VecDeque::new())),
            seen: Arc::new(Mutex::new(BTreeSet::new())),
            session: Mutex::new(None),
            stopped: AtomicBool::new(false),
        };
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// The commands declared by the package.
    pub fn descriptors(&self) -> Vec<ToolDescriptor> {
        self.inner.tools.clone()
    }

    fn call_session<T>(
        &self,
        operation: impl FnOnce(&mut Session) -> Result<T, String>,
    ) -> Result<T, ExtensionError> {
        if self.inner.stopped.load(Ordering::SeqCst) {
            return Err(self.runtime_error("the runtime has been shut down"));
        }
        let mut guard = self
            .inner
            .session
            .lock()
            .map_err(|_| self.runtime_error("session lock poisoned"))?;
        let dead = guard.as_mut().is_some_and(|session| !session.is_alive());
        if dead {
            *guard = None;
        }
        if guard.is_none() {
            let session = Session::start(&self.inner).map_err(|error| self.runtime_error(error))?;
            *guard = Some(session);
        }
        let session = guard.as_mut().expect("session was just created");
        let result = operation(session);
        if !session.is_alive() {
            *guard = None;
        }
        result.map_err(|error| self.runtime_error(error))
    }

    fn runtime_error(&self, message: impl Into<String>) -> ExtensionError {
        ExtensionError::Runtime {
            extension: self.inner.id.clone(),
            message: message.into(),
        }
    }
}

#[async_trait]
impl Runtime for VscodeRuntime {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::Vscode
    }

    async fn activate(&self) -> Result<(), ExtensionError> {
        if self.inner.stopped.load(Ordering::SeqCst) {
            return Err(self.runtime_error("the runtime has been shut down"));
        }
        let inner = Arc::clone(&self.inner);
        let result = tokio::task::spawn_blocking(move || {
            let mut guard = inner
                .session
                .lock()
                .map_err(|_| "session lock poisoned".to_string())?;
            if guard.as_mut().is_some_and(Session::is_alive) {
                return Ok(());
            }
            *guard = None;
            let session = Session::start(&inner)?;
            *guard = Some(session);
            Ok(())
        })
        .await
        .map_err(|error| self.runtime_error(format!("activation task failed: {error}")))?;
        result.map_err(|error: String| self.runtime_error(error))
    }

    async fn deactivate(&self) -> Result<(), ExtensionError> {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = inner.session.lock()
                && let Some(mut session) = guard.take()
            {
                session.stop();
            }
        })
        .await
        .map_err(|error| self.runtime_error(format!("deactivate task failed: {error}")))?;
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), ExtensionError> {
        self.inner.stopped.store(true, Ordering::SeqCst);
        self.deactivate().await
    }

    fn is_shutdown(&self) -> bool {
        self.inner.stopped.load(Ordering::SeqCst)
    }

    async fn tools(&self) -> Result<Vec<ToolDescriptor>, ExtensionError> {
        Ok(self.descriptors())
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        _context: &CallContext,
    ) -> Result<Value, ExtensionError> {
        let command = self
            .inner
            .command_names
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.to_string());
        let args = command_arguments(arguments);
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let runtime = VscodeRuntime { inner };
            runtime.call_session(|session| {
                session.invoke_command(&command, args, Duration::from_secs(120))
            })
        })
        .await
        .map_err(|error| self.runtime_error(format!("command task failed: {error}")))?
    }
}

/// Build model-facing tool descriptors for the package's VS Code commands.
/// Commands whose ids do not fit BSH's contribution grammar are mapped to a
/// sanitized id and resolved back to the original command on invocation.
fn command_tools(commands: &[VscodeCommand]) -> (Vec<ToolDescriptor>, BTreeMap<String, String>) {
    let reserved: BTreeSet<String> = commands
        .iter()
        .filter_map(|command| ContributionId::parse(command.command.clone()).ok())
        .map(|id| id.as_str().to_string())
        .collect();
    let mut emitted = BTreeSet::new();
    let mut seen = BTreeSet::new();
    let mut names = BTreeMap::new();
    let mut tools = Vec::new();
    for command in commands {
        if !seen.insert(command.command.clone()) {
            continue;
        }
        let id = match ContributionId::parse(command.command.clone()) {
            Ok(id) if emitted.insert(id.as_str().to_string()) => id,
            Ok(_) => continue,
            Err(_) => {
                let base = sanitize_command_id(&command.command);
                let mut candidate = base.clone();
                let mut suffix = 2u32;
                while reserved.contains(&candidate) || emitted.contains(&candidate) {
                    candidate = format!("{base}-{suffix}");
                    suffix += 1;
                }
                emitted.insert(candidate.clone());
                ContributionId::parse(candidate).expect("sanitized command id is valid")
            }
        };
        names.insert(id.as_str().to_string(), command.command.clone());
        tools.push(ToolDescriptor {
            id,
            description: command.title.clone(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "arguments": {
                        "type": "array",
                        "items": {},
                        "description": "Positional arguments passed to the VS Code command."
                    }
                }
            }),
            capabilities: Vec::new(),
        });
    }
    (tools, names)
}

fn sanitize_command_id(command: &str) -> String {
    let mapped: String = command
        .chars()
        .take(48)
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = mapped.trim_matches(|character| character == '_' || character == '-');
    if trimmed.is_empty() {
        "command".to_string()
    } else {
        trimmed.to_string()
    }
}

fn command_arguments(arguments: Value) -> Vec<Value> {
    match arguments {
        Value::Null => Vec::new(),
        Value::Array(items) => items,
        Value::Object(map) => {
            if let Some(Value::Array(items)) = map.get("arguments").or_else(|| map.get("args")) {
                items.clone()
            } else if map.is_empty() {
                Vec::new()
            } else {
                vec![Value::Object(map)]
            }
        }
        other => vec![other],
    }
}

fn extension_description(mut raw: Value, id: &str, root: &Path) -> Value {
    if let Some(object) = raw.as_object_mut() {
        let id = object
            .get("publisher")
            .and_then(Value::as_str)
            .map(|publisher| {
                format!(
                    "{publisher}.{}",
                    object
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                )
            })
            .unwrap_or_else(|| id.to_string());
        object.insert("id".into(), json!(id));
        object.insert("identifier".into(), extension_identifier(&id));
        object.insert("isBuiltin".into(), json!(false));
        object.insert("isUserBuiltin".into(), json!(false));
        object.insert("isUnderDevelopment".into(), json!(false));
        object.insert("extensionLocation".into(), file_uri(root));
        object.insert("targetPlatform".into(), json!("undefined"));
        object.insert("preRelease".into(), json!(false));
        if let Some(proposals) = object
            .get("enabledApiProposals")
            .and_then(Value::as_array)
            .cloned()
        {
            let names: Vec<Value> = proposals
                .iter()
                .filter_map(Value::as_str)
                .map(|proposal| json!(proposal.split('@').next()))
                .collect();
            object.insert(
                "originalEnabledApiProposals".into(),
                Value::Array(proposals),
            );
            object.insert("enabledApiProposals".into(), Value::Array(names));
        }
    }
    raw
}

fn extension_identifier(id: &str) -> Value {
    json!({ "value": id, "_lower": id.to_lowercase() })
}

fn file_uri(path: &Path) -> Value {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    json!({
        "$mid": 1,
        "scheme": "file",
        "authority": "",
        "path": path.to_string_lossy(),
        "query": "",
        "fragment": ""
    })
}

fn read_activation_events(id: &str, description: &Value) -> Vec<String> {
    if description.get("main").is_none() && description.get("browser").is_none() {
        return Vec::new();
    }
    let mut events: Vec<String> = description["activationEvents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|event| {
            if event == "onUri" {
                format!("onUri:{}", id.to_lowercase())
            } else {
                event.to_string()
            }
        })
        .collect();
    if let Some(contributes) = description.get("contributes").and_then(Value::as_object) {
        for (point, contrib) in contributes {
            match point.as_str() {
                "commands" => {
                    for item in contrib.as_array().into_iter().flatten() {
                        if let Some(command) = item.get("command").and_then(Value::as_str) {
                            events.push(format!("onCommand:{command}"));
                        }
                    }
                }
                "languages" => {
                    for item in contrib.as_array().into_iter().flatten() {
                        if item.get("configuration").is_some()
                            && let Some(language) = item.get("id").and_then(Value::as_str)
                        {
                            events.push(format!("onLanguage:{language}"));
                        }
                    }
                }
                "views" => {
                    for descriptors in contrib
                        .as_object()
                        .into_iter()
                        .flat_map(|locations| locations.values())
                    {
                        for descriptor in descriptors.as_array().into_iter().flatten() {
                            if let Some(id) = descriptor.get("id").and_then(Value::as_str) {
                                events.push(format!("onView:{id}"));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    events
}

fn configuration_defaults(description: &Value) -> Value {
    let mut defaults = Map::new();
    let Some(contributes) = description.get("contributes") else {
        return Value::Object(defaults);
    };
    let configurations: Vec<&Value> = match contributes.get("configuration") {
        Some(Value::Array(items)) => items.iter().collect(),
        Some(value @ Value::Object(_)) => vec![value],
        _ => Vec::new(),
    };
    for configuration in configurations {
        let Some(properties) = configuration.get("properties").and_then(Value::as_object) else {
            continue;
        };
        for (key, schema) in properties {
            let Some(default) = schema.get("default") else {
                continue;
            };
            insert_default(&mut defaults, key, default);
        }
    }
    Value::Object(defaults)
}

fn insert_default(root: &mut Map<String, Value>, key: &str, value: &Value) {
    let mut parts = key.split('.').peekable();
    let mut current = root;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            current.insert(part.to_string(), value.clone());
            return;
        }
        let entry = current
            .entry(part.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        current = entry.as_object_mut().expect("inserted an object");
    }
}

struct VscodeHost {
    app_root: PathBuf,
    entry: PathBuf,
    interpreter: PathBuf,
    runtime_args: Vec<&'static str>,
    product: Value,
}

impl VscodeHost {
    fn resolve(root: &Path) -> Result<Self, ExtensionError> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(explicit) = std::env::var_os("BSH_VSCODE_APP") {
            candidates.push(normalize_app_root(PathBuf::from(explicit)));
        }
        let entry = std::env::var_os("BSH_VSCODE_HOST_ENTRY").map(PathBuf::from);
        if let Some(app) = entry
            .as_deref()
            .and_then(Path::parent)
            .and_then(Path::parent)
        {
            candidates.push(app.to_path_buf());
        }
        candidates.push(PathBuf::from(
            "/Applications/RSCode.app/Contents/Resources/app",
        ));
        candidates.push(PathBuf::from(
            "/Applications/Visual Studio Code.app/Contents/Resources/app",
        ));
        let app_root = candidates
            .into_iter()
            .find(|candidate| candidate.join("out-exthost/bootstrap-exthost.js").is_file())
            .ok_or_else(|| ExtensionError::Runtime {
                extension: "vscode".into(),
                message: format!(
                    "no VS Code extension host was found (looked for RSCode.app under /Applications; set BSH_VSCODE_APP to its Resources/app directory) while loading {}",
                    root.display()
                ),
            })?;
        let entry = app_root.join("out-exthost/bootstrap-exthost.js");
        let product: Value = std::fs::read_to_string(app_root.join("product.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| json!({}));
        let (interpreter, runtime_args) =
            resolve_interpreter(&app_root).ok_or_else(|| ExtensionError::Runtime {
                extension: "vscode".into(),
                message: "no Bun or Node runtime was found for the VS Code extension host".into(),
            })?;
        Ok(Self {
            app_root,
            entry,
            interpreter,
            runtime_args,
            product,
        })
    }
}

fn normalize_app_root(path: PathBuf) -> PathBuf {
    if path.join("out-exthost/bootstrap-exthost.js").is_file() {
        return path;
    }
    for suffix in ["Contents/Resources/app", "Resources/app", "app"] {
        let candidate = path.join(suffix);
        if candidate.join("out-exthost/bootstrap-exthost.js").is_file() {
            return candidate;
        }
    }
    let staged = path
        .file_name()
        .is_some_and(|name| name == "bootstrap-exthost.js")
        .then(|| path.parent().and_then(Path::parent))
        .flatten()
        .filter(|app| app.join("out-exthost/bootstrap-exthost.js").is_file());
    if let Some(app) = staged {
        return app.to_path_buf();
    }
    path
}

fn resolve_interpreter(app_root: &Path) -> Option<(PathBuf, Vec<&'static str>)> {
    if let Some(explicit) = std::env::var_os("BSH_VSCODE_RUNTIME") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_lowercase();
            let args = if name.starts_with("bun") {
                vec!["--conditions=module-sync", "--no-env-file"]
            } else {
                Vec::new()
            };
            return Some((path, args));
        }
    }
    let bundled = app_root
        .parent()
        .map(|contents| contents.join("MacOS/bun"))
        .unwrap_or_else(|| app_root.join("bun"));
    if bundled.is_file() {
        return Some((bundled, vec!["--conditions=module-sync", "--no-env-file"]));
    }
    if let Some(path) = hostkit::programs::executable("bun") {
        return Some((path, vec!["--conditions=module-sync", "--no-env-file"]));
    }
    hostkit::programs::executable("node").map(|path| (path, Vec::new()))
}

struct ExtensionHost {
    child: Child,
    owner: hostkit::proc::TreeOwner,
    writer: Arc<Mutex<WriterState>>,
    incoming: Receiver<Incoming>,
    socket_path: PathBuf,
}

struct WriterState {
    stream: UnixStream,
    outgoing_id: u32,
    incoming_id: u32,
}

enum Incoming {
    Message(Vec<u8>),
    Closed,
}

impl ExtensionHost {
    fn start(inner: &Inner, init_data: &Value) -> Result<Self, String> {
        let unique = unique_socket_id();
        let socket_path = std::env::temp_dir().join(format!(
            "bsh-vscode-exthost-{}-{unique}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)
            .map_err(|error| format!("bind {}: {error}", socket_path.display()))?;
        listener
            .set_nonblocking(true)
            .map_err(|error| error.to_string())?;

        let mut command = Command::new(&inner.host.interpreter);
        command
            .args(&inner.host.runtime_args)
            .arg(&inner.host.entry)
            .arg("--skipWorkspaceStorageLock")
            .env("VSCODE_EXTHOST_IPC_HOOK", &socket_path)
            .env("VSCODE_HANDLES_UNCAUGHT_ERRORS", "true")
            .env("DO_NOT_TRACK", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(path) = hostkit::programs::extended_path() {
            command.env("PATH", path);
        }
        if let Some(workspace) = &inner.workspace {
            command.current_dir(workspace);
        } else {
            command.current_dir(&inner.root);
        }
        let mut owned = hostkit::proc::OwnedChild::spawn(&mut command).map_err(|error| {
            format!(
                "spawn extension host {}: {error}",
                inner.host.interpreter.display()
            )
        })?;
        if let Some(stderr) = owned.child_mut().stderr.take() {
            let log = Arc::clone(&inner.log);
            let _ = std::thread::Builder::new()
                .name("bsh-vscode-stderr".into())
                .spawn(move || {
                    for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                        push_log(&log, line);
                    }
                });
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Ok(Some(status)) = owned.try_wait() {
                        let _ = owned.terminate(Duration::from_millis(200));
                        let _ = std::fs::remove_file(&socket_path);
                        let tail = log_tail(&inner.log);
                        return Err(format!(
                            "extension host exited before connecting ({status}): {tail}"
                        ));
                    }
                    if Instant::now() >= deadline {
                        let _ = owned.terminate(Duration::from_millis(200));
                        let _ = std::fs::remove_file(&socket_path);
                        let tail = log_tail(&inner.log);
                        return Err(format!("extension host did not connect within 30s: {tail}"));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => {
                    let _ = owned.terminate(Duration::from_millis(200));
                    let _ = std::fs::remove_file(&socket_path);
                    return Err(format!("accept extension host connection: {error}"));
                }
            }
        };
        stream
            .set_nonblocking(false)
            .map_err(|error| error.to_string())?;
        let reader_stream = stream.try_clone().map_err(|error| error.to_string())?;
        let writer = Arc::new(Mutex::new(WriterState {
            stream,
            outgoing_id: 0,
            incoming_id: 0,
        }));
        let (sender, incoming) = channel();
        spawn_reader(reader_stream, Arc::clone(&writer), sender);
        let (child, owner) = owned.into_parts();
        let host = ExtensionHost {
            child,
            owner,
            writer,
            incoming,
            socket_path,
        };

        host.expect_one_byte(MESSAGE_READY)?;
        host.send(serde_json::to_vec(init_data).map_err(|error| error.to_string())?);
        host.expect_one_byte(MESSAGE_INITIALIZED)?;
        Ok(host)
    }

    fn expect_one_byte(&self, expected: u8) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let left = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| {
                format!("extension host handshake timed out waiting for message {expected}")
            })?;
        match self.incoming.recv_timeout(left) {
            Ok(Incoming::Message(bytes)) if bytes == [expected] => Ok(()),
            Ok(Incoming::Message(bytes)) => Err(format!(
                "expected handshake message {expected}, got {bytes:?}"
            )),
            Ok(Incoming::Closed) => {
                Err("extension host closed the socket during the handshake".into())
            }
            Err(error) => Err(format!("extension host handshake failed: {error}")),
        }
    }

    fn send(&self, data: Vec<u8>) {
        let mut writer = match self.writer.lock() {
            Ok(writer) => writer,
            Err(_) => return,
        };
        writer.outgoing_id = writer.outgoing_id.wrapping_add(1);
        let frame = Frame {
            kind: FrameType::Regular,
            id: writer.outgoing_id,
            ack: writer.incoming_id,
            data,
        };
        let mut bytes = Vec::with_capacity(frame::HEADER_LENGTH + frame.data.len());
        encode_frame(&frame, &mut bytes);
        let _ = writer.stream.write_all(&bytes);
    }

    fn recv_timeout(&self, timeout: Duration) -> Option<Incoming> {
        self.incoming.recv_timeout(timeout).ok()
    }

    fn terminate(&self) {
        self.send(vec![MESSAGE_TERMINATE]);
    }
}

impl Drop for ExtensionHost {
    fn drop(&mut self) {
        self.terminate();
        let _ = self.owner.kill(Duration::from_millis(500));
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

fn spawn_reader(mut stream: UnixStream, writer: Arc<Mutex<WriterState>>, sender: Sender<Incoming>) {
    let _ = std::thread::Builder::new()
        .name("bsh-vscode-reader".into())
        .spawn(move || {
            let mut reader = FrameReader::default();
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let n = match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                reader.push(&chunk[..n]);
                let mut received_regular = false;
                while let Ok(Some(frame)) = reader.next_frame() {
                    if frame.kind != FrameType::Regular {
                        continue;
                    }
                    let mut state = match writer.lock() {
                        Ok(state) => state,
                        Err(_) => break,
                    };
                    if frame.id != state.incoming_id + 1 {
                        continue;
                    }
                    state.incoming_id = frame.id;
                    drop(state);
                    received_regular = true;
                    if sender.send(Incoming::Message(frame.data)).is_err() {
                        return;
                    }
                }
                if received_regular && let Ok(mut state) = writer.lock() {
                    let ack = Frame {
                        kind: FrameType::Ack,
                        id: 0,
                        ack: state.incoming_id,
                        data: Vec::new(),
                    };
                    let mut bytes = Vec::with_capacity(frame::HEADER_LENGTH);
                    encode_frame(&ack, &mut bytes);
                    let _ = state.stream.write_all(&bytes);
                }
            }
            let _ = sender.send(Incoming::Closed);
        });
}

fn unique_socket_id() -> u64 {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn push_log(log: &Arc<Mutex<VecDeque<String>>>, line: impl Into<String>) {
    if let Ok(mut log) = log.lock() {
        log.push_back(line.into());
        while log.len() > 5000 {
            log.pop_front();
        }
    }
}

fn log_tail(log: &Arc<Mutex<VecDeque<String>>>) -> String {
    match log.lock() {
        Ok(log) => log
            .iter()
            .rev()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n"),
        Err(_) => String::new(),
    }
}

struct Session {
    host: ExtensionHost,
    next_request: u32,
    results: HashMap<u32, Result<Reply, Option<Value>>>,
    unawaited: HashSet<u32>,
    description: Value,
    defaults: Value,
    id: String,
    id_lower: String,
    workspace: Option<PathBuf>,
    data_root: PathBuf,
    log: Arc<Mutex<VecDeque<String>>>,
    seen: Arc<Mutex<BTreeSet<(u8, String)>>>,
    storage: StorageState,
    secrets: SecretState,
    context_keys: ContextKeys,
    clipboard: String,
    policy_seen: BTreeSet<(u8, String)>,
    next_output_channel: u32,
    window_error: Option<String>,
    workspace_state: workspace::WorkspaceState,
    activation_errors: HashMap<String, String>,
    commands: BTreeSet<String>,
}

impl Session {
    fn start(inner: &Inner) -> Result<Self, String> {
        let init = init_data(inner);
        let host = ExtensionHost::start(inner, &init)?;
        let storage = StorageState::load(&inner.data_root);
        let secrets = SecretState::load(&inner.data_root);
        let workspace_state =
            workspace::WorkspaceState::load(inner.workspace.as_deref(), &inner.data_root);
        let mut session = Session {
            host,
            next_request: 0,
            results: HashMap::new(),
            unawaited: HashSet::new(),
            description: inner.description.clone(),
            defaults: inner.defaults.clone(),
            id: inner.id.clone(),
            id_lower: inner.id_lower.clone(),
            workspace: inner.workspace.clone(),
            data_root: inner.data_root.clone(),
            log: Arc::clone(&inner.log),
            seen: Arc::clone(&inner.seen),
            storage,
            secrets,
            context_keys: ContextKeys::default(),
            clipboard: String::new(),
            policy_seen: BTreeSet::new(),
            next_output_channel: 0,
            window_error: None,
            workspace_state,
            activation_errors: HashMap::new(),
            commands: BTreeSet::new(),
        };
        session.start_workbench()?;
        session.activate_extension()?;
        Ok(session)
    }

    fn start_workbench(&mut self) -> Result<(), String> {
        let workspace = self.workspace.as_deref().map(workspace_data);
        self.notify(
            "ExtHostWorkspace",
            "$initializeWorkspace",
            vec![workspace.unwrap_or(Value::Null), json!(1), json!(true)],
        );
        let configuration = self.configuration_data();
        self.notify(
            "ExtHostConfiguration",
            "$initializeConfiguration",
            vec![configuration],
        );
        let languages: Vec<Value> = workspace::supported_language_ids()
            .into_iter()
            .map(|language| json!(language))
            .collect();
        self.notify(
            "ExtHostLanguages",
            "$acceptLanguageIds",
            vec![Value::Array(languages)],
        );
        self.notify(
            "ExtHostTelemetry",
            "$initializeTelemetryLevel",
            vec![
                json!(0),
                json!(false),
                json!({ "usage": false, "error": false }),
            ],
        );
        self.notify(
            "ExtHostEditorTabs",
            "$acceptEditorTabModel",
            vec![json!([{ "isActive": true, "viewColumn": 0, "groupId": 0, "tabs": [] }])],
        );
        let mut activation = Map::new();
        let events = self.activation_events_for_init();
        if !events.is_empty() {
            activation.insert(self.id_lower.clone(), json!(events));
        }
        let delta = json!({
            "versionId": 1,
            "toRemove": [],
            "toAdd": [],
            "addActivationEvents": Value::Object(activation),
            "myToRemove": [],
            "myToAdd": []
        });
        let reply = self.call(
            "ExtHostExtensionService",
            "$startExtensionHost",
            vec![Arg::Json(delta)],
            Duration::from_secs(15),
        )?;
        if matches!(reply, Reply::Empty) {
            return Ok(());
        }
        Ok(())
    }

    fn activation_events_for_init(&self) -> Vec<String> {
        read_activation_events(&self.id, &self.description)
    }

    fn activate_extension(&mut self) -> Result<(), String> {
        let identifier = extension_identifier(&self.id);
        let reason = json!({
            "startup": true,
            "extensionId": identifier,
            "activationEvent": "onStartupFinished"
        });
        self.call(
            "ExtHostExtensionService",
            "$activate",
            vec![Arg::Json(identifier), Arg::Json(reason)],
            Duration::from_secs(60),
        )?;
        let settle = Instant::now() + Duration::from_millis(250);
        while Instant::now() < settle {
            if !self.pump(Duration::from_millis(50))? {
                break;
            }
        }
        if let Some(error) = self.activation_errors.get(&self.id_lower) {
            return Err(format!(
                "activating {} failed: {error}\n{}",
                self.id,
                log_tail(&self.log)
            ));
        }
        Ok(())
    }

    fn invoke_command(
        &mut self,
        command: &str,
        args: Vec<Value>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let mut rpc_args = vec![Arg::Json(json!(command))];
        rpc_args.extend(args.into_iter().map(Arg::from_value));
        self.window_error = None;
        let reply = self.call(
            "ExtHostCommands",
            "$executeContributedCommand",
            rpc_args,
            timeout,
        )?;
        let value = reply_value(reply);
        if value.is_null()
            && let Some(message) = self.window_error.take()
        {
            return Err(format!("command '{command}' reported an error: {message}"));
        }
        Ok(value)
    }

    fn notify(&mut self, proxy: &str, method: &str, args: Vec<Value>) {
        let req = self.send_request(
            proxy,
            method,
            args.into_iter().map(Arg::from_value).collect(),
            false,
        );
        self.unawaited.insert(req);
    }

    fn send_request(
        &mut self,
        proxy: &str,
        method: &str,
        args: Vec<Arg>,
        cancellable: bool,
    ) -> u32 {
        self.next_request = self.next_request.wrapping_add(1);
        let req = self.next_request;
        let message = Message::Request {
            req,
            rpc_id: proxy_id(proxy),
            method: method.to_string(),
            args,
            cancellable,
        };
        self.host.send(rpc::encode(&message));
        req
    }

    fn call(
        &mut self,
        proxy: &str,
        method: &str,
        args: Vec<Arg>,
        timeout: Duration,
    ) -> Result<Reply, String> {
        let req = self.send_request(proxy, method, args, false);
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(result) = self.results.remove(&req) {
                return match result {
                    Ok(reply) => Ok(reply),
                    Err(error) => Err(format!(
                        "{proxy}.{method} failed: {}\n{}",
                        error.map(|value| error_text(&value)).unwrap_or_default(),
                        log_tail(&self.log)
                    )),
                };
            }
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| {
                    format!(
                        "{proxy}.{method} timed out after {timeout:?}\n{}",
                        log_tail(&self.log)
                    )
                })?;
            if !self.pump(left)? {
                return Err(format!(
                    "extension host exited during {proxy}.{method}\n{}",
                    log_tail(&self.log)
                ));
            }
        }
    }

    fn pump(&mut self, timeout: Duration) -> Result<bool, String> {
        let Some(incoming) = self.host.recv_timeout(timeout) else {
            return Ok(true);
        };
        let bytes = match incoming {
            Incoming::Message(bytes) => bytes,
            Incoming::Closed => return Ok(false),
        };
        match rpc::decode(&bytes)? {
            Message::Request {
                req,
                rpc_id,
                method,
                args,
                ..
            } => {
                self.host.send(rpc::encode(&Message::Acknowledged { req }));
                let outcome = self.handle_host_request(rpc_id, &method, &args);
                push_log(
                    &self.log,
                    format!("handled {} {} -> {}", rpc_id, method, outcome.is_ok()),
                );
                match outcome {
                    Ok(reply) => self
                        .host
                        .send(rpc::encode(&Message::ReplyOk { req, value: reply })),
                    Err(error) => self.host.send(rpc::encode(&Message::ReplyErr {
                        req,
                        error: Some(error),
                    })),
                }
                push_log(&self.log, format!("replied host req {req}"));
            }
            Message::ReplyOk { req, value } => {
                push_log(&self.log, format!("received reply {req}"));
                if !self.unawaited.remove(&req) {
                    self.results.insert(req, Ok(value));
                }
            }
            Message::ReplyErr { req, error } => {
                if !self.unawaited.remove(&req) {
                    self.results.insert(req, Err(error));
                } else {
                    let text = error.as_ref().map(error_text).unwrap_or_default();
                    push_log(&self.log, format!("unawaited request {req} failed: {text}"));
                }
            }
            Message::Acknowledged { .. } | Message::Cancel { .. } => {}
        }
        Ok(true)
    }

    fn handle_host_request(
        &mut self,
        rpc_id: u8,
        method: &str,
        args: &[Arg],
    ) -> Result<Reply, Value> {
        if let Ok(mut seen) = self.seen.lock() {
            seen.insert((rpc_id, method.to_string()));
        }
        push_log(
            &self.log,
            format!(
                "host request {rpc_id}.{method} {:?}",
                args.iter().take(2).collect::<Vec<_>>()
            ),
        );
        let arg = |index: usize| match args.get(index) {
            Some(Arg::Json(value)) => value.clone(),
            _ => Value::Null,
        };
        if let Some(outcome) = self.handle_workspace_rpc(rpc_id, method, args) {
            return outcome;
        }
        if let Some(outcome) = self.handle_surface_rpc(rpc_id, method, args) {
            return outcome;
        }
        match rpc_id {
            PROXY_MAIN_THREAD_COMMANDS => match method {
                "$registerCommand" => {
                    if let Some(id) = arg(0).as_str() {
                        self.commands.insert(id.to_string());
                    }
                }
                "$unregisterCommand" => {
                    if let Some(id) = arg(0).as_str() {
                        self.commands.remove(id);
                    }
                }
                "$getCommands" => {
                    return Ok(Reply::Json(json!(self.commands.iter().collect::<Vec<_>>())));
                }
                "$fireCommandActivationEvent" => {
                    push_log(
                        &self.log,
                        format!(
                            "command activation event {}",
                            arg(0).as_str().unwrap_or_default()
                        ),
                    );
                }
                "$executeCommand" => return self.execute_workbench_command(&arg(0), &arg(1)),
                "$publishTestRunProfile" => {
                    push_log(
                        &self.log,
                        format!(
                            "test run profile '{}' published; no test explorer runs it",
                            arg(0)["label"].as_str().unwrap_or_default()
                        ),
                    );
                }
                "$removeTestProfile" => {}
                _ => return self.unanswered(rpc_id, method),
            },
            PROXY_MAIN_THREAD_CONSOLE => match method {
                "$logExtensionHostMessage" => {
                    let entry = arg(0);
                    let severity = entry["severity"].as_str().unwrap_or("log");
                    let text = match entry["arguments"].as_array() {
                        Some(items) => items
                            .iter()
                            .map(|item| match item {
                                Value::String(text) => text.clone(),
                                other => other.to_string(),
                            })
                            .collect::<Vec<_>>()
                            .join(" "),
                        None => entry.to_string(),
                    };
                    push_log(&self.log, format!("[host {severity}] {text}"));
                }
                _ => return self.unanswered(rpc_id, method),
            },
            PROXY_MAIN_THREAD_ERRORS => match method {
                "$onUnexpectedError" => {
                    push_log(
                        &self.log,
                        format!("[unexpected error] {}", error_text(&arg(0))),
                    );
                }
                _ => return self.unanswered(rpc_id, method),
            },
            PROXY_MAIN_THREAD_LOGGER => {
                let file = arg(0)["path"].as_str().unwrap_or_default().to_string();
                for entry in arg(1).as_array().into_iter().flatten() {
                    let level = log_level_name(&entry[0]);
                    let text = entry[1].as_str().unwrap_or_default();
                    push_log(&self.log, format!("[{file}] [{level}] {text}"));
                }
            }
            PROXY_MAIN_THREAD_STORAGE => {
                if !matches!(
                    method,
                    "$initializeExtensionStorage"
                        | "$setValue"
                        | "$registerExtensionStorageKeysToSync"
                ) {
                    return self.unanswered(rpc_id, method);
                }
                let reply = self.storage.serve(method, args);
                if method == "$setValue" {
                    self.storage.save(&self.data_root);
                }
                return Ok(reply);
            }
            PROXY_MAIN_THREAD_EXTENSION_SERVICE => match method {
                "$getExtension" => {
                    let id = arg(0).as_str().unwrap_or_default().to_lowercase();
                    if id == self.id_lower {
                        return Ok(Reply::Json(self.description.clone()));
                    }
                    return Ok(Reply::Empty);
                }
                "$asBrowserUri" => return Ok(Reply::Json(arg(0))),
                "$onWillActivateExtension" => {
                    if let Some(id) = arg(0)["value"].as_str() {
                        self.commands.insert(format!("activated:{id}"));
                    }
                }
                "$activateExtension" => {
                    push_log(
                        &self.log,
                        format!(
                            "host asked to activate {} ({})",
                            arg(0)["value"].as_str().unwrap_or_default(),
                            arg(1).as_str().unwrap_or_default()
                        ),
                    );
                }
                "$setPerformanceMarks" => {
                    push_log(
                        &self.log,
                        format!(
                            "host reported {} performance marks",
                            arg(0).as_array().map(Vec::len).unwrap_or(0)
                        ),
                    );
                }
                "$onDidActivateExtension" => {
                    push_log(
                        &self.log,
                        format!("activated {}", arg(0)["value"].as_str().unwrap_or_default()),
                    );
                }
                "$onExtensionActivationError" => {
                    let id = arg(0)["value"].as_str().unwrap_or_default().to_lowercase();
                    let message = arg(1)["message"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| arg(1).to_string());
                    push_log(&self.log, format!("activating {id} failed: {message}"));
                    self.activation_errors.insert(id, message);
                }
                "$onExtensionRuntimeError" => {
                    push_log(
                        &self.log,
                        format!(
                            "[{}] {}",
                            arg(0)["value"].as_str().unwrap_or_default(),
                            error_text(&arg(1))
                        ),
                    );
                }
                _ => return self.unanswered(rpc_id, method),
            },
            7 => {
                if method == "$getTools" {
                    return Ok(Reply::Json(json!([])));
                }
                return self.unanswered(rpc_id, method);
            }
            PROXY_MAIN_THREAD_AUTHENTICATION => match method {
                "$getAccounts" => return Ok(Reply::Json(json!([]))),
                "$ensureProvider" => return Ok(Reply::Empty),
                "$getSession" => {
                    push_log(
                        &self.log,
                        format!(
                            "authentication provider '{}' has no session",
                            arg(0).as_str().unwrap_or_default()
                        ),
                    );
                    return Ok(Reply::Empty);
                }
                _ => return self.unanswered(rpc_id, method),
            },
            3 => {
                if method == "$selectChatModels" {
                    return Ok(Reply::Json(json!([])));
                }
                return self.unanswered(rpc_id, method);
            }
            5 => {
                if matches!(
                    method,
                    "$provideCustomAgents"
                        | "$provideInstructions"
                        | "$provideSkills"
                        | "$provideSlashCommands"
                        | "$provideHooks"
                        | "$providePlugins"
                ) {
                    return Ok(Reply::Json(json!([])));
                }
                return self.unanswered(rpc_id, method);
            }
            _ => return self.unanswered(rpc_id, method),
        }
        Ok(Reply::Empty)
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.host.child.try_wait(), Ok(None))
    }

    fn stop(&mut self) {
        self.host.terminate();
        let _ = self.host.owner.kill(Duration::from_millis(500));
        let _ = self.host.child.kill();
        let _ = self.host.child.wait();
    }
}

fn workspace_data(path: &Path) -> Value {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("workspace")
        .to_string();
    let id = format!("{:016x}", stable_hash(path.to_string_lossy().as_bytes()));
    json!({
        "id": id,
        "name": name,
        "transient": false,
        "configuration": Value::Null,
        "isUntitled": false,
        "folders": [{
            "uri": file_uri(path),
            "name": name,
            "index": 0
        }]
    })
}

fn stable_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn init_data(inner: &Inner) -> Value {
    let identifier = extension_identifier(&inner.id);
    let product = &inner.host.product;
    let version = product["version"].as_str().unwrap_or("1.98.0");
    let name = product["nameLong"].as_str().unwrap_or("BSH");
    let mut activation_events = Map::new();
    if !inner.activation_events.is_empty() {
        activation_events.insert(inner.id_lower.clone(), json!(inner.activation_events));
    }
    let workspace = inner.workspace.as_ref().map(|path| {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("workspace")
            .to_string();
        json!({
            "id": format!("{:016x}", stable_hash(path.to_string_lossy().as_bytes())),
            "name": name,
            "transient": false,
            "configuration": Value::Null,
            "isUntitled": false
        })
    });
    let global_storage = inner.data_root.join("User/globalStorage");
    let workspace_storage = inner.data_root.join("User/workspaceStorage");
    let logs = inner.data_root.join("logs/exthost");
    json!({
        "version": version,
        "quality": null,
        "parentPid": std::process::id(),
        "environment": {
            "isExtensionDevelopmentDebug": false,
            "appName": name,
            "appHost": "desktop",
            "appRoot": file_uri(&inner.host.app_root),
            "appLanguage": "en-US",
            "isExtensionTelemetryLoggingOnly": false,
            "appUriScheme": product["urlProtocol"].as_str().unwrap_or("bsh"),
            "globalStorageHome": file_uri(&global_storage),
            "workspaceStorageHome": file_uri(&workspace_storage),
            "extensionLogLevel": []
        },
        "workspace": workspace,
        "extensions": {
            "versionId": 1,
            "allExtensions": [inner.description],
            "activationEvents": activation_events,
            "myExtensions": [identifier]
        },
        "telemetryInfo": {
            "sessionId": "bsh.session",
            "machineId": "bsh.machine",
            "sqmId": "",
            "devDeviceId": "",
            "firstSessionDate": ""
        },
        "logLevel": 3,
        "loggers": [],
        "logsLocation": file_uri(&logs),
        "autoStart": false,
        "remote": { "isRemote": false, "authority": null, "connectionData": null },
        "consoleForward": { "includeStack": true, "logNative": false },
        "uiKind": 1
    })
}

fn proxy_id(name: &str) -> u8 {
    match name {
        "ExtHostCommands" => 92,
        "ExtHostConfiguration" => 93,
        "ExtHostDocumentsAndEditors" => 97,
        "ExtHostDocuments" => 98,
        "ExtHostDocumentContentProviders" => 99,
        "ExtHostFileSystemInfo" => 104,
        "ExtHostFileSystemEventService" => 105,
        "ExtHostLanguages" => 106,
        "ExtHostStatusBar" => 111,
        "ExtHostExtensionService" => 113,
        "ExtHostTerminalService" => 115,
        "ExtHostWorkspace" => 120,
        "ExtHostWindow" => 121,
        "ExtHostEditorTabs" => 128,
        "ExtHostTelemetry" => 164,
        "ExtHostSecretState" => 131,
        _ => 0,
    }
}

fn reply_value(reply: Reply) -> Value {
    match reply {
        Reply::Empty => Value::Null,
        Reply::Buffer(bytes) => json!(bytes),
        Reply::Json(value) => value,
        Reply::JsonWithBuffers { json, buffers } => restore_buffers(json, &buffers),
    }
}

fn restore_buffers(mut value: Value, buffers: &[Vec<u8>]) -> Value {
    fn restore(value: &mut Value, buffers: &[Vec<u8>]) {
        if let Some(buffer) = value
            .get("$$ref$$")
            .and_then(Value::as_u64)
            .and_then(|index| buffers.get(index as usize))
        {
            *value = json!(buffer);
            return;
        }
        match value {
            Value::Object(map) => map.values_mut().for_each(|value| restore(value, buffers)),
            Value::Array(items) => items.iter_mut().for_each(|value| restore(value, buffers)),
            _ => {}
        }
    }
    restore(&mut value, buffers);
    value
}

fn error_text(error: &Value) -> String {
    error["stack"]
        .as_str()
        .or_else(|| error["message"].as_str())
        .map_or_else(|| error.to_string(), str::to_owned)
}

fn log_level_name(level: &Value) -> &'static str {
    match level.as_u64() {
        Some(0) => "off",
        Some(1) => "trace",
        Some(2) => "debug",
        Some(3) => "info",
        Some(4) => "warning",
        _ => "error",
    }
}

#[derive(Default)]
struct StorageState {
    profile: BTreeMap<String, String>,
    workspace: BTreeMap<String, String>,
}

impl StorageState {
    fn load(data_root: &Path) -> Self {
        let path = data_root.join("vscode-storage.json");
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return Self::default();
        };
        let mut storage = Self::default();
        for (key, value) in value
            .get("profile")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if let Some(raw) = value.as_str() {
                storage.profile.insert(key.clone(), raw.to_string());
            }
        }
        for (key, value) in value
            .get("workspace")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if let Some(raw) = value.as_str() {
                storage.workspace.insert(key.clone(), raw.to_string());
            }
        }
        storage
    }

    fn save(&self, data_root: &Path) {
        let value = json!({ "profile": self.profile, "workspace": self.workspace });
        if let Ok(text) = serde_json::to_string_pretty(&value) {
            let _ = std::fs::write(data_root.join("vscode-storage.json"), text);
        }
    }

    fn serve(&mut self, method: &str, args: &[Arg]) -> Reply {
        let arg = |index: usize| match args.get(index) {
            Some(Arg::Json(value)) => value,
            _ => &Value::Null,
        };
        let shared = arg(0).as_bool() == Some(true);
        match method {
            "$initializeExtensionStorage" => {
                let Some(extension_id) = arg(1).as_str() else {
                    return Reply::Empty;
                };
                let map = if shared {
                    &self.profile
                } else {
                    &self.workspace
                };
                return map
                    .get(extension_id)
                    .map_or(Reply::Empty, |raw| Reply::Json(Value::String(raw.clone())));
            }
            "$setValue" => {
                let Some(extension_id) = arg(1).as_str() else {
                    return Reply::Empty;
                };
                let map = if shared {
                    &mut self.profile
                } else {
                    &mut self.workspace
                };
                match arg(2) {
                    Value::Null => {
                        map.remove(extension_id);
                    }
                    state => {
                        map.insert(extension_id.to_string(), state.to_string());
                    }
                }
            }
            _ => {}
        }
        Reply::Empty
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::CallContext;

    #[test]
    fn vscode_commands_map_to_valid_tool_ids_and_back() {
        let commands = vec![
            VscodeCommand {
                command: "visualjj.open-isl".to_string(),
                title: "Open".to_string(),
            },
            VscodeCommand {
                command: "example.helloVscode".to_string(),
                title: "Say Hello".to_string(),
            },
        ];
        let (tools, names) = command_tools(&commands);
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].id.as_str(), "visualjj.open-isl");
        let mapped = tools[1].id.as_str();
        assert_ne!(mapped, "example.helloVscode");
        assert_eq!(
            names.get(mapped).map(String::as_str),
            Some("example.helloVscode")
        );
    }

    #[test]
    fn command_id_mapping_avoids_existing_contribution_ids() {
        let commands = vec![
            VscodeCommand {
                command: "example_hellovscode".to_string(),
                title: "Lowercase".to_string(),
            },
            VscodeCommand {
                command: "example.helloVscode".to_string(),
                title: "Camel".to_string(),
            },
        ];
        let (tools, names) = command_tools(&commands);
        assert_eq!(tools[0].id.as_str(), "example_hellovscode");
        assert_eq!(tools[1].id.as_str(), "example_hellovscode-2");
        assert_eq!(
            names.get("example_hellovscode-2").map(String::as_str),
            Some("example.helloVscode")
        );
    }

    #[test]
    fn activates_a_real_vscode_extension_when_a_path_is_given() {
        let Ok(path) = std::env::var("FERRIS_VSCODE_TEST_PATH") else {
            return;
        };
        let root = PathBuf::from(path);
        let manifest = ferris_core::vscode_package::load_vscode_manifest(&root).expect("manifest");
        let workspace = std::env::var_os("FERRIS_VSCODE_TEST_WORKSPACE").map(PathBuf::from);
        let data_root =
            std::env::temp_dir().join(format!("ferris-vscode-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data_root);
        let runtime = VscodeRuntime::new(&manifest, &root, &data_root, workspace).expect("runtime");
        let tools = runtime.descriptors();
        assert!(!tools.is_empty());
        let package =
            ferris_core::vscode_package::VscodePackageJson::load(&root).expect("package");
        let commands = package.commands();
        let unique_commands: BTreeSet<&str> =
            commands.iter().map(|command| command.command.as_str()).collect();
        assert_eq!(
            tools.len(),
            unique_commands.len(),
            "every contributed command must become a tool"
        );
        for tool in &tools {
            let original = runtime
                .inner
                .command_names
                .get(tool.id.as_str())
                .cloned()
                .unwrap_or_else(|| tool.id.as_str().to_string());
            assert!(
                unique_commands.contains(original.as_str()),
                "tool {} does not map back to a contributed command",
                tool.id
            );
        }
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio");
        tokio.block_on(async {
            runtime.activate().await.expect("activate");
            if let Ok(command) = std::env::var("FERRIS_VSCODE_TEST_COMMAND") {
                let context = CallContext::new(
                    manifest.id().clone(),
                    "test",
                    std::env::var_os("FERRIS_VSCODE_TEST_WORKSPACE").map(PathBuf::from),
                    30_000,
                );
                let arguments: Vec<Value> = std::env::var("FERRIS_VSCODE_TEST_ARGUMENTS")
                    .ok()
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or_default();
                let value = runtime
                    .call_tool(&command, json!({ "arguments": arguments }), &context)
                    .await
                    .expect("command");
                println!("command result: {value}");
            }
            runtime.shutdown().await.expect("shutdown");
        });
        let recorded: BTreeSet<(u8, String)> = protocol::recorded_entries()
            .into_iter()
            .map(|(id, _, method)| (id, method))
            .collect();
        let seen = runtime
            .inner
            .seen
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default();
        let unrecorded: Vec<String> = seen
            .iter()
            .filter(|entry| !recorded.contains(*entry))
            .map(|(id, method)| format!("{id} {} {method}", protocol::proxy_name(*id)))
            .collect();
        assert!(
            unrecorded.is_empty(),
            "the host sent requests the fixture does not record; add these to \
             crates/ferris-runtime/tests/fixtures/vscode-mainthread-surface.txt: {unrecorded:#?}"
        );
        let logs = log_tail(&runtime.inner.log);
        println!("logs:\n{logs}");
        if std::env::var_os("FERRIS_VSCODE_TEST_FULL_LOG").is_some()
            && let Ok(log) = runtime.inner.log.lock()
        {
            for line in log.iter() {
                println!("FULL {line}");
            }
        }
    }
}
