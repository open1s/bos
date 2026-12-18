//! Local HTTP surfaces for extension webviews.
//!
//! A webview is HTML owned by an extension. The extension host never renders
//! it; it only hands us the HTML and expects a page that can call
//! `acquireVsCodeApi()`. This module serves that page from a loopback HTTP
//! server: it rewrites `asWebviewUri` resources onto the local server, injects
//! the bridge script, relays `postMessage` in both directions, and keeps one
//! SSE stream per open page for extension-to-webview messages.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Value, json};

/// One webview view provider an extension registered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebviewView {
    /// The contributed view id the extension registered.
    pub view_type: String,
    /// The display title of the view.
    pub title: String,
}

/// One open webview page: a resolved view or a panel the extension created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebviewSurface {
    /// The extension-host handle for this page.
    pub handle: String,
    /// The view type the page was created for.
    pub view_type: String,
    /// The page title.
    pub title: String,
    /// The loopback URL the page is served at.
    pub url: String,
    /// Whether the page is a panel rather than a contributed view.
    pub panel: bool,
}

/// The colour theme host pages render in.
///
/// VS Code hands every webview the active theme as `--vscode-*` custom
/// properties plus a theme-kind class on `<body>`; extension pages style
/// themselves from both, so a host that leaves them out paints the page with
/// unresolved `var()`s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebviewTheme {
    /// `vscode-light`, `vscode-dark` or `vscode-high-contrast`.
    pub kind: String,
    /// The theme's display name, exposed as `data-vscode-theme-name`.
    pub name: String,
    /// Custom property name without the `--vscode-` prefix, to its CSS value.
    pub variables: Vec<(String, String)>,
}

/// The theme every webview page renders in, set by the embedding host.
static HOST_THEME: Mutex<Option<WebviewTheme>> = Mutex::new(None);

/// Set the theme webview pages render in, from here on.
pub fn set_host_theme(theme: WebviewTheme) {
    if let Ok(mut slot) = HOST_THEME.lock() {
        *slot = Some(theme);
    }
}

/// The theme webview pages render in.
pub fn host_theme() -> WebviewTheme {
    HOST_THEME
        .lock()
        .ok()
        .and_then(|slot| slot.clone())
        .unwrap_or_else(|| WebviewTheme {
            kind: "vscode-light".to_string(),
            name: "Default Light".to_string(),
            variables: Vec::new(),
        })
}

/// Callback that delivers one webview message to the extension host.
pub type WebviewOutbox = Arc<dyn Fn(&str, String, Vec<Vec<u8>>) + Send + Sync>;

/// Callback that builds one page's right-click menu.
///
/// It is asked with the page's view type and the context data the page
/// collected from `data-vscode-context`, and answers the items to paint in
/// order, the way the workbench resolves `contributes.menus["webview/context"]`.
pub type WebviewMenu = Arc<dyn Fn(&str, &Value) -> Vec<Value> + Send + Sync>;

/// Callback that runs one command a page picked from its right-click menu.
///
/// The command id and the arguments the menu item carries go to the extension
/// host, which is where a contributed command's registry lives.
pub type WebviewCommandRunner = Arc<dyn Fn(String, Vec<Value>) + Send + Sync>;

/// The webview pages of one extension.
///
/// Cloning shares the same pages and loopback server.
#[derive(Clone)]
pub struct WebviewHost {
    inner: Arc<Inner>,
}

struct Inner {
    extension_root: PathBuf,
    workspace: Option<PathBuf>,
    state: Mutex<State>,
    outbox: Mutex<Option<WebviewOutbox>>,
    menu: Mutex<Option<WebviewMenu>>,
    command: Mutex<Option<WebviewCommandRunner>>,
    server: Mutex<Option<Server>>,
    next_handle: AtomicU64,
}

struct Server {
    port: u16,
    stop: Arc<AtomicBool>,
}

struct State {
    views: BTreeMap<String, String>,
    pages: BTreeMap<String, Page>,
}

struct Page {
    view_type: String,
    title: String,
    panel: bool,
    html: String,
    roots: Vec<PathBuf>,
    listeners: Vec<Sender<String>>,
}

impl WebviewHost {
    /// Build a host for one extension. The loopback server starts lazily on
    /// the first page.
    pub fn new(extension_id: &str, extension_root: &Path, workspace: Option<&Path>) -> Self {
        let _ = extension_id;
        Self {
            inner: Arc::new(Inner {
                extension_root: extension_root.to_path_buf(),
                workspace: workspace.map(Path::to_path_buf),
                state: Mutex::new(State {
                    views: BTreeMap::new(),
                    pages: BTreeMap::new(),
                }),
                outbox: Mutex::new(None),
                menu: Mutex::new(None),
                command: Mutex::new(None),
                server: Mutex::new(None),
                next_handle: AtomicU64::new(1),
            }),
        }
    }

    /// Route webview-originated messages to the extension host.
    pub fn set_outbox(&self, outbox: WebviewOutbox) {
        if let Ok(mut slot) = self.inner.outbox.lock() {
            *slot = Some(outbox);
        }
    }

    /// Answer a page's right-click menu from the extension's contributions.
    pub fn set_menu(&self, menu: WebviewMenu) {
        if let Ok(mut slot) = self.inner.menu.lock() {
            *slot = Some(menu);
        }
    }

    /// Run the command a page picked from its right-click menu.
    pub fn set_command_runner(&self, runner: WebviewCommandRunner) {
        if let Ok(mut slot) = self.inner.command.lock() {
            *slot = Some(runner);
        }
    }

    /// Record a view provider registration.
    pub fn register_view(&self, view_type: &str) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.views.entry(view_type.to_string()).or_default();
        }
    }

    /// Drop a view provider registration and close its pages.
    pub fn unregister_view(&self, view_type: &str) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.views.remove(view_type);
            state.pages.retain(|_, page| page.view_type != view_type);
        }
    }

    /// The registered view types, in id order.
    pub fn views(&self) -> Vec<String> {
        self.inner
            .state
            .lock()
            .map(|state| state.views.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// The open pages, in handle order.
    pub fn surfaces(&self) -> Vec<WebviewSurface> {
        let Ok(state) = self.inner.state.lock() else {
            return Vec::new();
        };
        let port = self
            .inner
            .server
            .lock()
            .ok()
            .and_then(|s| s.as_ref().map(|s| s.port));
        let Some(port) = port else {
            return Vec::new();
        };
        state
            .pages
            .iter()
            .map(|(handle, page)| WebviewSurface {
                handle: handle.clone(),
                view_type: page.view_type.clone(),
                title: page.title.clone(),
                url: format!("http://127.0.0.1:{port}/view/{handle}"),
                panel: page.panel,
            })
            .collect()
    }

    /// Open a page for a resolved view and return its handle.
    pub fn open_view_page(&self, view_type: &str, title: &str) -> Result<String, String> {
        let port = self.ensure_server()?;
        let _ = port;
        let handle = self.next_handle();
        let roots = self.default_roots();
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| "webview state lock poisoned".to_string())?;
        state.pages.insert(
            handle.clone(),
            Page {
                view_type: view_type.to_string(),
                title: title.to_string(),
                panel: false,
                html: String::new(),
                roots,
                listeners: Vec::new(),
            },
        );
        Ok(handle)
    }

    /// Record a panel the extension created and return its handle.
    pub fn register_panel(
        &self,
        handle: &str,
        view_type: &str,
        title: &str,
        options: &Value,
    ) -> Result<(), String> {
        self.ensure_server()?;
        let mut page = Page {
            view_type: view_type.to_string(),
            title: title.to_string(),
            panel: true,
            html: String::new(),
            roots: self.default_roots(),
            listeners: Vec::new(),
        };
        apply_options(&mut page, options);
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| "webview state lock poisoned".to_string())?;
        state.pages.insert(handle.to_string(), page);
        Ok(())
    }

    /// Replace one page's HTML.
    pub fn set_html(&self, handle: &str, html: &str) {
        if let Ok(mut state) = self.inner.state.lock()
            && let Some(page) = state.pages.get_mut(handle)
        {
            page.html = html.to_string();
        }
    }

    /// Apply one page's webview options, notably its local resource roots.
    pub fn set_options(&self, handle: &str, options: &Value) {
        if let Ok(mut state) = self.inner.state.lock()
            && let Some(page) = state.pages.get_mut(handle)
        {
            apply_options(page, options);
        }
    }

    /// Rename one page.
    pub fn set_title(&self, handle: &str, title: &str) {
        if let Ok(mut state) = self.inner.state.lock()
            && let Some(page) = state.pages.get_mut(handle)
        {
            page.title = title.to_string();
        }
    }

    /// Close one page and release its listeners.
    pub fn dispose(&self, handle: &str) {
        if let Ok(mut state) = self.inner.state.lock() {
            state.pages.remove(handle);
        }
    }

    /// Deliver one extension-to-webview message.
    pub fn post_message(&self, handle: &str, json_message: &str, buffers: Vec<Vec<u8>>) -> bool {
        let Ok(mut state) = self.inner.state.lock() else {
            return false;
        };
        let Some(page) = state.pages.get_mut(handle) else {
            return false;
        };
        let envelope = json!({
            "message": json_message,
            "buffers": buffers.iter().map(|bytes| base64_encode(bytes)).collect::<Vec<_>>(),
        })
        .to_string();
        page.listeners
            .retain(|sender| sender.send(envelope.clone()).is_ok());
        true
    }

    /// The page URL for one handle.
    pub fn url_for(&self, handle: &str) -> Option<String> {
        let port = self
            .inner
            .server
            .lock()
            .ok()
            .and_then(|s| s.as_ref().map(|s| s.port))?;
        let state = self.inner.state.lock().ok()?;
        state
            .pages
            .contains_key(handle)
            .then(|| format!("http://127.0.0.1:{port}/view/{handle}"))
    }

    /// Whether any page is open, so the extension host needs a pump.
    pub fn has_pages(&self) -> bool {
        self.inner
            .state
            .lock()
            .map(|state| !state.pages.is_empty())
            .unwrap_or(false)
    }

    /// Whether a page with this handle exists.
    pub fn has_page(&self, handle: &str) -> bool {
        self.inner
            .state
            .lock()
            .map(|state| state.pages.contains_key(handle))
            .unwrap_or(false)
    }

    /// The current HTML of one page, for tests and diagnostics.
    pub fn html(&self, handle: &str) -> Option<String> {
        self.inner
            .state
            .lock()
            .ok()
            .and_then(|state| state.pages.get(handle).map(|page| page.html.clone()))
    }

    fn next_handle(&self) -> String {
        let n = self.inner.next_handle.fetch_add(1, Ordering::SeqCst);
        format!("webview-{n}")
    }

    fn default_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.inner.extension_root.clone()];
        if let Some(workspace) = &self.inner.workspace {
            roots.push(workspace.clone());
        }
        roots
    }

    fn ensure_server(&self) -> Result<u16, String> {
        let mut slot = self
            .inner
            .server
            .lock()
            .map_err(|_| "webview server lock poisoned".to_string())?;
        if let Some(server) = slot.as_ref() {
            return Ok(server.port);
        }
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|error| format!("webview bind: {error}"))?;
        let port = listener
            .local_addr()
            .map_err(|error| format!("webview address: {error}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|error| format!("webview listener: {error}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        std::thread::Builder::new()
            .name("bsh-webview".to_string())
            .spawn(move || accept_loop(listener, weak, stop_for_thread))
            .map_err(|error| format!("webview thread: {error}"))?;
        *slot = Some(Server { port, stop });
        Ok(port)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn accept_loop(listener: TcpListener, weak: Weak<Inner>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let _ = stream.set_nonblocking(false);
                // BSD accept inherits the listener's non-blocking flag, and a
                // non-blocking write_all stops at the socket buffer, so a
                // response larger than it would be cut off mid-body.
                std::thread::spawn(move || {
                    let host = WebviewHost { inner };
                    let _ = host.serve(stream);
                });
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(8));
            }
            Err(_) => break,
        }
    }
}

impl WebviewHost {
    fn serve(&self, mut stream: TcpStream) -> Result<(), String> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let request = read_request(&mut stream)?;
        let path = request.target.split('#').next().unwrap_or("/");
        let (path, query) = match path.split_once('?') {
            Some((path, query)) => (path, query),
            None => (path, ""),
        };
        match request.method.as_str() {
            "GET" if path.starts_with("/view/") => {
                let handle = &path["/view/".len()..];
                self.serve_view(&mut stream, handle)
            }
            "GET" if path.starts_with("/theme/") => {
                let handle = &path["/theme/".len()..];
                self.serve_theme(&mut stream, handle)
            }
            "GET" if path.starts_with("/events/") => {
                let handle = &path["/events/".len()..];
                self.serve_events(&mut stream, handle)
            }
            "GET" if path.starts_with("/bridge/") => {
                let handle = &path["/bridge/".len()..];
                self.serve_bridge(&mut stream, handle)
            }
            "POST" if path.starts_with("/message/") => {
                let handle = &path["/message/".len()..];
                self.serve_message(&mut stream, handle, &request.body)
            }
            "POST" if path.starts_with("/menu/") => {
                let handle = &path["/menu/".len()..];
                self.serve_menu(&mut stream, handle, &request.body)
            }
            "POST" if path.starts_with("/command/") => {
                let handle = &path["/command/".len()..];
                self.serve_command(&mut stream, handle, &request.body)
            }
            "GET" if path.starts_with("/resource/") => {
                let rest = &path["/resource/".len()..];
                self.serve_resource(&mut stream, rest)
            }
            "GET" if path == "/health" => respond(&mut stream, 200, "text/plain", b"ok"),
            _ => {
                let _ = query;
                respond(&mut stream, 404, "text/plain", b"not found")
            }
        }
    }

    fn serve_view(&self, stream: &mut TcpStream, handle: &str) -> Result<(), String> {
        let port = self
            .inner
            .server
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|server| server.port))
            .ok_or_else(|| "webview server is not running".to_string())?;
        let html = self
            .inner
            .state
            .lock()
            .ok()
            .and_then(|state| state.pages.get(handle).map(|page| page.html.clone()));
        let Some(html) = html else {
            return respond(
                stream,
                404,
                "text/html; charset=utf-8",
                b"<h1>webview closed</h1>",
            );
        };
        let body = render_page(&html, handle, port);
        respond(stream, 200, "text/html; charset=utf-8", body.as_bytes())
    }

    /// The `--vscode-*` declarations and default page styles as a stylesheet,
    /// so a page CSP that allows the server origin accepts them without an
    /// inline-style exception.
    fn serve_theme(&self, stream: &mut TcpStream, handle: &str) -> Result<(), String> {
        if !self.has_page(handle) {
            return respond(stream, 404, "text/plain", b"webview closed");
        }
        let css = theme_stylesheet(&host_theme());
        respond(stream, 200, "text/css; charset=utf-8", css.as_bytes())
    }

    fn serve_events(&self, stream: &mut TcpStream, handle: &str) -> Result<(), String> {
        let (sender, receiver) = channel::<String>();
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| "webview state lock poisoned".to_string())?;
            let Some(page) = state.pages.get_mut(handle) else {
                return respond(stream, 404, "text/plain", b"webview closed");
            };
            page.listeners.push(sender);
        }
        let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
        stream
            .write_all(headers.as_bytes())
            .map_err(|error| format!("webview events write: {error}"))?;
        let _ = stream.flush();
        loop {
            match receiver.recv_timeout(Duration::from_secs(10)) {
                Ok(payload) => {
                    let event = format!("data: {payload}\n\n");
                    if stream.write_all(event.as_bytes()).is_err() || stream.flush().is_err() {
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if stream.write_all(b": ping\n\n").is_err() || stream.flush().is_err() {
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    }

    /// Serve the bridge as an external script so a page CSP that allows
    /// `webview.cspSource` (self) accepts it without an inline-script nonce.
    fn serve_bridge(&self, stream: &mut TcpStream, handle: &str) -> Result<(), String> {
        let port = self
            .inner
            .server
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|server| server.port))
            .ok_or_else(|| "webview server is not running".to_string())?;
        if !self.has_page(handle) {
            return respond(stream, 404, "text/plain", b"webview closed");
        }
        let base = format!("http://127.0.0.1:{port}");
        let script = bridge_script(handle, &base);
        respond(
            stream,
            200,
            "text/javascript; charset=utf-8",
            script.as_bytes(),
        )
    }

    fn serve_message(
        &self,
        stream: &mut TcpStream,
        handle: &str,
        body: &[u8],
    ) -> Result<(), String> {
        let payload: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let Some(message) = payload.get("message").and_then(Value::as_str) else {
            return respond(stream, 400, "application/json", b"{\"ok\":false}");
        };
        let buffers: Vec<Vec<u8>> = payload
            .get("buffers")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(base64_decode)
                    .collect()
            })
            .unwrap_or_default();
        let delivered = if self.has_page(handle) {
            let outbox = self.inner.outbox.lock().ok().and_then(|slot| slot.clone());
            if let Some(outbox) = outbox {
                outbox(handle, message.to_string(), buffers);
                true
            } else {
                false
            }
        } else {
            false
        };
        let body = if delivered {
            "{\"ok\":true}"
        } else {
            "{\"ok\":false}"
        };
        respond(stream, 200, "application/json", body.as_bytes())
    }

    /// Resolve one page's right-click menu for the context it collected.
    fn serve_menu(&self, stream: &mut TcpStream, handle: &str, body: &[u8]) -> Result<(), String> {
        let view_type = {
            let state = self
                .inner
                .state
                .lock()
                .map_err(|_| "webview state lock poisoned".to_string())?;
            match state.pages.get(handle) {
                Some(page) => page.view_type.clone(),
                None => return respond(stream, 404, "application/json", b"{\"items\":[]}"),
            }
        };
        let payload: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let context = payload.get("context").cloned().unwrap_or(Value::Null);
        let menu = self.inner.menu.lock().ok().and_then(|slot| slot.clone());
        let items = match menu {
            Some(menu) => menu(&view_type, &context),
            None => Vec::new(),
        };
        if std::env::var_os("FERRIS_WEBVIEW_TRACE").is_some() {
            eprintln!(
                "webview menu {handle} context={context} items={}",
                items.len()
            );
        }
        let body = json!({ "items": items }).to_string();
        respond(stream, 200, "application/json", body.as_bytes())
    }

    /// Run one command a page picked from its menu.
    ///
    /// The command runs on its own thread: a contributed command may take a
    /// while, and the page should get its answer — and close the menu — now.
    fn serve_command(
        &self,
        stream: &mut TcpStream,
        handle: &str,
        body: &[u8],
    ) -> Result<(), String> {
        let payload: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let Some(command) = payload.get("command").and_then(Value::as_str) else {
            return respond(stream, 400, "application/json", b"{\"ok\":false}");
        };
        let args = payload
            .get("args")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let runner = if self.has_page(handle) {
            self.inner.command.lock().ok().and_then(|slot| slot.clone())
        } else {
            None
        };
        let Some(runner) = runner else {
            return respond(stream, 200, "application/json", b"{\"ok\":false}");
        };
        let command = command.to_string();
        let spawned = std::thread::Builder::new()
            .name("bsh-vscode-webview-command".to_string())
            .spawn(move || runner(command, args));
        let body: &[u8] = match spawned {
            Ok(_) => b"{\"ok\":true}",
            Err(_) => b"{\"ok\":false}",
        };
        respond(stream, 200, "application/json", body)
    }

    fn serve_resource(&self, stream: &mut TcpStream, rest: &str) -> Result<(), String> {
        let Some((handle, remainder)) = rest.split_once('/') else {
            return respond(stream, 404, "text/plain", b"not found");
        };
        let (authority, raw_path) = match remainder.split_once('/') {
            Some((authority, path)) => (authority, format!("/{path}")),
            None => (remainder, "/".to_string()),
        };
        if resource_scheme(authority) != "file" {
            return respond(stream, 404, "text/plain", b"unsupported resource scheme");
        }
        let path = resource_path(&raw_path);
        let roots = {
            let state = self
                .inner
                .state
                .lock()
                .map_err(|_| "webview state lock poisoned".to_string())?;
            match state.pages.get(handle) {
                Some(page) => page.roots.clone(),
                None => return respond(stream, 404, "text/plain", b"webview closed"),
            }
        };
        let relative = Path::new(&path);
        if relative.components().any(|component| {
            // A disk prefix is how an absolute Windows path starts and is what
            // the roots check below constrains; any other prefix (a UNC share,
            // a device path) is a way out of the roots and is refused here.
            matches!(component, Component::ParentDir | Component::CurDir)
                || matches!(
                    component,
                    Component::Prefix(prefix) if !matches!(prefix.kind(), Prefix::Disk(_))
                )
        }) {
            return respond(stream, 403, "text/plain", b"forbidden");
        }
        let canonical_target = match std::fs::canonicalize(relative) {
            Ok(target) => target,
            Err(_) => return respond(stream, 404, "text/plain", b"not found"),
        };
        let allowed = roots.iter().any(|root| {
            let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
            canonical_target.starts_with(&root)
        });
        if !allowed {
            return respond(stream, 403, "text/plain", b"forbidden");
        }
        match std::fs::read(&canonical_target) {
            Ok(bytes) => {
                let mime = mime_for(&canonical_target);
                respond(stream, 200, mime, &bytes)
            }
            Err(_) => respond(stream, 404, "text/plain", b"not found"),
        }
    }
}

fn apply_options(page: &mut Page, options: &Value) {
    let Some(items) = options.get("localResourceRoots").and_then(Value::as_array) else {
        return;
    };
    let roots: Vec<PathBuf> = items
        .iter()
        .filter_map(|item| match item {
            Value::String(path) => Some(PathBuf::from(path)),
            Value::Object(map) => {
                let scheme = map.get("scheme").and_then(Value::as_str).unwrap_or("file");
                if scheme != "file" {
                    return None;
                }
                map.get("path").and_then(Value::as_str).map(PathBuf::from)
            }
            _ => None,
        })
        .collect();
    if !roots.is_empty() {
        page.roots = roots;
    }
}

struct HttpRequest {
    method: String,
    target: String,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<HttpRequest, String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
            break position;
        }
        if buffer.len() > 64 * 1024 {
            return Err("webview request too large".to_string());
        }
        let read = stream
            .read(&mut chunk)
            .map_err(|error| format!("webview request: {error}"))?;
        if read == 0 {
            return Err("webview request closed".to_string());
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.lines();
    let mut start = lines
        .next()
        .ok_or_else(|| "webview request line missing".to_string())?
        .split_whitespace();
    let method = start.next().unwrap_or_default().to_string();
    let target = start.next().unwrap_or_default().to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    content_length = content_length.min(16 * 1024 * 1024);
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream
            .read(&mut chunk)
            .map_err(|error| format!("webview body: {error}"))?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Ok(HttpRequest {
        method,
        target,
        body,
    })
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<(), String> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body))
        .and_then(|_| stream.flush())
        .map_err(|error| format!("webview response: {error}"))
}

/// Rewrite one extension page for local serving, inject the bridge and theme,
/// and stamp the page body with the active theme kind.
fn render_page(html: &str, handle: &str, port: u16) -> String {
    let base = format!("http://127.0.0.1:{port}");
    let rewritten = rewrite_resource_urls(html, &base, handle);
    let stamped = stamp_body_theme(&rewritten, &host_theme());
    let head = format!(
        "<link rel=\"stylesheet\" href=\"{base}/theme/{handle}\"><script src=\"{base}/bridge/{handle}\"></script>"
    );
    if let Some(index) = find_tag_end(&stamped, "<head") {
        let mut out = String::with_capacity(stamped.len() + head.len());
        out.push_str(&stamped[..index]);
        out.push_str(&head);
        out.push_str(&stamped[index..]);
        out
    } else {
        format!("{head}{stamped}")
    }
}

/// The custom properties every page needs before the host theme's own, for
/// the fonts and metrics VS Code always defines.
const BASE_VARIABLES: &[(&str, &str)] = &[
    (
        "font-family",
        "-apple-system, BlinkMacSystemFont, \"Segoe UI\", sans-serif",
    ),
    ("font-weight", "normal"),
    ("font-size", "13px"),
    (
        "editor-font-family",
        "Menlo, Monaco, \"Courier New\", monospace",
    ),
    ("editor-font-weight", "normal"),
    ("editor-font-size", "13px"),
];

/// The stylesheet a page loads before its own: the `--vscode-*` custom
/// properties and the default body styles VS Code gives every webview.
fn theme_stylesheet(theme: &WebviewTheme) -> String {
    let mut css = String::from(":root {\n");
    for (name, value) in BASE_VARIABLES {
        css.push_str(&format!("  --vscode-{name}: {value};\n"));
    }
    for (name, value) in &theme.variables {
        if value.contains(['}', ';', '\n', '\r']) {
            continue;
        }
        css.push_str(&format!("  --vscode-{name}: {value};\n"));
    }
    css.push_str(
        "}\nhtml {\n  box-sizing: border-box;\n  width: 100%;\n  height: 100%;\n}\nbody {\n  box-sizing: border-box;\n  min-height: 100%;\n  margin: 0;\n  padding: 0 20px;\n  background-color: var(--vscode-editor-background, transparent);\n  color: var(--vscode-foreground, #1f1f1f);\n  font-family: var(--vscode-font-family);\n  font-weight: var(--vscode-font-weight);\n  font-size: var(--vscode-font-size);\n  line-height: 1.4;\n}\na {\n  color: var(--vscode-textLink-foreground, #006ab1);\n}\na:hover {\n  color: var(--vscode-textLink-activeForeground, #006ab1);\n}\ncode {\n  color: var(--vscode-textPreformat-foreground, #a31515);\n}\nblockquote {\n  background: var(--vscode-textBlockQuote-background, transparent);\n  border-color: var(--vscode-textBlockQuote-border, #d0d7de);\n}\n::-webkit-scrollbar {\n  width: 10px;\n  height: 10px;\n}\n::-webkit-scrollbar-corner {\n  background-color: var(--vscode-scrollbar-shadow, transparent);\n}\n::-webkit-scrollbar-thumb {\n  background-color: var(--vscode-scrollbarSlider-background, rgba(121, 121, 121, 0.4));\n}\n::-webkit-scrollbar-thumb:hover {\n  background-color: var(--vscode-scrollbarSlider-hoverBackground, rgba(100, 100, 100, 0.7));\n}\n::-webkit-scrollbar-thumb:active {\n  background-color: var(--vscode-scrollbarSlider-activeBackground, rgba(0, 0, 0, 0.5));\n}\n.vscode-context-menu {\n  position: fixed;\n  z-index: 2147483000;\n  min-width: 160px;\n  max-width: 480px;\n  padding: 4px 0;\n  border: 1px solid var(--vscode-menu-border, var(--vscode-widget-border, #454545));\n  border-radius: 5px;\n  background-color: var(--vscode-menu-background, #252526);\n  color: var(--vscode-menu-foreground, #cccccc);\n  box-shadow: 0 2px 8px var(--vscode-menu-shadow, var(--vscode-widget-shadow, rgba(0, 0, 0, 0.36)));\n  font-family: var(--vscode-menu-font-family, var(--vscode-font-family));\n  font-size: var(--vscode-menu-font-size, var(--vscode-font-size));\n  outline: none;\n}\n.vscode-context-menu-item {\n  padding: 4px 26px;\n  white-space: nowrap;\n  overflow: hidden;\n  text-overflow: ellipsis;\n  cursor: pointer;\n  user-select: none;\n}\n.vscode-context-menu-item:hover,\n.vscode-context-menu-item:focus {\n  background-color: var(--vscode-menu-selectionBackground, #094771);\n  color: var(--vscode-menu-selectionForeground, #ffffff);\n  outline: none;\n}\n.vscode-context-menu-item[aria-disabled=\"true\"] {\n  opacity: 0.5;\n  pointer-events: none;\n}\n.vscode-context-menu-separator {\n  height: 1px;\n  margin: 4px 0;\n  background-color: var(--vscode-menu-separatorBackground, #454545);\n}\n",
    );
    css
}

/// Stamp a page's `<body>` with the theme-kind class and the
/// `data-vscode-theme-*` attributes extension stylesheets key off.
fn stamp_body_theme(html: &str, theme: &WebviewTheme) -> String {
    let lower = html.to_ascii_lowercase();
    let Some(start) = lower.find("<body") else {
        return html.to_string();
    };
    if !lower[start + "<body".len()..]
        .chars()
        .next()
        .is_none_or(|c| c == '>' || c.is_whitespace())
    {
        return html.to_string();
    }
    let Some(offset) = lower[start..].find('>') else {
        return html.to_string();
    };
    let tag = &html[start..start + offset];
    let kind = escape_attribute(&theme.kind);
    let mut stamped = match class_range(tag) {
        Some((value_start, value_end)) => {
            let existing = tag[value_start..value_end].trim();
            let merged = if existing.is_empty() {
                theme.kind.clone()
            } else {
                format!("{existing} {}", theme.kind)
            };
            let mut out = String::with_capacity(tag.len() + merged.len() + 80);
            out.push_str(&tag[..value_start]);
            out.push_str(&escape_attribute(&merged));
            out.push_str(&tag[value_end..]);
            out
        }
        None => format!("{tag} class=\"{kind}\""),
    };
    stamped.push_str(&format!(
        " data-vscode-theme-kind=\"{kind}\" data-vscode-theme-name=\"{}\"",
        escape_attribute(&theme.name)
    ));
    let mut out = String::with_capacity(html.len() + 80);
    out.push_str(&html[..start]);
    out.push_str(&stamped);
    out.push_str(&html[start + offset..]);
    out
}

/// The byte range of a `class` attribute's value inside one start tag.
fn class_range(tag: &str) -> Option<(usize, usize)> {
    let lower = tag.to_ascii_lowercase();
    let attribute = lower.find("class=")?;
    let quote = lower[attribute + "class=".len()..].chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let value_start = attribute + "class=".len() + quote.len_utf8();
    let value_end = value_start + lower[value_start..].find(quote)?;
    Some((value_start, value_end))
}

/// Escape a value for a double-quoted HTML attribute.
fn escape_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn find_tag_end(html: &str, needle: &str) -> Option<usize> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find(needle)?;
    let end = lower[start..].find('>')?;
    Some(start + end + 1)
}

fn rewrite_resource_urls(html: &str, base: &str, handle: &str) -> String {
    let out = html
        .replace("https://*.vscode-cdn.net", base)
        .replace("http://*.vscode-cdn.net", base)
        .replace("https://vscode-cdn.net", base);
    rewrite_origin(&out, ".vscode-resource.vscode-cdn.net", base, handle)
}

fn rewrite_origin(html: &str, suffix: &str, base: &str, handle: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(index) = rest.find(suffix) {
        let before = &rest[..index];
        let scheme_start = ["https://", "http://"]
            .iter()
            .filter_map(|scheme| before.rfind(scheme).map(|start| (start, scheme.len())))
            .max_by_key(|(start, _)| *start);
        let Some((origin_start, scheme_len)) = scheme_start else {
            out.push_str(&rest[..index + suffix.len()]);
            rest = &rest[index + suffix.len()..];
            continue;
        };
        let authority = &rest[origin_start + scheme_len..index];
        if authority.is_empty()
            || authority
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '/' | '"' | '\'' | '<' | '>'))
        {
            out.push_str(&rest[..index + suffix.len()]);
            rest = &rest[index + suffix.len()..];
            continue;
        }
        out.push_str(&rest[..origin_start]);
        out.push_str(&format!("{base}/resource/{handle}/{authority}"));
        rest = &rest[index + suffix.len()..];
    }
    out.push_str(rest);
    out
}

fn bridge_script(handle: &str, base: &str) -> String {
    BRIDGE
        .replace(
            "__HANDLE__",
            &serde_json::to_string(handle).unwrap_or_default(),
        )
        .replace("__BASE__", &serde_json::to_string(base).unwrap_or_default())
}

const BRIDGE: &str = r#"
(function () {
  var handle = __HANDLE__;
  var base = __BASE__;
  var state = undefined;
  try {
    var saved = sessionStorage.getItem("ferris-webview:" + handle);
    if (saved !== null) state = JSON.parse(saved);
  } catch (error) {}
  function bytesToBase64(bytes) {
    var text = "";
    for (var i = 0; i < bytes.length; i++) text += String.fromCharCode(bytes[i]);
    return btoa(text);
  }
  function base64ToBytes(value) {
    var binary = atob(value);
    var bytes = new Uint8Array(binary.length);
    for (var i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
    return bytes;
  }
  var typed = [
    null,
    typeof Int8Array !== "undefined" ? Int8Array : null,
    typeof Uint8Array !== "undefined" ? Uint8Array : null,
    typeof Uint8ClampedArray !== "undefined" ? Uint8ClampedArray : null,
    typeof Int16Array !== "undefined" ? Int16Array : null,
    typeof Uint16Array !== "undefined" ? Uint16Array : null,
    typeof Int32Array !== "undefined" ? Int32Array : null,
    typeof Uint32Array !== "undefined" ? Uint32Array : null,
    typeof Float32Array !== "undefined" ? Float32Array : null,
    typeof Float64Array !== "undefined" ? Float64Array : null,
    typeof BigInt64Array !== "undefined" ? BigInt64Array : null,
    typeof BigUint64Array !== "undefined" ? BigUint64Array : null
  ];
  function viewType(value) {
    for (var i = 1; i < typed.length; i++) {
      if (typed[i] && value instanceof typed[i]) return i;
    }
    return 0;
  }
  function serialize(message) {
    var buffers = [];
    var json = JSON.stringify(message, function (_key, value) {
      if (value instanceof ArrayBuffer) {
        var index = buffers.length;
        buffers.push(new Uint8Array(value));
        return { $$vscode_array_buffer_reference$$: true, index: index };
      }
      if (ArrayBuffer.isView(value)) {
        var type = viewType(value);
        if (type) {
          var index = buffers.length;
          buffers.push(new Uint8Array(value.buffer, value.byteOffset, value.byteLength));
          return {
            $$vscode_array_buffer_reference$$: true,
            index: index,
            view: { type: type, byteLength: value.byteLength, byteOffset: value.byteOffset }
          };
        }
      }
      return value;
    });
    return { message: json, buffers: buffers.map(bytesToBase64) };
  }
  function revive(json, buffers) {
    var arrays = buffers.map(function (value) {
      var bytes = base64ToBytes(value);
      return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
    });
    if (!arrays.length) return JSON.parse(json);
    return JSON.parse(json, function (_key, value) {
      if (value && typeof value === "object" && value.$$vscode_array_buffer_reference$$) {
        var buffer = arrays[value.index];
        var view = value.view;
        if (!view) return buffer;
        var ctor = typed[view.type];
        if (!ctor) return buffer;
        return new ctor(buffer, view.byteOffset, view.byteLength / ctor.BYTES_PER_ELEMENT);
      }
      return value;
    });
  }
  var api = {
    postMessage: function (message) {
      var payload = serialize(message);
      fetch(base + "/message/" + encodeURIComponent(handle), {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(payload)
      });
    },
    getState: function () { return state; },
    setState: function (next) {
      state = next;
      try {
        sessionStorage.setItem("ferris-webview:" + handle, JSON.stringify(next === undefined ? null : next));
      } catch (error) {}
      return next;
    }
  };
  window.acquireVsCodeApi = function () { return api; };
  var menuElement = null;
  function closeMenu() {
    if (menuElement && menuElement.parentNode) {
      menuElement.parentNode.removeChild(menuElement);
    }
    menuElement = null;
  }
  // The context a right click carries: every `data-vscode-context` from the
  // target up, the closest one winning, as the workbench merges it.
  function menuContext(target) {
    var chain = [];
    for (var node = target; node && node.nodeType === 1; node = node.parentElement) {
      var raw = node.getAttribute("data-vscode-context");
      if (raw) chain.push(raw);
    }
    var merged = {};
    for (var index = chain.length - 1; index >= 0; index--) {
      var parsed;
      try {
        parsed = JSON.parse(chain[index]);
      } catch (error) {
        continue;
      }
      if (!parsed || typeof parsed !== "object") continue;
      for (var key in parsed) {
        if (Object.prototype.hasOwnProperty.call(parsed, key)) merged[key] = parsed[key];
      }
    }
    return merged;
  }
  function runMenuItem(item) {
    if (item.action) {
      try { document.execCommand(item.action); } catch (error) {}
      return;
    }
    if (!item.command) return;
    fetch(base + "/command/" + encodeURIComponent(handle), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ command: item.command, args: item.args || [] })
    }).catch(function () {});
  }
  function menuRows() {
    if (!menuElement) return [];
    var rows = menuElement.querySelectorAll(".vscode-context-menu-item");
    var live = [];
    for (var index = 0; index < rows.length; index++) {
      if (rows[index].getAttribute("aria-disabled") !== "true") live.push(rows[index]);
    }
    return live;
  }
  function paintMenu(x, y, items) {
    closeMenu();
    var box = document.createElement("div");
    box.className = "vscode-context-menu";
    box.setAttribute("role", "menu");
    box.tabIndex = -1;
    for (var index = 0; index < items.length; index++) {
      var item = items[index];
      if (item.separator) {
        var line = document.createElement("div");
        line.className = "vscode-context-menu-separator";
        line.setAttribute("role", "separator");
        box.appendChild(line);
        continue;
      }
      var row = document.createElement("div");
      row.className = "vscode-context-menu-item";
      row.setAttribute("role", "menuitem");
      row.textContent = typeof item.label === "string" ? item.label : "";
      if (item.disabled) row.setAttribute("aria-disabled", "true");
      row.addEventListener("click", (function (chosen) {
        return function (event) {
          event.preventDefault();
          event.stopPropagation();
          closeMenu();
          runMenuItem(chosen);
        };
      })(item));
      box.appendChild(row);
    }
    document.body.appendChild(box);
    var left = Math.max(0, Math.min(x, window.innerWidth - box.offsetWidth - 1));
    var top = Math.max(0, Math.min(y, window.innerHeight - box.offsetHeight - 1));
    box.style.left = left + "px";
    box.style.top = top + "px";
    box.focus();
    menuElement = box;
  }
  document.addEventListener("contextmenu", function (event) {
    var context = menuContext(event.target);
    // Keys the workbench keeps current for every `when` clause that reads them.
    context.altKeyPressed = event.altKey;
    context.ctrlKeyPressed = event.ctrlKey;
    context.shiftKeyPressed = event.shiftKey;
    context.metaKeyPressed = event.metaKey;
    var x = event.clientX;
    var y = event.clientY;
    event.preventDefault();
    event.stopPropagation();
    fetch(base + "/menu/" + encodeURIComponent(handle), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ context: context })
    }).then(function (response) {
      return response.ok ? response.json() : null;
    }).then(function (payload) {
      if (!payload || !payload.items || !payload.items.length) return;
      paintMenu(x, y, payload.items);
    }).catch(function () {});
  }, true);
  window.addEventListener("mousedown", function (event) {
    if (menuElement && !menuElement.contains(event.target)) closeMenu();
  }, true);
  window.addEventListener("blur", closeMenu);
  window.addEventListener("resize", closeMenu);
  window.addEventListener("keydown", function (event) {
    if (!menuElement) return;
    if (event.key === "Escape") {
      event.preventDefault();
      closeMenu();
      return;
    }
    if (event.key !== "ArrowDown" && event.key !== "ArrowUp" && event.key !== "Enter") return;
    event.preventDefault();
    var rows = menuRows();
    if (!rows.length) return;
    var at = rows.indexOf(document.activeElement);
    if (event.key === "Enter") {
      if (at >= 0) rows[at].click();
      return;
    }
    var next = event.key === "ArrowDown" ? at + 1 : at - 1;
    if (next < 0) next = rows.length - 1;
    if (next >= rows.length) next = 0;
    rows[next].focus();
  }, true);
  try {
    var source = new EventSource(base + "/events/" + encodeURIComponent(handle));
    source.onmessage = function (event) {
      var envelope = JSON.parse(event.data);
      var message;
      try {
        message = revive(envelope.message, envelope.buffers || []);
      } catch (error) {
        return;
      }
      window.dispatchEvent(new MessageEvent("message", { data: message }));
    };
  } catch (error) {}
})();
"#;

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") | Some("cjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("txt") | Some("md") | Some("map") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex_value(bytes[index + 1]);
            let low = hex_value(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                out.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// The filesystem path a `/resource/` URL names. A file URI reaches the server
/// with a slash before the drive, `/C:/Users/...`, and that slash is not a
/// directory name, so it comes off before the path is used. The roots check
/// downstream is what confines the result, on every host alike.
fn resource_path(raw_path: &str) -> String {
    let decoded = percent_decode(raw_path);
    let bytes = decoded.as_bytes();
    let drive =
        bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':';
    if drive {
        return decoded[1..].to_string();
    }
    decoded
}

/// The URI scheme of a rewritten resource origin, such as `file+`.
///
/// VS Code sometimes percent-encodes the `+` in `file%2B.vscode-resource...`,
/// so the decoded authority is what names the scheme.
fn resource_scheme(authority: &str) -> String {
    let decoded = percent_decode(authority);
    decoded.split('+').next().unwrap_or_default().to_string()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Standard base64, padded, as the bridge's `btoa` produces.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(value: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(value.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in value.bytes() {
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => return None,
        };
        buffer = (buffer << 6) | digit as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips() {
        for bytes in [b"".as_slice(), b"a", b"ab", b"abc", b"\x00\xff\x10"] {
            let encoded = base64_encode(bytes);
            assert_eq!(base64_decode(&encoded).as_deref(), Some(bytes));
        }
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
    }

    #[test]
    fn rewritten_page_targets_the_local_server_and_keeps_csp_working() {
        let html = r#"<head><meta http-equiv="Content-Security-Policy" content="img-src https://*.vscode-cdn.net"><script nonce="x" src="https://file+.vscode-resource.vscode-cdn.net/ext/media/main.js"></script></head><body><img src="https://file+.vscode-resource.vscode-cdn.net/Users/me/shot.png?x=1"></body>"#;
        let page = render_page(html, "webview-1", 4321);
        assert!(page.contains("<script src=\"http://127.0.0.1:4321/bridge/webview-1\">"));
        assert!(page.contains("Content-Security-Policy"));
        assert!(page.contains("http://127.0.0.1:4321"));
        assert!(page.contains("http://127.0.0.1:4321/resource/webview-1/file+/ext/media/main.js"));
        assert!(
            page.contains("http://127.0.0.1:4321/resource/webview-1/file+/Users/me/shot.png?x=1")
        );
        assert!(!page.contains("vscode-resource.vscode-cdn.net"));
    }

    /// The URL for one file under the webview's root, in the file-URI form the
    /// page rewrite produces: forward slashes, and a leading slash before a
    /// Windows drive (`/C:/Users/...`).
    fn resource_url(handle: &str, path: &Path) -> String {
        let path = path.to_string_lossy().replace('\\', "/");
        let path = if path.starts_with('/') {
            path
        } else {
            format!("/{path}")
        };
        format!("/resource/{handle}/file+{path}")
    }

    #[test]
    fn a_file_uri_drive_keeps_its_drive_and_drops_the_leading_slash() {
        assert_eq!(
            resource_path("/C:/Users/me/media/a.css"),
            "C:/Users/me/media/a.css"
        );
        assert_eq!(
            resource_path("/c%3A/Users/me/a.css"),
            "c:/Users/me/a.css",
            "a real file URI percent-encodes the colon"
        );
        assert_eq!(
            resource_path("/Users/me/a.css"),
            "/Users/me/a.css",
            "a plain absolute path keeps its root"
        );
        assert_eq!(
            resource_path("/cd:/tmp"),
            "/cd:/tmp",
            "a drive is one letter"
        );
    }

    #[test]
    fn percent_decode_handles_escaped_paths() {
        assert_eq!(percent_decode("/a%20b/c%2Bd"), "/a b/c+d");
    }

    #[test]
    fn an_escaped_resource_origin_keeps_its_file_scheme() {
        // VisualJJ emits `<base href="https://file%2B.vscode-resource...">`.
        assert_eq!(resource_scheme("file%2B"), "file");
        assert_eq!(resource_scheme("file+"), "file");
        assert_ne!(resource_scheme("https+"), "file");
        let html = r#"<head><base href="https://file%2B.vscode-resource.vscode-cdn.net/ext/dist/webview/"></head>"#;
        let page = render_page(html, "webview-1", 4321);
        assert!(page.contains(
            r#"<base href="http://127.0.0.1:4321/resource/webview-1/file%2B/ext/dist/webview/">"#
        ));
    }

    #[test]
    fn views_titles_round_trip_through_surfaces() {
        let root = std::env::temp_dir().join(format!("ferris-webview-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("media")).expect("dir");
        std::fs::write(root.join("media/style.css"), "body{}").expect("write");
        let host = WebviewHost::new("publisher.ext", &root, None);
        host.register_view("main");
        assert_eq!(host.views(), vec!["main".to_string()]);
        let handle = host.open_view_page("main", "VisualJJ").expect("page");
        host.set_html(&handle, "<html><head></head><body>hi</body></html>");
        host.set_options(
            &handle,
            &json!({ "localResourceRoots": [{ "scheme": "file", "authority": "", "path": root.to_string_lossy() }] }),
        );
        let surface = host.surfaces().into_iter().next().expect("surface");
        assert_eq!(surface.title, "VisualJJ");
        assert!(surface.url.starts_with("http://127.0.0.1:"));

        // Fetch the page, then a resource under the allowed root and one outside it.
        let url = url_parts(&surface.url);
        let (status, body) = http_get(url.0, url.1);
        assert_eq!(status, 200);
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("/bridge/webview-1"));
        assert!(text.contains("hi"));
        let (status, body) = http_get(url.0, &format!("/bridge/{handle}"));
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body).contains("acquireVsCodeApi"));
        let resource = resource_url(&handle, &root.join("media/style.css"));
        let (status, body) = http_get(url.0, &resource);
        assert_eq!(status, 200);
        assert_eq!(body, b"body{}");
        // The temp directory holds the root and is not inside it.
        let outside = resource_url(&handle, &std::env::temp_dir());
        let (status, _) = http_get(url.0, &outside);
        assert_eq!(status, 403);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_page_carries_the_host_theme_as_vscode_custom_properties_and_a_body_kind() {
        let root =
            std::env::temp_dir().join(format!("ferris-webview-theme-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("dir");
        set_host_theme(WebviewTheme {
            kind: "vscode-dark".to_string(),
            name: "BSH Dark".to_string(),
            variables: vec![
                ("editor-background".to_string(), "#101014".to_string()),
                ("foreground".to_string(), "#e6e6e6".to_string()),
            ],
        });
        let host = WebviewHost::new("publisher.ext", &root, None);
        let handle = host.open_view_page("main", "VisualJJ").expect("page");
        host.set_html(
            &handle,
            r#"<html><head></head><body class="webview view"><div id="root"></div></body></html>"#,
        );
        let surface = host.surfaces().into_iter().next().expect("surface");
        let (port, path) = url_parts(&surface.url);
        let (status, body) = http_get(port, path);
        assert_eq!(status, 200);
        let page = String::from_utf8_lossy(&body);
        assert!(page.contains(&format!(
            r#"<link rel="stylesheet" href="http://127.0.0.1:{port}/theme/{handle}">"#
        )));
        assert!(page.contains(
            r#"<body class="webview view vscode-dark" data-vscode-theme-kind="vscode-dark" data-vscode-theme-name="BSH Dark">"#
        ));
        let (status, body) = http_get(port, &format!("/theme/{handle}"));
        assert_eq!(status, 200);
        let css = String::from_utf8_lossy(&body);
        assert!(
            css.contains("--vscode-editor-background: #101014;"),
            "{css}"
        );
        assert!(css.contains("--vscode-foreground: #e6e6e6;"), "{css}");
        assert!(css.contains("--vscode-editor-font-family:"), "{css}");
        assert!(css.contains("padding: 0 20px;"), "{css}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_resource_larger_than_the_socket_buffer_arrives_whole() {
        // A non-blocking accepted stream cut every response off at the socket
        // buffer, so a real extension's 590 KB stylesheet reached the page
        // truncated and its module graph never ran.
        let root = std::env::temp_dir().join(format!("ferris-webview-big-{}", std::process::id()));
        std::fs::create_dir_all(root.join("media")).expect("dir");
        let big = vec![b'x'; 640 * 1024];
        std::fs::write(root.join("media/big.js"), &big).expect("write");
        let host = WebviewHost::new("publisher.ext", &root, None);
        let handle = host.open_view_page("main", "View").expect("page");
        let surface = host.surfaces().into_iter().next().expect("surface");
        let url = url_parts(&surface.url);
        let resource = resource_url(&handle, &root.join("media/big.js"));
        let (status, body) = http_get(url.0, &resource);
        assert_eq!(status, 200);
        assert_eq!(body.len(), big.len());
        assert_eq!(body, big);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn message_relay_reaches_both_directions() {
        let root = std::env::temp_dir().join(format!("ferris-webview-msg-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("dir");
        let host = WebviewHost::new("publisher.ext", &root, None);
        let inbox = Arc::new(Mutex::new(Vec::<(String, String, Vec<Vec<u8>>)>::new()));
        let sink = Arc::clone(&inbox);
        host.set_outbox(Arc::new(move |handle, json, buffers| {
            sink.lock()
                .unwrap()
                .push((handle.to_string(), json, buffers));
        }));
        let handle = host.open_view_page("main", "View").expect("page");
        let surface = host.surfaces().into_iter().next().expect("surface");
        let (port, _) = url_parts(&surface.url);

        // Webview -> extension.
        let request =
            json!({ "message": "{\"type\":\"ready\"}", "buffers": [base64_encode(b"bin")] });
        let (status, _) = http_post(
            port,
            &format!("/message/{handle}"),
            &request.to_string().into_bytes(),
        );
        assert_eq!(status, 200);
        let received = inbox.lock().unwrap().clone();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].0, handle);
        assert_eq!(received[0].1, "{\"type\":\"ready\"}");
        assert_eq!(received[0].2, vec![b"bin".to_vec()]);

        // Extension -> webview: hold an SSE stream and post one message.
        let events = std::thread::spawn({
            let handle = handle.clone();
            move || {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
                let request = format!("GET /events/{handle} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
                stream.write_all(request.as_bytes()).expect("write");
                let mut buffer = [0u8; 2048];
                let mut seen = String::new();
                for _ in 0..8 {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    seen.push_str(&String::from_utf8_lossy(&buffer[..read]));
                    if seen.contains("data: ") {
                        break;
                    }
                }
                seen
            }
        });
        std::thread::sleep(Duration::from_millis(120));
        let delivered = host.post_message(&handle, "{\"state\":1}", vec![b"\x01\x02".to_vec()]);
        assert!(delivered);
        let seen = events.join().expect("events");
        assert!(seen.contains("text/event-stream"), "{seen}");
        assert!(seen.contains("data: {"), "{seen}");
        assert!(seen.contains("\"buffers\":[\"AQI=\"]"), "{seen}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_right_click_menu_comes_from_the_extension_and_runs_the_command_it_picks() {
        let root = std::env::temp_dir().join(format!("ferris-webview-menu-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("dir");
        let host = WebviewHost::new("publisher.ext", &root, None);
        host.set_menu(Arc::new(|view_type, data| {
            assert_eq!(view_type, "visualjj.isl");
            assert_eq!(data["element"], "commit");
            vec![json!({ "label": "Go to Commit", "command": "visualjj.commit.go-to-commit", "args": [data.clone()] })]
        }));
        let ran = Arc::new(Mutex::new(Vec::<(String, Vec<Value>)>::new()));
        let sink = Arc::clone(&ran);
        host.set_command_runner(Arc::new(move |command, args| {
            sink.lock().unwrap().push((command, args));
        }));
        let handle = host
            .open_view_page("visualjj.isl", "VisualJJ")
            .expect("page");
        let surface = host.surfaces().into_iter().next().expect("surface");
        let (port, _) = url_parts(&surface.url);

        let request = json!({ "context": { "element": "commit", "change_id": "wqnwkozp" } });
        let (status, body) = http_post(
            port,
            &format!("/menu/{handle}"),
            &request.to_string().into_bytes(),
        );
        assert_eq!(status, 200);
        let payload: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(payload["items"][0]["label"], "Go to Commit");
        assert_eq!(
            payload["items"][0]["command"],
            "visualjj.commit.go-to-commit"
        );

        // Picking the item runs the command the extension registered.
        let picked = payload["items"][0].clone();
        let request = json!({ "command": picked["command"], "args": picked["args"] });
        let (status, body) = http_post(
            port,
            &format!("/command/{handle}"),
            &request.to_string().into_bytes(),
        );
        assert_eq!(status, 200);
        assert_eq!(String::from_utf8_lossy(&body), "{\"ok\":true}");
        let mut waited = 0;
        while ran.lock().unwrap().is_empty() && waited < 100 {
            std::thread::sleep(Duration::from_millis(10));
            waited += 1;
        }
        let ran = ran.lock().unwrap().clone();
        assert_eq!(ran.len(), 1);
        assert_eq!(ran[0].0, "visualjj.commit.go-to-commit");
        assert_eq!(ran[0].1[0]["change_id"], "wqnwkozp");

        // The page's bridge paints the menu from `data-vscode-context`, and
        // the page's stylesheet styles it with the host's menu colours.
        let (_, bridge) = http_get(port, &format!("/bridge/{handle}"));
        let bridge = String::from_utf8_lossy(&bridge);
        assert!(bridge.contains("data-vscode-context"), "{bridge}");
        assert!(bridge.contains("\"/menu/\""), "{bridge}");
        assert!(bridge.contains("\"/command/\""), "{bridge}");
        let (_, css) = http_get(port, &format!("/theme/{handle}"));
        let css = String::from_utf8_lossy(&css);
        assert!(css.contains(".vscode-context-menu {"), "{css}");
        assert!(css.contains("var(--vscode-menu-background"), "{css}");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn url_parts(url: &str) -> (u16, &str) {
        let rest = url.split("://").nth(1).expect("scheme");
        let (host, _) = rest.split_once('/').expect("path");
        let port: u16 = host.rsplit(':').next().unwrap().parse().expect("port");
        (port, &rest[host.len()..])
    }

    fn http_get(port: u16, path: &str) -> (u16, Vec<u8>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).expect("write");
        read_response(&mut stream)
    }

    fn http_post(port: u16, path: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).expect("write");
        stream.write_all(body).expect("write body");
        read_response(&mut stream)
    }

    fn read_response(stream: &mut TcpStream) -> (u16, Vec<u8>) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes);
        let text = String::from_utf8_lossy(&bytes);
        let status = text
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        let body = bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|index| bytes[index + 4..].to_vec())
            .unwrap_or_default();
        (status, body)
    }
}
