//! Local IPC transport for the Runtime Host (RFC-015).
//!
//! One Host serves one workspace over a private connection directory: each
//! client creates a memory-mapped queue file in `<data-dir>/ipc/`, and the Host
//! attaches to it. The adapter frames the Application Contract and proves the
//! caller's identity; it adds no domain semantics of its own, so a second
//! transport (HTTP/SSE, a future WebSocket) can carry the same requests without
//! touching the Host.
//!
//! # What the transport guarantees
//!
//! - The connection directory lives inside the Host's private (0700) data
//!   directory, is created 0700, and nothing is ever mapped from outside it.
//! - Every connection's principal is the owner of the queue file it arrived on.
//!   A client cannot claim an identity in a frame: `Hello` carries registration
//!   data only. Only the Host user can create a file in a 0700 directory, and a
//!   file this user does not own is refused rather than served as them.
//! - One request frame is bounded; a frame larger than the configured cap is
//!   refused instead of buffered.
//! - A slow client loses its *subscription* (with `SlowConsumer`) and never
//!   causes a committed event to be dropped: replay from the cursor is always
//!   available.
//! - A Host needs no descriptor per connection, so the connection count is a
//!   configuration bound rather than a limit of the process's descriptor table.
//! - Windows: the directory's ACL is the data directory's, which admits the
//!   Host user, SYSTEM and Administrators. An administrator can read the data
//!   directory anyway, so the queue is not a weaker path than the journal; the
//!   peer principal is the Host's local user.
//!
//! # Lifetime
//!
//! A connection file is created by the client, so the Host learns of a
//! connection by reading the directory - there is no `accept` to block in. The
//! scan is short and the directory empty between clients, and a connection
//! discovered there is served exactly as an accepted socket was: mapped, its
//! owner proved, and a task per connection under the same `max_connections`
//! semaphore.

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
///
/// This is the connect latency a client sees: the file is created and
/// published before the first frame is written, so a Host that scanned faster
/// than this would only spend syscalls on an empty directory.
const SCAN_INTERVAL: Duration = Duration::from_millis(5);

/// The local IPC listener.
pub struct IpcServer {
    host: RuntimeHost,
}

impl IpcServer {
    /// Build a listener for a Host. The endpoint paths come from its config.
    #[must_use]
    pub fn new(host: RuntimeHost) -> Self {
        Self { host }
    }

    /// Create the connection directory, publish the discovery record and serve
    /// until the Host stops.
    ///
    /// Returns only after the discovery record is removed and every connection
    /// task has finished, so a caller can treat the `Ok` as "no further client
    /// can reach this Host".
    pub async fn serve(self) -> Result<(), ServerError> {
        let config = self.host.config().clone();
        self.ensure_private_paths(&config)?;

        let directory = ConnectionDirectory::create(&config.ipc_dir)?;
        publish_endpoint(&self.host, &config)?;
        let phase = self.host.watch_phase();
        let connections = Arc::new(Semaphore::new(config.max_connections));
        let mut attached: HashSet<PathBuf> = HashSet::new();
        let mut tasks: Vec<tokio::task::JoinHandle<()>> = Vec::new();

        log::info!(
            "runtime host {} serving {} at {}",
            self.host.instance_id(),
            self.host.workspace_id(),
            config.ipc_dir.display()
        );

        loop {
            let permit = match connections.clone().acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => break,
            };
            let path = tokio::select! {
                path = directory.next(&mut attached) => path?,
                () = host_stopping(phase.clone()) => break,
            };
            let host = self.host.clone();
            let max_frame = config.max_frame_bytes;
            let phase = self.host.watch_phase();
            tasks.push(tokio::spawn(async move {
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
                        // A file this build cannot attach is not a connection:
                        // leaving it would make every later scan of the
                        // directory carry it again, and nothing else owns it.
                        let _ = std::fs::remove_file(&path);
                        return;
                    }
                    Err(error) => {
                        log::warn!("runtime ipc attach failed: {error}");
                        return;
                    }
                };
                // The file is the credential: its owner is the principal, and a
                // file this user does not own is refused rather than served as
                // them - the rule the socket's peer credentials applied.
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
            }));
        }

        // Draining: give every connection a bounded chance to flush its own
        // close frames, then abort the ones still reading.
        let deadline = tokio::time::Instant::now() + DRAIN_FLUSH_GRACE;
        loop {
            if tasks.iter().all(|task| task.is_finished())
                || tokio::time::Instant::now() >= deadline
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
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

/// The directory a Host publishes to and scans for client queues.
struct ConnectionDirectory {
    path: PathBuf,
}

impl ConnectionDirectory {
    /// Create the directory and clear what a killed Host left in it.
    fn create(path: &Path) -> Result<Self, ServerError> {
        std::fs::create_dir_all(path).map_err(|source| ServerError::Directory {
            path: path.display().to_string(),
            source,
        })?;
        // Owner-only, like the socket it replaces: the file that lands here is
        // the connection's credential.
        restrict(path);
        // The Host instance lock is held, so no other Host serves this
        // directory: every queue in it belongs to a client that is gone.
        clear(path);
        Ok(Self {
            path: path.to_path_buf(),
        })
    }

    /// The next connection file no scan has taken yet.
    ///
    /// `attached` keeps one client from being served twice between the attach
    /// and the file's removal. It is pruned against each listing, so it tracks
    /// the directory rather than the Host's lifetime.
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
    ///
    /// An end that can remove its own file has already done so (see
    /// [`Queue`]); this is the Windows case, where a file stays until the last
    /// mapping of it is gone, and it runs after every connection task ended.
    fn sweep(&self) {
        clear(&self.path);
    }
}

/// Remove every queue, and every half-made queue, in `dir` - best effort.
///
/// The directory is the Host's own private one, so while the Host holds the
/// instance lock a file in it is either a connection whose client is gone or
/// the scratch file of a create that was killed. Both are garbage, and neither
/// is small: a queue is half a megabyte, a temp file as much again.
fn clear(dir: &Path) {
    let queues = queue::published(dir).unwrap_or_default();
    let temps = queue::leftovers(dir).unwrap_or_default();
    for path in queues.into_iter().chain(temps) {
        let _ = std::fs::remove_file(path);
    }
}

/// Make the connection directory owner-only.
fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// The Host's end of one connection queue.
///
/// Both directions are the one file, read and written in place: `Read`/`Write`
/// syscalls are gone, so what is left is a poll of the ring, which yields to
/// the runtime between looks rather than blocking a worker thread.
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
    ///
    /// Nothing is consumed that does not belong to a whole frame, so a caller
    /// that cancels this future - `select!` against a Host shutdown - resumes
    /// on the next call with every byte it had already read.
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
                // The close and the last frame are two separate stores, so an
                // end that closed may still have published a frame this round
                // read. Only an empty ring for the grace window is the end.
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
        // The bound this connection actually applies, so a client that wraps
        // its own frames can measure against the Host's configured value
        // rather than the compiled default.
        max_frame_bytes: max_frame,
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

    // --- request/response --------------------------------------------------
    // The two directions are one queue, so the writer task gets its own end
    // of it rather than a split socket half.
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
        let HostReply {
            response,
            subscription,
        } = host.handle_request(&ctx, request);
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
///
/// The two streams have different failure stories. A committed event the
/// journal dropped is recovered by replay from the client's cursor; a live
/// activity frame that overflowed only costs the client its partial text, so it
/// is told to reset instead of being handed a gap.
async fn forward_subscription(
    host: RuntimeHost,
    outbound: mpsc::Sender<ServerFrame>,
    subscription_id: u64,
    mut receiver: mpsc::Receiver<EventEnvelope>,
    mut activity: broadcast::Receiver<ActivityEvent>,
) {
    // Cleared when every sender is gone: the Host no longer runs turns, so a
    // closed activity channel must not spin the select loop. Committed events
    // still arrive until the journal closes its subscriber.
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
