//! Local IPC transport for the Runtime Host (RFC-015).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Semaphore, broadcast, mpsc, watch};

use crate::runtime::authz::Principal;
use crate::runtime::config::RuntimeConfig;
use crate::runtime::contract::{
    ClientFrame, ClientInfo, ClientKind, EventEnvelope, Hello, HostPhase, PROTOCOL_VERSION,
    ProtocolError, ProtocolErrorCode, Request, Response, ResponseFrame, ServerFrame, Welcome,
};
use crate::runtime::endpoint::Endpoint;
use crate::runtime::host::{
    ActivityEvent, ConnectionContext, HostReply, LiveSubscription, RuntimeHost,
};
use crate::runtime::queue::{
    self, CLOSE_GRACE, FrameError, Frames, Liveness, PEER_SILENCE, POLL_MIN, Queue,
};

/// Failures that stop the transport.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// The connection directory cannot be created, read or cleaned.
    #[error("connection directory {path}: {source}")]
    Directory {
        /// Path involved.
        path: String,
        /// OS error.
        #[source]
        source: std::io::Error,
    },
    /// The discovery record cannot be published.
    #[error("cannot publish {path}: {source}")]
    Endpoint {
        /// Path involved.
        path: String,
        /// OS error.
        #[source]
        source: std::io::Error,
    },
    /// The connection directory could not be made, or is not, owner-only.
    #[error("connection directory {path}: {operation} failed: {source}")]
    Permissions {
        /// Path involved.
        path: String,
        /// Which permission step failed.
        operation: &'static str,
        /// OS error.
        #[source]
        source: std::io::Error,
    },
    /// The connection directory is outside the Host's private data directory.
    #[error("connection directory {0} is outside the Host data directory; refusing to serve it")]
    UnsafePath(String),
    /// The data directory itself is unusable.
    #[error("data directory {path}: {source}")]
    DataDir {
        /// Path involved.
        path: String,
        /// OS error.
        #[source]
        source: std::io::Error,
    },
}

/// How long a connection task gets to flush after the Host starts draining.
const DRAIN_FLUSH_GRACE: Duration = Duration::from_millis(200);

/// How often the Host looks for a client's connection file.
const SCAN_INTERVAL: Duration = Duration::from_millis(5);

/// How the connection directory is made owner-only: the real helper, or a
/// test's stand-in that fails.
type Harden = fn(&Path) -> Result<(), ServerError>;

/// The local IPC listener.
pub struct IpcServer {
    host: RuntimeHost,
    /// How many finished connection tasks have been joined, so tests can
    /// observe reaping while the Host serves.
    #[cfg(test)]
    reaped: Arc<std::sync::atomic::AtomicUsize>,
    /// Test seam: when set, the connection directory's permission step is
    /// this function instead, so a failure can be injected.
    #[cfg(test)]
    restrict: Option<Harden>,
}

impl IpcServer {
    /// Build a listener for a Host. The endpoint paths come from its config.
    #[must_use]
    pub fn new(host: RuntimeHost) -> Self {
        Self {
            host,
            #[cfg(test)]
            reaped: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            restrict: None,
        }
    }

    /// Create the connection directory, publish the discovery record and serve
    /// until the Host stops.
    pub async fn serve(self) -> Result<(), ServerError> {
        let config = self.host.config().clone();
        self.ensure_private_paths(&config)?;

        #[cfg(test)]
        let harden = self.restrict.unwrap_or(restrict);
        #[cfg(not(test))]
        let harden = restrict;
        let directory = ConnectionDirectory::create_with(&config.ipc_dir, harden)?;
        publish_endpoint(&self.host, &config)?;
        let phase = self.host.watch_phase();
        let connections = Arc::new(Semaphore::new(config.max_connections));
        let mut attached: HashSet<PathBuf> = HashSet::new();
        #[cfg(test)]
        let mut tasks = ConnectionTasks::new(Arc::clone(&self.reaped));
        #[cfg(not(test))]
        let mut tasks = ConnectionTasks::new();

        log::info!(
            "runtime host {} serving {} at {}",
            self.host.instance_id(),
            self.host.workspace_id(),
            config.ipc_dir.display()
        );

        loop {
            tasks.reap_finished();
            // Waiting for a permit can block behind full connections, so reap
            // finished tasks and notice a stopping Host while waiting.
            let active = !tasks.is_empty();
            let permit = tokio::select! {
                permit = connections.clone().acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => break,
                },
                () = host_stopping(phase.clone()) => break,
                _ = tasks.join_next(), if active => continue,
            };
            let active = !tasks.is_empty();
            let path = tokio::select! {
                path = directory.next(&mut attached) => path?,
                () = host_stopping(phase.clone()) => break,
                _ = tasks.join_next(), if active => continue,
            };
            let host = self.host.clone();
            let max_frame = config.max_frame_bytes;
            let phase = self.host.watch_phase();
            tasks.spawn(async move {
                let _permit = permit;
                // Mapping the file opens and maps it, which is the short
                // blocking work a socket's accept did inside the kernel.
                let queue = match tokio::task::spawn_blocking({
                    let path = path.clone();
                    move || Queue::attach(&path)
                })
                .await
                {
                    Ok(Ok(queue)) => queue,
                    Ok(Err(error)) => {
                        log::warn!("runtime ipc refused {error}");
                        let _ = std::fs::remove_file(&path);
                        return;
                    }
                    Err(error) => {
                        log::warn!("runtime ipc attach failed: {error}");
                        return;
                    }
                };
                let owner = queue.owner();
                if owner != crate::runtime::authz::current_uid() {
                    log::warn!("runtime ipc refused a connection owned by another user ({owner})");
                    return;
                }
                let ctx = host.connection(Principal::local(owner));
                if let Err(error) =
                    serve_connection(host, ctx, HostLink::new(queue), max_frame, phase).await
                {
                    log::debug!("runtime ipc connection ended: {error}");
                }
            });
        }

        // Draining: give every connection a bounded chance to flush its own
        // close frames, then abort the ones still reading.
        tasks.reap_finished();
        let deadline = tokio::time::Instant::now() + DRAIN_FLUSH_GRACE;
        while !tasks.is_empty() && tokio::time::Instant::now() < deadline {
            tokio::select! {
                _ = tasks.join_next() => {}
                () = tokio::time::sleep(Duration::from_millis(10)) => {}
            }
        }
        tasks.abort_all();
        while !tasks.is_empty() {
            tasks.join_next().await;
        }

        remove_endpoint(self.host.instance_id(), &config);
        directory.sweep();
        Ok(())
    }

    fn ensure_private_paths(&self, config: &RuntimeConfig) -> Result<(), ServerError> {
        std::fs::create_dir_all(&config.data_dir).map_err(|source| ServerError::DataDir {
            path: config.data_dir.display().to_string(),
            source,
        })?;
        if !config.ipc_dir_is_private() {
            return Err(ServerError::UnsafePath(
                config.ipc_dir.display().to_string(),
            ));
        }
        Ok(())
    }
}

/// The connection tasks the server is serving, kept in a [`JoinSet`] so a
/// finished connection's handle is reaped instead of accumulating.
struct ConnectionTasks {
    tasks: tokio::task::JoinSet<()>,
    #[cfg(test)]
    reaped: Arc<std::sync::atomic::AtomicUsize>,
}

impl ConnectionTasks {
    #[cfg(test)]
    fn new(reaped: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        Self {
            tasks: tokio::task::JoinSet::new(),
            reaped,
        }
    }

    #[cfg(not(test))]
    fn new() -> Self {
        Self {
            tasks: tokio::task::JoinSet::new(),
        }
    }

    fn spawn(&mut self, task: impl std::future::Future<Output = ()> + Send + 'static) {
        self.tasks.spawn(task);
    }

    fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    /// Join every task that has already finished, without waiting for others.
    fn reap_finished(&mut self) {
        while let Some(result) = self.tasks.try_join_next() {
            self.observe(result);
        }
    }

    /// Wait for one task to finish, returning whether one was joined.
    async fn join_next(&mut self) -> bool {
        match self.tasks.join_next().await {
            Some(result) => {
                self.observe(result);
                true
            }
            None => false,
        }
    }

    fn observe(&mut self, result: Result<(), tokio::task::JoinError>) {
        if let Err(error) = result
            && !error.is_cancelled()
        {
            log::warn!("runtime ipc connection task failed: {error}");
        }
        #[cfg(test)]
        self.reaped
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn abort_all(&mut self) {
        self.tasks.abort_all();
    }
}

/// The directory a Host publishes to and scans for client queues.
struct ConnectionDirectory {
    path: PathBuf,
}

impl ConnectionDirectory {
    /// Create the directory, harden it with `harden` and clear what a killed
    /// Host left in it.
    fn create_with(path: &Path, harden: Harden) -> Result<Self, ServerError> {
        // Remembered so a directory this call created is not left behind when
        // hardening it fails: the Host must not serve it, and nothing else
        // should find it either.
        let existed = path.exists();
        std::fs::create_dir_all(path).map_err(|source| ServerError::Directory {
            path: path.display().to_string(),
            source,
        })?;
        // Owner-only, like the socket it replaces: the file that lands here is
        // the connection's credential.
        if let Err(error) = harden(path) {
            if !existed {
                let _ = std::fs::remove_dir(path);
            }
            return Err(error);
        }
        // The Host instance lock is held, so no other Host serves this
        // directory: every queue in it belongs to a client that is gone.
        clear(path);
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    /// The next connection file no scan has taken yet.
    async fn next(&self, attached: &mut HashSet<PathBuf>) -> Result<PathBuf, ServerError> {
        loop {
            let files = queue::published(&self.path).map_err(|source| ServerError::Directory {
                path: self.path.display().to_string(),
                source,
            })?;
            // `published` sorts, so a name that is gone costs one search and a
            // connection that ended is forgotten instead of accumulating.
            attached.retain(|path| files.binary_search(path).is_ok());
            for file in files {
                if attached.insert(file.clone()) {
                    return Ok(file);
                }
            }
            tokio::time::sleep(SCAN_INTERVAL).await;
        }
    }

    /// Remove whatever a connection left behind, best effort.
    fn sweep(&self) {
        clear(&self.path);
    }
}

/// Remove every queue, and every half-made queue, in `dir` - best effort.
fn clear(dir: &Path) {
    let queues = queue::published(dir).unwrap_or_default();
    let temps = queue::leftovers(dir).unwrap_or_default();
    for path in queues.into_iter().chain(temps) {
        let _ = std::fs::remove_file(path);
    }
}

/// Make the connection directory owner-only; a directory the Host cannot
/// restrict is a directory it refuses to serve (#528).
fn restrict(path: &Path) -> Result<(), ServerError> {
    hostkit::fspriv::private_dir_permissions(path).map_err(|source| ServerError::Permissions {
        path: path.display().to_string(),
        operation: "owner-only permission setup",
        source,
    })
}

/// The Host's end of one connection queue.
struct HostLink {
    queue: Arc<Queue>,
    liveness: Liveness,
    /// How long the next idle wait sleeps, doubling up to [`queue::POLL_MAX`].
    poll: Duration,
}

impl HostLink {
    fn new(queue: Queue) -> Self {
        let liveness = Liveness::new(&queue);
        Self {
            queue: Arc::new(queue),
            liveness,
            poll: POLL_MIN,
        }
    }

    /// Close this end; the client reads end of stream after draining.
    fn close(&self) {
        self.queue.close();
    }

    /// Wait one poll interval, publishing this end's heartbeat on the way.
    async fn idle(&mut self) {
        self.queue.beat();
        tokio::time::sleep(self.poll).await;
        self.poll = (self.poll * 2).min(queue::POLL_MAX);
    }

    /// The next complete frame, or `None` once the client is gone.
    async fn next_frame(
        &mut self,
        frames: &mut Frames,
        limit: usize,
    ) -> Result<Option<Vec<u8>>, FrameError> {
        let mut closed_for = Duration::ZERO;
        loop {
            let gained = frames.fill(&self.queue, limit)?;
            if gained > 0 {
                self.poll = POLL_MIN;
            }
            if let Some(frame) = frames.take() {
                return Ok(Some(frame));
            }
            if self.queue.peer_closed() {
                if closed_for >= CLOSE_GRACE {
                    return if frames.unterminated() {
                        Err(FrameError::Unterminated)
                    } else {
                        Ok(None)
                    };
                }
            } else if self.liveness.stale(&self.queue, PEER_SILENCE) {
                return Err(FrameError::Silent);
            }
            let waiting_since = std::time::Instant::now();
            self.idle().await;
            if self.queue.peer_closed() {
                closed_for += waiting_since.elapsed();
            } else {
                closed_for = Duration::ZERO;
            }
        }
    }

    /// Write one frame whole, waiting for the ring to drain if it is full.
    async fn write_frame(&mut self, frame: &ServerFrame) -> std::io::Result<()> {
        let mut bytes = serde_json::to_vec(frame)
            .map_err(|error| std::io::Error::other(format!("frame cannot be encoded: {error}")))?;
        crate::runtime::host::host_trace(format!("frame {} bytes", bytes.len()));
        // One buffer, one frame: the newline belongs to the frame it ends, so
        // the client's reader cannot mistake a paused writer for a short one.
        bytes.push(b'\n');
        let mut sent = 0;
        while sent < bytes.len() {
            let written = self.queue.write(&bytes[sent..]);
            if written > 0 {
                sent += written;
                self.poll = POLL_MIN;
                continue;
            }
            if self.queue.peer_closed() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "the client closed the connection",
                ));
            }
            if self.liveness.stale(&self.queue, PEER_SILENCE) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the client stopped answering",
                ));
            }
            self.idle().await;
        }
        Ok(())
    }
}

impl Clone for HostLink {
    fn clone(&self) -> Self {
        Self {
            queue: Arc::clone(&self.queue),
            liveness: Liveness::new(&self.queue),
            poll: POLL_MIN,
        }
    }
}

/// One connection: handshake, then request/response plus live subscriptions.
async fn serve_connection(
    host: RuntimeHost,
    ctx: ConnectionContext,
    mut link: HostLink,
    max_frame: usize,
    phase: watch::Receiver<HostPhase>,
) -> Result<(), String> {
    let mut frames = Frames::default();

    // --- handshake ---------------------------------------------------------
    let first = link
        .next_frame(&mut frames, max_frame)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "connection closed before Hello".to_string())?;
    let ClientFrame {
        request_id,
        request,
    } = decode_client_frame(&first)?;
    let Request::Hello(hello) = request else {
        let response = Response::Error(ProtocolError {
            code: ProtocolErrorCode::BadRequest,
            message: "first frame must be a Hello".to_string(),
        });
        let _ = link
            .write_frame(&ServerFrame::Response(ResponseFrame {
                request_id,
                response,
            }))
            .await;
        return Err("handshake refused: first frame was not Hello".to_string());
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        let response = Response::Error(ProtocolError {
            code: ProtocolErrorCode::ProtocolVersion,
            message: format!(
                "client speaks protocol {}, this Host speaks {PROTOCOL_VERSION}",
                hello.protocol_version
            ),
        });
        let _ = link
            .write_frame(&ServerFrame::Response(ResponseFrame {
                request_id,
                response,
            }))
            .await;
        return Err("handshake refused: protocol version".to_string());
    }
    let welcome = Welcome {
        protocol_version: PROTOCOL_VERSION,
        instance_id: host.instance_id(),
        client_instance_id: ctx.client_instance_id,
        principal: ctx.principal.view.clone(),
        workspace_id: host.workspace_id(),
        capabilities: capabilities(),
        max_frame_bytes: max_frame,
        max_image_bytes: crate::runtime::contract::MAX_IMAGE_BYTES,
        max_message_image_bytes: crate::runtime::contract::MAX_MESSAGE_IMAGE_BYTES,
        max_message_images: crate::runtime::contract::MAX_MESSAGE_IMAGES,
    };
    link.write_frame(&ServerFrame::Response(ResponseFrame {
        request_id,
        response: Response::Welcome(welcome),
    }))
    .await
    .map_err(|error| error.to_string())?;
    log::debug!(
        "runtime client {} connected as {} ({})",
        hello.client.name,
        ctx.principal.view.display,
        client_kind(hello.client.kind)
    );

    let (outbound, mut outgoing) = mpsc::channel::<ServerFrame>(32);
    let mut writer_link = link.clone();
    let writer = tokio::spawn(async move {
        while let Some(frame) = outgoing.recv().await {
            if let Err(error) = writer_link.write_frame(&frame).await {
                log::warn!("runtime server writer failed: {error}");
                break;
            }
            log::debug!("runtime server wrote a frame");
        }
    });

    let mut subscriptions: Vec<(u64, tokio::task::JoinHandle<()>)> = Vec::new();
    let mut budget = Budget::new(host.config().requests_per_second);
    loop {
        let next = tokio::select! {
            frame = link.next_frame(&mut frames, max_frame) => frame,
            () = host_stopping(phase.clone()) => {
                log::debug!("runtime server: the Host is stopping");
                break;
            }
        };
        let Some(bytes) = (match next {
            Ok(frame) => frame,
            Err(error) => {
                log::warn!("runtime server read failed: {error}");
                let _ = outbound
                    .send(ServerFrame::Response(ResponseFrame {
                        request_id: 0,
                        response: Response::Error(ProtocolError {
                            code: frame_code(&error),
                            message: error.to_string(),
                        }),
                    }))
                    .await;
                break;
            }
        }) else {
            log::debug!("runtime server: the client closed the connection");
            break;
        };
        // A malformed frame still needs its correlation id echoed when one can
        // be recovered, so the client can fail that request instead of waiting.
        let request_id = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|value| value.get("request_id").and_then(|id| id.as_u64()))
            .unwrap_or(0);
        let ClientFrame {
            request_id,
            request,
        } = match decode_client_frame(&bytes) {
            Ok(frame) => frame,
            Err(message) => {
                if outbound
                    .send(ServerFrame::Response(ResponseFrame {
                        request_id,
                        response: Response::Error(ProtocolError {
                            code: ProtocolErrorCode::BadRequest,
                            message,
                        }),
                    }))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };
        if !budget.allow() {
            let _ = outbound
                .send(ServerFrame::Response(ResponseFrame {
                    request_id,
                    response: Response::Error(ProtocolError {
                        code: ProtocolErrorCode::RateLimited,
                        message: "request budget exhausted for this connection".to_string(),
                    }),
                }))
                .await;
            continue;
        }
        // A request can decode a cold session off disk and build its
        // projection, so it runs on a blocking worker: one slow session never
        // stalls this connection's peer connections or the Host's timers
        // (#530). The reply carries the subscription's channels back, so it
        // moves out of the worker unchanged.
        let handled = {
            let host = host.clone();
            let ctx = ctx.clone();
            tokio::task::spawn_blocking(move || host.handle_request(&ctx, request)).await
        };
        let HostReply {
            response,
            subscription,
        } = match handled {
            Ok(reply) => reply,
            Err(error) => {
                log::warn!("runtime server request handling failed: {error}");
                break;
            }
        };
        log::debug!("runtime server handled request {request_id}");
        if outbound
            .send(ServerFrame::Response(ResponseFrame {
                request_id,
                response,
            }))
            .await
            .is_err()
        {
            break;
        }
        if let Some(subscription) = subscription {
            let LiveSubscription {
                id,
                receiver,
                activity,
            } = subscription;
            let outbound = outbound.clone();
            let host = host.clone();
            subscriptions.push((
                id,
                tokio::spawn(forward_subscription(host, outbound, id, receiver, activity)),
            ));
            subscriptions.retain(|(_, task)| !task.is_finished());
        }
    }

    // --- teardown ----------------------------------------------------------
    for (id, task) in subscriptions {
        task.abort();
        host.handle_request(
            &ctx,
            Request::Unsubscribe {
                subscription_id: id,
            },
        );
    }
    drop(outbound);
    let _ = writer.await;
    // After the writer drained, so the client reads the frames it is owed
    // before it reads the end of stream.
    link.close();
    Ok(())
}

/// Forward one subscription's committed events and live activity to its
/// connection writer.
async fn forward_subscription(
    host: RuntimeHost,
    outbound: mpsc::Sender<ServerFrame>,
    subscription_id: u64,
    mut receiver: mpsc::Receiver<EventEnvelope>,
    mut activity: broadcast::Receiver<ActivityEvent>,
) {
    let mut activity_open = true;
    let reason = loop {
        tokio::select! {
            event = receiver.recv() => match event {
                Some(event) => {
                    if outbound
                        .send(ServerFrame::Event {
                            subscription_id,
                            event: Box::new(event),
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                // The journal only drops a subscriber on overflow or when the
                // Host closes every subscriber while draining.
                None => {
                    break if host.phase() == HostPhase::Ready {
                        crate::runtime::contract::SubscriptionClosedReason::SlowConsumer
                    } else {
                        crate::runtime::contract::SubscriptionClosedReason::HostShutdown
                    };
                }
            },
            live = activity.recv(), if activity_open => match live {
                Ok(ActivityEvent {
                    session_id,
                    execution_id,
                    activity,
                }) => {
                    if outbound
                        .send(ServerFrame::Activity {
                            subscription_id,
                            session_id,
                            execution_id,
                            activity,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                // This connection's writer could not keep up with the deltas.
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    log::debug!(
                        "subscription {subscription_id} missed {missed} live activity frames"
                    );
                    if outbound
                        .send(ServerFrame::ActivityReset { subscription_id })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => activity_open = false,
            },
        }
    };
    let _ = outbound
        .send(ServerFrame::SubscriptionClosed {
            subscription_id,
            reason,
        })
        .await;
}

/// Resolve when the Host stops accepting new work.
async fn host_stopping(mut phase: watch::Receiver<HostPhase>) {
    loop {
        let current = *phase.borrow_and_update();
        if matches!(
            current,
            HostPhase::Draining | HostPhase::Stopped | HostPhase::Failed
        ) {
            return;
        }
        if phase.changed().await.is_err() {
            return;
        }
    }
}

fn capabilities() -> Vec<String> {
    [
        "sessions",
        "queries",
        "subscriptions",
        "approvals",
        "host-control",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn client_kind(kind: ClientKind) -> &'static str {
    match kind {
        ClientKind::Gui => "gui",
        ClientKind::Tui => "tui",
        ClientKind::Cli => "cli",
        ClientKind::Web => "web",
        ClientKind::Mobile => "mobile",
    }
}

fn decode_client_frame(bytes: &[u8]) -> Result<ClientFrame, String> {
    serde_json::from_slice::<ClientFrame>(bytes)
        .map_err(|error| format!("malformed request frame: {error}"))
}

/// The protocol class of a frame that could not be read.
fn frame_code(error: &FrameError) -> ProtocolErrorCode {
    match error {
        FrameError::TooLarge { .. } => ProtocolErrorCode::FrameTooLarge,
        FrameError::Unterminated | FrameError::Silent => ProtocolErrorCode::BadRequest,
    }
}

/// A per-connection request budget over a one-second window.
struct Budget {
    per_second: u32,
    window_start: tokio::time::Instant,
    count: u32,
}

impl Budget {
    fn new(per_second: u32) -> Self {
        Self {
            per_second: per_second.max(1),
            window_start: tokio::time::Instant::now(),
            count: 0,
        }
    }

    fn allow(&mut self) -> bool {
        let now = tokio::time::Instant::now();
        if now.duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.count = 0;
        }
        self.count += 1;
        self.count <= self.per_second
    }
}

fn publish_endpoint(host: &RuntimeHost, config: &RuntimeConfig) -> Result<(), ServerError> {
    let endpoint = Endpoint {
        instance_id: host.instance_id(),
        workspace_id: host.workspace_id(),
        queue_dir: config.ipc_dir.clone(),
        pid: std::process::id(),
        protocol_version: PROTOCOL_VERSION,
        started_at: host.status().started_at,
    };
    endpoint
        .write(&config.endpoint_path())
        .map_err(|error| ServerError::Endpoint {
            path: config.endpoint_path().display().to_string(),
            source: std::io::Error::other(error.to_string()),
        })
}

fn remove_endpoint(instance_id: crate::runtime::ids::HostInstanceId, config: &RuntimeConfig) {
    let path = config.endpoint_path();
    // Only our own record is removed: a newer Host that took the lock after a
    // crash may already have published its own.
    if let Ok(current) = Endpoint::read(&path)
        && current.instance_id == instance_id
    {
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod tests;

/// A client's registration payload, as the TUI sends it.
#[must_use]
pub fn tui_client_info() -> ClientInfo {
    ClientInfo {
        name: "bsh-tui".to_string(),
        kind: ClientKind::Tui,
        version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

/// A client's registration payload for a scripted CLI.
#[must_use]
pub fn cli_client_info() -> ClientInfo {
    ClientInfo {
        name: "bsh-cli".to_string(),
        kind: ClientKind::Cli,
        version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

/// Build the `Hello` a client sends first.
#[must_use]
pub fn hello(info: ClientInfo) -> Hello {
    Hello {
        protocol_version: PROTOCOL_VERSION,
        client: info,
    }
}

/// Where a client should look for a Host, for diagnostics.
#[must_use]
pub fn endpoint_hint(data_dir: &Path) -> String {
    data_dir.join("runtime.json").display().to_string()
}
