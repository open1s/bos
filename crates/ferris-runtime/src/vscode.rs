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
mod webview;
mod when;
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
use ferris_core::manifest::validate_relative_path;
use ferris_core::types::{ContributionId, ExtensionError, RuntimeKind};
use ferris_core::vscode_package::VscodePackageJson;
use serde_json::{Map, Value, json};

use crate::contract::{CallContext, Runtime, ToolDescriptor};
use crate::declarative::{DeclarativeContributions, RawContribution};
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
const PROXY_MAIN_THREAD_WEBVIEWS: u8 = 44;
const PROXY_MAIN_THREAD_WEBVIEW_PANELS: u8 = 45;
const PROXY_MAIN_THREAD_WEBVIEW_VIEWS: u8 = 46;

const EDITOR_OPEN_BACKLOG: usize = 32;

/// A runtime for VS Code extensions, backed by the RSCode extension host.
pub struct VscodeRuntime {
    inner: Arc<Inner>,
}

struct Inner {
    id: String,
    id_lower: String,
    root: PathBuf,
    description: Value,
    all_extensions: Vec<Value>,
    my_extensions: BTreeSet<String>,
    workspace: Option<PathBuf>,
    data_root: PathBuf,
    defaults: Value,
    host: Option<VscodeHost>,
    contributions: DeclarativeContributions,
    /// Contributed VS Code commands, addressable from UI actions by their
    /// folded id; they are never offered to the agent as tools.
    commands: Vec<ContributedCommand>,
    log: Arc<Mutex<VecDeque<String>>>,
    seen: Arc<Mutex<BTreeSet<(u8, String)>>>,
    session: Mutex<Option<Session>>,
    webviews: crate::webview::WebviewHost,
    /// Diffs the extension asked the workbench to open, waiting for the host
    /// to drain them. Kept outside the session lock: the pump thread that
    /// answers host requests also needs to queue into it.
    editor_diffs: Arc<Mutex<Vec<crate::editor::EditorDiff>>>,
    /// Files the extension asked the workbench to open, drained alongside
    /// diffs for the same reason.
    editor_opens: Arc<Mutex<Vec<crate::editor::EditorOpen>>>,
    /// Quick pick and input box interactions the extension asked the workbench
    /// to show, drained alongside diffs for the same reason.
    quick: crate::quick_input::QuickInputBridge,
    /// Whether a quick-input interaction still awaits the workbench's answer;
    /// the relay keeps pumping the host while one does.
    quick_active: Arc<AtomicBool>,
    stopped: AtomicBool,
    /// Whether a relay thread is pumping the host for open webview pages.
    relay: AtomicBool,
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
        // A package without an entry carries no code to run: themes, grammars,
        // snippets, keymaps and extension packs are declarative. Only a package
        // with code needs the extension host and its interpreter.
        let entry = manifest.runtime.entry.clone();
        if let Some(entry) = &entry
            && !root.join(entry).is_file()
        {
            return Err(ExtensionError::Manifest {
                path: root.join("package.json"),
                message: format!("main entry {entry} does not exist"),
            });
        }
        let host = match &entry {
            Some(_) => Some(VscodeHost::resolve(&root)?),
            None => None,
        };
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
        let workspace = workspace.map(|path| std::fs::canonicalize(&path).unwrap_or(path));
        let id = package.id()?.as_str().to_string();
        let id_lower = id.to_lowercase();
        std::fs::create_dir_all(data_root).map_err(|source| ExtensionError::Io {
            path: data_root.to_path_buf(),
            source,
        })?;
        let (all_extensions, my_extensions) = extension_catalog(
            &root,
            host.as_ref().map(|host| host.app_root.as_path()),
            data_root,
            &id,
            &description,
        );
        let defaults = configuration_defaults_for(&all_extensions);
        let contributions = vscode_contributions(&root, data_root, &description)?;
        let commands = contributed_commands(&package);
        let webviews = crate::webview::WebviewHost::new(&id, &root, workspace.as_deref());
        let inner = Arc::new(Inner {
            id,
            id_lower,
            root,
            description,
            all_extensions,
            my_extensions,
            workspace,
            data_root: data_root.to_path_buf(),
            host,
            contributions,
            commands,
            defaults,
            log: Arc::new(Mutex::new(VecDeque::new())),
            seen: Arc::new(Mutex::new(BTreeSet::new())),
            session: Mutex::new(None),
            webviews,
            editor_diffs: Arc::new(Mutex::new(Vec::new())),
            editor_opens: Arc::new(Mutex::new(Vec::new())),
            quick: crate::quick_input::QuickInputBridge::default(),
            quick_active: Arc::new(AtomicBool::new(false)),
            stopped: AtomicBool::new(false),
            relay: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&inner);
        inner
            .webviews
            .set_outbox(Arc::new(move |handle, json, buffers| {
                if let Some(inner) = weak.upgrade()
                    && let Ok(mut guard) = inner.session.lock()
                    && let Some(session) = guard.as_mut()
                {
                    session.send_webview_message(handle, json, buffers);
                }
            }));
        let weak = Arc::downgrade(&inner);
        inner.webviews.set_menu(Arc::new(move |view_type, data| {
            let Some(inner) = weak.upgrade() else {
                return Vec::new();
            };
            // The keys the extension set through `setContext` gate the menu
            // together with the page's own `data-vscode-context`.
            let keys = inner
                .session
                .lock()
                .ok()
                .and_then(|guard| {
                    guard
                        .as_ref()
                        .map(|session| session.context_keys.snapshot())
                })
                .unwrap_or(Value::Null);
            webview::context_menu(&inner.description, view_type, &keys, data)
        }));
        let weak = Arc::downgrade(&inner);
        inner
            .webviews
            .set_command_runner(Arc::new(move |command, args| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let Ok(mut guard) = inner.session.lock() else {
                    return;
                };
                let Some(session) = guard.as_mut() else {
                    return;
                };
                if let Err(error) = session.invoke_command(&command, args, Duration::from_secs(60))
                {
                    push_log(
                        &session.log,
                        format!("webview menu command '{command}' failed: {error}"),
                    );
                }
            }));
        Ok(Self { inner })
    }

    fn call_session<T>(
        &self,
        operation: impl FnOnce(&mut Session) -> Result<T, String>,
    ) -> Result<T, ExtensionError> {
        if self.inner.stopped.load(Ordering::SeqCst) {
            return Err(self.runtime_error("the runtime has been shut down"));
        }
        if self.inner.host.is_none() {
            return Err(self.runtime_error(
                "the package has no VS Code entry: it contributes declarative content only",
            ));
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
        drop(guard);
        self.ensure_relay();
        result.map_err(|error| self.runtime_error(error))
    }

    /// Keep pumping the extension host while a webview page is open or a
    /// quick pick or input box awaits the reader.
    ///
    /// The extension answers webview messages through `MainThreadWebviews.$postMessage` and every other
    /// host request, and between tool calls nothing else reads the socket. Without this relay those
    /// requests sit in the channel and the page never leaves its loading state, and a picker never
    /// sees the rows or the keyboard input that follows it.
    fn ensure_relay(&self) {
        let needed =
            |inner: &Inner| inner.webviews.has_pages() || inner.quick_active.load(Ordering::SeqCst);
        if !needed(&self.inner) || self.inner.stopped.load(Ordering::SeqCst) {
            return;
        }
        if self.inner.relay.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let spawned = std::thread::Builder::new()
            .name("bsh-vscode-webview-relay".to_string())
            .spawn(move || {
                loop {
                    let mut idle = false;
                    loop {
                        if inner.stopped.load(Ordering::SeqCst) {
                            break;
                        }
                        if !inner.webviews.has_pages() && !inner.quick_active.load(Ordering::SeqCst)
                        {
                            idle = true;
                            break;
                        }
                        let pumped = {
                            let mut guard = match inner.session.lock() {
                                Ok(guard) => guard,
                                Err(_) => break,
                            };
                            match guard.as_mut() {
                                Some(session) => session.pump(Duration::from_millis(20)),
                                None => break,
                            }
                        };
                        if !matches!(pumped, Ok(true)) {
                            break;
                        }
                        // Yield the session lock so tool calls and page messages waiting on it
                        // are not starved by this loop re-acquiring it immediately.
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    inner.relay.store(false, Ordering::SeqCst);
                    // A page can open between the empty check and clearing the flag;
                    // take the relay back so no open page is left without a pump.
                    if !idle || !needed(&inner) || inner.relay.swap(true, Ordering::SeqCst) {
                        break;
                    }
                }
            });
        if spawned.is_err() {
            self.inner.relay.store(false, Ordering::SeqCst);
        }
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

    fn declarative(&self) -> DeclarativeContributions {
        self.inner.contributions.clone()
    }

    async fn activate(&self) -> Result<(), ExtensionError> {
        if self.inner.stopped.load(Ordering::SeqCst) {
            return Err(self.runtime_error("the runtime has been shut down"));
        }
        if self.inner.host.is_none() {
            return Ok(());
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
        // `contributes.commands` are extension UI commands, not model tools.
        Ok(Vec::new())
    }

    async fn command(&self, id: &str, arguments: Value) -> Result<Value, ExtensionError> {
        // A UI action addresses the folded id; the extension host executes the
        // command id the extension declared.
        let command = self
            .inner
            .commands
            .iter()
            .find(|entry| entry.id.as_str() == id)
            .map(|entry| entry.command.clone())
            .unwrap_or_else(|| id.to_string());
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

    async fn call_tool(
        &self,
        name: &str,
        _arguments: Value,
        _context: &CallContext,
    ) -> Result<Value, ExtensionError> {
        Err(ExtensionError::NotFound {
            id: format!("{}::{name}", self.inner.id),
        })
    }

    fn webview_views(&self) -> Vec<crate::webview::WebviewView> {
        let titles = webview_view_titles(&self.inner.description);
        // Declared views are offered before the extension activates; activation
        // only adds provider registrations for the same ids.
        let mut view_types: BTreeSet<String> = webview_declared_view_ids(&self.inner.description)
            .into_iter()
            .collect();
        view_types.extend(self.inner.webviews.views());
        view_types
            .into_iter()
            .map(|view_type| crate::webview::WebviewView {
                title: titles
                    .get(&view_type)
                    .cloned()
                    .unwrap_or_else(|| view_type.clone()),
                view_type,
            })
            .collect()
    }

    fn webview_panels(&self) -> Vec<crate::webview::WebviewSurface> {
        self.inner
            .webviews
            .surfaces()
            .into_iter()
            .filter(|surface| surface.panel)
            .collect()
    }

    async fn open_webview_view(
        &self,
        view_type: &str,
        title: &str,
    ) -> Result<crate::webview::WebviewSurface, ExtensionError> {
        if let Some(existing) = self
            .inner
            .webviews
            .surfaces()
            .into_iter()
            .find(|surface| !surface.panel && surface.view_type == view_type)
        {
            return Ok(existing);
        }
        let handle = self
            .inner
            .webviews
            .open_view_page(view_type, title)
            .map_err(|error| self.runtime_error(error))?;
        let inner = Arc::clone(&self.inner);
        let requested_view = view_type.to_string();
        let requested_title = title.to_string();
        let resolved_handle = handle.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut guard = inner
                .session
                .lock()
                .map_err(|_| "session lock poisoned".to_string())?;
            if guard.as_mut().is_some_and(|session| !session.is_alive()) {
                *guard = None;
            }
            if guard.is_none() {
                *guard = Some(Session::start(&inner)?);
            }
            guard
                .as_mut()
                .expect("session was just created")
                .resolve_webview_view(&resolved_handle, &requested_view, &requested_title)
        })
        .await
        .map_err(|error| self.runtime_error(format!("webview resolve task failed: {error}")))?;
        if let Err(error) = result {
            self.inner.webviews.dispose(&handle);
            return Err(self.runtime_error(error));
        }
        self.ensure_relay();
        self.inner
            .webviews
            .surfaces()
            .into_iter()
            .find(|surface| surface.handle == handle)
            .ok_or_else(|| self.runtime_error("webview view disappeared before it could open"))
    }

    fn dispose_webview(&self, handle: &str) {
        self.inner.webviews.dispose(handle);
    }

    fn take_editor_diffs(&self) -> Vec<crate::editor::EditorDiff> {
        match self.inner.editor_diffs.lock() {
            Ok(mut queued) => std::mem::take(&mut *queued),
            Err(_) => Vec::new(),
        }
    }

    fn take_editor_opens(&self) -> Vec<crate::editor::EditorOpen> {
        match self.inner.editor_opens.lock() {
            Ok(mut queued) => std::mem::take(&mut *queued),
            Err(_) => Vec::new(),
        }
    }

    fn take_quick_inputs(&self) -> Vec<crate::quick_input::QuickInputUpdate> {
        self.inner.quick.take_updates()
    }
}

/// View ids a package declares under `contributes.views`.
fn declared_view_ids(description: &Value) -> Vec<String> {
    let Some(views) = description
        .get("contributes")
        .and_then(|contributes| contributes.get("views"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entries in views.values() {
        for item in entries.as_array().into_iter().flatten() {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                ids.push(id.to_string());
            }
        }
    }
    ids
}

/// View ids a package declares with `type: "webview"` under `contributes.views`.
fn webview_declared_view_ids(description: &Value) -> Vec<String> {
    let Some(views) = description
        .get("contributes")
        .and_then(|contributes| contributes.get("views"))
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entries in views.values() {
        for item in entries.as_array().into_iter().flatten() {
            let id = item.get("id").and_then(Value::as_str);
            let kind = item.get("type").and_then(Value::as_str);
            if let (Some(id), Some("webview")) = (id, kind) {
                ids.push(id.to_string());
            }
        }
    }
    ids
}

/// Display titles of the webview views a package contributes.
fn webview_view_titles(description: &Value) -> BTreeMap<String, String> {
    let mut titles = BTreeMap::new();
    let Some(views) = description
        .get("contributes")
        .and_then(|contributes| contributes.get("views"))
        .and_then(Value::as_object)
    else {
        return titles;
    };
    for entries in views.values() {
        for item in entries.as_array().into_iter().flatten() {
            let id = item.get("id").and_then(Value::as_str);
            let name = item.get("name").and_then(Value::as_str);
            if let (Some(id), Some(name)) = (id, name) {
                titles.insert(id.to_string(), name.to_string());
            }
        }
    }
    titles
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

fn extension_description_id(description: &Value) -> Option<String> {
    if let Some(id) = description
        .get("identifier")
        .and_then(|identifier| identifier.get("value"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        return Some(id.to_string());
    }
    let publisher = description.get("publisher").and_then(Value::as_str)?;
    let name = description.get("name").and_then(Value::as_str)?;
    Some(format!("{publisher}.{name}"))
}

fn package_version(description: &Value) -> (Vec<u64>, String) {
    let raw = description
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let core = raw.split(['-', '+']).next().unwrap_or_default();
    let parts = core
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or_default())
        .collect();
    (parts, raw.to_string())
}

fn scan_extension_directory(directory: &Path, builtin: bool, into: &mut BTreeMap<String, Value>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path.join("package.json")) else {
            continue;
        };
        let Ok(raw) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(publisher) = raw.get("publisher").and_then(Value::as_str) else {
            continue;
        };
        let Some(name) = raw.get("name").and_then(Value::as_str) else {
            continue;
        };
        if publisher.is_empty() || name.is_empty() {
            continue;
        }
        let id = format!("{publisher}.{name}");
        let mut description = extension_description(raw, &id, &path);
        if let Some(object) = description.as_object_mut() {
            object.insert("isBuiltin".into(), json!(builtin));
            object.insert("isUserBuiltin".into(), json!(false));
        }
        let key = id.to_lowercase();
        if let Some(existing) = into.get(&key) {
            let (existing_parts, existing_raw) = package_version(existing);
            let (candidate_parts, candidate_raw) = package_version(&description);
            if (candidate_parts, candidate_raw) <= (existing_parts, existing_raw) {
                continue;
            }
        }
        into.insert(key, description);
    }
}

fn synthesize_builtin(directory: &Path, id: &str) {
    let name = id.rsplit('.').next().unwrap_or("builtin");
    let publisher = id.split('.').next().unwrap_or("vscode");
    let _ = std::fs::create_dir_all(directory);
    let entry = directory.join("extension.js");
    if !entry.is_file() {
        let _ = std::fs::write(
            &entry,
            "exports.activate = function () {};\nexports.deactivate = function () {};\n",
        );
    }
    let manifest = json!({
        "name": name,
        "publisher": publisher,
        "version": "1.0.0",
        "displayName": name,
        "engines": { "vscode": "*" },
        "main": "./extension.js",
        "activationEvents": ["*"]
    });
    let _ = std::fs::write(
        directory.join("package.json"),
        serde_json::to_vec_pretty(&manifest).unwrap_or_default(),
    );
}

fn extension_catalog(
    root: &Path,
    app_root: Option<&Path>,
    data_root: &Path,
    own_id: &str,
    own_description: &Value,
) -> (Vec<Value>, BTreeSet<String>) {
    let mut catalog: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(app_root) = app_root {
        scan_extension_directory(&app_root.join("extensions"), true, &mut catalog);
    }
    if let Some(parent) = root.parent() {
        scan_extension_directory(parent, false, &mut catalog);
    }
    let stub_id = "vscode.github-authentication";
    if !catalog.contains_key(stub_id) {
        let directory = data_root
            .join("builtin-extensions")
            .join("vscode.github-authentication");
        synthesize_builtin(&directory, stub_id);
        let mut builtins = BTreeMap::new();
        scan_extension_directory(&data_root.join("builtin-extensions"), true, &mut builtins);
        if let Some(description) = builtins.remove(stub_id) {
            catalog.insert(stub_id.to_string(), description);
        }
    }
    catalog.insert(own_id.to_lowercase(), own_description.clone());
    let mut my_extensions = BTreeSet::new();
    let mut pending = vec![own_id.to_lowercase()];
    while let Some(id) = pending.pop() {
        if !my_extensions.insert(id.clone()) {
            continue;
        }
        let Some(description) = catalog.get(&id) else {
            continue;
        };
        for dependency in description
            .get("extensionDependencies")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let dependency = dependency.to_lowercase();
            if catalog.contains_key(&dependency) {
                pending.push(dependency);
            }
        }
    }
    (catalog.into_values().collect(), my_extensions)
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

fn editor_open_for_uri(uri: &Value, workspace: Option<&Path>) -> crate::editor::EditorOpen {
    let canonical = workspace::canonical_uri(uri);
    let Some(path) = workspace::path_from_uri(&canonical) else {
        return crate::editor::EditorOpen {
            path: workspace::uri_key(&canonical),
            in_workspace: false,
        };
    };
    if let Some(root) = workspace
        && let Ok(relative) = path.strip_prefix(root)
        && !relative.as_os_str().is_empty()
    {
        return crate::editor::EditorOpen {
            path: relative.to_string_lossy().replace('\\', "/"),
            in_workspace: true,
        };
    }
    crate::editor::EditorOpen {
        path: path.to_string_lossy().replace('\\', "/"),
        in_workspace: false,
    }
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

fn activation_events_for<'a>(
    extensions: impl IntoIterator<Item = &'a Value>,
) -> Map<String, Value> {
    let mut activation = Map::new();
    for description in extensions {
        let Some(id) = extension_description_id(description) else {
            continue;
        };
        let events = read_activation_events(&id, description);
        if !events.is_empty() {
            activation.insert(id.to_lowercase(), json!(events));
        }
    }
    activation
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

fn configuration_defaults_for(descriptions: &[Value]) -> Value {
    let mut defaults = Map::new();
    for description in descriptions {
        let Some(contributes) = description.get("contributes") else {
            continue;
        };
        let configurations: Vec<&Value> = match contributes.get("configuration") {
            Some(Value::Array(items)) => items.iter().collect(),
            Some(value @ Value::Object(_)) => vec![value],
            _ => Vec::new(),
        };
        for configuration in configurations {
            let Some(properties) = configuration.get("properties").and_then(Value::as_object)
            else {
                continue;
            };
            for (key, schema) in properties {
                let Some(default) = schema.get("default") else {
                    continue;
                };
                insert_default(&mut defaults, key, default);
            }
        }
    }
    Value::Object(defaults)
}

/// Translate a VS Code color theme into the host's palette tokens.
///
/// VS Code names its colors after workbench parts (`editor.background`,
/// `sideBar.background`, ...); the host resolves semantic tokens (`page`,
/// `sidebar_bg`, ...). Only colors that are hex literals are carried over, so a
/// theme reference such as `editor.background: "#00000000"` still parses.
const VSCODE_THEME_TOKENS: &[(&str, &[&str])] = &[
    ("page", &["editor.background"]),
    (
        "sidebar_bg",
        &["sideBar.background", "activityBar.background"],
    ),
    ("text", &["editor.foreground", "foreground"]),
    (
        "accent",
        &[
            "focusBorder",
            "activityBar.activeBorder",
            "button.background",
        ],
    ),
    (
        "border",
        &["sideBar.border", "panel.border", "editorGroup.border"],
    ),
    ("border_soft", &["editorWidget.border", "panel.border"]),
    (
        "muted",
        &["descriptionForeground", "editorLineNumber.foreground"],
    ),
    (
        "faint",
        &["disabledForeground", "editorLineNumber.activeForeground"],
    ),
    (
        "hover",
        &["list.hoverBackground", "toolbar.hoverBackground"],
    ),
    (
        "selected_row",
        &[
            "list.activeSelectionBackground",
            "list.inactiveSelectionBackground",
        ],
    ),
    (
        "new_session_fill",
        &[
            "editorWidget.background",
            "input.background",
            "editorGroupHeader.tabsBackground",
        ],
    ),
    ("error", &["errorForeground", "editorError.foreground"]),
    ("warn", &["editorWarning.foreground"]),
    (
        "success",
        &[
            "gitDecoration.addedResourceForeground",
            "terminal.ansiGreen",
        ],
    ),
];

const BSH_THEME_TOKENS: &[&str] = &[
    "page",
    "sidebar_bg",
    "sidebar",
    "selected_row",
    "selected-row",
    "new_session_fill",
    "new-session-fill",
    "hover",
    "text",
    "muted",
    "faint",
    "border_soft",
    "border-soft",
    "border",
    "border_strong",
    "border-strong",
    "accent",
    "error",
    "success",
    "warn",
    "user_bubble",
];

fn is_hex_color(raw: &str) -> bool {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    (hex.len() == 6 || hex.len() == 8) && hex.chars().all(|c| c.is_ascii_hexdigit())
}

fn translate_vscode_theme(raw: &Value, fallback_name: &str) -> Value {
    let mut colors = Map::new();
    if let Some(source) = raw.get("colors").and_then(Value::as_object) {
        for token in BSH_THEME_TOKENS {
            if let Some(value) = source.get(*token).and_then(Value::as_str)
                && is_hex_color(value)
            {
                colors.insert((*token).to_string(), json!(value.trim()));
            }
        }
        for (target, sources) in VSCODE_THEME_TOKENS {
            if colors.contains_key(*target) {
                continue;
            }
            if let Some(value) = sources
                .iter()
                .find_map(|source_key| source.get(*source_key).and_then(Value::as_str))
                .filter(|value| is_hex_color(value))
            {
                colors.insert((*target).to_string(), json!(value.trim()));
            }
        }
    }
    let name = raw
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(fallback_name);
    json!({ "name": name, "colors": Value::Object(colors) })
}

/// Contribution ids are lowercase ASCII; a VS Code label can be any text.
fn theme_id(raw: &str, used: &mut BTreeSet<String>) -> Option<ContributionId> {
    let mapped: String = raw
        .chars()
        .take(48)
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = mapped.trim_matches('-');
    let base = if trimmed.is_empty() { "theme" } else { trimmed };
    let mut candidate = base.to_string();
    let mut suffix = 2u32;
    while !used.insert(candidate.clone()) {
        candidate = format!("{base}-{suffix}");
        suffix += 1;
    }
    ContributionId::parse(candidate).ok()
}

/// One contributed VS Code command. VS Code `contributes.commands` are
/// extension UI commands, not model tools, so they are kept for UI actions
/// and never listed by [`Runtime::tools`].
struct ContributedCommand {
    /// The folded contribution id a UI action addresses.
    id: ContributionId,
    /// The VS Code command id the extension host executes.
    command: String,
}

/// The commands a package declares in `contributes.commands`, one per folded
/// id. Two commands that fold to the same id keep the first, so an action
/// always reaches the command it named.
fn contributed_commands(package: &VscodePackageJson) -> Vec<ContributedCommand> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    package
        .commands()
        .into_iter()
        .filter_map(|declared| {
            let id = command_ui_id(&declared.command);
            if !seen.insert(id.clone()) {
                return None;
            }
            let id = ContributionId::parse(id).ok()?;
            Some(ContributedCommand {
                id,
                command: declared.command,
            })
        })
        .collect()
}

/// The UI id for one VS Code command: the command id lowercased with every
/// character outside the contribution-id alphabet folded to `_`, so
/// `example.helloVscode` is addressed as `example_hellovscode`.
fn command_ui_id(command: &str) -> String {
    let mut id: String = command
        .chars()
        .map(|character| {
            let lower = character.to_ascii_lowercase();
            if lower.is_ascii_lowercase() || lower.is_ascii_digit() || lower == '-' || lower == '_'
            {
                lower
            } else {
                '_'
            }
        })
        .collect();
    if !id
        .starts_with(|character: char| character.is_ascii_lowercase() || character.is_ascii_digit())
    {
        id.insert(0, 'c');
    }
    // A contribution id segment is at most 63 bytes; a longer command keeps a
    // hash suffix so two long commands never share one UI id.
    const LIMIT: usize = 63;
    if id.len() > LIMIT {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        command.hash(&mut hasher);
        let suffix = format!("_{:08x}", hasher.finish() as u32);
        id.truncate(LIMIT - suffix.len());
        id.push_str(&suffix);
    }
    id
}

/// Build the declarative contributions a VS Code package declares in its
/// `package.json`: today the color themes, translated into host palettes.
fn vscode_contributions(
    root: &Path,
    data_root: &Path,
    description: &Value,
) -> Result<DeclarativeContributions, ExtensionError> {
    let mut contributions = DeclarativeContributions::default();
    let Some(themes) = description
        .get("contributes")
        .and_then(|contributes| contributes.get("themes"))
        .and_then(Value::as_array)
    else {
        return Ok(contributions);
    };
    let directory = data_root.join("themes");
    if !themes.is_empty() {
        std::fs::create_dir_all(&directory).map_err(|source| ExtensionError::Io {
            path: directory.clone(),
            source,
        })?;
    }
    let mut used = BTreeSet::new();
    for theme in themes {
        let Some(raw_path) = theme.get("path").and_then(Value::as_str) else {
            continue;
        };
        let mut relative = raw_path.trim();
        while let Some(rest) = relative.strip_prefix("./") {
            relative = rest;
        }
        let Ok(relative) = validate_relative_path(relative) else {
            continue;
        };
        let source = root.join(relative);
        let Ok(text) = std::fs::read_to_string(&source) else {
            continue;
        };
        let Ok(document) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let label = theme
            .get("label")
            .and_then(Value::as_str)
            .or_else(|| theme.get("id").and_then(Value::as_str))
            .unwrap_or("theme");
        let Some(id) = theme_id(label, &mut used) else {
            continue;
        };
        let palette = translate_vscode_theme(&document, label);
        let target = directory.join(format!("{}.json", id.as_str()));
        let bytes = serde_json::to_vec_pretty(&palette).map_err(|error| ExtensionError::Json {
            path: target.clone(),
            message: error.to_string(),
        })?;
        std::fs::write(&target, bytes).map_err(|source| ExtensionError::Io {
            path: target.clone(),
            source,
        })?;
        contributions
            .themes
            .push(RawContribution { id, path: target });
    }
    Ok(contributions)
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

/// Whether this host can run a VS Code package that carries code: an
/// extension host app is installed and an interpreter can start it. Without
/// one only declarative packages (themes, grammars, snippets) load.
pub fn host_available() -> bool {
    app_root().is_some_and(|app| resolve_interpreter(&app).is_some())
}

/// The installed VS Code extension host app directory, when one is found.
fn app_root() -> Option<PathBuf> {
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
    candidates
        .into_iter()
        .find(|candidate| candidate.join("out-exthost/bootstrap-exthost.js").is_file())
}

impl VscodeHost {
    fn resolve(root: &Path) -> Result<Self, ExtensionError> {
        let app_root = app_root().ok_or_else(|| ExtensionError::Runtime {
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
        let host = inner
            .host
            .as_ref()
            .ok_or_else(|| "the package has no VS Code entry to run".to_string())?;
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

        let mut command = Command::new(&host.interpreter);
        command
            .args(&host.runtime_args)
            .arg(&host.entry)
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
                host.interpreter.display()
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

/// A GitHub session sourced from the `gh` CLI, when one is signed in.
///
/// BSH has no account UI of its own, so sign-in rides on the credential the
/// user's terminal already has: `gh auth status` names the active account and
/// `gh auth token` reads its token. An extension asking for a `github`
/// session gets the answer `gh` would give.
fn gh_github_session() -> Option<Value> {
    let gh = hostkit::programs::executable("gh")?;
    let status = Command::new(&gh)
        .args(["auth", "status", "--json", "hosts"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !status.status.success() {
        return None;
    }
    let parsed: Value = serde_json::from_slice(&status.stdout).ok()?;
    let hosts = parsed.get("hosts")?.as_object()?;
    let account = hosts
        .values()
        .filter_map(Value::as_array)
        .flatten()
        .find(|entry| entry.get("active") == Some(&json!(true)))
        .or_else(|| hosts.values().filter_map(Value::as_array).flatten().next())?;
    let login = account.get("login")?.as_str()?;
    let token = Command::new(&gh)
        .args(["auth", "token"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())?;
    if token.is_empty() {
        return None;
    }
    let scopes: Vec<String> = account
        .get("scopes")
        .and_then(Value::as_str)
        .map(|scopes| {
            scopes
                .split(',')
                .map(|scope| scope.trim().to_string())
                .filter(|scope| !scope.is_empty())
                .collect()
        })
        .unwrap_or_default();
    Some(json!({
        "id": "github",
        "accessToken": token,
        "account": { "id": login, "label": login },
        "scopes": scopes,
    }))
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

/// Why a call into the extension host produced no reply.
enum CallFailure {
    /// The host answered with an RPC error payload.
    Host(Option<Value>),
    /// No answer arrived: the call timed out or the host exited.
    Transport(String),
}

impl CallFailure {
    fn describe(self, proxy: &str, method: &str, log: &Arc<Mutex<VecDeque<String>>>) -> String {
        match self {
            Self::Host(error) => format!(
                "{proxy}.{method} failed: {}\n{}",
                error.map(|value| error_text(&value)).unwrap_or_default(),
                log_tail(log)
            ),
            Self::Transport(message) => message,
        }
    }
}

/// What the session answers to one host request.
enum HostOutcome {
    /// The reply travels on the next frame.
    Reply(Result<Reply, Value>),
    /// The reader answers later; the reply is sent then.
    Deferred,
}

/// How long a pump waits for the host while a quick input is open, so an
/// answer queued by the workbench is read promptly.
const QUICK_POLL_INTERVAL: Duration = Duration::from_millis(20);

struct Session {
    host: ExtensionHost,
    next_request: u32,
    results: HashMap<u32, Result<Reply, Option<Value>>>,
    unawaited: HashSet<u32>,
    description: Value,
    extensions: BTreeMap<String, Value>,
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
    webviews: crate::webview::WebviewHost,
    editor_diffs: Arc<Mutex<Vec<crate::editor::EditorDiff>>>,
    editor_opens: Arc<Mutex<Vec<crate::editor::EditorOpen>>>,
    quick: crate::quick_input::QuickInputs,
    /// Our `$validateInput` request id → the interaction it validates.
    validation_requests: HashMap<u32, u64>,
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
            extensions: inner
                .all_extensions
                .iter()
                .filter_map(|description| {
                    extension_description_id(description)
                        .map(|id| (id.to_lowercase(), description.clone()))
                })
                .collect(),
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
            webviews: inner.webviews.clone(),
            editor_diffs: Arc::clone(&inner.editor_diffs),
            editor_opens: Arc::clone(&inner.editor_opens),
            quick: crate::quick_input::QuickInputs::new(
                inner.quick.clone(),
                Arc::clone(&inner.quick_active),
            ),
            validation_requests: HashMap::new(),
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
        let activation = activation_events_for(self.extensions.values());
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

    /// Record that the workbench should show one document an extension opened.
    ///
    /// Only local files inside the open workspace can become workspace tabs;
    /// paths outside it keep their absolute or URI form so the host can report
    /// the boundary instead of opening the wrong file.
    fn queue_editor_open(&mut self, uri: &Value) {
        let open = editor_open_for_uri(uri, self.workspace.as_deref());
        match self.editor_opens.lock() {
            Ok(mut queued) => {
                if queued.len() >= EDITOR_OPEN_BACKLOG {
                    queued.remove(0);
                }
                queued.push(open);
            }
            Err(_) => log::warn!("the editor open queue was poisoned"),
        }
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

    /// Ask the extension host to resolve one registered webview view.
    fn resolve_webview_view(
        &mut self,
        handle: &str,
        view_type: &str,
        title: &str,
    ) -> Result<(), String> {
        let args = vec![
            Arg::Json(json!(handle)),
            Arg::Json(json!(view_type)),
            Arg::Json(json!(title)),
            Arg::Undefined,
        ];
        self.call_cancellable(
            "ExtHostWebviewViews",
            "$resolveWebviewView",
            args,
            Duration::from_secs(30),
        )?;
        Ok(())
    }

    /// Deliver one webview message to the extension host.
    fn send_webview_message(&mut self, handle: &str, json_message: String, buffers: Vec<Vec<u8>>) {
        let references: Vec<Value> = (0..buffers.len())
            .map(|index| json!({ "$$ref$$": index }))
            .collect();
        let args = vec![
            Arg::Json(json!(handle)),
            Arg::Json(json!(json_message)),
            Arg::JsonWithBuffers {
                json: Value::Array(references),
                buffers,
            },
        ];
        let req = self.send_request("ExtHostWebviews", "$onMessage", args, false);
        self.unawaited.insert(req);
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
        self.call_inner(proxy, method, args, timeout, false)
            .map_err(|failure| failure.describe(proxy, method, &self.log))
    }

    /// Like [`Self::call`], but keeps a host error payload so the caller can
    /// tell "the host rejected this request" apart from "nothing answered".
    fn call_checked(
        &mut self,
        proxy: &str,
        method: &str,
        args: Vec<Arg>,
        timeout: Duration,
    ) -> Result<Reply, CallFailure> {
        self.call_inner(proxy, method, args, timeout, false)
    }

    /// Invoke one extension-host method that takes a cancellation token.
    fn call_cancellable(
        &mut self,
        proxy: &str,
        method: &str,
        args: Vec<Arg>,
        timeout: Duration,
    ) -> Result<Reply, String> {
        self.call_inner(proxy, method, args, timeout, true)
            .map_err(|failure| failure.describe(proxy, method, &self.log))
    }

    fn call_inner(
        &mut self,
        proxy: &str,
        method: &str,
        args: Vec<Arg>,
        timeout: Duration,
        cancellable: bool,
    ) -> Result<Reply, CallFailure> {
        let req = self.send_request(proxy, method, args, cancellable);
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(result) = self.results.remove(&req) {
                return match result {
                    Ok(reply) => Ok(reply),
                    Err(error) => Err(CallFailure::Host(error)),
                };
            }
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| {
                    CallFailure::Transport(format!(
                        "{proxy}.{method} timed out after {timeout:?}\n{}",
                        log_tail(&self.log)
                    ))
                })?;
            if !self.pump(left).map_err(CallFailure::Transport)? {
                return Err(CallFailure::Transport(format!(
                    "extension host exited during {proxy}.{method}\n{}",
                    log_tail(&self.log)
                )));
            }
        }
    }

    fn pump(&mut self, timeout: Duration) -> Result<bool, String> {
        self.drain_quick_answers();
        // A quick input is answered on another thread, so wait no longer than
        // the next answer could take to arrive.
        let timeout = if self.quick.is_active() {
            timeout.min(QUICK_POLL_INTERVAL)
        } else {
            timeout
        };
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
                let outcome = self.handle_host_request(req, rpc_id, &method, &args);
                match outcome {
                    HostOutcome::Reply(Ok(reply)) => {
                        self.host
                            .send(rpc::encode(&Message::ReplyOk { req, value: reply }));
                    }
                    HostOutcome::Reply(Err(error)) => {
                        self.host.send(rpc::encode(&Message::ReplyErr {
                            req,
                            error: Some(error),
                        }));
                    }
                    HostOutcome::Deferred => {
                        push_log(&self.log, format!("deferred host req {req}"));
                    }
                }
            }
            Message::ReplyOk { req, value } => {
                push_log(&self.log, format!("received reply {req}"));
                if let Some(id) = self.validation_requests.remove(&req) {
                    let effects = self.quick.apply_validation(id, &reply_value(value));
                    self.execute_quick_effects(effects);
                } else if !self.unawaited.remove(&req) {
                    self.results.insert(req, Ok(value));
                }
            }
            Message::ReplyErr { req, error } => {
                if let Some(id) = self.validation_requests.remove(&req) {
                    let effects = self.quick.apply_validation(id, &Value::Null);
                    self.execute_quick_effects(effects);
                } else if self.unawaited.remove(&req) {
                    let text = error.as_ref().map(error_text).unwrap_or_default();
                    push_log(&self.log, format!("unawaited request {req} failed: {text}"));
                } else {
                    self.results.insert(req, Err(error));
                }
            }
            Message::Acknowledged { .. } | Message::Cancel { .. } => {}
        }
        Ok(true)
    }

    /// Apply the quick-input answers the reader gave since the last pump.
    fn drain_quick_answers(&mut self) {
        for (id, action) in self.quick.take_answers() {
            let effects = self.quick.apply_answer(id, action);
            self.execute_quick_effects(effects);
        }
    }

    /// Carry out what one quick-input transition asks of the host and the
    /// workbench.
    fn execute_quick_effects(&mut self, effects: Vec<crate::quick_input::QuickInputEffect>) {
        use crate::quick_input::QuickInputEffect;
        for effect in effects {
            match effect {
                QuickInputEffect::Publish(update) => self.quick.publish(update),
                QuickInputEffect::Reply { req, value } => {
                    self.host.send(rpc::encode(&Message::ReplyOk {
                        req,
                        value: Reply::Json(value),
                    }));
                }
                QuickInputEffect::Notify { method, args } => {
                    self.notify("ExtHostQuickOpen", method, args);
                }
                QuickInputEffect::Validate { id, value } => {
                    let req = self.send_request(
                        "ExtHostQuickOpen",
                        "$validateInput",
                        vec![Arg::Json(json!(value))],
                        false,
                    );
                    self.validation_requests.insert(req, id);
                }
            }
        }
    }

    fn handle_host_request(
        &mut self,
        req: u32,
        rpc_id: u8,
        method: &str,
        args: &[Arg],
    ) -> HostOutcome {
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
        if rpc_id == surface::MAIN_THREAD_QUICK_OPEN {
            return self.handle_quick_open(req, method, args);
        }
        let arg = |index: usize| match args.get(index) {
            Some(Arg::Json(value)) => value.clone(),
            _ => Value::Null,
        };
        if let Some(outcome) = self.handle_workspace_rpc(rpc_id, method, args) {
            return HostOutcome::Reply(outcome);
        }
        if let Some(outcome) = self.handle_webview_rpc(rpc_id, method, args) {
            return HostOutcome::Reply(outcome);
        }
        if let Some(outcome) = self.handle_surface_rpc(rpc_id, method, args) {
            return HostOutcome::Reply(outcome);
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
                    return HostOutcome::Reply(Ok(Reply::Json(json!(
                        self.commands.iter().collect::<Vec<_>>()
                    ))));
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
                "$executeCommand" => {
                    return HostOutcome::Reply(self.execute_workbench_command(&arg(0), &arg(1)));
                }
                _ => return HostOutcome::Reply(self.unanswered(rpc_id, method)),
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
                _ => return HostOutcome::Reply(self.unanswered(rpc_id, method)),
            },
            PROXY_MAIN_THREAD_ERRORS => match method {
                "$onUnexpectedError" => {
                    push_log(
                        &self.log,
                        format!("[unexpected error] {}", error_text(&arg(0))),
                    );
                }
                _ => return HostOutcome::Reply(self.unanswered(rpc_id, method)),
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
                    return HostOutcome::Reply(self.unanswered(rpc_id, method));
                }
                let reply = self.storage.serve(method, args);
                if method == "$setValue" {
                    self.storage.save(&self.data_root);
                }
                return HostOutcome::Reply(Ok(reply));
            }
            PROXY_MAIN_THREAD_EXTENSION_SERVICE => match method {
                "$getExtension" => {
                    let id = arg(0).as_str().unwrap_or_default().to_lowercase();
                    if let Some(description) = self.extensions.get(&id) {
                        return HostOutcome::Reply(Ok(Reply::Json(description.clone())));
                    }
                    return HostOutcome::Reply(Ok(Reply::Empty));
                }
                "$asBrowserUri" => return HostOutcome::Reply(Ok(Reply::Json(arg(0)))),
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
                "$acquireExtensionLock" | "$releaseExtensionLock" => {}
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
                _ => return HostOutcome::Reply(self.unanswered(rpc_id, method)),
            },
            7 => {
                if method == "$getTools" {
                    return HostOutcome::Reply(Ok(Reply::Json(json!([]))));
                }
                return HostOutcome::Reply(self.unanswered(rpc_id, method));
            }
            PROXY_MAIN_THREAD_AUTHENTICATION => match method {
                "$getAccounts" => {
                    let accounts = match gh_github_session() {
                        Some(session) => json!([{
                            "id": session["account"]["id"],
                            "label": session["account"]["label"],
                            "providerId": "github",
                        }]),
                        None => json!([]),
                    };
                    return HostOutcome::Reply(Ok(Reply::Json(accounts)));
                }
                "$ensureProvider" => return HostOutcome::Reply(Ok(Reply::Empty)),
                "$getSession" => {
                    let provider = arg(0).as_str().unwrap_or_default().to_lowercase();
                    if provider == "github"
                        && let Some(session) = gh_github_session()
                    {
                        push_log(
                            &self.log,
                            format!(
                                "authentication provider '{provider}' served the gh session for {}",
                                session["account"]["label"]
                            ),
                        );
                        return HostOutcome::Reply(Ok(Reply::Json(session)));
                    }
                    push_log(
                        &self.log,
                        format!(
                            "authentication provider '{provider}' has no session (gh is not signed in)"
                        ),
                    );
                    return HostOutcome::Reply(Ok(Reply::Empty));
                }
                _ => return HostOutcome::Reply(self.unanswered(rpc_id, method)),
            },
            3 => {
                if method == "$selectChatModels" {
                    return HostOutcome::Reply(Ok(Reply::Json(json!([]))));
                }
                return HostOutcome::Reply(self.unanswered(rpc_id, method));
            }
            _ => return HostOutcome::Reply(self.unanswered(rpc_id, method)),
        }
        HostOutcome::Reply(Ok(Reply::Empty))
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.host.child.try_wait(), Ok(None))
    }

    fn stop(&mut self) {
        self.quick.clear();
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
    let host = inner.host.as_ref();
    let product = host.map(|host| &host.product);
    let version = product
        .and_then(|product| product["version"].as_str())
        .unwrap_or("1.98.0");
    let name = product
        .and_then(|product| product["nameLong"].as_str())
        .unwrap_or("BSH");
    let activation_events = activation_events_for(inner.all_extensions.iter());
    let my_extensions: Vec<Value> = inner
        .my_extensions
        .iter()
        .map(|id| extension_identifier(id))
        .collect();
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
            "appRoot": host
                .map(|host| file_uri(&host.app_root))
                .unwrap_or(Value::Null),
            "appLanguage": "en-US",
            "isExtensionTelemetryLoggingOnly": false,
            "appUriScheme": product
                .and_then(|product| product["urlProtocol"].as_str())
                .unwrap_or("bsh"),
            "globalStorageHome": file_uri(&global_storage),
            "workspaceStorageHome": file_uri(&workspace_storage),
            "extensionLogLevel": []
        },
        "workspace": workspace,
        "extensions": {
            "versionId": 1,
            "allExtensions": inner.all_extensions,
            "activationEvents": activation_events,
            "myExtensions": my_extensions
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
        "ExtHostQuickOpen" => 108,
        "ExtHostStatusBar" => 111,
        "ExtHostExtensionService" => 113,
        "ExtHostTerminalService" => 115,
        "ExtHostSearch" => 118,
        "ExtHostWorkspace" => 120,
        "ExtHostWindow" => 121,
        "ExtHostWebviews" => 123,
        "ExtHostWebviewPanels" => 124,
        "ExtHostWebviewViews" => 126,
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

    /// Every `"ExtHost..."` literal in a source file, as the proxy name it spells.
    ///
    /// Only identifier-shaped names count, so prose in comments is skipped.
    fn ext_host_proxy_names(source: &str) -> Vec<&str> {
        source
            .match_indices("\"ExtHost")
            .filter_map(|(start, _)| {
                let rest = &source[start + 1..];
                rest.find('"').map(|end| &rest[..end])
            })
            .filter(|name| {
                name.len() > "ExtHost".len() && name.chars().all(|c| c.is_ascii_alphanumeric())
            })
            .collect()
    }

    #[test]
    fn every_ext_host_proxy_name_has_a_wire_id() {
        // The extension host looks the id up in its own proxy table, so a name
        // left out of `proxy_id` arrives as actor 0 and fails as "Unknown actor".
        let sources = [
            include_str!("vscode.rs"),
            include_str!("vscode/workspace.rs"),
            include_str!("vscode/workbench.rs"),
            include_str!("vscode/surface.rs"),
            include_str!("vscode/edits.rs"),
            include_str!("vscode/secrets.rs"),
            include_str!("vscode/webview.rs"),
        ];
        let mut unknown: Vec<String> = sources
            .iter()
            .flat_map(|source| ext_host_proxy_names(source))
            .filter(|name| proxy_id(name) == 0)
            .map(str::to_owned)
            .collect();
        unknown.sort();
        unknown.dedup();
        assert!(unknown.is_empty(), "no wire id for: {unknown:?}");
    }

    /// The GitHub session the auth proxy serves comes from `gh`. When the
    /// machine has no signed-in `gh`, the honest answer is "no session", which
    /// is what an extension sees as `undefined` from `getSession`.
    #[test]
    fn a_signed_in_gh_yields_a_github_session() {
        let signed_in = Command::new("gh")
            .args(["auth", "status"])
            .stderr(Stdio::null())
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if !signed_in {
            return;
        }
        let session = gh_github_session().expect("a signed-in gh yields a session");
        assert_eq!(session["id"], json!("github"));
        assert!(
            session["accessToken"]
                .as_str()
                .is_some_and(|t| !t.is_empty())
        );
        assert!(
            session["account"]["label"]
                .as_str()
                .is_some_and(|l| !l.is_empty())
        );
    }

    /// A package's contributed commands stay UI commands: they keep their
    /// folded id for UI actions while no descriptor reaches the agent.
    #[test]
    fn contributed_commands_are_ui_commands_not_agent_tools() {
        let root = std::env::temp_dir().join(format!(
            "ferris-vscode-commands-{}-{}",
            std::process::id(),
            stable_hash(b"commands")
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("package directory");
        let long = "example.".to_string() + &"a".repeat(80);
        let long_twin = "example.".to_string() + &"a".repeat(79) + "b";
        std::fs::write(
            root.join("package.json"),
            json!({
                "name": "hello",
                "publisher": "example",
                "version": "1.0.0",
                "engines": { "vscode": "*" },
                "contributes": {
                    "commands": [
                        { "command": "example.helloVscode", "title": "Hello World" },
                        // The same command declared twice is offered once.
                        { "command": "example.helloVscode", "title": "Hello World" },
                        { "command": "Example:Hello", "title": "  " },
                        { "command": long, "title": "Long" },
                        { "command": long_twin, "title": "Long twin" }
                    ]
                }
            })
            .to_string(),
        )
        .expect("package.json");
        let manifest = ferris_core::vscode_package::load_vscode_manifest(&root).expect("manifest");
        let runtime =
            VscodeRuntime::new(&manifest, &root, &root.join("data"), None).expect("runtime");
        let commands = &runtime.inner.commands;
        let ids: Vec<&str> = commands.iter().map(|command| command.id.as_str()).collect();
        assert_eq!(ids.len(), 4, "one command per distinct folded id: {ids:?}");
        assert_eq!(ids[0], "example_hellovscode");
        assert_eq!(ids[1], "example_hello");
        assert_eq!(
            commands[0].command, "example.helloVscode",
            "the command keeps the id the extension declared"
        );
        for command in commands {
            assert!(
                command.id.as_str().len() <= 63,
                "a folded id stays a valid contribution id segment: {:?}",
                command.id.as_str()
            );
        }
        assert_ne!(
            commands[2].id, commands[3].id,
            "two long commands that share a prefix keep distinct ids"
        );
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio");
        tokio.block_on(async {
            let tools = Runtime::tools(&runtime).await.expect("tools");
            assert!(
                tools.is_empty(),
                "contributed commands are UI commands, not agent tools: {tools:?}"
            );
        });
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_vscode_color_theme_becomes_a_host_palette_contribution() {
        let root = std::env::temp_dir().join(format!(
            "ferris-vscode-theme-{}-{}",
            std::process::id(),
            stable_hash(b"theme")
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("themes")).expect("theme directory");
        std::fs::write(
            root.join("package.json"),
            r##"{
                "name": "nord-theme",
                "publisher": "example",
                "version": "1.0.0",
                "engines": { "vscode": "*" },
                "contributes": {
                    "themes": [
                        { "label": "Nord", "uiTheme": "vs-dark", "path": "./themes/nord.json" }
                    ]
                }
            }"##,
        )
        .expect("package.json");
        std::fs::write(
            root.join("themes/nord.json"),
            r##"{
                "name": "Nord",
                "colors": {
                    "editor.background": "#2e3440",
                    "sideBar.background": "#2b303b",
                    "editor.foreground": "#d8dee9",
                    "focusBorder": "#88c0d0",
                    "editorError.foreground": "#bf616a",
                    "terminal.ansiGreen": "#a3be8c",
                    "not-a-color": "inherit"
                }
            }"##,
        )
        .expect("theme file");
        let manifest = ferris_core::vscode_package::load_vscode_manifest(&root).expect("manifest");
        let data_root = root.join("data");
        let runtime = VscodeRuntime::new(&manifest, &root, &data_root, None).expect("runtime");
        let themes = &runtime.inner.contributions.themes;
        assert_eq!(themes.len(), 1);
        assert_eq!(themes[0].id.as_str(), "nord");
        let palette: Value =
            serde_json::from_slice(&std::fs::read(&themes[0].path).expect("palette file"))
                .expect("palette json");
        assert_eq!(palette["name"], "Nord");
        assert_eq!(palette["colors"]["page"], "#2e3440");
        assert_eq!(palette["colors"]["sidebar_bg"], "#2b303b");
        assert_eq!(palette["colors"]["text"], "#d8dee9");
        assert_eq!(palette["colors"]["accent"], "#88c0d0");
        assert_eq!(palette["colors"]["error"], "#bf616a");
        assert_eq!(palette["colors"]["success"], "#a3be8c");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn activation_events_cover_every_catalog_extension_with_code() {
        let command = json!({
            "publisher": "me",
            "name": "command",
            "main": "./a.js",
            "contributes": {
                "commands": [{ "command": "me.run", "title": "Run" }],
                "languages": [{ "id": "alpha", "configuration": "./language.json" }],
                "views": { "explorer": [{ "id": "me.view" }] }
            }
        });
        let browser = json!({
            "publisher": "me",
            "name": "browser",
            "browser": "./b.js",
            "contributes": { "commands": [{ "command": "me.browse", "title": "Browse" }] }
        });
        let declarative = json!({
            "publisher": "me",
            "name": "theme",
            "contributes": { "themes": [{ "label": "T", "uiTheme": "vs-dark", "path": "./t.json" }] }
        });
        let explicit = json!({
            "publisher": "me",
            "name": "explicit",
            "main": "./d.js",
            "activationEvents": ["onUri", "onLanguage:rust"]
        });
        let descriptions = [command, browser, declarative, explicit];
        let map = activation_events_for(descriptions.iter());
        let events = |id: &str| {
            let mut values: Vec<String> = map
                .get(id)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            values.sort();
            values
        };
        assert_eq!(
            events("me.command"),
            ["onCommand:me.run", "onLanguage:alpha", "onView:me.view"]
        );
        assert_eq!(events("me.browser"), ["onCommand:me.browse"]);
        assert_eq!(
            events("me.explicit"),
            ["onLanguage:rust", "onUri:me.explicit"]
        );
        assert!(
            !map.contains_key("me.theme"),
            "declarative extensions have no activation code"
        );
    }

    #[test]
    fn extension_catalog_scans_builtins_and_dependency_closure() {
        let base = std::env::temp_dir().join(format!(
            "ferris-vscode-catalog-{}-{}",
            std::process::id(),
            stable_hash(b"catalog")
        ));
        let _ = std::fs::remove_dir_all(&base);
        let workspace = base.join("extensions");
        let own = workspace.join("own");
        let dependency = workspace.join("dep");
        let builtin = base.join("app/extensions/builtin");
        for (directory, publisher, name) in [
            (&own, "me", "own"),
            (&dependency, "dep", "ext"),
            (&builtin, "vscode", "builtin"),
        ] {
            std::fs::create_dir_all(directory).expect("extension directory");
            std::fs::write(
                directory.join("package.json"),
                serde_json::to_vec(&json!({
                    "publisher": publisher,
                    "name": name,
                    "version": "1.0.0",
                    "engines": { "vscode": "*" },
                    "main": "./extension.js"
                }))
                .expect("package"),
            )
            .expect("package.json");
        }
        std::fs::write(
            dependency.join("package.json"),
            serde_json::to_vec(&json!({
                "publisher": "dep",
                "name": "ext",
                "version": "1.0.0",
                "engines": { "vscode": "*" },
                "main": "./extension.js",
                "extensionDependencies": ["vscode.builtin"]
            }))
            .expect("package"),
        )
        .expect("dependency package.json");
        let own_description = json!({
            "publisher": "me",
            "name": "own",
            "version": "1.0.0",
            "engines": { "vscode": "*" },
            "main": "./extension.js",
            "extensionDependencies": ["dep.ext", "missing.ext"]
        });
        let data_root = base.join("data");
        let (all, mine) = extension_catalog(
            &own,
            Some(&base.join("app")),
            &data_root,
            "me.own",
            &own_description,
        );
        let by_id: BTreeMap<String, Value> = all
            .into_iter()
            .map(|description| (extension_description_id(&description).unwrap(), description))
            .collect();
        assert_eq!(by_id["vscode.builtin"]["isBuiltin"], json!(true));
        assert_eq!(by_id["dep.ext"]["isBuiltin"], json!(false));
        assert!(by_id.contains_key("vscode.github-authentication"));
        assert_eq!(
            mine,
            BTreeSet::from([
                "dep.ext".to_string(),
                "me.own".to_string(),
                "vscode.builtin".to_string(),
            ])
        );
        let _ = std::fs::remove_dir_all(&base);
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
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio");
        let activation = tokio.block_on(async {
            let tools = Runtime::tools(&runtime).await.expect("tools");
            assert!(
                tools.is_empty(),
                "contributed commands are UI commands, not agent tools: {tools:?}"
            );
            let activation = runtime.activate().await;
            if activation.is_ok()
                && let Ok(command) = std::env::var("FERRIS_VSCODE_TEST_COMMAND")
            {
                let arguments: Vec<Value> = std::env::var("FERRIS_VSCODE_TEST_ARGUMENTS")
                    .ok()
                    .and_then(|raw| serde_json::from_str(&raw).ok())
                    .unwrap_or_default();
                match Runtime::command(&runtime, &command, json!({ "arguments": arguments })).await
                {
                    Ok(value) => println!("command result: {value}"),
                    // A sweep over installed extensions runs commands that
                    // expect editor state or arguments. That failure says
                    // nothing about the MainThread surface, so the smoke
                    // harness records it and still checks the gate below.
                    Err(error)
                        if std::env::var_os("FERRIS_VSCODE_TEST_ALLOW_COMMAND_ERROR").is_some() =>
                    {
                        println!("command error: {error}");
                    }
                    Err(error) => panic!("command: {error:?}"),
                }
            }
            runtime.shutdown().await.expect("shutdown");
            activation
        });
        if std::env::var_os("FERRIS_VSCODE_TEST_FULL_LOG").is_some()
            && let Ok(log) = runtime.inner.log.lock()
        {
            for line in log.iter() {
                println!("FULL {line}");
            }
        }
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
        activation.expect("activate");
    }

    /// Real-extension check: open a contributed webview view, load its page from
    /// our server, and prove a message round-trips through the extension host.
    /// VisualJJ echoes `{ type: "heartbeat" }` back to the page, so the answer
    /// arriving on the page's event stream means both relay directions work.
    #[test]
    fn resolves_a_real_webview_view_when_a_path_and_view_are_given() {
        let (Ok(path), Ok(view_type)) = (
            std::env::var("FERRIS_VSCODE_TEST_PATH"),
            std::env::var("FERRIS_VSCODE_TEST_VIEW"),
        ) else {
            return;
        };
        let root = PathBuf::from(path);
        let manifest = ferris_core::vscode_package::load_vscode_manifest(&root).expect("manifest");
        let workspace = std::env::var_os("FERRIS_VSCODE_TEST_WORKSPACE").map(PathBuf::from);
        let data_root =
            std::env::temp_dir().join(format!("ferris-vscode-view-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data_root);
        let runtime = VscodeRuntime::new(&manifest, &root, &data_root, workspace).expect("runtime");
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio");
        tokio.block_on(async {
            runtime.activate().await.expect("activate");
            let surface = runtime
                .open_webview_view(&view_type, "View test")
                .await
                .expect("webview view");
            let html = runtime
                .inner
                .webviews
                .html(&surface.handle)
                .unwrap_or_default();
            assert!(
                !html.is_empty(),
                "the view provider set no html for {view_type}"
            );
            let rest = surface.url.split("://").nth(1).expect("url host");
            let (host, _) = rest.split_once('/').expect("url path");
            let port: u16 = host.rsplit(':').next().unwrap().parse().expect("port");
            use std::io::{Read, Write};
            let exchange = |target: &str| {
                let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                write!(stream, "GET {target} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                    .unwrap();
                let mut body = String::new();
                let _ = stream.read_to_string(&mut body);
                body
            };
            let page = exchange(&format!("/view/{}", surface.handle));
            if std::env::var_os("FERRIS_VSCODE_TEST_DUMP_HTML").is_some() {
                let _ = std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/vscode-page.html"), &page);
            }
            {
                // Fetch every resource the page names, relative to its base.
                let body = page.split_once("\r\n\r\n").map(|(_, body)| body).unwrap_or("");
                let base = body
                    .split("<base href=\"")
                    .nth(1)
                    .and_then(|rest| rest.split_once('"'))
                    .map(|(href, _)| href.to_string())
                    .unwrap_or_default();
                let mut refs: Vec<String> = Vec::new();
                for key in ["src=\"", "href=\""] {
                    let mut rest = body;
                    while let Some((_, tail)) = rest.split_once(key) {
                        let Some((value, after)) = tail.split_once('"') else { break };
                        rest = after;
                        if value.is_empty() || value == base {
                            // `<base>` names the document base, it is not fetched.
                            continue;
                        }
                        if value.starts_with("http://") || value.starts_with("https://") {
                            refs.push(value.to_string());
                        } else if !base.is_empty() {
                            refs.push(format!("{base}{value}"));
                        }
                    }
                }
                for reference in refs {
                    let path = reference
                        .split_once("://")
                        .and_then(|(_, rest)| rest.split_once('/'))
                        .map(|(_, path)| format!("/{path}"))
                        .unwrap_or_default();
                    let reply = exchange(&path);
                    let status = reply.lines().next().unwrap_or("").to_string();
                    println!("RESOURCE {reference} -> {status}");
                    assert!(status.contains("200"), "resource failed: {reference} -> {status}");
                }
            }
            let bridge = format!("/bridge/{}", surface.handle);
            assert!(
                page.starts_with("HTTP/1.1 200") && page.contains(&bridge),
                "the page did not serve the bridge script: {}",
                &page[..page.len().min(400)]
            );
            let script = exchange(&bridge);
            assert!(
                script.starts_with("HTTP/1.1 200") && script.contains("acquireVsCodeApi"),
                "the bridge script was not served: {}",
                &script[..script.len().min(400)]
            );
            let handle = surface.handle.clone();
            let (ready, subscribed) = std::sync::mpsc::channel();
            let events = std::thread::spawn(move || {
                let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                write!(stream, "GET /events/{handle} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
                let mut seen = String::new();
                let mut buffer = [0u8; 4096];
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while std::time::Instant::now() < deadline && !seen.contains("probe-1") {
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(500)));
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(read) => {
                            seen.push_str(&String::from_utf8_lossy(&buffer[..read]));
                            let _ = ready.send(());
                        }
                        Err(_) => {}
                    }
                }
                seen
            });
            subscribed
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("the event stream must answer before the page posts");
            // VisualJJ posts its protocol as JSON text, so the message value is a
            // string and the bridge sends the JSON encoding of that string.
            let message = "{\"type\":\"heartbeat\",\"id\":\"probe-1\"}";
            let body = serde_json::json!({
                "message": serde_json::to_string(message).unwrap(),
                "buffers": [],
            })
            .to_string();
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            write!(
                stream,
                "POST /message/{} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                surface.handle,
                body.len(),
                body
            )
            .unwrap();
            let mut reply = Vec::new();
            let _ = stream.read_to_end(&mut reply);
            let reply = String::from_utf8_lossy(&reply).to_string();
            assert!(
                reply.contains("\"ok\":true"),
                "the server refused the page message: {reply}"
            );
            let seen = events.join().expect("event thread");
            assert!(
                seen.contains("probe-1"),
                "the extension never answered the page message; events were: {seen}\n{}",
                log_tail(&runtime.inner.log)
            );
            runtime.shutdown().await.expect("shutdown");
        });
    }

    #[test]
    fn editor_open_requests_keep_workspace_files_relative_and_reject_outsiders() {
        let base = std::env::temp_dir().join(format!("ferris-editor-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let workspace = base.join("workspace");
        let inside = workspace.join("src").join("main.rs");
        std::fs::create_dir_all(inside.parent().expect("parent")).expect("directories");
        std::fs::write(&inside, "fn main() {}\n").expect("file");
        let outside = base.join("outside.txt");
        std::fs::write(&outside, "outside\n").expect("file");
        let workspace = std::fs::canonicalize(&workspace).expect("workspace");
        assert_eq!(
            editor_open_for_uri(&file_uri(&inside), Some(&workspace)),
            crate::editor::EditorOpen {
                path: "src/main.rs".to_string(),
                in_workspace: true,
            }
        );
        let outside = editor_open_for_uri(&file_uri(&outside), Some(&workspace));
        assert!(!outside.in_workspace);
        assert_eq!(
            outside.path,
            std::fs::canonicalize(base.join("outside.txt"))
                .expect("outside")
                .to_string_lossy()
                .replace('\\', "/")
        );
        assert!(!editor_open_for_uri(&file_uri(&inside), None).in_workspace);
        let virtual_uri = json!({
            "$mid": 1,
            "scheme": "visualjj-diff",
            "path": "/workspace/src/main.rs",
        });
        let virtual_open = editor_open_for_uri(&virtual_uri, Some(&workspace));
        assert!(!virtual_open.in_workspace);
        assert!(virtual_open.path.starts_with("visualjj-diff://"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Real-extension check: VisualJJ's webview context menu "Open File"
    /// (`visualjj.file.open-file`) plus the page's `platform/openFile` message
    /// reaches the host as a workspace file-open request.
    #[test]
    fn visualjj_open_file_reaches_the_host_queue_when_a_path_and_workspace_are_given() {
        let (Ok(path), Ok(workspace)) = (
            std::env::var("FERRIS_VSCODE_TEST_PATH"),
            std::env::var("FERRIS_VSCODE_TEST_WORKSPACE"),
        ) else {
            return;
        };
        let root = PathBuf::from(path);
        let workspace = PathBuf::from(workspace);
        let manifest = ferris_core::vscode_package::load_vscode_manifest(&root).expect("manifest");
        let data_root =
            std::env::temp_dir().join(format!("ferris-vscode-open-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data_root);
        let runtime =
            VscodeRuntime::new(&manifest, &root, &data_root, Some(workspace)).expect("runtime");
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio");
        tokio.block_on(async {
            runtime.activate().await.expect("activate");
            let surface = runtime
                .open_webview_view("visualjj.isl", "VisualJJ")
                .await
                .expect("visualjj view");
            let rest = surface.url.split("://").nth(1).expect("url host");
            let (host, _) = rest.split_once('/').expect("url path");
            let port: u16 = host.rsplit(':').next().unwrap().parse().expect("port");
            let handle = surface.handle.clone();
            let post = |target: &str, body: Value| {
                use std::io::{Read, Write};
                let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                let body = body.to_string();
                write!(
                    stream,
                    "POST {target} HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                let mut reply = String::new();
                let _ = stream.read_to_string(&mut reply);
                reply
            };
            let page_message = |message: &str| {
                json!({
                    "message": serde_json::to_string(message).unwrap(),
                    "buffers": [],
                })
            };
            let ready = post(
                &format!("/message/{handle}"),
                page_message("{\"type\":\"ready\"}"),
            );
            assert!(ready.contains("\"ok\":true"), "ready message refused: {ready}");
            std::thread::sleep(Duration::from_secs(2));
            let context = json!({
                "element": "file",
                "path": "Cargo.toml",
                "change_id": "zzzzzzzz",
                "canRevert": false,
                "canSplitUp": false,
                "canTrack": false,
                "canUntrack": false,
                "canDelete": false,
                "preventDefaultContextMenuItems": true,
                "webviewId": "visualjj.isl"
            });
            let menu = post(&format!("/menu/{handle}"), json!({ "context": context }));
            let body = menu
                .split_once("\r\n\r\n")
                .map(|(_, body)| body)
                .unwrap_or(&menu);
            let parsed: Value = serde_json::from_str(body.trim()).expect("menu JSON");
            let item = parsed["items"]
                .as_array()
                .and_then(|items| {
                    items
                        .iter()
                        .find(|item| item["command"] == "visualjj.file.open-file")
                })
                .cloned()
                .expect("Open File context menu item");
            let command = post(
                &format!("/command/{handle}"),
                json!({ "command": item["command"], "args": item["args"] }),
            );
            assert!(
                command.contains("\"ok\":true"),
                "menu command refused: {command}"
            );
            std::thread::sleep(Duration::from_secs(1));
            let _ = runtime.take_editor_opens();
            let message = post(
                &format!("/message/{handle}"),
                page_message("{\"type\":\"platform/openFile\",\"path\":\"Cargo.toml\"}"),
            );
            assert!(
                message.contains("\"ok\":true"),
                "page message refused: {message}"
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut seen = Vec::new();
            let opened = loop {
                seen.extend(runtime.take_editor_opens());
                if let Some(open) = seen.iter().find(|open| open.path == "Cargo.toml").cloned() {
                    break Some(open);
                }
                if Instant::now() >= deadline {
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            runtime.shutdown().await.expect("shutdown");
            let open = opened.unwrap_or_else(|| {
                panic!(
                    "no editor open request for Cargo.toml; saw {seen:?}\n{}",
                    log_tail(&runtime.inner.log)
                )
            });
            assert_eq!(
                open,
                crate::editor::EditorOpen {
                    path: "Cargo.toml".to_string(),
                    in_workspace: true,
                }
            );
        });
    }

    /// Real-extension check: the quick pick and input box requests reach the
    /// workbench as prompts, and the reader's answer resolves the extension's
    /// promise — `showInputBox` through its reply (with validation first), and
    /// `createQuickPick` through the `ExtHostQuickOpen` notifications the
    /// extension listens on.
    #[test]
    fn a_real_extension_quick_input_round_trips_through_the_workbench() {
        if !host_available() || crate::bridge::find_interpreter().is_none() {
            eprintln!("skipping VS Code quick-input test: no extension host is installed");
            return;
        }
        let base = std::env::temp_dir().join(format!("ferris-quick-input-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("extension");
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&root).expect("extension directory");
        std::fs::create_dir_all(&workspace).expect("workspace directory");
        std::fs::write(
            root.join("package.json"),
            r#"{
                "publisher": "example",
                "name": "quick-input",
                "version": "1.0.0",
                "displayName": "Quick Input",
                "main": "./extension.js",
                "engines": { "vscode": "^1.86.0" },
                "activationEvents": ["onStartupFinished"],
                "contributes": {
                    "commands": [
                        { "command": "example.pickName", "title": "Pick Name" },
                        { "command": "example.pickBranch", "title": "Pick Branch" }
                    ]
                }
            }"#,
        )
        .expect("package.json");
        std::fs::write(
            root.join("extension.js"),
            r#"
const vscode = require('vscode');

exports.activate = function (context) {
    context.subscriptions.push(
        vscode.commands.registerCommand('example.pickName', async () => {
            const name = await vscode.window.showInputBox({
                prompt: 'Enter a name',
                placeHolder: 'name',
                validateInput: (value) => value.length >= 3 ? undefined : 'Too short',
            });
            return { name: name === undefined ? null : name };
        }),
        vscode.commands.registerCommand('example.pickBranch', () => new Promise((resolve) => {
            const pick = vscode.window.createQuickPick();
            const base = [{ label: 'main' }, { label: 'feature' }];
            const seen = [];
            pick.placeholder = 'Select existing branch or enter name for a new branch.';
            pick.items = base;
            pick.onDidChangeValue((value) => {
                seen.push(value);
                pick.items = [{ label: value }, ...base];
            });
            pick.onDidAccept(() => {
                const chosen = pick.activeItems[0] ? pick.activeItems[0].label : pick.value;
                resolve({ chosen, seen });
                pick.hide();
            });
            pick.onDidHide(() => pick.dispose());
            pick.show();
        })),
    );
};
exports.deactivate = function () {};
"#,
        )
        .expect("extension.js");
        let manifest = ferris_core::vscode_package::load_vscode_manifest(&root).expect("manifest");
        let data_root = base.join("data");
        let runtime =
            VscodeRuntime::new(&manifest, &root, &data_root, Some(workspace)).expect("runtime");
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio");
        tokio.block_on(async {
            runtime.activate().await.expect("activate");
        });

        let take_show = |runtime: &VscodeRuntime| {
            runtime
                .take_quick_inputs()
                .into_iter()
                .rev()
                .find_map(|update| match update {
                    crate::quick_input::QuickInputUpdate::Show(prompt) => Some(prompt),
                    crate::quick_input::QuickInputUpdate::Hide { .. } => None,
                })
        };
        let wait_for =
            |runtime: &VscodeRuntime,
             accept: &dyn Fn(&crate::quick_input::QuickInputViewKind) -> bool| {
                let deadline = Instant::now() + Duration::from_secs(20);
                while Instant::now() < deadline {
                    if let Some(prompt) = take_show(runtime)
                        && accept(&prompt.view)
                    {
                        return prompt;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                panic!(
                    "no matching quick input arrived\n{}",
                    log_tail(&runtime.inner.log)
                );
            };
        let run_command = |runtime: &VscodeRuntime, command: &'static str| {
            let runtime = VscodeRuntime {
                inner: Arc::clone(&runtime.inner),
            };
            std::thread::spawn(move || {
                runtime.call_session(|session| {
                    session.invoke_command(command, Vec::new(), Duration::from_secs(30))
                })
            })
        };

        // showInputBox: a short name is refused by the extension's own
        // validator, a long one resolves the command's promise.
        let command = run_command(&runtime, "example.pickName");
        let prompt = wait_for(
            &runtime,
            &|view| matches!(view, crate::quick_input::QuickInputViewKind::Input(input) if input.prompt == "Enter a name"),
        );
        prompt.answer(crate::quick_input::QuickInputAction::Edit {
            value: "ab".to_string(),
        });
        prompt.answer(crate::quick_input::QuickInputAction::Accept {
            value: "ab".to_string(),
            active: None,
            selected: Vec::new(),
        });
        let refused = wait_for(
            &runtime,
            &|view| matches!(view, crate::quick_input::QuickInputViewKind::Input(input) if input.message.as_deref() == Some("Too short")),
        );
        refused.answer(crate::quick_input::QuickInputAction::Edit {
            value: "abc".to_string(),
        });
        refused.answer(crate::quick_input::QuickInputAction::Accept {
            value: "abc".to_string(),
            active: None,
            selected: Vec::new(),
        });
        let result = command.join().expect("command thread").expect("command");
        assert_eq!(result, json!({ "name": "abc" }));

        // createQuickPick: typing notifies the extension, which replaces the
        // rows, and accepting picks the row now active.
        let command = run_command(&runtime, "example.pickBranch");
        let prompt = wait_for(
            &runtime,
            &|view| matches!(view, crate::quick_input::QuickInputViewKind::Pick(pick) if pick.placeholder.starts_with("Select existing branch")),
        );
        prompt.answer(crate::quick_input::QuickInputAction::Edit {
            value: "m".to_string(),
        });
        let filtered = wait_for(&runtime, &|view| {
            matches!(view, crate::quick_input::QuickInputViewKind::Pick(pick)
                if pick.items.first().is_some_and(|item| item.label == "m"))
        });
        let view = match &filtered.view {
            crate::quick_input::QuickInputViewKind::Pick(view) => view.clone(),
            other => panic!("not a pick: {other:?}"),
        };
        assert_eq!(
            view.items
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            vec!["m", "main"]
        );
        assert_eq!(view.active, Some(0));
        filtered.answer(crate::quick_input::QuickInputAction::Accept {
            value: "m".to_string(),
            active: view.active,
            selected: Vec::new(),
        });
        let result = command.join().expect("command thread").expect("command");
        assert_eq!(result, json!({ "chosen": "m", "seen": ["m"] }));

        tokio.block_on(async {
            runtime.shutdown().await.expect("shutdown");
        });
        let _ = std::fs::remove_dir_all(&base);
    }
}
