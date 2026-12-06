//! The ACP Client: BSH driving an external Agent over its pipes.
//!
//! The server role in [`super::server`] answers an editor; this is the other
//! direction. An external Agent owns its own model loop, tools and session
//! state, and BSH owns the connection: the process, the frame stream, the
//! negotiated version and, later, the projection of what that Agent did into
//! BSH's own delegation domain (RFC ACP-12/13).
//!
//! Three rules hold here, and each one is a rule the server role has too:
//!
//! - **The child is started by [`super::launch`] and by nothing else**, so the
//!   executable, the arguments and the environment were validated and approved
//!   as one exact command before the first byte moved. There is no shell.
//! - **A frame is bounded.** The reader reuses [`super::transport::read_frames`]
//!   and therefore [`super::transport::MAX_FRAME_BYTES`]: the Agent is another
//!   program, and an unbounded line from it would be an out-of-memory write.
//!   Its stderr is drained on its own thread into the log, one bounded line at
//!   a time, because a child that fills its stderr pipe would otherwise block
//!   forever and never answer.
//! - **The version is negotiated, never inferred.** [`Connection::start`] sends
//!   the one `initialize` this client speaks, waits for the answer inside
//!   [`HANDSHAKE_TIMEOUT`] and refuses a peer that answers any other version
//!   (RFC §10.1). Nothing else is sent until that answer has been read.
//!
//! What this client advertises is nothing: [`ClientCapabilities`] is empty, so
//! BSH claims no filesystem and no terminal capability for the Agent to call
//! back into (RFC §9.3). Until BSH can enforce those capabilities' authorization
//! and sandbox semantics it will not say it can. A request the Agent makes
//! anyway is answered `method not found`, and a permission request is answered
//! `cancelled` - refused, not deferred, because an unanswered request blocks the
//! Agent's own turn and there is no approval channel on this path until ACP-14.
//!
//! `bsh acp connect` is the entry point that exercises this path end to end:
//! handshake, `session/new`, one `session/prompt` turn and a clean shutdown.

use std::collections::BTreeSet;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::jsonrpc::{INTERNAL_ERROR, Id, METHOD_NOT_FOUND, Message, RpcError};
use super::launch::PreparedLaunch;
use super::protocol::v1::{
    ClientCapabilities, ClientInitializeParams, ClientInitializeResult, Implementation,
    PROTOCOL_VERSION, method,
};
use super::transport::{Inbox, MAX_FRAME_BYTES, Peer, spawn_peer_reader};

/// How long the Agent has to answer `initialize`.
///
/// A handshake is one round trip on a local pipe: twenty seconds is generous
/// for a program that has to start, read a config file and answer, and short
/// enough that a wedged child is reported as wedged rather than as a hang.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a child gets to exit after its stdin is closed.
///
/// Closing stdin is the protocol's own way of saying "no more requests", so a
/// well-behaved Agent exits on it. One that does not is killed: a Client that
/// waited forever would leak a process per connection.
pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// The longest stderr line copied into the log.
///
/// stderr is diagnostics, not protocol: it is bounded and truncated so a child
/// cannot turn its error stream into a memory or log-size attack.
pub(crate) const MAX_STDERR_LINE: usize = 8 * 1024;

/// The id of this Client's only handshake request.
///
/// One connection, one `initialize`: a second one would be a second version
/// negotiation on a connection that already has one.
const INITIALIZE_ID: Id = Id::Number(1);

/// What a connection agreed with its Agent.
#[derive(Clone, Debug)]
pub(crate) struct Negotiated {
    /// The version both sides speak. Always [`PROTOCOL_VERSION`].
    pub(crate) protocol_version: u16,
    /// Who the Agent says it is.
    pub(crate) agent: Option<Implementation>,
    /// What it says it can do.
    ///
    /// Recorded for a report and for later mapping decisions; never trusted for
    /// authorization, the same rule the server role applies to client
    /// capabilities.
    pub(crate) capabilities: Value,
    /// Login methods it offered. A local stdio Agent normally offers none.
    pub(crate) auth_methods: Vec<Value>,
}

/// Why a connection could not be started or kept.
#[derive(Debug)]
pub(crate) enum ConnectError {
    /// The child could not be started.
    Spawn(io::Error),
    /// A frame could not be written to the child.
    Write(io::Error),
    /// The child said nothing inside the deadline.
    Timeout,
    /// The child's stdout ended before the handshake finished.
    PeerClosed,
    /// The child answered the handshake with an error.
    Refused(RpcError),
    /// The child answered something this client cannot accept.
    Protocol(String),
}

impl ConnectError {
    /// The sentence a CLI or a pane shows for this failure.
    pub(crate) fn reason(&self) -> String {
        match self {
            Self::Spawn(error) => format!("the agent could not be started: {error}"),
            Self::Write(error) => format!("the agent stopped reading its input: {error}"),
            Self::Timeout => format!(
                "the agent did not answer initialize within {}s",
                HANDSHAKE_TIMEOUT.as_secs()
            ),
            Self::PeerClosed => {
                "the agent closed its output before finishing the handshake".to_string()
            }
            Self::Refused(error) => format!("the agent refused initialize: {error}"),
            Self::Protocol(detail) => format!("the agent broke the protocol: {detail}"),
        }
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason())
    }
}

/// One live external Agent: the child, its pipes and what it agreed to.
///
/// Dropping the connection kills a child that is still running, so a failed
/// handshake or a caller that forgets [`Connection::close`] cannot leave an
/// Agent process behind.
pub(crate) struct Connection {
    /// The child process.
    child: Child,
    /// The output half; `None` once the caller closed the connection.
    peer: Option<Peer<ChildStdin>>,
    /// Frames the reader thread decoded.
    inbox: Receiver<Inbox>,
    /// The thread draining stderr into the log.
    stderr: Option<std::thread::JoinHandle<()>>,
    /// What the handshake agreed.
    negotiated: Negotiated,
    /// The next request id; `initialize` took the first one.
    next_id: i64,
    /// Requests this client stopped waiting for, by id key.
    ///
    /// A timed-out turn is cancelled but the Agent may still answer it, and
    /// that late answer would otherwise arrive while a later request is
    /// outstanding and read as a protocol violation. Remembering the id lets
    /// the wait drop its answer instead of failing a healthy connection.
    abandoned: BTreeSet<String>,
}

impl Connection {
    /// Start the Agent behind `launch` and negotiate the version.
    ///
    /// `launch` must already be approved: this is the last point before a child
    /// process exists, and it takes the type that proves the policy ran.
    pub(crate) fn start(launch: PreparedLaunch) -> Result<Self, ConnectError> {
        let mut command = launch.command();
        log::info!(
            "starting ACP agent '{}' at {} in {}",
            launch.name(),
            launch.program().display(),
            launch.cwd().display()
        );
        let mut child = command.spawn().map_err(ConnectError::Spawn)?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ConnectError::Protocol(
                "the started process has no input pipe".to_string(),
            ));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ConnectError::Protocol(
                "the started process has no output pipe".to_string(),
            ));
        };
        let stderr = child.stderr.take();
        let mut peer = Peer::new(stdin);
        let (sender, inbox) = channel();
        spawn_peer_reader(stdout, sender, MAX_FRAME_BYTES);
        let stderr = stderr.map(spawn_stderr_logger);
        match negotiate(&mut peer, &inbox, HANDSHAKE_TIMEOUT) {
            Ok(negotiated) => Ok(Self {
                child,
                peer: Some(peer),
                inbox,
                stderr,
                negotiated,
                next_id: FIRST_SESSION_ID,
                abandoned: BTreeSet::new(),
            }),
            Err(error) => {
                // A refused or broken handshake is this side's decision, so the
                // child that produced it is stopped here rather than left to
                // whatever the caller does next.
                let _ = child.kill();
                let _ = child.wait();
                if let Some(thread) = stderr {
                    let _ = thread.join();
                }
                Err(error)
            }
        }
    }

    /// What the handshake agreed.
    pub(crate) fn negotiated(&self) -> &Negotiated {
        &self.negotiated
    }

    /// The child's process id, for a report.
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Close the connection: close the child's input, let it exit, stop it if
    /// it does not.
    ///
    /// Consumes the connection because a closed connection has no further
    /// request to make: the frame stream after this point is drained and
    /// dropped, not interpreted.
    pub(crate) fn close(mut self) {
        self.peer = None;
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    log::info!("ACP agent exited with {status}");
                    break;
                }
                Ok(None) => {}
                Err(error) => {
                    log::warn!("cannot wait for the ACP agent: {error}");
                    break;
                }
            }
            if Instant::now() >= deadline {
                log::warn!("ACP agent did not exit; stopping it");
                let _ = self.child.kill();
                let _ = self.child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.stop_reader();
    }

    /// Join the stderr thread, once the child has stopped writing to it.
    fn stop_reader(&mut self) {
        if let Some(thread) = self.stderr.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Idempotent: after `close` the child has already been reaped, and
        // `try_wait` simply reports that.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(thread) = self.stderr.take() {
            let _ = thread.join();
        }
        // The inbox sender lives on the reader thread; dropping the receiver
        // here is what ends that thread when the child is still writing.
        let _ = &self.inbox;
    }
}

/// Drain the child's stderr into the log, one bounded line at a time.
///
/// stderr is where an Agent writes its own diagnostics, and it is never the
/// protocol: nothing here is parsed as a frame, and nothing is forwarded to the
/// caller's stdout.
fn spawn_stderr_logger(stderr: impl Read + Send + 'static) -> std::thread::JoinHandle<()> {
    let spawned = std::thread::Builder::new()
        .name("bsh-acp-client-stderr".to_string())
        .spawn(move || {
            let mut lines = BufReader::new(stderr);
            let mut buffer = Vec::new();
            loop {
                buffer.clear();
                match lines
                    .by_ref()
                    .take(MAX_STDERR_LINE as u64)
                    .read_until(b'\n', &mut buffer)
                {
                    Ok(0) => return,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&buffer);
                        log::debug!("acp agent stderr: {}", text.trim_end());
                    }
                    Err(error) => {
                        log::debug!("acp agent stderr ended: {error}");
                        return;
                    }
                }
            }
        });
    match spawned {
        Ok(handle) => handle,
        Err(error) => {
            log::error!("cannot start the ACP client stderr thread: {error}");
            std::thread::spawn(|| {})
        }
    }
}

/// Send `initialize` and read its answer.
///
/// The loop ignores notifications (an Agent may start talking before the answer
/// arrives, and nothing is this client's turn yet) and refuses anything else:
/// a request before the version is agreed is a peer that did not read the
/// capabilities BSH advertised, which are none.
fn negotiate<W: Write>(
    peer: &mut Peer<W>,
    inbox: &Receiver<Inbox>,
    timeout: Duration,
) -> Result<Negotiated, ConnectError> {
    let params = serde_json::to_value(ClientInitializeParams {
        protocol_version: PROTOCOL_VERSION,
        client_capabilities: ClientCapabilities::default(),
        client_info: Implementation {
            name: "bsh".to_string(),
            title: Some("BSH".to_string()),
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
    })
    .map_err(|error| ConnectError::Protocol(format!("cannot build initialize: {error}")))?;
    peer.request(&INITIALIZE_ID, method::INITIALIZE, params)
        .map_err(ConnectError::Write)?;
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ConnectError::Timeout);
        }
        let item = match inbox.recv_timeout(remaining) {
            Ok(item) => item,
            Err(RecvTimeoutError::Timeout) => return Err(ConnectError::Timeout),
            Err(RecvTimeoutError::Disconnected) => return Err(ConnectError::PeerClosed),
        };
        match item {
            Inbox::Message(Message::Response { id, result, error }) => {
                if id != INITIALIZE_ID {
                    return Err(ConnectError::Protocol(format!(
                        "the agent answered request {id} while initialize was outstanding"
                    )));
                }
                if let Some(error) = error {
                    return Err(ConnectError::Refused(decode_error(&error)));
                }
                let Some(result) = result else {
                    return Err(ConnectError::Protocol(
                        "a response with neither a result nor an error".to_string(),
                    ));
                };
                return accepted(result);
            }
            // Notifications are dropped, not queued: there is no session yet,
            // so nothing a peer sends now belongs to a turn.
            Inbox::Message(Message::Notification { method, .. }) => {
                log::debug!("acp agent sent '{method}' during initialize");
            }
            Inbox::Message(Message::Request { method, .. }) => {
                return Err(ConnectError::Protocol(format!(
                    "the agent sent '{method}' before the version was negotiated, and this client advertises no capability that would answer it"
                )));
            }
            Inbox::Malformed { error, .. } => {
                return Err(ConnectError::Protocol(format!(
                    "malformed frame during initialize: {error}"
                )));
            }
            Inbox::PeerClosed | Inbox::HostClosed => return Err(ConnectError::PeerClosed),
            // The server role's own stream; a client never produces one.
            Inbox::Host(_) => {}
        }
    }
}

/// Read the Agent's `initialize` result, refusing a version this client does
/// not speak.
fn accepted(result: Value) -> Result<Negotiated, ConnectError> {
    let parsed: ClientInitializeResult = serde_json::from_value(result)
        .map_err(|error| ConnectError::Protocol(format!("initialize result: {error}")))?;
    if parsed.protocol_version != PROTOCOL_VERSION {
        return Err(ConnectError::Protocol(format!(
            "the agent negotiated version {} but this client speaks {PROTOCOL_VERSION}",
            parsed.protocol_version
        )));
    }
    Ok(Negotiated {
        protocol_version: parsed.protocol_version,
        agent: parsed.agent_info,
        capabilities: parsed.agent_capabilities,
        auth_methods: parsed.auth_methods,
    })
}

/// Read a JSON-RPC error object the way the wire defines it.
fn decode_error(value: &Value) -> RpcError {
    let code = value
        .get("code")
        .and_then(Value::as_i64)
        .unwrap_or(INTERNAL_ERROR);
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("the agent refused the request without a message")
        .to_string();
    let mut error = RpcError::new(code, message);
    if let Some(data) = value.get("data") {
        error = error.with_data(data.clone());
    }
    error
}

/// How long one turn may run before this client stops waiting for it.
///
/// A prompt is a model loop with tools, so it is legitimately long; the bound
/// exists so an Agent that stops answering is reported as wedged rather than
/// holding the caller forever.
pub(crate) const TURN_TIMEOUT: Duration = Duration::from_secs(600);

/// The first id this client uses after the handshake's `initialize`.
const FIRST_SESSION_ID: i64 = 2;

/// The error a request on an already-closed connection gets.
const CLOSED: &str = "the connection is already closed";

/// What one turn against an external Agent produced.
///
/// This is the client's own record of what the Agent said, not a translation of
/// it into BSH facts: ACP-13 is the projection into the delegation domain, and
/// nothing here claims the Agent's tool calls were BSH's.
#[derive(Debug, Default)]
pub(crate) struct TurnReport {
    /// Why the Agent said the turn ended (`end_turn`, `cancelled`, ...).
    pub(crate) stop_reason: String,
    /// The text the Agent streamed as its answer, in order.
    pub(crate) text: String,
    /// The tool calls it reported, by id, so a repeated update counts once.
    pub(crate) tool_calls: BTreeSet<String>,
    /// Permission requests this client denied, by title.
    ///
    /// Denied, not deferred: there is no approval channel on this path until
    /// ACP-14 adds one, and an unanswered request would block the Agent's own
    /// turn. Saying no is the honest answer; waiting forever is not.
    pub(crate) denied: Vec<String>,
    /// Requests the Agent made that this client does not implement.
    pub(crate) refused: Vec<String>,
}

impl Connection {
    /// Create a session on the Agent for `cwd` and return its id.
    ///
    /// The directory is the one the launch was approved for: an Agent given
    /// some other root would be working where the user never approved. No MCP
    /// servers are offered either - BSH owns its MCP configuration, and an
    /// ACP-supplied server would be an executable configuration from outside
    /// the approval record (RFC §9.3).
    pub(crate) fn open_session(&mut self, cwd: &Path) -> Result<String, ConnectError> {
        let id = self.take_id();
        let params = session_new_params(cwd);
        let mut report = TurnReport::default();
        let result = self.exchange(&id, method::SESSION_NEW, params, None, &mut report)?;
        let session = result
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|session| !session.is_empty())
            .ok_or_else(|| {
                ConnectError::Protocol("session/new answered without a session id".to_string())
            })?;
        log::info!("acp agent opened session {session} in {}", cwd.display());
        Ok(session.to_string())
    }

    /// Submit one turn and follow it to its end.
    ///
    /// One turn is one outstanding `session/prompt`, the same rule the server
    /// role applies in the other direction: a second prompt before this one is
    /// answered would be two turns on one session, and the protocol has no way
    /// to tell their updates apart.
    pub(crate) fn prompt(&mut self, session: &str, text: &str) -> Result<TurnReport, ConnectError> {
        let id = self.take_id();
        let params = prompt_params(session, text);
        let mut report = TurnReport::default();
        let result = self.exchange(
            &id,
            method::SESSION_PROMPT,
            params,
            Some(session),
            &mut report,
        );
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                // A turn that ran out of time is a turn the Agent may still be
                // running: ask it to stop, so this connection does not leave a
                // model loop behind it. Whether it complied is not known here -
                // the protocol confirms a cancellation by ending the prompt -
                // so the failure is still reported as a timeout.
                if matches!(error, ConnectError::Timeout) {
                    // The turn is abandoned now: its answer may still arrive,
                    // and the next wait must drop it rather than fail on it.
                    self.abandoned.insert(id.key());
                    let _ = self.cancel(session);
                }
                return Err(error);
            }
        };
        report.stop_reason = result
            .get("stopReason")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ConnectError::Protocol("session/prompt answered without a stop reason".to_string())
            })?
            .to_string();
        Ok(report)
    }

    /// Ask the Agent to abandon its active turn. A notification: no answer.
    pub(crate) fn cancel(&mut self, session: &str) -> Result<(), ConnectError> {
        let peer = self
            .peer
            .as_mut()
            .ok_or_else(|| ConnectError::Protocol(CLOSED.to_string()))?;
        peer.notify(method::SESSION_CANCEL, json!({ "sessionId": session }))
            .map_err(ConnectError::Write)
    }

    /// The next id this connection sends.
    fn take_id(&mut self) -> Id {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        Id::Number(id)
    }

    /// Write one request and read its answer, following whatever the Agent
    /// sends while it is outstanding.
    fn exchange(
        &mut self,
        id: &Id,
        called: &str,
        params: Value,
        session: Option<&str>,
        report: &mut TurnReport,
    ) -> Result<Value, ConnectError> {
        let deadline = Instant::now() + TURN_TIMEOUT;
        let peer = self
            .peer
            .as_mut()
            .ok_or_else(|| ConnectError::Protocol(CLOSED.to_string()))?;
        peer.request(id, called, params)
            .map_err(ConnectError::Write)?;
        await_response(
            peer,
            &self.inbox,
            &mut self.abandoned,
            id,
            session,
            report,
            deadline,
        )
    }
}

/// Wait for the answer to `id`, following the Agent's frames until it arrives.
///
/// Two duties beyond waiting. Every update that names this session is recorded
/// in `report`, and every request the Agent makes is answered - a permission
/// request with a refusal, anything else with `method not found`. An Agent whose
/// request is left unanswered blocks its own turn, so silence is not an option;
/// the server role owes its client the same courtesy in the other direction.
fn await_response<W: Write>(
    peer: &mut Peer<W>,
    inbox: &Receiver<Inbox>,
    abandoned: &mut BTreeSet<String>,
    id: &Id,
    session: Option<&str>,
    report: &mut TurnReport,
    deadline: Instant,
) -> Result<Value, ConnectError> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ConnectError::Timeout);
        }
        let item = match inbox.recv_timeout(remaining) {
            Ok(item) => item,
            Err(RecvTimeoutError::Timeout) => return Err(ConnectError::Timeout),
            Err(RecvTimeoutError::Disconnected) => return Err(ConnectError::PeerClosed),
        };
        match item {
            Inbox::Message(Message::Response {
                id: answered,
                result,
                error,
            }) => {
                if &answered != id {
                    // A turn this client gave up on may still be answered;
                    // that answer belongs to no request now, so it is dropped
                    // rather than taken as proof the Agent is confused.
                    if abandoned.remove(&answered.key()) {
                        log::debug!("dropping the late answer to the abandoned request {answered}");
                        continue;
                    }
                    return Err(ConnectError::Protocol(format!(
                        "the agent answered request {answered} while request {id} was outstanding"
                    )));
                }
                if let Some(error) = error {
                    return Err(ConnectError::Refused(decode_error(&error)));
                }
                return result.ok_or_else(|| {
                    ConnectError::Protocol(
                        "a response with neither a result nor an error".to_string(),
                    )
                });
            }
            Inbox::Message(Message::Notification {
                method: notification,
                params,
            }) => {
                if notification == method::SESSION_UPDATE {
                    observe_update(session, &params, report);
                } else {
                    log::debug!("acp agent sent '{notification}'");
                }
            }
            Inbox::Message(Message::Request {
                id: asked,
                method: asked_method,
                params,
            }) => {
                if asked_method == method::SESSION_REQUEST_PERMISSION {
                    let title = params["toolCall"]["title"]
                        .as_str()
                        .unwrap_or("an action")
                        .to_string();
                    log::warn!("denying the acp agent's permission request for {title}");
                    report.denied.push(title);
                    // `cancelled` is the protocol's own word for "the user did
                    // not decide", which is exactly what happened here.
                    peer.result(&asked, json!({ "outcome": { "outcome": "cancelled" } }))
                        .map_err(ConnectError::Write)?;
                } else {
                    log::warn!("refusing the acp agent's '{asked_method}': not implemented");
                    report.refused.push(asked_method.clone());
                    peer.error(
                        Some(&asked),
                        &RpcError::new(
                            METHOD_NOT_FOUND,
                            format!("bsh does not implement {asked_method}"),
                        ),
                    )
                    .map_err(ConnectError::Write)?;
                }
            }
            Inbox::Malformed { id: broken, error } => {
                if broken.as_ref() == Some(id) {
                    return Err(ConnectError::Protocol(format!(
                        "the agent's answer to {id} was malformed: {error}"
                    )));
                }
                peer.error(broken.as_ref(), &error)
                    .map_err(ConnectError::Write)?;
            }
            Inbox::PeerClosed => return Err(ConnectError::PeerClosed),
            // Neither can arrive on a client connection: there is no Host here.
            Inbox::HostClosed => {
                return Err(ConnectError::Protocol(
                    "the client's inbox carried a host frame".to_string(),
                ));
            }
            Inbox::Host(_) => {}
        }
    }
}

/// Record one `session/update` that belongs to `session`.
///
/// Only the three kinds this client can honestly report are read: the answer
/// text, the tool calls by id, and everything else at debug level. An update
/// that names another session is not folded into this turn - attributing one
/// session's work to another is the mistake the server role refuses too.
fn observe_update(session: Option<&str>, params: &Value, report: &mut TurnReport) {
    let Some(update) = params.get("update") else {
        log::warn!("an acp update without params");
        return;
    };
    let from = params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if session.is_some_and(|session| from != session) {
        log::debug!("acp agent sent an update for {from} during another turn");
        return;
    }
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("agent_message_chunk") => {
            if let Some(text) = update
                .get("content")
                .and_then(|content| content.get("text"))
                .and_then(Value::as_str)
            {
                report.text.push_str(text);
            }
        }
        Some("tool_call") | Some("tool_call_update") => {
            if let Some(call) = update.get("toolCallId").and_then(Value::as_str) {
                report.tool_calls.insert(call.to_string());
            }
        }
        Some(other) => log::debug!("acp agent sent '{other}'"),
        None => log::warn!("an acp update without a sessionUpdate discriminator"),
    }
}

/// The `session/new` params: the approved directory, and no MCP servers.
///
/// A server list here would hand the Agent an executable configuration this
/// client never approved, so the list is always empty (RFC §9.3).
fn session_new_params(cwd: &Path) -> Value {
    json!({
        "cwd": cwd.to_string_lossy(),
        "mcpServers": [],
    })
}

/// The `session/prompt` params for one text turn.
fn prompt_params(session: &str, text: &str) -> Value {
    json!({
        "sessionId": session,
        "prompt": [{ "type": "text", "text": text }],
    })
}

/// One session and one turn, the shape `bsh acp connect --prompt` uses.
fn one_turn(
    connection: &mut Connection,
    cwd: &Path,
    text: &str,
) -> Result<TurnReport, ConnectError> {
    let session = connection.open_session(cwd)?;
    println!("session: {session}");
    connection.prompt(&session, text)
}

/// `bsh acp connect`: launch one external Agent, negotiate and report.
/// This is the command that proves the Client's launch path end to end. It
/// spawns nothing without `--digest`: `--check` validates the declaration and
/// prints the digest a user has to approve, and a digest that no longer matches
/// is refused instead of applied (RFC §9.3).
pub(crate) fn connect_main(args: &[String]) -> i32 {
    let mut spec = super::launch::AgentSpec {
        name: "external".to_string(),
        ..Default::default()
    };
    let mut approved: Option<String> = None;
    let mut prompt: Option<String> = None;
    let mut check = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--help" | "-h" => {
                println!("{CONNECT_USAGE}");
                return 0;
            }
            "--check" => check = true,
            "--program" | "--arg" | "--env" | "--cwd" | "--name" | "--digest" | "--prompt" => {
                let flag = args[index].clone();
                let Some(value) = args.get(index + 1) else {
                    eprintln!("{flag} needs a value");
                    eprintln!("{CONNECT_USAGE}");
                    return 2;
                };
                index += 1;
                match flag.as_str() {
                    "--program" => spec.program = std::path::PathBuf::from(value),
                    "--arg" => spec.args.push(value.clone()),
                    "--env" => match value.split_once('=') {
                        Some((name, value)) => {
                            spec.env.insert(name.to_string(), value.to_string());
                        }
                        None => {
                            eprintln!("--env takes NAME=VALUE");
                            return 2;
                        }
                    },
                    "--cwd" => spec.cwd = Some(std::path::PathBuf::from(value)),
                    "--name" => spec.name = value.clone(),
                    "--digest" => approved = Some(value.clone()),
                    "--prompt" => prompt = Some(value.clone()),
                    _ => unreachable!("every flag in the arm above is handled"),
                }
            }
            other => {
                eprintln!("unknown argument {other}");
                eprintln!("{CONNECT_USAGE}");
                return 2;
            }
        }
        index += 1;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    let prepared = match PreparedLaunch::inspect(spec, &cwd) {
        Ok(prepared) => prepared,
        Err(refusal) => {
            eprintln!("refused: {}", refusal.reason());
            return 1;
        }
    };
    println!("agent:   {}", prepared.name());
    println!("program: {}", prepared.program().display());
    println!("cwd:     {}", prepared.cwd().display());
    // The NAMES only: a user approving a launch is entitled to see everything
    // that reaches the child, and to never be shown a value it must not learn.
    let mut environment: Vec<String> = prepared
        .environment()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    environment.sort();
    println!("env:     {}", environment.join(", "));
    println!("digest:  {}", prepared.digest());
    if check {
        return 0;
    }
    let Some(approved) = approved else {
        eprintln!(
            "refused: launching needs --digest {} (approve the command printed above)",
            prepared.digest()
        );
        return 1;
    };
    let prepared = match prepared.approve(&approved) {
        Ok(prepared) => prepared,
        Err(refusal) => {
            eprintln!("refused: {}", refusal.reason());
            return 1;
        }
    };
    // Captured before the launch is consumed: the session must be created in
    // the directory the user approved, not in one the caller happens to be in.
    let session_cwd = prepared.cwd().to_path_buf();
    let mut connection = match Connection::start(prepared) {
        Ok(connection) => connection,
        Err(error) => {
            eprintln!("failed: {}", error.reason());
            return 1;
        }
    };
    let negotiated = connection.negotiated();
    println!("pid:     {}", connection.pid());
    println!("version: {}", negotiated.protocol_version);
    match &negotiated.agent {
        Some(agent) => match agent.title.as_deref() {
            Some(title) => println!("agent says: {title} ({}) {}", agent.name, agent.version),
            None => println!("agent says: {} {}", agent.name, agent.version),
        },
        None => println!("agent says: nothing about itself"),
    }
    let mut capabilities: Vec<&str> = negotiated
        .capabilities
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();
    capabilities.sort_unstable();
    println!("capabilities: {}", capabilities.join(", "));
    println!("auth methods: {}", negotiated.auth_methods.len());
    let Some(text) = prompt else {
        connection.close();
        return 0;
    };
    match one_turn(&mut connection, &session_cwd, &text) {
        Ok(report) => {
            println!("stop:    {}", report.stop_reason);
            if report.text.trim().is_empty() {
                println!("reply:   (no text)");
            } else {
                println!("reply:   {}", report.text.trim_end());
            }
            println!("tools:   {}", report.tool_calls.len());
            if !report.denied.is_empty() {
                println!("denied:  {}", report.denied.join("; "));
            }
            if !report.refused.is_empty() {
                println!("refused: {}", report.refused.join("; "));
            }
            connection.close();
            0
        }
        Err(error) => {
            eprintln!("failed: {}", error.reason());
            connection.close();
            1
        }
    }
}

/// What `bsh acp connect` accepts.
const CONNECT_USAGE: &str = "\
usage: bsh acp connect --program <path> [options]

Launch one external Agent over ACP, negotiate the protocol version and print
what it supports. With --prompt, also create a session in the approved working
directory and send one turn, reporting what the Agent streamed back. Nothing is started without --digest: `--check` validates the
declaration and prints the digest a user approves, and a digest for a different
command is refused rather than applied.

The program must be an absolute path to an executable. It is started without a
shell, with the documented environment baseline plus the variables named here,
and nothing else.

options:
  --program <path>    absolute path to the Agent's executable (required)
  --arg <value>       one argument; repeat for each
  --env <NAME=VALUE>  one environment variable for the child; repeat for each
  --cwd <dir>         the child's working directory (default the current one)
  --name <label>      how the Agent is named in the digest and the report
  --digest <hex>      the launch digest the user approved
  --prompt <text>     after the handshake, create a session and send this turn
  --check             print the digest and start nothing
  --help              show this message
";

#[cfg(test)]
mod tests;
