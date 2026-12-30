//! The Wasmtime Component runtime.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::Value;
use wasmtime::component::{Component, HasSelf, Linker, bindgen};
use wasmtime::{
    Config, Engine, ResourceLimiter, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline,
};
use wasmtime_wasi::p2::add_to_linker_sync as add_wasi_to_linker;
use wasmtime_wasi::{WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use crate::contract::{CallContext, Runtime, ToolDescriptor, ToolResult};
use ferris_core::capability::{CallScope, Capability, GrantScope, PolicyEngine};
use ferris_core::events::{EventBus, EventFilter, ExtensionEvent, TopicPattern};
use ferris_core::manifest::{Manifest, ResourcesSpec, validate_relative_path};
use ferris_core::package::write_atomic;
use ferris_core::storage::ExtensionStorage;
use ferris_core::types::{
    ContributionId, ExtensionError, ExtensionId, HOST_VERSION, RuntimeKind, TrustLevel,
};

bindgen!({
    path: "wit",
    world: "bsh-extension",
});

mod capability_world {
    wasmtime::component::bindgen!({
        path: "wit",
        world: "bsh-extension-capability",
    });
}

use capability_world::BshExtensionCapability;

/// The largest file or network body a host function will return.
const MAX_HOST_BODY: usize = 8 * 1024 * 1024;

/// Run a synchronous guest operation without occupying a multi-thread Tokio
/// worker. On a current-thread runtime there is no other worker to protect, so
/// the call runs inline; block_in_place would panic there.
fn off_worker<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

/// The largest number of event subscriptions one component may hold.
const MAX_SUBSCRIPTIONS: usize = 16;

/// One epoch tick is ten milliseconds.
const EPOCH_TICK_MS: u64 = 10;

/// The process-wide engine. Compiling it is expensive, so every extension
/// shares one; per-extension limits live on its Store.
/// The identity of a component file: path, modified time and size.
type ComponentKey = (PathBuf, u64, u64);

/// Compiled components, keyed by file identity.
type ComponentCache = Mutex<BTreeMap<ComponentKey, Arc<Component>>>;

/// Compiled components, keyed by file identity (path, mtime, size).
fn components() -> &'static ComponentCache {
    static COMPONENTS: OnceLock<ComponentCache> = OnceLock::new();
    COMPONENTS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// The compiled form of one component file, shared across runtimes.
fn compiled(path: &Path) -> Result<Arc<Component>, wasmtime::Error> {
    let metadata = std::fs::metadata(path)?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or_default();
    let key = (path.to_path_buf(), modified, metadata.len());
    if let Ok(cache) = components().lock()
        && let Some(component) = cache.get(&key)
    {
        return Ok(Arc::clone(component));
    }
    let component = Arc::new(Component::from_file(engine(), path)?);
    if let Ok(mut cache) = components().lock() {
        if cache.len() >= 32
            && let Some(oldest) = cache.keys().next().cloned()
        {
            cache.remove(&oldest);
        }
        cache.insert(key, Arc::clone(&component));
    }
    Ok(component)
}

fn engine() -> &'static Engine {
    static ENGINE: OnceLock<Engine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.consume_fuel(true);
        config.epoch_interruption(true);
        let engine = Engine::new(&config).expect("the wasmtime engine configuration is valid");
        let ticker = engine.clone();
        std::thread::Builder::new()
            .name("bsh-wasm-epoch".to_string())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_millis(EPOCH_TICK_MS));
                    ticker.increment_epoch();
                }
            })
            .expect("the epoch thread starts");
        engine
    })
}

/// Store limits plus the current linear-memory high-water mark.
struct TrackingLimiter {
    limits: StoreLimits,
    used: Arc<AtomicU64>,
}

impl ResourceLimiter for TrackingLimiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let allowed = self.limits.memory_growing(current, desired, maximum)?;
        let size = if allowed { desired } else { current };
        self.used.store(size as u64, Ordering::Relaxed);
        Ok(allowed)
    }

    fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.limits.memory_grow_failed(error)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.limits.table_growing(current, desired, maximum)
    }

    fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
        self.limits.table_grow_failed(error)
    }

    fn instances(&self) -> usize {
        self.limits.instances()
    }

    fn tables(&self) -> usize {
        self.limits.tables()
    }

    fn memories(&self) -> usize {
        self.limits.memories()
    }
}

/// State passed to every host function.
struct HostState {
    extension: ExtensionId,
    trust: TrustLevel,
    policy: Arc<PolicyEngine>,
    events: Arc<EventBus>,
    storage: ExtensionStorage,
    workspace: Option<PathBuf>,
    publishes: Vec<String>,
    subscribes: Vec<String>,
    config: String,
    limits: TrackingLimiter,
    /// subscription id -> (topic, queue), so a repeat is idempotent.
    subscriptions: BTreeMap<u64, (String, ferris_core::events::Subscription)>,
    next_subscription: u64,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
    progress: Option<tokio::sync::mpsc::Sender<Value>>,
    artifacts: capability::ArtifactService,
    capability_invocation: Option<capability::InvocationContext>,
    capability_observer: Option<Arc<dyn crate::contract::CapabilityEventObserver>>,
    capability_invocation_id: Option<String>,
    capability_last_sequence: u64,
    max_output_bytes: u64,
    /// WASI preview 2 state. Clock and random are available to a guest that
    /// imports the standard interfaces; the filesystem and environment are
    /// empty, no socket permission is granted, and stdin is closed. The host's
    /// own imports remain the only route to the workspace and network.
    wasi: WasiCtx,
    table: wasmtime::component::ResourceTable,
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

/// The WASI context every guest gets: clock and random, inherited stdout and
/// stderr, no stdin, an empty filesystem and environment, and no socket
/// permission.
fn wasi_context() -> (WasiCtx, wasmtime::component::ResourceTable) {
    (
        WasiCtxBuilder::new()
            .inherit_stdout()
            .inherit_stderr()
            .build(),
        wasmtime::component::ResourceTable::new(),
    )
}

/// Map a guest-reported host error back onto the platform error.
fn host_failure(
    extension: &ExtensionId,
    error: self::bsh::extension::types::HostError,
) -> ExtensionError {
    use self::bsh::extension::types::HostError;
    match error {
        HostError::Denied(reason) => ExtensionError::Denied {
            extension: extension.to_string(),
            capability: "host".to_string(),
            reason,
        },
        HostError::NotFound(id) => ExtensionError::NotFound { id },
        HostError::Limited(message) => ExtensionError::Limit {
            extension: extension.to_string(),
            message,
        },
        HostError::Timeout(message) => ExtensionError::Timeout {
            extension: extension.to_string(),
            operation: message,
            millis: 0,
        },
        HostError::Runtime(message) => ExtensionError::Runtime {
            extension: extension.to_string(),
            message,
        },
    }
}

impl HostState {
    fn host_error(error: ExtensionError) -> self::bsh::extension::types::HostError {
        use self::bsh::extension::types::HostError;
        match error {
            ExtensionError::Denied { reason, .. }
            | ExtensionError::MissingCapability { reason, .. } => HostError::Denied(reason),
            ExtensionError::NotFound { id } => HostError::NotFound(id),
            ExtensionError::Limit { message, .. } => HostError::Limited(message),
            ExtensionError::Timeout { .. } => HostError::Timeout("host operation timed out".into()),
            other => HostError::Runtime(other.to_string()),
        }
    }

    fn authorize(
        &self,
        capability: Capability,
        scope: CallScope,
    ) -> Result<(), self::bsh::extension::types::HostError> {
        self.policy
            .authorize_call(self.extension.as_str(), self.trust, capability, &scope)
            .map(|_| ())
            .map_err(Self::host_error)
    }

    /// Resolve a guest path and prove it stays inside the workspace.
    fn workspace_path(&self, raw: &str) -> Result<PathBuf, self::bsh::extension::types::HostError> {
        let Some(workspace) = &self.workspace else {
            return Err(self::bsh::extension::types::HostError::Denied(
                "no workspace is open".to_string(),
            ));
        };
        let relative =
            validate_relative_path(raw).map_err(self::bsh::extension::types::HostError::Denied)?;
        let path = workspace.join(relative);
        let canonical_workspace = workspace
            .canonicalize()
            .map_err(|error| self::bsh::extension::types::HostError::Runtime(error.to_string()))?;
        let mut ancestor = path.parent().unwrap_or(workspace).to_path_buf();
        while !ancestor.exists() {
            match ancestor.parent() {
                Some(parent) if parent.starts_with(workspace) => ancestor = parent.to_path_buf(),
                _ => break,
            }
        }
        let canonical_ancestor = ancestor
            .canonicalize()
            .map_err(|error| self::bsh::extension::types::HostError::Runtime(error.to_string()))?;
        if !canonical_ancestor.starts_with(&canonical_workspace) {
            return Err(self::bsh::extension::types::HostError::Denied(
                "path escapes the workspace".to_string(),
            ));
        }
        // The ancestor walk resolves parents; an existing leaf still has to be
        // checked itself, because fs::read/write follow a final symlink.
        if let Ok(metadata) = std::fs::symlink_metadata(&path) {
            if metadata.file_type().is_symlink() {
                return Err(self::bsh::extension::types::HostError::Denied(
                    "the final path component is a symlink".to_string(),
                ));
            }
            let canonical = path.canonicalize().map_err(|error| {
                self::bsh::extension::types::HostError::Runtime(error.to_string())
            })?;
            if !canonical.starts_with(&canonical_workspace) {
                return Err(self::bsh::extension::types::HostError::Denied(
                    "path escapes the workspace".to_string(),
                ));
            }
        }
        Ok(path)
    }

    /// Refuse a host call once the runtime has been cancelled.
    fn check_alive(&self) -> Result<(), self::bsh::extension::types::HostError> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(self::bsh::extension::types::HostError::Denied(
                "the call was cancelled".to_string(),
            ));
        }
        Ok(())
    }

    fn publish_allowed(&self, topic: &str) -> bool {
        if topic.starts_with("tool.") {
            return true;
        }
        self.publishes.iter().any(|pattern| {
            TopicPattern::parse(pattern, true)
                .map(|pattern| pattern.matches(topic))
                .unwrap_or(false)
        })
    }
}

/// Whether an address is outside the range public egress may reach.
fn is_prohibited_destination(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_multicast()
                || ip.is_broadcast()
                || ip.is_unspecified()
                || a == 0
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19))
                || a >= 240
        }
        std::net::IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_prohibited_destination(std::net::IpAddr::V4(v4));
            }
            let segments = ip.segments();
            ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || (segments[0] & 0xffc0) == 0xfe80
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        }
    }
}

/// The literal address a grant names, when it names one.
fn granted_literal(grant: &GrantScope) -> Option<std::net::IpAddr> {
    match grant {
        GrantScope::Domain(name) | GrantScope::DomainMethod(name, _) => name.parse().ok(),
        _ => None,
    }
}

/// Whether this destination is allowed for this URL host and grant.
fn destination_allowed(ip: std::net::IpAddr, host: &str, grant: &GrantScope) -> bool {
    if !is_prohibited_destination(ip) {
        return true;
    }
    host.parse::<std::net::IpAddr>().ok() == Some(ip) && granted_literal(grant) == Some(ip)
}

/// Resolve one hop and classify every answer before the request is sent.
fn resolve_destination(
    host: &str,
    port: u16,
    grant: &GrantScope,
) -> Result<Vec<std::net::SocketAddr>, self::bsh::extension::types::HostError> {
    use std::net::ToSocketAddrs as _;
    let literal = host.parse::<std::net::IpAddr>().ok();
    let addresses: Vec<std::net::SocketAddr> = if let Some(ip) = literal {
        vec![std::net::SocketAddr::new(ip, port)]
    } else {
        (host, port)
            .to_socket_addrs()
            .map_err(|error| {
                self::bsh::extension::types::HostError::Denied(format!(
                    "cannot resolve {host}: {error}"
                ))
            })?
            .collect()
    };
    if addresses.is_empty() {
        return Err(self::bsh::extension::types::HostError::Denied(format!(
            "{host} resolved to no addresses"
        )));
    }
    // Every answer must be acceptable: a host that mixes a public and a
    // private address is refused rather than silently using the public one.
    for address in &addresses {
        if !destination_allowed(address.ip(), host, grant) {
            return Err(self::bsh::extension::types::HostError::Denied(format!(
                "destination {} for {host} is not allowed",
                address.ip()
            )));
        }
    }
    Ok(addresses)
}

impl self::bsh::extension::types::Host for HostState {}

impl self::bsh::extension::host::Host for HostState {
    fn log(&mut self, level: self::bsh::extension::types::LogLevel, message: String) {
        let message: String = message.chars().take(4096).collect();
        match level {
            self::bsh::extension::types::LogLevel::Trace => {
                log::trace!(target: "self::bsh::extension", "{}: {message}", self.extension)
            }
            self::bsh::extension::types::LogLevel::Debug => {
                log::debug!(target: "self::bsh::extension", "{}: {message}", self.extension)
            }
            self::bsh::extension::types::LogLevel::Info => {
                log::info!(target: "self::bsh::extension", "{}: {message}", self.extension)
            }
            self::bsh::extension::types::LogLevel::Warn => {
                log::warn!(target: "self::bsh::extension", "{}: {message}", self.extension)
            }
            self::bsh::extension::types::LogLevel::Error => {
                log::error!(target: "self::bsh::extension", "{}: {message}", self.extension)
            }
        }
    }

    fn emit(
        &mut self,
        event: self::bsh::extension::types::Event,
    ) -> Result<(), self::bsh::extension::types::HostError> {
        self.check_alive()?;
        self.authorize(Capability::EventsPublish, CallScope::default())?;
        if !self.publish_allowed(&event.event_type) {
            return Err(self::bsh::extension::types::HostError::Denied(format!(
                "topic {} is not declared in contributes.publishes",
                event.event_type
            )));
        }
        let payload: Value = serde_json::from_str(&event.payload).unwrap_or(Value::Null);
        let mut published = ExtensionEvent::new(self.extension.as_str(), event.event_type, payload)
            .map_err(Self::host_error)?;
        published.correlation_id = event.correlation_id;
        self.events.publish(&published).map_err(Self::host_error)?;
        Ok(())
    }

    fn subscribe(&mut self, topic: String) -> Result<u64, self::bsh::extension::types::HostError> {
        self.check_alive()?;
        if !self.subscribes.iter().any(|pattern| {
            TopicPattern::parse(pattern, true)
                .map(|pattern| pattern.matches(&topic))
                .unwrap_or(false)
        }) {
            return Err(self::bsh::extension::types::HostError::Denied(format!(
                "topic {topic} is not declared in contributes.events"
            )));
        }
        self.authorize(Capability::EventsSubscribe, CallScope::default())?;
        if let Some((id, _)) = self
            .subscriptions
            .iter()
            .find(|(_, (existing, _))| existing == &topic)
        {
            return Ok(*id);
        }
        if self.subscriptions.len() >= MAX_SUBSCRIPTIONS {
            return Err(self::bsh::extension::types::HostError::Limited(format!(
                "the extension already holds {MAX_SUBSCRIPTIONS} event subscriptions"
            )));
        }
        let filter = EventFilter::from_topics(std::slice::from_ref(&topic))
            .map_err(self::bsh::extension::types::HostError::Denied)?;
        let id = self.next_subscription;
        self.next_subscription = self.next_subscription.saturating_add(1);
        let subscription = self
            .events
            .subscribe(filter, 64)
            .map_err(Self::host_error)?;
        self.subscriptions.insert(id, (topic, subscription));
        Ok(id)
    }

    fn unsubscribe(&mut self, subscription: u64) {
        self.subscriptions.remove(&subscription);
    }

    fn read_file(
        &mut self,
        path: String,
    ) -> Result<Vec<u8>, self::bsh::extension::types::HostError> {
        self.check_alive()?;
        let relative = validate_relative_path(&path)
            .map_err(self::bsh::extension::types::HostError::Denied)?;
        let path = self.workspace_path(&path)?;
        self.authorize(
            Capability::WorkspaceRead,
            CallScope {
                workspace: self.workspace.clone(),
                path: Some(path.clone()),
                ..CallScope::default()
            },
        )?;
        #[cfg(unix)]
        {
            use std::io::Read as _;
            let workspace = self.workspace.as_ref().ok_or_else(|| {
                self::bsh::extension::types::HostError::Denied("no workspace is open".to_string())
            })?;
            let mut file = open_beneath(workspace, &relative).map_err(|error| {
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ELOOP) | Some(libc::ENOTDIR)
                ) {
                    self::bsh::extension::types::HostError::Denied(
                        "a path component is a symlink or not a directory".to_string(),
                    )
                } else {
                    self::bsh::extension::types::HostError::Runtime(error.to_string())
                }
            })?;
            let metadata = file.metadata().map_err(|error| {
                self::bsh::extension::types::HostError::Runtime(error.to_string())
            })?;
            if metadata.len() > MAX_HOST_BODY as u64 {
                return Err(self::bsh::extension::types::HostError::Limited(format!(
                    "{} is larger than {MAX_HOST_BODY} bytes",
                    path.display()
                )));
            }
            let mut bytes = Vec::with_capacity(metadata.len() as usize);
            file.read_to_end(&mut bytes).map_err(|error| {
                self::bsh::extension::types::HostError::Runtime(error.to_string())
            })?;
            Ok(bytes)
        }
        #[cfg(not(unix))]
        {
            let metadata = std::fs::metadata(&path).map_err(|error| {
                self::bsh::extension::types::HostError::Runtime(error.to_string())
            })?;
            if metadata.len() > MAX_HOST_BODY as u64 {
                return Err(self::bsh::extension::types::HostError::Limited(format!(
                    "{} is larger than {MAX_HOST_BODY} bytes",
                    path.display()
                )));
            }
            std::fs::read(&path)
                .map_err(|error| self::bsh::extension::types::HostError::Runtime(error.to_string()))
        }
    }

    fn write_file(
        &mut self,
        path: String,
        bytes: Vec<u8>,
    ) -> Result<(), self::bsh::extension::types::HostError> {
        if bytes.len() > MAX_HOST_BODY {
            return Err(self::bsh::extension::types::HostError::Limited(format!(
                "write is {} bytes; the ceiling is {MAX_HOST_BODY}",
                bytes.len()
            )));
        }
        self.check_alive()?;
        let path = self.workspace_path(&path)?;
        self.authorize(
            Capability::WorkspaceWrite,
            CallScope {
                workspace: self.workspace.clone(),
                path: Some(path.clone()),
                ..CallScope::default()
            },
        )?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                self::bsh::extension::types::HostError::Runtime(error.to_string())
            })?;
        }
        write_atomic(&path, &bytes).map_err(Self::host_error)
    }

    fn fetch(
        &mut self,
        url: String,
        method: String,
        body: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, self::bsh::extension::types::HostError> {
        self.check_alive()?;
        let parsed = reqwest::Url::parse(&url)
            .map_err(|error| self::bsh::extension::types::HostError::Denied(error.to_string()))?;
        if parsed.scheme() != "https" && parsed.scheme() != "http" {
            return Err(self::bsh::extension::types::HostError::Denied(
                "only http and https are allowed".to_string(),
            ));
        }
        let mut granted = self
            .policy
            .authorize_call(
                self.extension.as_str(),
                self.trust,
                Capability::NetworkHttp,
                &CallScope {
                    domain: parsed.host_str().map(str::to_string),
                    method: Some(method.to_ascii_uppercase()),
                    ..CallScope::default()
                },
            )
            .map_err(Self::host_error)?;
        if body.as_ref().is_some_and(|body| body.len() > MAX_HOST_BODY) {
            return Err(self::bsh::extension::types::HostError::Limited(
                "request body is too large".to_string(),
            ));
        }
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|error| self::bsh::extension::types::HostError::Denied(error.to_string()))?;
        if !matches!(
            method,
            reqwest::Method::GET
                | reqwest::Method::HEAD
                | reqwest::Method::POST
                | reqwest::Method::PUT
                | reqwest::Method::DELETE
                | reqwest::Method::PATCH
        ) {
            return Err(self::bsh::extension::types::HostError::Denied(format!(
                "method {method} is not allowed"
            )));
        }
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(self::bsh::extension::types::HostError::Timeout(
                "the call deadline elapsed before the fetch".to_string(),
            ));
        }
        let requested_bytes = body.as_ref().map(|body| body.len() as u64).unwrap_or(0);
        let method_text = method.as_str().to_string();
        let started = Instant::now();
        let mut current = parsed;
        let mut current_method = method;
        let mut current_body = body;
        let mut redirects = 0usize;
        let response = loop {
            let host = current
                .host_str()
                .ok_or_else(|| {
                    self::bsh::extension::types::HostError::Denied(
                        "the URL has no host".to_string(),
                    )
                })?
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string();
            let port = current.port_or_known_default().ok_or_else(|| {
                self::bsh::extension::types::HostError::Denied(
                    "the URL has no default port".to_string(),
                )
            })?;
            let addresses = resolve_destination(&host, port, &granted)?;
            let mut builder = reqwest::blocking::Client::builder()
                .timeout(remaining)
                .redirect(reqwest::redirect::Policy::none());
            if host.parse::<std::net::IpAddr>().is_err() {
                // Pin the validated answers: a second DNS lookup at connect
                // time could return a private address (DNS rebinding).
                builder = builder.resolve_to_addrs(&host, &addresses);
            }
            let client = builder.build().map_err(|error| {
                self::bsh::extension::types::HostError::Runtime(error.to_string())
            })?;
            let mut request = client.request(current_method.clone(), current.clone());
            if let Some(body) = &current_body {
                request = request.body(body.clone());
            }
            let response = match request.send() {
                Ok(response) => response,
                Err(error) => {
                    let message = error.to_string();
                    crate::hooks::observe(
                        "http.exchange",
                        crate::hooks::http_exchange(
                            self.extension.as_str(),
                            &method_text,
                            current.as_str(),
                            None,
                            requested_bytes,
                            0,
                            None,
                            0,
                            started.elapsed().as_millis() as u64,
                            Some(&message),
                        ),
                    );
                    return Err(self::bsh::extension::types::HostError::Runtime(message));
                }
            };
            if self.cancelled.load(Ordering::Relaxed) {
                return Err(self::bsh::extension::types::HostError::Denied(
                    "the call was cancelled".to_string(),
                ));
            }
            if !response.status().is_redirection() {
                break response;
            }
            redirects += 1;
            if redirects > 5 {
                return Err(self::bsh::extension::types::HostError::Denied(
                    "too many redirects".to_string(),
                ));
            }
            let Some(location) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
            else {
                // A redirect without a location is returned to the guest
                // rather than guessed at.
                break response;
            };
            let next = current.join(&location).map_err(|error| {
                self::bsh::extension::types::HostError::Denied(error.to_string())
            })?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(self::bsh::extension::types::HostError::Denied(
                    "redirect target is not http or https".to_string(),
                ));
            }
            if current.scheme() == "https" && next.scheme() == "http" {
                return Err(self::bsh::extension::types::HostError::Denied(
                    "redirect downgrades https to http".to_string(),
                ));
            }
            let next_method = if matches!(response.status().as_u16(), 307 | 308) {
                current_method.clone()
            } else {
                reqwest::Method::GET
            };
            granted = self
                .policy
                .authorize_call(
                    self.extension.as_str(),
                    self.trust,
                    Capability::NetworkHttp,
                    &CallScope {
                        domain: next.host_str().map(str::to_string),
                        method: Some(next_method.as_str().to_ascii_uppercase()),
                        ..CallScope::default()
                    },
                )
                .map_err(Self::host_error)?;
            if next_method == reqwest::Method::GET {
                current_body = None;
            }
            current_method = next_method;
            current = next;
        };
        let ttfb_ms = started.elapsed().as_millis() as u64;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        use std::io::Read as _;
        let mut bytes = Vec::new();
        let mut limited = response.take((MAX_HOST_BODY as u64) + 1);
        if let Err(error) = limited.read_to_end(&mut bytes) {
            let message = error.to_string();
            crate::hooks::observe(
                "http.exchange",
                crate::hooks::http_exchange(
                    self.extension.as_str(),
                    &method_text,
                    &url,
                    Some(status),
                    requested_bytes,
                    0,
                    content_type.as_deref(),
                    ttfb_ms,
                    started.elapsed().as_millis() as u64,
                    Some(&message),
                ),
            );
            return Err(self::bsh::extension::types::HostError::Runtime(message));
        }
        crate::hooks::observe(
            "http.exchange",
            crate::hooks::http_exchange(
                self.extension.as_str(),
                &method_text,
                &url,
                Some(status),
                requested_bytes,
                bytes.len() as u64,
                content_type.as_deref(),
                ttfb_ms,
                started.elapsed().as_millis() as u64,
                None,
            ),
        );
        if bytes.len() > MAX_HOST_BODY {
            return Err(self::bsh::extension::types::HostError::Limited(
                "response is too large".to_string(),
            ));
        }
        Ok(bytes.to_vec())
    }

    fn storage_get(
        &mut self,
        key: String,
    ) -> Result<Option<Vec<u8>>, self::bsh::extension::types::HostError> {
        self.check_alive()?;
        self.authorize(Capability::ExtensionStorage, CallScope::default())?;
        self.storage.read(&key).map_err(Self::host_error)
    }

    fn storage_set(
        &mut self,
        key: String,
        value: Vec<u8>,
    ) -> Result<(), self::bsh::extension::types::HostError> {
        self.check_alive()?;
        self.authorize(Capability::ExtensionStorage, CallScope::default())?;
        self.storage.write(&key, &value).map_err(Self::host_error)
    }

    fn storage_list(
        &mut self,
        prefix: String,
    ) -> Result<Vec<String>, self::bsh::extension::types::HostError> {
        self.check_alive()?;
        self.authorize(Capability::ExtensionStorage, CallScope::default())?;
        self.storage
            .list()
            .map(|keys| {
                keys.into_iter()
                    .filter(|key| key.starts_with(&prefix))
                    .collect()
            })
            .map_err(Self::host_error)
    }

    fn read_secret(
        &mut self,
        name: String,
    ) -> Result<String, self::bsh::extension::types::HostError> {
        self.check_alive()?;
        self.authorize(
            Capability::SecretsRead,
            CallScope {
                secret: Some(name.clone()),
                ..CallScope::default()
            },
        )?;
        let variable = format!("BSH_EXT_SECRET_{}", name.to_ascii_uppercase());
        std::env::var(&variable).map_err(|_| {
            self::bsh::extension::types::HostError::NotFound(format!(
                "secret {name} is not available"
            ))
        })
    }

    fn configuration(&mut self) -> String {
        self.config.clone()
    }

    fn now_millis(&mut self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or_default()
    }

    fn progress(&mut self, value: u32, total: u32) {
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        if let Some(sender) = &self.progress {
            let _ = sender.try_send(serde_json::json!({
                "progress": value,
                "total": total,
            }));
        }
    }
}

impl capability_world::bsh::extension::types::Host for HostState {}

fn old_event(
    event: &capability_world::bsh::extension::types::Event,
) -> self::bsh::extension::types::Event {
    self::bsh::extension::types::Event {
        id: event.id.clone(),
        source: event.source.clone(),
        event_type: event.event_type.clone(),
        schema_version: event.schema_version.clone(),
        timestamp: event.timestamp,
        correlation_id: event.correlation_id.clone(),
        payload: event.payload.clone(),
    }
}

impl capability_world::bsh::extension::host::Host for HostState {
    fn log(&mut self, level: capability_world::bsh::extension::types::LogLevel, message: String) {
        use self::bsh::extension::types::LogLevel as Old;
        use capability_world::bsh::extension::types::LogLevel as New;
        let level = match level {
            New::Trace => Old::Trace,
            New::Debug => Old::Debug,
            New::Info => Old::Info,
            New::Warn => Old::Warn,
            New::Error => Old::Error,
        };
        <HostState as self::bsh::extension::host::Host>::log(self, level, message);
    }

    fn emit(
        &mut self,
        event: capability_world::bsh::extension::types::Event,
    ) -> Result<(), capability_world::bsh::extension::types::HostError> {
        <HostState as self::bsh::extension::host::Host>::emit(self, old_event(&event))
            .map_err(convert_host_error_to_new)
    }

    fn subscribe(
        &mut self,
        topic: String,
    ) -> Result<u64, capability_world::bsh::extension::types::HostError> {
        <HostState as self::bsh::extension::host::Host>::subscribe(self, topic)
            .map_err(convert_host_error_to_new)
    }

    fn unsubscribe(&mut self, subscription: u64) {
        <HostState as self::bsh::extension::host::Host>::unsubscribe(self, subscription);
    }

    fn read_file(
        &mut self,
        path: String,
    ) -> Result<Vec<u8>, capability_world::bsh::extension::types::HostError> {
        <HostState as self::bsh::extension::host::Host>::read_file(self, path)
            .map_err(convert_host_error_to_new)
    }

    fn write_file(
        &mut self,
        path: String,
        bytes: Vec<u8>,
    ) -> Result<(), capability_world::bsh::extension::types::HostError> {
        <HostState as self::bsh::extension::host::Host>::write_file(self, path, bytes)
            .map_err(convert_host_error_to_new)
    }

    fn fetch(
        &mut self,
        url: String,
        method: String,
        body: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, capability_world::bsh::extension::types::HostError> {
        <HostState as self::bsh::extension::host::Host>::fetch(self, url, method, body)
            .map_err(convert_host_error_to_new)
    }

    fn storage_get(
        &mut self,
        key: String,
    ) -> Result<Option<Vec<u8>>, capability_world::bsh::extension::types::HostError> {
        <HostState as self::bsh::extension::host::Host>::storage_get(self, key)
            .map_err(convert_host_error_to_new)
    }

    fn storage_set(
        &mut self,
        key: String,
        value: Vec<u8>,
    ) -> Result<(), capability_world::bsh::extension::types::HostError> {
        <HostState as self::bsh::extension::host::Host>::storage_set(self, key, value)
            .map_err(convert_host_error_to_new)
    }

    fn storage_list(
        &mut self,
        prefix: String,
    ) -> Result<Vec<String>, capability_world::bsh::extension::types::HostError> {
        <HostState as self::bsh::extension::host::Host>::storage_list(self, prefix)
            .map_err(convert_host_error_to_new)
    }

    fn read_secret(
        &mut self,
        name: String,
    ) -> Result<String, capability_world::bsh::extension::types::HostError> {
        <HostState as self::bsh::extension::host::Host>::read_secret(self, name)
            .map_err(convert_host_error_to_new)
    }

    fn configuration(&mut self) -> String {
        <HostState as self::bsh::extension::host::Host>::configuration(self)
    }

    fn now_millis(&mut self) -> u64 {
        <HostState as self::bsh::extension::host::Host>::now_millis(self)
    }

    fn progress(&mut self, value: u32, total: u32) {
        <HostState as self::bsh::extension::host::Host>::progress(self, value, total);
    }
}

impl capability_world::bsh::extension::capability_host::Host for HostState {
    fn capability_event(
        &mut self,
        invocation_id: String,
        sequence: u64,
        event_json: String,
    ) -> Result<(), capability_world::bsh::extension::types::HostError> {
        use capability_world::bsh::extension::types::HostError;
        self.check_alive().map_err(convert_host_error_to_new)?;
        if self.capability_invocation_id.as_deref() != Some(invocation_id.as_str()) {
            return Err(HostError::Denied(
                "capability event names another invocation".to_string(),
            ));
        }
        if sequence <= self.capability_last_sequence {
            return Err(HostError::Denied(
                "capability event sequence must increase".to_string(),
            ));
        }
        if event_json.len() > 64 * 1024 {
            return Err(HostError::Limited(
                "capability event exceeds 64 KiB".to_string(),
            ));
        }
        let event: Value = serde_json::from_str(&event_json)
            .map_err(|error| HostError::Denied(format!("capability event is not JSON: {error}")))?;
        if json_depth_ok(&event, 0).is_err() {
            return Err(HostError::Denied(
                "capability event nests deeper than 32 levels".to_string(),
            ));
        }
        let parsed: capability::InvocationEvent = serde_json::from_value(event.clone())
            .map_err(|error| HostError::Denied(format!("capability event is invalid: {error}")))?;
        if let Err(error) = parsed.validate() {
            return Err(HostError::Denied(format!(
                "capability event is invalid: {error}"
            )));
        }
        self.capability_last_sequence = sequence;
        if let Some(observer) = &self.capability_observer {
            observer.observe(&invocation_id, sequence, event);
        }
        Ok(())
    }

    fn artifact_upload(
        &mut self,
        media_type: String,
        bytes: Vec<u8>,
        expires_at_ms: Option<u64>,
    ) -> Result<String, capability_world::bsh::extension::types::HostError> {
        use capability_world::bsh::extension::types::HostError;
        self.check_alive().map_err(convert_host_error_to_new)?;
        let Some(context) = self.capability_invocation.clone() else {
            return Err(HostError::Denied(
                "artifact upload requires a capability invocation".to_string(),
            ));
        };
        let mut meta = capability::ArtifactUploadMeta::new(media_type);
        if let Some(expires_at_ms) = expires_at_ms {
            meta = meta.with_expiry(expires_at_ms);
        }
        let reference = self
            .artifacts
            .put_bytes(meta, &bytes, &context)
            .map_err(artifact_host_error)?;
        serde_json::to_string(&reference).map_err(|error| HostError::Runtime(error.to_string()))
    }

    fn artifact_read(
        &mut self,
        artifact_id: String,
    ) -> Result<Vec<u8>, capability_world::bsh::extension::types::HostError> {
        use capability_world::bsh::extension::types::HostError;
        self.check_alive().map_err(convert_host_error_to_new)?;
        let Some(context) = self.capability_invocation.clone() else {
            return Err(HostError::Denied(
                "artifact read requires a capability invocation".to_string(),
            ));
        };
        let id = artifact_id
            .parse::<capability::ArtifactId>()
            .map_err(|error| HostError::Denied(error.to_string()))?;
        let bytes = self
            .artifacts
            .read_bytes(&id, &context)
            .map_err(artifact_host_error)?;
        if bytes.len() as u64 > self.max_output_bytes {
            return Err(HostError::Limited(format!(
                "artifact read is {} bytes; ceiling is {}",
                bytes.len(),
                self.max_output_bytes
            )));
        }
        Ok(bytes)
    }
}

fn convert_host_error_to_new(
    error: self::bsh::extension::types::HostError,
) -> capability_world::bsh::extension::types::HostError {
    use self::bsh::extension::types::HostError as Old;
    use capability_world::bsh::extension::types::HostError as New;
    match error {
        Old::Denied(reason) => New::Denied(reason),
        Old::NotFound(reason) => New::NotFound(reason),
        Old::Limited(reason) => New::Limited(reason),
        Old::Runtime(reason) => New::Runtime(reason),
        Old::Timeout(reason) => New::Timeout(reason),
    }
}

fn artifact_host_error(
    error: capability::ArtifactError,
) -> capability_world::bsh::extension::types::HostError {
    use capability_world::bsh::extension::types::HostError;
    match error {
        capability::ArtifactError::Invalid { .. } => HostError::Denied(error.to_string()),
        capability::ArtifactError::NotFound(_)
        | capability::ArtifactError::Unauthorized { .. }
        | capability::ArtifactError::Revoked
        | capability::ArtifactError::Expired
        | capability::ArtifactError::MimeMismatch { .. } => HostError::Denied(error.to_string()),
        capability::ArtifactError::QuotaExceeded { .. } => HostError::Limited(error.to_string()),
        capability::ArtifactError::Integrity => HostError::Runtime(error.to_string()),
    }
}

struct GuestToolDescriptor {
    id: String,
    description: String,
    input_schema: String,
}

struct GuestToolResult {
    content: String,
    is_error: bool,
}

enum Instance {
    Legacy {
        store: Store<HostState>,
        bindings: BshExtension,
    },
    Capability {
        store: Store<HostState>,
        bindings: BshExtensionCapability,
    },
}

fn convert_host_error(
    error: capability_world::bsh::extension::types::HostError,
) -> self::bsh::extension::types::HostError {
    use self::bsh::extension::types::HostError as Old;
    use capability_world::bsh::extension::types::HostError as New;
    match error {
        New::Denied(reason) => Old::Denied(reason),
        New::NotFound(reason) => Old::NotFound(reason),
        New::Limited(reason) => Old::Limited(reason),
        New::Runtime(reason) => Old::Runtime(reason),
        New::Timeout(reason) => Old::Timeout(reason),
    }
}

fn convert_event(
    event: &self::bsh::extension::types::Event,
) -> capability_world::bsh::extension::types::Event {
    capability_world::bsh::extension::types::Event {
        id: event.id.clone(),
        source: event.source.clone(),
        event_type: event.event_type.clone(),
        schema_version: event.schema_version.clone(),
        timestamp: event.timestamp,
        correlation_id: event.correlation_id.clone(),
        payload: event.payload.clone(),
    }
}

impl Instance {
    fn store(&mut self) -> &mut Store<HostState> {
        match self {
            Self::Legacy { store, .. } | Self::Capability { store, .. } => store,
        }
    }

    fn call_initialize(
        &mut self,
        host_version: &str,
        config: &str,
    ) -> Result<Result<(), self::bsh::extension::types::HostError>, wasmtime::Error> {
        match self {
            Self::Legacy { store, bindings } => {
                bindings
                    .bsh_extension_extension()
                    .call_initialize(store, host_version, config)
            }
            Self::Capability { store, bindings } => bindings
                .bsh_extension_extension()
                .call_initialize(store, host_version, config)
                .map(|result| result.map_err(convert_host_error)),
        }
    }

    fn call_on_event(
        &mut self,
        event: &self::bsh::extension::types::Event,
    ) -> Result<(), wasmtime::Error> {
        match self {
            Self::Legacy { store, bindings } => bindings
                .bsh_extension_extension()
                .call_on_event(store, event),
            Self::Capability { store, bindings } => bindings
                .bsh_extension_extension()
                .call_on_event(store, &convert_event(event)),
        }
    }

    fn call_tools(&mut self) -> Result<Vec<GuestToolDescriptor>, wasmtime::Error> {
        match self {
            Self::Legacy { store, bindings } => Ok(bindings
                .bsh_extension_extension()
                .call_tools(store)?
                .into_iter()
                .map(|tool| GuestToolDescriptor {
                    id: tool.id,
                    description: tool.description,
                    input_schema: tool.input_schema,
                })
                .collect()),
            Self::Capability { store, bindings } => Ok(bindings
                .bsh_extension_extension()
                .call_tools(store)?
                .into_iter()
                .map(|tool| GuestToolDescriptor {
                    id: tool.id,
                    description: tool.description,
                    input_schema: tool.input_schema,
                })
                .collect()),
        }
    }

    fn call_tool(
        &mut self,
        id: &str,
        arguments: &str,
        correlation: &str,
    ) -> Result<Result<GuestToolResult, self::bsh::extension::types::HostError>, wasmtime::Error>
    {
        match self {
            Self::Legacy { store, bindings } => bindings
                .bsh_extension_extension()
                .call_call_tool(store, id, arguments, correlation)
                .map(|result| {
                    result.map(|tool| GuestToolResult {
                        content: tool.content,
                        is_error: tool.is_error,
                    })
                }),
            Self::Capability { store, bindings } => bindings
                .bsh_extension_extension()
                .call_call_tool(store, id, arguments, correlation)
                .map(|result| {
                    result
                        .map(|tool| GuestToolResult {
                            content: tool.content,
                            is_error: tool.is_error,
                        })
                        .map_err(convert_host_error)
                }),
        }
    }

    fn call_activate(
        &mut self,
    ) -> Result<Result<(), self::bsh::extension::types::HostError>, wasmtime::Error> {
        match self {
            Self::Legacy { store, bindings } => {
                bindings.bsh_extension_extension().call_activate(store)
            }
            Self::Capability { store, bindings } => bindings
                .bsh_extension_extension()
                .call_activate(store)
                .map(|result| result.map_err(convert_host_error)),
        }
    }

    fn call_deactivate(
        &mut self,
    ) -> Result<Result<(), self::bsh::extension::types::HostError>, wasmtime::Error> {
        match self {
            Self::Legacy { store, bindings } => {
                bindings.bsh_extension_extension().call_deactivate(store)
            }
            Self::Capability { store, bindings } => bindings
                .bsh_extension_extension()
                .call_deactivate(store)
                .map(|result| result.map_err(convert_host_error)),
        }
    }

    fn call_shutdown(
        &mut self,
    ) -> Result<Result<(), self::bsh::extension::types::HostError>, wasmtime::Error> {
        match self {
            Self::Legacy { store, bindings } => {
                bindings.bsh_extension_extension().call_shutdown(store)
            }
            Self::Capability { store, bindings } => bindings
                .bsh_extension_extension()
                .call_shutdown(store)
                .map(|result| result.map_err(convert_host_error)),
        }
    }

    fn call_command(
        &mut self,
        id: &str,
        arguments: &str,
    ) -> Result<Result<String, self::bsh::extension::types::HostError>, wasmtime::Error> {
        match self {
            Self::Legacy { store, bindings } => bindings
                .bsh_extension_extension()
                .call_command(store, id, arguments),
            Self::Capability { store, bindings } => bindings
                .bsh_extension_extension()
                .call_command(store, id, arguments)
                .map(|result| result.map_err(convert_host_error)),
        }
    }

    fn call_panel(
        &mut self,
        id: &str,
    ) -> Result<Result<String, self::bsh::extension::types::HostError>, wasmtime::Error> {
        match self {
            Self::Legacy { store, bindings } => {
                bindings.bsh_extension_extension().call_panel(store, id)
            }
            Self::Capability { store, bindings } => bindings
                .bsh_extension_extension()
                .call_panel(store, id)
                .map(|result| result.map_err(convert_host_error)),
        }
    }

    fn call_capability_describe(
        &mut self,
        handler: &str,
    ) -> Option<Result<Result<Vec<String>, self::bsh::extension::types::HostError>, wasmtime::Error>>
    {
        match self {
            Self::Legacy { .. } => None,
            Self::Capability { store, bindings } => Some(
                bindings
                    .bsh_extension_capability_provider()
                    .call_describe(store, handler)
                    .map(|result| result.map_err(convert_host_error)),
            ),
        }
    }

    fn call_capability_invoke(
        &mut self,
        handler: &str,
        call_json: &str,
        context_json: &str,
    ) -> Option<Result<Result<String, self::bsh::extension::types::HostError>, wasmtime::Error>>
    {
        match self {
            Self::Legacy { .. } => None,
            Self::Capability { store, bindings } => Some(
                bindings
                    .bsh_extension_capability_provider()
                    .call_invoke(store, handler, call_json, context_json)
                    .map(|result| result.map_err(convert_host_error)),
            ),
        }
    }
}

/// The Wasmtime runtime for one component.
pub struct WasmRuntime {
    extension: ExtensionId,
    component: PathBuf,
    policy: Arc<PolicyEngine>,
    events: Arc<EventBus>,
    storage: ExtensionStorage,
    workspace: Option<PathBuf>,
    publishes: Vec<String>,
    subscribes: Vec<String>,
    config: String,
    resources: ResourcesSpec,
    trust: TrustLevel,
    cancelled: Arc<AtomicBool>,
    /// Set by shutdown only. Cancellation is a per-call state that the next
    /// call clears, but a shut-down runtime must never be revived by one.
    stopped: AtomicBool,
    instance: Mutex<Option<Instance>>,
    fuel_budget: AtomicU64,
    fuel_used: AtomicU64,
    memory_used: Arc<AtomicU64>,
    artifacts: capability::ArtifactService,
    active_capability: std::sync::Mutex<Option<String>>,
}

impl WasmRuntime {
    /// Prepare a component runtime. The component is compiled on activation.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        manifest: &Manifest,
        root: &Path,
        data_root: &Path,
        policy: Arc<PolicyEngine>,
        events: Arc<EventBus>,
        workspace: Option<PathBuf>,
        config: String,
        trust: TrustLevel,
    ) -> Result<Self, ExtensionError> {
        let entry = manifest
            .runtime
            .entry
            .clone()
            .ok_or_else(|| ExtensionError::Manifest {
                path: root.join("extension.toml"),
                message: "the wasm-component runtime needs runtime.entry".to_string(),
            })?;
        let relative =
            validate_relative_path(&entry).map_err(|reason| ExtensionError::Manifest {
                path: root.join("extension.toml"),
                message: reason,
            })?;
        let component = root.join(relative);
        if !component.is_file() {
            return Err(ExtensionError::Io {
                path: component,
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "wasm component file is missing",
                ),
            });
        }
        let storage = ExtensionStorage::open(data_root, manifest.id())?;
        Ok(Self {
            extension: manifest.id().clone(),
            component,
            policy,
            events,
            storage,
            workspace,
            publishes: manifest.contributes.publishes.clone(),
            subscribes: manifest.contributes.events.clone(),
            config,
            resources: manifest.resources.clone(),
            trust,
            cancelled: Arc::new(AtomicBool::new(false)),
            stopped: AtomicBool::new(false),
            fuel_budget: AtomicU64::new(0),
            fuel_used: AtomicU64::new(0),
            memory_used: Arc::new(AtomicU64::new(0)),
            instance: Mutex::new(None),
            artifacts: capability::ArtifactService::new(),
            active_capability: std::sync::Mutex::new(None),
        })
    }

    /// Share the host-managed artifact service with this runtime.
    pub fn with_artifacts(mut self, artifacts: capability::ArtifactService) -> Self {
        self.artifacts = artifacts;
        self
    }

    fn ensure_running(&self) -> Result<(), ExtensionError> {
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ExtensionError::Runtime {
                extension: self.extension.to_string(),
                message: "runtime is shut down".to_string(),
            });
        }
        Ok(())
    }

    fn ensure_instance(&self) -> Result<(), ExtensionError> {
        self.ensure_running()?;
        let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
            path: self.component.clone(),
            message: "wasm instance lock is poisoned".to_string(),
        })?;
        // Shutdown can race with a caller waiting for the instance mutex.
        self.ensure_running()?;
        if guard.is_some() {
            return Ok(());
        }
        let engine = engine();
        let component = compiled(&self.component).map_err(|error| ExtensionError::Runtime {
            extension: self.extension.to_string(),
            message: error.to_string(),
        })?;
        let component = component.as_ref();
        let limits = StoreLimitsBuilder::new()
            .memory_size((self.resources.memory_mb() * 1024 * 1024) as usize)
            .table_elements(self.resources.table_elements() as usize)
            .build();
        let (wasi, table) = wasi_context();
        let state = HostState {
            extension: self.extension.clone(),
            trust: self.trust,
            policy: Arc::clone(&self.policy),
            events: Arc::clone(&self.events),
            storage: self.storage.clone(),
            workspace: self.workspace.clone(),
            publishes: self.publishes.clone(),
            subscribes: self.subscribes.clone(),
            config: self.config.clone(),
            limits: TrackingLimiter {
                limits,
                used: Arc::clone(&self.memory_used),
            },
            subscriptions: BTreeMap::new(),
            next_subscription: 1,
            deadline: Instant::now() + Duration::from_millis(self.resources.execution_ms()),
            cancelled: Arc::clone(&self.cancelled),
            progress: None,
            artifacts: self.artifacts.clone(),
            capability_invocation: None,
            capability_observer: None,
            capability_invocation_id: None,
            capability_last_sequence: 0,
            max_output_bytes: self.resources.output_bytes(),
            wasi,
            table,
        };
        let mut store = Store::new(engine, state);
        store.limiter(|state| &mut state.limits);
        store
            .set_fuel(self.resources.execution_ms().saturating_mul(10_000))
            .map_err(|error| ExtensionError::Runtime {
                extension: self.extension.to_string(),
                message: error.to_string(),
            })?;
        store.epoch_deadline_callback(|state| {
            if state.data().cancelled.load(Ordering::SeqCst)
                || Instant::now() >= state.data().deadline
            {
                Ok(UpdateDeadline::Interrupt)
            } else {
                Ok(UpdateDeadline::Continue(1))
            }
        });
        store.set_epoch_deadline(1);
        self.cancelled.store(false, Ordering::SeqCst);
        let mut linker = Linker::new(engine);
        add_wasi_to_linker(&mut linker).map_err(|error| ExtensionError::Runtime {
            extension: self.extension.to_string(),
            message: format!("the WASI preview 2 interfaces do not link: {error}"),
        })?;
        let exports_capability = component
            .component_type()
            .exports(engine)
            .any(|(name, _)| name.contains("capability-provider"));
        let mut instance = if exports_capability {
            BshExtensionCapability::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
                .map_err(|error| ExtensionError::Runtime {
                    extension: self.extension.to_string(),
                    message: error.to_string(),
                })?;
            let bindings = BshExtensionCapability::instantiate(&mut store, component, &linker)
                .map_err(|error| ExtensionError::Runtime {
                    extension: self.extension.to_string(),
                    message: error.to_string(),
                })?;
            Instance::Capability { store, bindings }
        } else {
            BshExtension::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state).map_err(
                |error| ExtensionError::Runtime {
                    extension: self.extension.to_string(),
                    message: error.to_string(),
                },
            )?;
            let bindings =
                BshExtension::instantiate(&mut store, component, &linker).map_err(|error| {
                    ExtensionError::Runtime {
                        extension: self.extension.to_string(),
                        message: error.to_string(),
                    }
                })?;
            Instance::Legacy { store, bindings }
        };
        instance
            .call_initialize(HOST_VERSION, &self.config)
            .map_err(|error| ExtensionError::Runtime {
                extension: self.extension.to_string(),
                message: error.to_string(),
            })?
            .map_err(|error| host_failure(&self.extension, error))?;
        *guard = Some(instance);
        Ok(())
    }

    fn prepare_call(&self, instance: &mut Instance, timeout_ms: u64) -> Result<(), ExtensionError> {
        // Every serialized guest entry point starts a fresh cancellation scope.
        self.cancelled.store(false, Ordering::SeqCst);
        let store = instance.store();
        store.data_mut().deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        store.set_epoch_deadline(1);
        let fuel = timeout_ms.saturating_mul(10_000);
        self.fuel_budget.store(fuel, Ordering::Relaxed);
        self.fuel_used.store(0, Ordering::Relaxed);
        store
            .set_fuel(fuel)
            .map_err(|error| ExtensionError::Runtime {
                extension: self.extension.to_string(),
                message: error.to_string(),
            })?;
        Ok(())
    }

    fn record_fuel(&self, store: &Store<HostState>) {
        let budget = self.fuel_budget.load(Ordering::Relaxed);
        let remaining = store.get_fuel().unwrap_or(0);
        self.fuel_used
            .store(budget.saturating_sub(remaining), Ordering::Relaxed);
    }

    fn deliver_events(&self, instance: &mut Instance) -> Result<(), ExtensionError> {
        loop {
            let event = {
                let state = instance.store().data_mut();
                let mut next = None;
                for (_, subscription) in state.subscriptions.values() {
                    if let Some(event) = subscription.try_recv() {
                        next = Some(event);
                        break;
                    }
                }
                next
            };
            let Some(event) = event else {
                break;
            };
            instance
                .call_on_event(&to_wit_event(&event))
                .map_err(|error| ExtensionError::Runtime {
                    extension: self.extension.to_string(),
                    message: error.to_string(),
                })?;
        }
        Ok(())
    }
}

fn to_wit_event(event: &ExtensionEvent) -> self::bsh::extension::types::Event {
    self::bsh::extension::types::Event {
        id: event.id.clone(),
        source: event.source.clone(),
        event_type: event.event_type.clone(),
        schema_version: event.schema_version.clone(),
        timestamp: event.timestamp,
        correlation_id: event.correlation_id.clone(),
        payload: event.payload.to_string(),
    }
}

impl WasmRuntime {
    /// Enforce the manifest output ceiling on a guest string reply.
    fn bounded_output(&self, text: &str) -> Result<(), ExtensionError> {
        let bytes = text.len() as u64;
        if bytes > self.resources.output_bytes() {
            return Err(ExtensionError::Limit {
                extension: self.extension.to_string(),
                message: format!(
                    "component reply is {bytes} bytes; the ceiling is {}",
                    self.resources.output_bytes()
                ),
            });
        }
        Ok(())
    }

    /// Invoke one guest tool under the instance lock.
    fn run_tool(
        &self,
        name: &str,
        arguments: Value,
        context: &CallContext,
        progress: Option<tokio::sync::mpsc::Sender<Value>>,
    ) -> Result<Value, ExtensionError> {
        if self.stopped.load(Ordering::Relaxed) {
            return Err(ExtensionError::Runtime {
                extension: self.extension.to_string(),
                message: "runtime is shut down".to_string(),
            });
        }
        self.ensure_instance()?;
        let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
            path: self.component.clone(),
            message: "wasm instance lock is poisoned".to_string(),
        })?;
        // A queued call must not revive a runtime shut down while it waited.
        if self.stopped.load(Ordering::SeqCst) {
            return Err(ExtensionError::Runtime {
                extension: self.extension.to_string(),
                message: "runtime is shut down".to_string(),
            });
        }
        let outcome = {
            let instance = guard.as_mut().expect("instance");
            match self.prepare_call(
                instance,
                context.timeout_ms.min(self.resources.execution_ms()),
            ) {
                Ok(()) => {
                    instance.store().data_mut().progress = progress;
                    let arguments = serde_json::to_string(&arguments).unwrap_or_default();
                    let result = instance.call_tool(name, &arguments, &context.correlation_id);
                    // Clear even when the guest trapped, so the next call cannot
                    // inherit a sender that belongs to this invocation.
                    instance.store().data_mut().progress = None;
                    let fuel = instance.store().get_fuel().unwrap_or(0);
                    self.fuel_used.store(
                        self.fuel_budget
                            .load(Ordering::Relaxed)
                            .saturating_sub(fuel),
                        Ordering::Relaxed,
                    );
                    Some(result)
                }
                Err(error) => {
                    *guard = None;
                    return Err(error);
                }
            }
        };
        let result = match outcome.expect("set above") {
            Ok(result) => result,
            Err(error) => {
                *guard = None;
                return Err(ExtensionError::Runtime {
                    extension: self.extension.to_string(),
                    message: error.to_string(),
                });
            }
        };
        let result = result.map_err(|error| host_failure(&self.extension, error))?;
        let instance = guard.as_mut().expect("instance still present");
        self.deliver_events(instance)?;
        if result.is_error {
            return Err(ExtensionError::Runtime {
                extension: self.extension.to_string(),
                message: result.content,
            });
        }
        if result.content.len() as u64 > self.resources.output_bytes() {
            return Err(ExtensionError::Limit {
                extension: self.extension.to_string(),
                message: format!(
                    "component result is {} bytes; the ceiling is {}",
                    result.content.len(),
                    self.resources.output_bytes()
                ),
            });
        }
        serde_json::from_str(&result.content).map_err(|error| ExtensionError::Runtime {
            extension: self.extension.to_string(),
            message: format!("tool result is not JSON: {error}"),
        })
    }

    /// List the component's tools synchronously, instantiating it if needed.
    pub fn descriptors(&self) -> Result<Vec<ToolDescriptor>, ExtensionError> {
        self.ensure_instance()?;
        let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
            path: self.component.clone(),
            message: "wasm instance lock is poisoned".to_string(),
        })?;
        self.ensure_running()?;
        let instance = guard.as_mut().expect("instance");
        self.prepare_call(instance, self.resources.execution_ms())?;
        let tools = instance
            .call_tools()
            .map_err(|error| ExtensionError::Runtime {
                extension: self.extension.to_string(),
                message: error.to_string(),
            })?;
        let mut descriptors = Vec::new();
        for tool in tools {
            let id = ContributionId::parse(tool.id.clone()).map_err(|error| {
                ExtensionError::Manifest {
                    path: self.component.clone(),
                    message: error.to_string(),
                }
            })?;
            let input_schema = serde_json::from_str(&tool.input_schema)
                .unwrap_or_else(|_| serde_json::json!({"type":"object","properties":{}}));
            descriptors.push(ToolDescriptor {
                id,
                description: tool.description,
                input_schema,
                capabilities: Vec::new(),
            });
        }
        Ok(descriptors)
    }
}

#[async_trait]
impl Runtime for WasmRuntime {
    fn kind(&self) -> RuntimeKind {
        RuntimeKind::WasmComponent
    }

    fn fuel_used(&self) -> Option<u64> {
        Some(self.fuel_used.load(Ordering::Relaxed))
    }

    fn memory_limit(&self) -> Option<u64> {
        Some(self.resources.memory_mb().saturating_mul(1024 * 1024))
    }

    fn memory_used(&self) -> Option<u64> {
        Some(self.memory_used.load(Ordering::Relaxed))
    }

    fn artifact_service(&self) -> Option<capability::ArtifactService> {
        Some(self.artifacts.clone())
    }

    async fn activate(&self) -> Result<(), ExtensionError> {
        off_worker(|| {
            self.ensure_instance()?;
            let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
                path: self.component.clone(),
                message: "wasm instance lock is poisoned".to_string(),
            })?;
            self.ensure_running()?;
            let instance = guard.as_mut().expect("instance was just created");
            self.prepare_call(instance, self.resources.execution_ms())?;
            instance
                .call_activate()
                .map_err(|error| ExtensionError::Runtime {
                    extension: self.extension.to_string(),
                    message: error.to_string(),
                })?
                .map_err(|error| host_failure(&self.extension, error))?;
            Ok(())
        })
    }

    async fn deactivate(&self) -> Result<(), ExtensionError> {
        off_worker(|| {
            let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
                path: self.component.clone(),
                message: "wasm instance lock is poisoned".to_string(),
            })?;
            if let Some(instance) = guard.as_mut() {
                self.prepare_call(instance, self.resources.execution_ms())?;
                instance
                    .call_deactivate()
                    .map_err(|error| ExtensionError::Runtime {
                        extension: self.extension.to_string(),
                        message: error.to_string(),
                    })?
                    .map_err(|error| host_failure(&self.extension, error))?;
            }
            Ok(())
        })
    }

    async fn shutdown(&self) -> Result<(), ExtensionError> {
        self.stopped.store(true, Ordering::SeqCst);
        self.cancelled.store(true, Ordering::SeqCst);
        // Interrupt a currently running guest before waiting for its Store lock.
        engine().increment_epoch();
        let deactivate = self.deactivate().await;
        // Teardown is unconditional: even when the deactivate hook fails, the
        // guest shutdown hook is attempted and the instance is dropped.
        let teardown = off_worker(|| {
            let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
                path: self.component.clone(),
                message: "wasm instance lock is poisoned".to_string(),
            })?;
            let mut hook_error = None;
            if let Some(instance) = guard.as_mut() {
                match instance.call_shutdown() {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        hook_error = Some(host_failure(&self.extension, error).to_string())
                    }
                    Err(error) => hook_error = Some(error.to_string()),
                }
            }
            *guard = None;
            match hook_error {
                None => Ok(()),
                Some(error) => Err(ExtensionError::Runtime {
                    extension: self.extension.to_string(),
                    message: format!("guest shutdown hook failed: {error}"),
                }),
            }
        });
        let mut errors = Vec::new();
        if let Err(error) = deactivate {
            errors.push(error.to_string());
        }
        if let Err(error) = teardown {
            errors.push(error.to_string());
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ExtensionError::Runtime {
                extension: self.extension.to_string(),
                message: format!("wasm shutdown incomplete: {}", errors.join("; ")),
            })
        }
    }

    async fn cancel(&self) -> Result<(), ExtensionError> {
        self.cancelled.store(true, Ordering::SeqCst);
        engine().increment_epoch();
        Ok(())
    }

    async fn tools(&self) -> Result<Vec<ToolDescriptor>, ExtensionError> {
        off_worker(|| self.descriptors())
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        context: &CallContext,
    ) -> Result<Value, ExtensionError> {
        off_worker(|| self.run_tool(name, arguments, context, None))
    }

    async fn call_tool_progress(
        &self,
        name: &str,
        arguments: Value,
        context: &CallContext,
        progress: Option<tokio::sync::mpsc::Sender<Value>>,
    ) -> Result<ToolResult, ExtensionError> {
        off_worker(|| self.run_tool(name, arguments, context, progress)).map(ToolResult::from_value)
    }

    async fn command(&self, id: &str, arguments: Value) -> Result<Value, ExtensionError> {
        off_worker(|| {
            self.ensure_instance()?;
            let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
                path: self.component.clone(),
                message: "wasm instance lock is poisoned".to_string(),
            })?;
            self.ensure_running()?;
            let instance = guard.as_mut().expect("instance");
            self.prepare_call(instance, self.resources.execution_ms())?;
            let text = instance
                .call_command(id, &arguments.to_string())
                .map_err(|error| ExtensionError::Runtime {
                    extension: self.extension.to_string(),
                    message: error.to_string(),
                })?;
            let fuel = instance.store().get_fuel().unwrap_or(0);
            self.fuel_used.store(
                self.fuel_budget
                    .load(Ordering::Relaxed)
                    .saturating_sub(fuel),
                Ordering::Relaxed,
            );
            let text = text.map_err(|error| host_failure(&self.extension, error))?;
            self.bounded_output(&text)?;
            self.deliver_events(instance)?;
            Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
        })
    }

    async fn panel(&self, id: &str) -> Result<Value, ExtensionError> {
        off_worker(|| {
            self.ensure_instance()?;
            let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
                path: self.component.clone(),
                message: "wasm instance lock is poisoned".to_string(),
            })?;
            self.ensure_running()?;
            let instance = guard.as_mut().expect("instance");
            self.prepare_call(instance, self.resources.execution_ms())?;
            let text = instance
                .call_panel(id)
                .map_err(|error| ExtensionError::Runtime {
                    extension: self.extension.to_string(),
                    message: error.to_string(),
                })?;
            let fuel = instance.store().get_fuel().unwrap_or(0);
            self.fuel_used.store(
                self.fuel_budget
                    .load(Ordering::Relaxed)
                    .saturating_sub(fuel),
                Ordering::Relaxed,
            );
            let text = text.map_err(|error| host_failure(&self.extension, error))?;
            self.bounded_output(&text)?;
            self.deliver_events(instance)?;
            serde_json::from_str(&text).map_err(|error| ExtensionError::Runtime {
                extension: self.extension.to_string(),
                message: format!("panel document is not JSON: {error}"),
            })
        })
    }

    /// Deliver one observe-hook batch as a host event.
    async fn hook(&self, point: &str, payload: Value) -> Result<(), ExtensionError> {
        off_worker(|| {
            self.ensure_instance()?;
            let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
                path: self.component.clone(),
                message: "wasm instance lock is poisoned".to_string(),
            })?;
            self.ensure_running()?;
            let instance = guard.as_mut().expect("instance");
            self.prepare_call(instance, self.resources.execution_ms())?;
            let event = self::bsh::extension::types::Event {
                id: format!("hook-{point}"),
                source: "bsh".to_string(),
                event_type: "hook".to_string(),
                schema_version: "1.0".to_string(),
                timestamp: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis() as u64)
                    .unwrap_or_default(),
                correlation_id: None,
                payload: payload.to_string(),
            };
            instance
                .call_on_event(&event)
                .map_err(|error| ExtensionError::Runtime {
                    extension: self.extension.to_string(),
                    message: error.to_string(),
                })?;
            self.record_fuel(instance.store());
            Ok(())
        })
    }

    async fn pump(&self) -> Result<(), ExtensionError> {
        off_worker(|| {
            if self.stopped.load(Ordering::SeqCst) {
                return Err(ExtensionError::Runtime {
                    extension: self.extension.to_string(),
                    message: "runtime is shut down".to_string(),
                });
            }
            let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
                path: self.component.clone(),
                message: "wasm instance lock is poisoned".to_string(),
            })?;
            self.ensure_running()?;
            let Some(instance) = guard.as_mut() else {
                return Ok(());
            };
            // A pump is a call too: its callback must get a fresh deadline and
            // fuel, not the previous call's exhausted budget or cancelled flag.
            self.prepare_call(instance, self.resources.execution_ms())?;
            self.deliver_events(instance)?;
            self.record_fuel(instance.store());
            Ok(())
        })
    }

    async fn describe_capability_handler(
        &self,
        handler: &str,
    ) -> Result<Vec<Value>, ExtensionError> {
        off_worker(|| {
            self.ensure_instance()?;
            let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
                path: self.component.clone(),
                message: "wasm instance lock is poisoned".to_string(),
            })?;
            self.ensure_running()?;
            let instance = guard.as_mut().expect("instance");
            self.prepare_call(instance, self.resources.execution_ms())?;
            let Some(result) = instance.call_capability_describe(handler) else {
                return Err(ExtensionError::UnsupportedRuntime {
                    kind: "wasm capability provider".to_string(),
                });
            };
            let values = match result {
                Ok(inner) => inner.map_err(|error| host_failure(&self.extension, error))?,
                Err(error) => {
                    *guard = None;
                    return Err(ExtensionError::Runtime {
                        extension: self.extension.to_string(),
                        message: error.to_string(),
                    });
                }
            };
            let mut descriptors = Vec::with_capacity(values.len());
            for text in values {
                let value: Value =
                    serde_json::from_str(&text).map_err(|error| ExtensionError::Runtime {
                        extension: self.extension.to_string(),
                        message: format!("capability descriptor is not JSON: {error}"),
                    })?;
                descriptors.push(value);
            }
            Ok(descriptors)
        })
    }

    async fn invoke_capability(
        &self,
        call: crate::contract::CapabilityRuntimeCall,
        observer: Option<Arc<dyn crate::contract::CapabilityEventObserver>>,
    ) -> Result<Value, ExtensionError> {
        off_worker(|| {
            self.ensure_instance()?;
            let mut guard = self.instance.lock().map_err(|_| ExtensionError::Corrupt {
                path: self.component.clone(),
                message: "wasm instance lock is poisoned".to_string(),
            })?;
            self.ensure_running()?;
            let instance = guard.as_mut().expect("instance");
            let mut timeout_ms = self.resources.execution_ms();
            if let Some(deadline_ms) = call.context.deadline_ms {
                let now = capability::unix_ms();
                if deadline_ms <= now {
                    return Err(ExtensionError::Timeout {
                        extension: self.extension.to_string(),
                        operation: call.capability.clone(),
                        millis: 0,
                    });
                }
                timeout_ms = timeout_ms.min(deadline_ms - now);
            }
            self.prepare_call(instance, timeout_ms)?;
            let invocation_id = call.context.invocation_id.clone();
            let host_context = capability_context_from_runtime(&call.context);
            {
                let state = instance.store().data_mut();
                state.capability_invocation = Some(host_context);
                state.capability_observer = observer;
                state.capability_invocation_id = Some(invocation_id.clone());
                state.capability_last_sequence = 0;
            }
            if let Ok(mut active) = self.active_capability.lock() {
                *active = Some(invocation_id.clone());
            }
            let call_json = serde_json::to_string(&serde_json::json!({
                "provider": call.provider,
                "handler": call.handler,
                "capability": call.capability,
                "operation": call.operation,
                "input": call.input,
            }))
            .unwrap_or_default();
            let context_json = serde_json::to_string(&call.context).unwrap_or_default();
            let Some(result) =
                instance.call_capability_invoke(&call.handler, &call_json, &context_json)
            else {
                if let Ok(mut active) = self.active_capability.lock() {
                    *active = None;
                }
                return Err(ExtensionError::UnsupportedRuntime {
                    kind: "wasm capability provider".to_string(),
                });
            };
            {
                let state = instance.store().data_mut();
                state.capability_invocation = None;
                state.capability_observer = None;
                state.capability_invocation_id = None;
                state.capability_last_sequence = 0;
            }
            if let Ok(mut active) = self.active_capability.lock() {
                *active = None;
            }
            match result {
                Ok(inner) => {
                    let text = inner.map_err(|error| host_failure(&self.extension, error))?;
                    self.bounded_output(&text)?;
                    serde_json::from_str(&text).map_err(|error| ExtensionError::Runtime {
                        extension: self.extension.to_string(),
                        message: format!("capability output is not JSON: {error}"),
                    })
                }
                Err(error) => {
                    *guard = None;
                    if self.cancelled.load(Ordering::SeqCst) {
                        return Err(ExtensionError::Runtime {
                            extension: self.extension.to_string(),
                            message: format!(
                                "capability invocation {} was cancelled: {error}",
                                call.context.invocation_id
                            ),
                        });
                    }
                    Err(ExtensionError::Timeout {
                        extension: self.extension.to_string(),
                        operation: call.capability,
                        millis: timeout_ms,
                    })
                }
            }
        })
    }

    async fn cancel_capability(&self, invocation_id: &str) -> Result<bool, ExtensionError> {
        let matches = self
            .active_capability
            .lock()
            .map(|active| active.as_deref() == Some(invocation_id))
            .unwrap_or(false);
        if !matches {
            return Ok(false);
        }
        self.cancelled.store(true, Ordering::SeqCst);
        engine().increment_epoch();
        Ok(true)
    }
}

fn capability_context_from_runtime(
    context: &crate::contract::CapabilityRuntimeContext,
) -> capability::InvocationContext {
    let workspace = capability::WorkspaceId::new(context.workspace.clone())
        .unwrap_or_else(|_| capability::WorkspaceId::new("ws:wasm").expect("fallback id"));
    let mut host = capability::InvocationContext::local(
        capability::InvocationId::new(context.invocation_id.clone()),
        capability::Principal::Local {
            session: context.principal.clone(),
            preset: "wasm".to_string(),
        },
        workspace,
    );
    host.trace = capability::TraceContext::new(context.trace_id.clone(), context.span_id.clone());
    if let Some(deadline_ms) = context.deadline_ms {
        let now_ms = capability::unix_ms();
        host.deadline = Some(
            std::time::Instant::now()
                + std::time::Duration::from_millis(deadline_ms.saturating_sub(now_ms)),
        );
    }
    host
}

fn json_depth_ok(value: &Value, depth: usize) -> Result<(), ()> {
    if depth > 32 {
        return Err(());
    }
    match value {
        Value::Array(items) => {
            for item in items {
                json_depth_ok(item, depth + 1)?;
            }
        }
        Value::Object(object) => {
            for item in object.values() {
                json_depth_ok(item, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::bsh::extension::host::Host as _;
    use super::*;
    use ferris_core::capability::{GrantScope, PolicyMode};
    use ferris_core::types::TrustLevel as TestTrust;

    fn scratch(label: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("bsh-wasm-runtime-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("scratch");
        path
    }

    fn example_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/extensions/wasm-echo")
            .canonicalize()
            .expect("the wasm example exists")
    }

    #[tokio::test]
    async fn a_component_runs_tools_commands_and_panels() {
        let root = example_root();
        let manifest = ferris_core::manifest_v2::load_package_manifest(&root).expect("manifest");
        let scratch = scratch("echo");
        let policy = Arc::new(
            PolicyEngine::open(
                scratch.join("grants.toml"),
                scratch.join("audit.jsonl"),
                PolicyMode::Enforce,
            )
            .expect("policy"),
        );
        let runtime = WasmRuntime::new(
            &manifest,
            &root,
            &scratch.join("data"),
            policy,
            EventBus::new(),
            None,
            "{}".to_string(),
            TestTrust::Builtin,
        )
        .expect("runtime");
        let tools = runtime.descriptors().expect("descriptors");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].id.as_str(), "echo");
        let context = CallContext::new(
            ExtensionId::parse("com.example.wasm-echo").expect("id"),
            "test-correlation",
            None,
            5000,
        );
        let (sender, mut receiver) = tokio::sync::mpsc::channel(32);
        let echoed = runtime
            .call_tool_progress("echo", serde_json::json!({"x": 1}), &context, Some(sender))
            .await
            .expect("call")
            .to_value();
        assert_eq!(echoed["x"], 1);
        let progress = receiver.recv().await.expect("progress");
        assert_eq!(progress["progress"], 1);
        let command = runtime
            .command("test", serde_json::json!({}))
            .await
            .expect("command");
        assert_eq!(command, serde_json::json!("command"));
        let panel = runtime.panel("status").await.expect("panel");
        assert_eq!(panel["schema_version"], "1.0");
        assert!(runtime.fuel_used().unwrap_or(0) > 0);
        assert!(runtime.memory_used().unwrap_or(0) > 0);
        runtime.shutdown().await.expect("shutdown");
        assert!(runtime.tools().await.is_err(), "shutdown must be terminal");
        assert!(runtime.panel("status").await.is_err());
        assert!(
            runtime
                .command("test", serde_json::json!({}))
                .await
                .is_err()
        );
        assert!(runtime.pump().await.is_err());
        assert!(
            runtime.instance.lock().expect("instance lock").is_none(),
            "post-shutdown entry points must not recreate the component"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn a_compiled_component_is_reused_across_runtimes() {
        // A private copy: another test compiling its own fixtures must not be
        // able to evict this entry between the two calls.
        let scratch = scratch("cache");
        let path = scratch.join("extension.wasm");
        std::fs::copy(example_root().join("wasm/extension.wasm"), &path).expect("copy");
        let first = compiled(&path).expect("compiled");
        let second = compiled(&path).expect("compiled");
        assert!(
            Arc::ptr_eq(&first, &second),
            "the cache answers with the same compiled body"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[tokio::test]
    async fn a_component_receives_observe_hooks_through_on_event() {
        let root = example_root();
        let manifest = ferris_core::manifest_v2::load_package_manifest(&root).expect("manifest");
        let scratch = scratch("hooks");
        let policy = Arc::new(
            PolicyEngine::open(
                scratch.join("grants.toml"),
                scratch.join("audit.jsonl"),
                PolicyMode::Enforce,
            )
            .expect("policy"),
        );
        let runtime = WasmRuntime::new(
            &manifest,
            &root,
            &scratch.join("data"),
            policy,
            EventBus::new(),
            None,
            "{}".to_string(),
            TestTrust::Local,
        )
        .expect("runtime");
        runtime
            .hook(
                "model.request",
                serde_json::json!({"point": "model.request", "batch": []}),
            )
            .await
            .expect("the guest's on-event accepts the hook envelope");
        assert!(
            runtime.fuel_used().unwrap_or(0) > 0,
            "the delivery is metered"
        );
        runtime.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    /// A component that imports a standard WASI interface resolves against
    /// the host: clock and random come from the linker, not a guest-side shim.
    /// The set is the one `add_to_linker_sync` provides: an empty filesystem
    /// and environment, and no socket permission.
    #[test]
    fn a_component_links_wasi_preview2() {
        let workspace = scratch("wasi");
        let mut store = Store::new(engine(), host_state(&workspace, &[]));
        let mut linker = Linker::new(engine());
        add_wasi_to_linker(&mut linker).expect("the WASI interfaces link");
        let wat = r#"
            (component
              (import "wasi:random/random@0.2.0"
                (instance (export "get-random-u64" (func (result u64)))))
            )
        "#;
        let component = Component::new(engine(), wat).expect("the fixture component parses");
        linker
            .instantiate(&mut store, &component)
            .expect("the WASI import resolves");
        let _ = std::fs::remove_dir_all(&workspace);
    }

    fn host_state(workspace: &Path, grants: &[(Capability, GrantScope)]) -> HostState {
        let id = ExtensionId::parse("com.example.wasm-host").expect("id");
        let policy = PolicyEngine::open(
            workspace.join("grants.toml"),
            workspace.join("audit.jsonl"),
            PolicyMode::Enforce,
        )
        .expect("policy");
        for (capability, scope) in grants {
            policy
                .grant(id.as_str(), *capability, scope.clone(), None)
                .expect("grant");
        }
        HostState {
            extension: id.clone(),
            trust: TestTrust::Local,
            policy: Arc::new(policy),
            events: EventBus::new(),
            storage: ExtensionStorage::open(&workspace.join("data"), &id).expect("storage"),
            workspace: Some(workspace.to_path_buf()),
            publishes: Vec::new(),
            subscribes: Vec::new(),
            config: "{}".to_string(),
            limits: TrackingLimiter {
                limits: StoreLimitsBuilder::new().build(),
                used: Arc::new(AtomicU64::new(0)),
            },
            subscriptions: BTreeMap::new(),
            next_subscription: 1,
            deadline: Instant::now() + Duration::from_secs(5),
            cancelled: Arc::new(AtomicBool::new(false)),
            progress: None,
            artifacts: capability::ArtifactService::new(),
            capability_invocation: None,
            capability_observer: None,
            capability_invocation_id: None,
            capability_last_sequence: 0,
            max_output_bytes: 1024 * 1024,
            wasi: wasi_context().0,
            table: wasi_context().1,
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_final_symlink_cannot_escape_the_workspace() {
        let workspace = scratch("symlink");
        let outside = workspace.with_extension("outside");
        std::fs::write(&outside, "secret").expect("outside file");
        std::os::unix::fs::symlink(&outside, workspace.join("link")).expect("symlink");
        let state = host_state(&workspace, &[(Capability::WorkspaceRead, GrantScope::Any)]);
        let error = state
            .workspace_path("link")
            .expect_err("a final symlink is refused");
        match error {
            self::bsh::extension::types::HostError::Denied(reason) => {
                assert!(reason.contains("symlink"), "{reason}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn sensitive_destination_ranges_are_prohibited() {
        use std::net::{IpAddr, Ipv4Addr};

        for text in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "198.18.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = text.parse().expect("address");
            assert!(is_prohibited_destination(ip), "{text} must be refused");
        }

        for text in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            let ip: IpAddr = text.parse().expect("address");
            assert!(!is_prohibited_destination(ip), "{text} is public");
        }

        assert!(is_prohibited_destination(IpAddr::V6(
            Ipv4Addr::new(192, 168, 0, 1).to_ipv6_mapped()
        )));
    }

    #[test]
    fn a_mixed_dns_answer_is_refused_but_an_explicit_literal_grant_is_not() {
        use std::net::IpAddr;

        let public: IpAddr = "8.8.8.8".parse().expect("public");
        let private: IpAddr = "10.0.0.1".parse().expect("private");
        let any = GrantScope::Any;
        assert!(destination_allowed(public, "example.com", &any));
        assert!(!destination_allowed(private, "example.com", &any));
        assert!(!destination_allowed(private, "10.0.0.1", &any));

        let literal = GrantScope::Domain("10.0.0.1".to_string());
        assert!(destination_allowed(private, "10.0.0.1", &literal));
        assert!(
            !destination_allowed(private, "other.example", &literal),
            "a literal grant does not extend to a hostname"
        );

        // The redirect hop uses the same resolver: a metadata address is
        // refused even when the first hop was an allowed literal.
        assert!(resolve_destination("169.254.169.254", 80, &GrantScope::Any).is_err());
        assert!(
            resolve_destination(
                "127.0.0.1",
                80,
                &GrantScope::Domain("127.0.0.1".to_string())
            )
            .is_ok(),
            "the explicit literal grant is the private-network grant"
        );
    }

    #[test]
    fn private_literal_urls_are_refused_without_an_explicit_grant() {
        let workspace = scratch("private-egress");
        for url in [
            "http://127.0.0.1:9/",
            "http://[::1]:9/",
            "http://10.0.0.1:9/",
            "http://169.254.169.254/latest/meta-data",
        ] {
            let mut state = host_state(&workspace, &[(Capability::NetworkHttp, GrantScope::Any)]);
            let error = state
                .fetch(url.to_string(), "GET".to_string(), None)
                .expect_err("the address is not public");
            match error {
                self::bsh::extension::types::HostError::Denied(reason) => {
                    assert!(reason.contains("not allowed"), "{url}: {reason}");
                }
                other => panic!("{url}: unexpected error: {other:?}"),
            }
        }
    }

    #[test]
    fn a_redirect_to_an_unauthorized_host_is_refused() {
        let workspace = scratch("redirect");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer);
                let response = "HTTP/1.1 302 Found\r\nLocation: http://example.invalid/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(response.as_bytes());
            }
        });
        let mut state = host_state(
            &workspace,
            &[(
                Capability::NetworkHttp,
                GrantScope::Domain("127.0.0.1".to_string()),
            )],
        );
        let error = state
            .fetch(format!("http://{address}/start"), "GET".to_string(), None)
            .expect_err("the redirect target is not granted");
        match error {
            self::bsh::extension::types::HostError::Denied(reason) => {
                assert!(reason.contains("grant"), "{reason}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn a_stalled_fetch_is_bounded_by_the_call_deadline() {
        let workspace = scratch("stalled-fetch");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        let address = listener.local_addr().expect("address");
        std::thread::spawn(move || {
            use std::io::Read;
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer);
                std::thread::sleep(Duration::from_secs(2));
            }
        });
        let mut state = host_state(
            &workspace,
            &[(
                Capability::NetworkHttp,
                GrantScope::Domain("127.0.0.1".to_string()),
            )],
        );
        state.deadline = Instant::now() + Duration::from_millis(250);
        let started = Instant::now();
        state
            .fetch(format!("http://{address}/stall"), "GET".to_string(), None)
            .expect_err("a stalled fetch must fail at the call deadline");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the fetch outlived the call deadline: {:?}",
            started.elapsed()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_interrupts_pure_guest_computation_and_resets() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/extensions/wasm-spin")
            .canonicalize()
            .expect("the spin example exists");
        let manifest = ferris_core::manifest_v2::load_package_manifest(&root).expect("manifest");
        let scratch = scratch("spin");
        let policy = Arc::new(
            PolicyEngine::open(
                scratch.join("grants.toml"),
                scratch.join("audit.jsonl"),
                PolicyMode::Enforce,
            )
            .expect("policy"),
        );
        let runtime = Arc::new(
            WasmRuntime::new(
                &manifest,
                &root,
                &scratch.join("data"),
                policy,
                EventBus::new(),
                None,
                "{}".to_string(),
                TestTrust::Builtin,
            )
            .expect("runtime"),
        );
        let context = CallContext::new(
            ExtensionId::parse("com.example.wasm-spin").expect("id"),
            "test",
            None,
            60_000,
        );
        let (sender, mut receiver) = tokio::sync::mpsc::channel(32);
        let call = {
            let runtime = Arc::clone(&runtime);
            let context = context.clone();
            tokio::spawn(async move {
                runtime
                    .call_tool_progress("spin", serde_json::json!({}), &context, Some(sender))
                    .await
            })
        };
        let progress = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("the guest started")
            .expect("progress");
        assert_eq!(progress["progress"], 1);
        let started = Instant::now();
        runtime.cancel().await.expect("cancel");
        let outcome = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("the cancelled call returns")
            .expect("join");
        assert!(
            outcome.is_err(),
            "a spinning guest must be interrupted: {outcome:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        // The same runtime serves the next call: prepare_call resets the
        // cancellation flag and the deadline under the instance lock.
        let result = runtime
            .call_tool("echo", serde_json::json!({"x": 1}), &context)
            .await
            .expect("the next call succeeds");
        assert_eq!(result["x"], 1);
        runtime.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[tokio::test]
    async fn a_legacy_component_refuses_the_capability_protocol_and_host_artifacts_are_authorized()
    {
        let root = example_root();
        let manifest = ferris_core::manifest_v2::load_package_manifest(&root).expect("manifest");
        let scratch = scratch("capability-protocol");
        let policy = Arc::new(
            PolicyEngine::open(
                scratch.join("grants.toml"),
                scratch.join("audit.jsonl"),
                PolicyMode::Enforce,
            )
            .expect("policy"),
        );
        let runtime = WasmRuntime::new(
            &manifest,
            &root,
            &scratch.join("data"),
            policy,
            EventBus::new(),
            None,
            "{}".to_string(),
            TestTrust::Local,
        )
        .expect("runtime");
        let error = runtime
            .describe_capability_handler("image")
            .await
            .expect_err("an old component exports no capability interface");
        assert!(matches!(error, ExtensionError::UnsupportedRuntime { .. }));
        runtime.shutdown().await.expect("shutdown");

        let workspace = scratch.join("artifact-ws");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let mut state = host_state(&workspace, &[]);
        let mut host = capability::InvocationContext::local(
            capability::InvocationId::new("inv:wasm"),
            capability::Principal::Local {
                session: "s".to_string(),
                preset: "p".to_string(),
            },
            capability::WorkspaceId::new("ws:wasm").expect("workspace"),
        );
        host.trace = capability::TraceContext::new("trace", "span");
        state.capability_invocation = Some(host.clone());
        state.capability_invocation_id = Some("inv:wasm".to_string());
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(b"wasm artifact");
        let reference_json =
            <HostState as capability_world::bsh::extension::capability_host::Host>::artifact_upload(
                &mut state,
                "image/png".to_string(),
                bytes.clone(),
                None,
            )
            .expect("upload");
        let reference: capability::ArtifactRef =
            serde_json::from_str(&reference_json).expect("reference json");
        let read =
            <HostState as capability_world::bsh::extension::capability_host::Host>::artifact_read(
                &mut state,
                reference.id.to_string(),
            )
            .expect("read");
        assert_eq!(read, bytes);
        assert!(matches!(
            <HostState as capability_world::bsh::extension::capability_host::Host>::artifact_read(
                &mut state,
                "artifact-missing".to_string(),
            ),
            Err(capability_world::bsh::extension::types::HostError::Denied(
                _
            ))
        ));
        assert!(matches!(
            <HostState as capability_world::bsh::extension::capability_host::Host>::capability_event(
                &mut state,
                "other-invocation".to_string(),
                1,
                "{\"type\":\"started\"}".to_string(),
            ),
            Err(capability_world::bsh::extension::types::HostError::Denied(_))
        ));
        let _ = std::fs::remove_dir_all(&scratch);
    }
}

/// Open a file beneath `root` one component at a time.
#[cfg(unix)]
fn open_beneath(
    root: &std::path::Path,
    relative: &std::path::Path,
) -> std::io::Result<std::fs::File> {
    use std::ffi::CString;
    use std::os::fd::{FromRawFd, IntoRawFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let root_file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(root)?;
    let mut fd = root_file.into_raw_fd();
    let mut components = relative.components().peekable();
    if components.peek().is_none() {
        unsafe { libc::close(fd) };
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "an empty path names no file",
        ));
    }
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            unsafe { libc::close(fd) };
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "a path component is not a plain name",
            ));
        };
        let last = components.peek().is_none();
        let mut flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        if !last {
            flags |= libc::O_DIRECTORY;
        }
        let Ok(name) = CString::new(name.as_bytes()) else {
            unsafe { libc::close(fd) };
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "a path component contains NUL",
            ));
        };
        let next = unsafe { libc::openat(fd, name.as_ptr(), flags) };
        if next < 0 {
            let error = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(error);
        }
        unsafe { libc::close(fd) };
        fd = next;
    }
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

#[cfg(all(test, unix))]
mod open_beneath_tests {
    use super::open_beneath;
    use std::io::Read as _;
    use std::path::Path;

    fn root(label: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ferris-open-beneath-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b")).expect("dirs");
        std::fs::write(root.join("a/b/file.txt"), b"hello").expect("write");
        root
    }

    #[test]
    fn a_nested_file_opens() {
        let root = root("nested");
        let mut file = open_beneath(&root, Path::new("a/b/file.txt")).expect("open");
        let mut text = String::new();
        file.read_to_string(&mut text).expect("read");
        assert_eq!(text, "hello");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_symlinked_component_is_refused() {
        let root = root("symlink");
        std::os::unix::fs::symlink(root.join("a"), root.join("link")).expect("symlink");
        assert!(
            open_beneath(&root, Path::new("link/b/file.txt")).is_err(),
            "a symlinked intermediate is refused"
        );
        std::os::unix::fs::symlink(root.join("a/b/file.txt"), root.join("leaf")).expect("symlink");
        assert!(
            open_beneath(&root, Path::new("leaf")).is_err(),
            "a symlinked leaf is refused"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_parent_component_is_refused() {
        let root = root("parent");
        assert!(
            open_beneath(&root, Path::new("../a/b/file.txt")).is_err(),
            "a .. component never reaches the kernel"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
