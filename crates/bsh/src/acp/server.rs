//! The ACP server: the JSON-RPC methods of [`super::protocol::v1`] answered
//! through the BSH Runtime Host.
//!
//! Everything an ACP client asks for is a Runtime command, and everything the
//! agent says is a Runtime event. This module is the state machine that keeps
//! the two in step:
//!
//! - **Method → command.** `session/new` creates a Host session,
//!   `session/prompt` sends it a message, `session/cancel` marks the turn
//!   cancelled and asks the Host to stop it.
//! - **Event → update.** Activity frames become `tool_call` /
//!   `tool_call_update` notifications, and the durable envelope becomes
//!   `agent_message_chunk`, `plan` and the rest.
//! - **Approval → permission.** The Host asks the client for authority; the
//!   adapter turns that into `session/request_permission` and forwards the
//!   client's answer back as a `DecideApproval` command.
//!
//! The loop is single-threaded on purpose: the turn state needs no locks, and a
//! turn is exactly one outstanding `session/prompt` request. The target of a
//! turn is the request id, so both how a turn ends and who is waiting for it
//! are one field.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::runtime::client::{ClientError, RuntimeClient};
use crate::runtime::contract::{
    ApprovalVerdict, ClientInfo, ClientKind, CommandOutcome, ControlPayload, EventEnvelope,
    EventPayload, ExecutionActivity, ImageAttachment, MessageRole, ServerFrame, SessionConfig,
    SessionConfigChange, SessionProjection, extension_of, is_sent_image_mime,
};
use crate::runtime::ids::{ActionDigest, ApprovalId, ExecutionId, SessionId};

use super::hosts::Workspaces;
use super::jsonrpc::{
    INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, Id, METHOD_NOT_FOUND, REFUSED, RpcError,
};
use super::protocol::v1::{
    self, ContentChunk, SessionNewParams, SessionPromptParams, SessionUpdate, config_option, mode,
};
use super::transport::{self, Inbox, Peer};
use super::updates;

/// The longest silence a turn tolerates before this adapter stops waiting.
///
/// Silence, not duration: the deadline is reset by every frame the Host sends
/// about the turn, so a long turn that keeps reporting progress is never cut
/// off, and only a Host that says nothing at all is given up on. Without it an
/// unanswered `session/prompt` blocks its session for the life of the
/// connection - a second prompt is a conflict and `session/close` is refused -
/// and the client could not tell a slow turn from a wedged Host.
///
/// It is a liveness guard on this connection, not a turn budget: RFC §9 puts
/// the turn's own timeout on the client, and a client that wants a shorter wait
/// sends `session/cancel`. Ten minutes matches the wait the same process allows
/// when it plays the other role ([`super::client::TURN_TIMEOUT`]).
pub(crate) const TURN_SILENCE_LIMIT: Duration = Duration::from_secs(600);

/// The one outstanding turn of a session.
#[derive(Debug)]
struct Turn {
    /// The `session/prompt` request this turn answers.
    request: Id,
    /// The Host's execution, known once the Host accepted the message or once
    /// the first activity frame names it.
    execution: Option<ExecutionId>,
    /// The client cancelled before the turn ended.
    cancel: bool,
    /// Assistant text already reached the client as activity.
    streamed_text: bool,
    /// Reasoning already reached the client as activity.
    streamed_reasoning: bool,
    /// When the Host last said anything about this turn.
    heard_at: Instant,
}

/// How a turn ends, from the client's point of view.
enum TurnEnd {
    /// The turn finished; the prompt request gets a `PromptResult`.
    Stop(&'static str),
    /// The turn failed; the prompt request gets a JSON-RPC error.
    Failed(RpcError),
}

/// A permission request sent to the client and not yet answered.
struct PendingPermission {
    session: SessionId,
    approval: ApprovalId,
    digest: ActionDigest,
    /// The Host's own deadline for the decision.
    ///
    /// The Host refuses a decision after it, so an entry past it names a
    /// decision that can no longer be taken; keeping it would grow this
    /// connection's memory for turns the client never answers.
    expires_at: chrono::DateTime<chrono::Utc>,
}

/// One ACP session, i.e. one Host session this connection adopted.
/// A session whose folder this connection's Host does not serve.
///
/// The folder's own Host is reached when the session is loaded (see
/// [`Workspaces`]), and from then on every command and frame of this session
/// belongs to it. Kept per session, not per connection: one connection can hold
/// sessions of several folders, and the id is what says which Host answers.
struct Foreign {
    /// The folder that Host serves.
    root: PathBuf,
    /// The connection to it, shared with every other session of that folder.
    client: RuntimeClient,
}

struct Session {
    turn: Option<Turn>,
    /// Whether the first prompt still owes this chat its name, see [`owes_title`].
    title_pending: bool,
    /// What this connection last told the client about the session itself.
    told: Told,
    /// The Host of the session's own folder, when this connection does not
    /// serve that folder. `None` - the ordinary case - means this connection's
    /// own Host answers for the session.
    home: Option<Foreign>,
}

/// The session facts a `session/update` reports.
///
/// The Host journals the mode and the model as its own facts, so a change made
/// in the window or the terminal reaches this connection as one event. Keeping
/// the values the client already knows is what lets the adapter forward that
/// event without echoing the one its own `session/set_mode` or
/// `session/set_config_option` caused.
#[derive(Debug, Default)]
struct Told {
    /// The permission mode, which is the ACP mode.
    permission: Option<String>,
    /// The session's own provider and model; `None` follows the machine.
    model: Option<(Option<String>, Option<String>)>,
}

/// The ACP agent, driven frame by frame.
pub(crate) struct Server<W: Write> {
    client: RuntimeClient,
    peer: Peer<W>,
    /// The directory this agent serves; an ACP session outside it is refused.
    workspace: PathBuf,
    sessions: HashMap<SessionId, Session>,
    /// Permission requests awaiting the client, by request id.
    pending: HashMap<String, PendingPermission>,
    /// `initialize` must precede every other request.
    initialized: bool,
    /// The name the client gave in `initialize`, or the stand-in for one that
    /// gave none.
    ///
    /// It is held for the log only. Two editors run two `bsh acp` processes
    /// against one Host and both write to the same file: without the name here,
    /// a deleted or released session cannot be attributed to the editor that
    /// did it, which is the difference between "this editor never asked" and
    /// "the command this editor sent was refused".
    connected_as: String,
    /// Adapter-originated request ids, distinct from anything the client uses.
    next_request: u64,
    /// How long a turn may leave the Host silent, see [`TURN_SILENCE_LIMIT`].
    turn_silence: Duration,
    /// Set when the connection itself failed; the loop then ends.
    broken: bool,
    /// The folders this connection was not started in, and how to reach them.
    workspaces: Box<dyn Workspaces>,
    /// The loop's inbox, which a Host reached after the connection started must
    /// feed its frames into.
    inbox: Sender<Inbox>,
}

impl<W: Write> Server<W> {
    /// Build a server over an already-connected Host client.
    pub(crate) fn new(
        client: RuntimeClient,
        peer: Peer<W>,
        workspace: PathBuf,
        workspaces: Box<dyn Workspaces>,
        inbox: Sender<Inbox>,
    ) -> Self {
        Self {
            client,
            peer,
            workspace,
            sessions: HashMap::new(),
            pending: HashMap::new(),
            initialized: false,
            connected_as: UNNAMED_CLIENT.to_string(),
            next_request: 0,
            turn_silence: TURN_SILENCE_LIMIT,
            broken: false,
            workspaces,
            inbox,
        }
    }

    /// Give the connection a different silence bound, for a test that cannot
    /// wait ten minutes to observe one.
    #[cfg(test)]
    pub(crate) fn with_turn_silence(mut self, turn_silence: Duration) -> Self {
        self.turn_silence = turn_silence;
        self
    }

    /// How long this connection lets a turn stay silent.
    pub(crate) fn turn_silence(&self) -> Duration {
        self.turn_silence
    }

    /// Handle one inbox item; `false` means the connection is over.
    pub(crate) fn step(&mut self, item: Inbox) -> bool {
        match item {
            Inbox::Message(message) => self.message(message),
            Inbox::Malformed { id, error } => self.send_error(id.as_ref(), error),
            Inbox::PeerClosed => return false,
            Inbox::Host(frame) => self.host_frame(*frame),
            Inbox::HostClosed => {
                log::warn!("the Runtime Host connection ended; stopping the ACP agent");
                return false;
            }
        }
        !self.broken
    }

    /// End the turns whose Host has gone silent, and forget the permissions
    /// whose Host deadline has passed.
    ///
    /// Called by the connection loop on its own timer, because silence is
    /// exactly the thing that sends nothing to wake it. Returns `false` when
    /// the connection broke while answering, the same contract as
    /// [`Server::step`].
    pub(crate) fn expire(&mut self) -> bool {
        let now = Instant::now();
        let silent: Vec<SessionId> = self
            .sessions
            .iter()
            .filter(|(_, entry)| {
                entry
                    .turn
                    .as_ref()
                    .is_some_and(|turn| now.duration_since(turn.heard_at) >= self.turn_silence)
            })
            .map(|(session, _)| *session)
            .collect();
        for session in silent {
            self.give_up(session, now);
        }
        self.forget_expired_permissions();
        !self.broken
    }

    /// Stop waiting on a turn the Host has left silent.
    ///
    /// The Host is asked to stop the execution first, so the turn this adapter
    /// stopped waiting for is not still running in BSH; then the `session/prompt`
    /// request is answered with an error instead of being left open forever. An
    /// open request would block its session - a second prompt is a conflict and
    /// `session/close` is refused - which is the deadlock this bound exists to
    /// avoid.
    fn give_up(&mut self, session: SessionId, now: Instant) {
        let Some((silent, execution)) = self.sessions.get(&session).and_then(|entry| {
            entry
                .turn
                .as_ref()
                .map(|turn| (now.duration_since(turn.heard_at), turn.execution))
        }) else {
            return;
        };
        if let Some(execution) = execution {
            let client = self.host(session).clone();
            match client.cancel_execution(session, execution) {
                Ok(CommandOutcome::Accepted { .. }) => {
                    log::info!("asked the Host to stop the silent execution {execution}")
                }
                Ok(CommandOutcome::Rejected { rejection, .. }) => log::debug!(
                    "the Host already ended the silent execution {execution}: {}",
                    rejection.message
                ),
                Err(error) => log::warn!("cannot cancel the silent execution {execution}: {error}"),
            }
        }
        log::warn!(
            "session {session} heard nothing from the Host for {}s: ending the turn",
            silent.as_secs()
        );
        self.finish_turn(
            session,
            TurnEnd::Failed(
                RpcError::new(
                    INTERNAL_ERROR,
                    format!(
                        "the Host said nothing about this turn for {}s; it was cancelled. \
                         Send the prompt again, or `session/cancel` a turn you do not want to \
                         wait for.",
                        silent.as_secs()
                    ),
                )
                .with_data(serde_json::json!({
                    "code": "turn_timeout",
                    "silentMs": u64::try_from(silent.as_millis()).unwrap_or(u64::MAX),
                })),
            ),
        );
    }

    /// Forget the permission requests whose Host deadline has passed.
    ///
    /// The Host stamps every approval with `expires_at` and refuses a decision
    /// after it, so an entry past its deadline names a decision that can no
    /// longer be taken. Dropping it is not the same as dropping the turn's
    /// pending permissions: an answer that arrives late but in time is still
    /// forwarded, because the deadline is the Host's and not this adapter's.
    fn forget_expired_permissions(&mut self) {
        let now = chrono::Utc::now();
        self.pending.retain(|id, pending| {
            if pending.expires_at <= now {
                log::debug!("forgetting the permission request {id}: its deadline passed");
                false
            } else {
                true
            }
        });
    }

    // ---------------------------------------------------------------- frames

    fn message(&mut self, message: super::jsonrpc::Message) {
        use super::jsonrpc::Message;
        match message {
            Message::Request { id, method, params } => self.request(id, &method, params),
            Message::Notification { method, params } => self.notification(&method, params),
            Message::Response { id, result, error } => self.response(id, result, error),
        }
    }

    fn request(&mut self, id: Id, method: &str, params: Value) {
        if method != v1::method::INITIALIZE && !self.initialized {
            return self.send_error(
                Some(&id),
                RpcError::new(INVALID_REQUEST, "initialize must be the first request")
                    .with_data(serde_json::json!({ "code": "not_initialized" })),
            );
        }
        match method {
            v1::method::INITIALIZE => self.initialize(id, params),
            v1::method::SESSION_NEW => self.session_new(id, params),
            v1::method::SESSION_LOAD => self.session_load(id, params),
            v1::method::SESSION_RESUME => self.session_resume(id, params),
            v1::method::SESSION_LIST => self.session_list(id, params),
            v1::method::SESSION_DELETE => self.session_delete(id, params),
            v1::method::SESSION_CLOSE => self.session_close(id, params),
            v1::method::SESSION_SET_MODE => self.session_set_mode(id, params),
            v1::method::SESSION_PROMPT => self.session_prompt(id, params),
            v1::method::SESSION_SET_CONFIG_OPTION => self.session_set_config_option(id, params),
            v1::method::AUTHENTICATE | v1::method::LOGOUT => {
                self.send_error(Some(&id), unsupported_authentication())
            }
            // Named, not silent: a client that speaks a method this adapter
            // does not answer - a newer ACP, or one an editor only pretends to
            // support - would otherwise look like a feature that does nothing.
            other => {
                log::warn!(
                    "the ACP client asked for `{other}`, which this adapter does not answer"
                );
                self.send_error(
                    Some(&id),
                    RpcError::new(METHOD_NOT_FOUND, format!("{other} is not an ACP v1 method"))
                        .with_data(serde_json::json!({ "code": "unsupported" })),
                )
            }
        }
    }

    fn notification(&mut self, method: &str, params: Value) {
        match method {
            v1::method::SESSION_CANCEL => self.session_cancel(params),
            v1::method::CANCEL_REQUEST => self.cancel_request(params),
            other => log::debug!("ignoring the unsupported notification {other}"),
        }
    }

    fn response(&mut self, id: Id, result: Option<Value>, error: Option<Value>) {
        let Some(pending) = self.pending.remove(&id.key()) else {
            log::debug!("ignoring a response to a request this agent did not send");
            return;
        };
        let approved = match (result, error) {
            (Some(result), None) => {
                match serde_json::from_value::<v1::PermissionResponse>(result) {
                    Ok(v1::PermissionResponse {
                        outcome: v1::PermissionOutcome::Selected { option_id },
                    }) => {
                        if option_id != v1::permission_option::ALLOW
                            && option_id != v1::permission_option::REJECT
                        {
                            log::warn!(
                                "the client chose the unknown permission option {option_id}"
                            );
                        }
                        option_id == v1::permission_option::ALLOW
                    }
                    Ok(v1::PermissionResponse {
                        outcome: v1::PermissionOutcome::Cancelled,
                    }) => false,
                    Err(error) => {
                        log::warn!("the client's permission answer does not parse: {error}");
                        false
                    }
                }
            }
            (_, error) => {
                log::warn!("the client failed a permission request: {error:?}");
                false
            }
        };
        self.decide(pending, approved);
    }

    // --------------------------------------------------------------- methods

    fn initialize(&mut self, id: Id, params: Value) {
        if self.initialized {
            return self.send_error(
                Some(&id),
                RpcError::new(INVALID_REQUEST, "already initialized")
                    .with_data(serde_json::json!({ "code": "conflict" })),
            );
        }
        let params: v1::InitializeParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return self.send_error(Some(&id), invalid_params(error)),
        };
        let client = params
            .client_info
            .as_ref()
            .map(|info| info.name.as_str())
            .unwrap_or(UNNAMED_CLIENT);
        self.connected_as = client.to_string();
        if params.protocol_version != v1::PROTOCOL_VERSION {
            log::warn!(
                "{client} asked for ACP {}, answering with the only version this adapter speaks",
                params.protocol_version,
            );
        }
        log::info!("ACP client {client} connected");
        log::debug!("client capabilities: {}", params.client_capabilities);
        self.initialized = true;
        // The capability profile names exactly what this adapter answers, so a
        // client that reads it never calls a method that is not dispatched here.
        let result = v1::InitializeResult::current();
        match serde_json::to_value(result) {
            Ok(result) => self.send_result(&id, result),
            Err(error) => self.send_error(Some(&id), internal(error)),
        }
    }

    fn session_new(&mut self, id: Id, params: Value) {
        let params: SessionNewParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return self.send_error(Some(&id), invalid_params(error)),
        };
        if !params.mcp_servers.is_empty() {
            return self.send_error(Some(&id), unsupported_mcp_servers());
        }
        if let Err(error) = refuse_session_extras(
            &params.additional_directories,
            params.system_prompt.as_ref(),
        ) {
            return self.send_error(Some(&id), error);
        }
        if let Err(error) = self.check_cwd(&params.cwd) {
            return self.send_error(Some(&id), error);
        }
        // The chat opens untitled and is named from its first prompt, which
        // `session_prompt` sends: ACP gives `session/new` no title at all, and
        // naming the session after its working directory made every editor's
        // first thread read `bos` - the one row text a session list cannot
        // tell apart.
        match self.client.create_session(untitled_title()) {
            Ok(session) => {
                // The modes and selectors an IDE draws beside its composer, from
                // the same facts the desktop's own pickers read: the mode list is
                // the Host's permission vocabulary and the selector its catalogue.
                let modes = self.adopt(session);
                self.announce_commands(session);
                let result = v1::SessionNewResult {
                    session_id: session.to_string(),
                    modes,
                    config_options: self.config_options(session),
                };
                match serde_json::to_value(result) {
                    Ok(result) => self.send_result(&id, result),
                    Err(error) => self.send_error(Some(&id), internal(error)),
                }
            }
            Err(error) => self.send_error(Some(&id), client_error(error)),
        }
    }

    /// Adopt an existing Host session and replay its history (`session/load`).
    fn session_load(&mut self, id: Id, params: Value) {
        let params: v1::SessionLoadParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return self.send_error(Some(&id), invalid_params(error)),
        };
        if let Err(error) = refuse_session_extras(
            &params.additional_directories,
            params.system_prompt.as_ref(),
        ) {
            return self.send_error(Some(&id), error);
        }
        self.attach(id, params.session_id, params.cwd, params.mcp_servers, true);
    }

    /// Adopt an existing Host session without replaying it (`session/resume`).
    ///
    /// The difference from `session/load` is exactly the history: a client that
    /// already drew the conversation - one reconnecting to a session it had
    /// open - asks for the controls and the id, not for every row again.
    fn session_resume(&mut self, id: Id, params: Value) {
        let params: v1::SessionResumeParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return self.send_error(Some(&id), invalid_params(error)),
        };
        if let Err(error) = refuse_session_extras(
            &params.additional_directories,
            params.system_prompt.as_ref(),
        ) {
            return self.send_error(Some(&id), error);
        }
        self.attach(id, params.session_id, params.cwd, params.mcp_servers, false);
    }

    /// Attach one existing Host session to this connection.
    ///
    /// The session's own folder answers. That is this connection's Host when the
    /// folder is the one it serves; otherwise it is the folder's own Host,
    /// reached through [`Workspaces`] - an editor that was closed in one project
    /// and opened in another loads the sessions it had there, and they live in
    /// the folder that created them, not in the one the editor is now in. A
    /// session no known folder holds is refused by id rather than adopted into a
    /// connection that would then fail its first turn.
    fn attach(
        &mut self,
        id: Id,
        session_id: String,
        cwd: Option<String>,
        mcp_servers: Vec<Value>,
        replay: bool,
    ) {
        if !mcp_servers.is_empty() {
            return self.send_error(Some(&id), unsupported_mcp_servers());
        }
        let Ok(session) = session_id.parse::<SessionId>() else {
            return self.send_error(Some(&id), unknown_session(&session_id));
        };
        let (projection, home) = match self.client.session(session) {
            Ok(Some(projection)) => (projection, None),
            Ok(None) => match self.workspaces.home(session) {
                Ok(Some(home)) => match home.client.session(session) {
                    Ok(Some(projection)) => (projection, Some(home)),
                    Ok(None) => return self.send_error(Some(&id), unknown_session(&session_id)),
                    Err(error) => return self.send_error(Some(&id), client_error(error)),
                },
                Ok(None) => return self.send_error(Some(&id), unknown_session(&session_id)),
                Err(error) => return self.send_error(Some(&id), unreachable_host(&error)),
            },
            Err(error) => return self.send_error(Some(&id), client_error(error)),
        };
        // The folder the turns really run in is the one that holds the session;
        // the cwd an editor sends is the folder it has open, which is the same
        // one unless the editor switched projects. Both are accepted there, and
        // anything else is refused as it always was.
        let root = match home.as_ref() {
            Some(home) => home.root.clone(),
            None => self.workspace.clone(),
        };
        if let Some(cwd) = cwd.as_deref()
            && let Err(error) = self.check_cwd_in(&root, cwd)
        {
            return self.send_error(Some(&id), error);
        }
        let foreign = home.map(|home| {
            if let Some(frames) = home.frames {
                // The reached Host's frames belong in this connection's inbox,
                // beside the ones its own Host sends: they are told apart by the
                // session id, which is what `event` and `activity` read.
                transport::spawn_host_forwarder(frames, self.inbox.clone());
            }
            Foreign {
                root: home.root,
                client: home.client,
            }
        });
        self.sessions.insert(
            session,
            Session {
                turn: None,
                title_pending: owes_title(&projection),
                told: Told {
                    permission: Some(projection.config.permission.clone()),
                    model: Some((
                        projection.config.provider.clone(),
                        projection.config.model.clone(),
                    )),
                },
                home: foreign,
            },
        );
        if let Some(Foreign { root, .. }) = self
            .sessions
            .get(&session)
            .and_then(|entry| entry.home.as_ref())
            && *root != self.workspace
        {
            log::info!(
                "session {session} belongs to {}; this connection serves {}",
                root.display(),
                self.workspace.display()
            );
        }
        if replay {
            for update in updates::replay(&projection) {
                let params = v1::session_update_params(&session.to_string(), &update);
                self.send_notification(v1::method::SESSION_UPDATE, params);
            }
        }
        self.announce_commands(session);
        let result = v1::SessionAttachResult {
            modes: Some(updates::mode_state(&projection.config)),
            config_options: self.config_options(session),
        };
        match serde_json::to_value(result) {
            Ok(result) => self.send_result(&id, result),
            Err(error) => self.send_error(Some(&id), internal(error)),
        }
    }

    /// List the sessions this workspace holds, newest activity first.
    ///
    /// The list is the Host's `ListSessions` answer, so a session an editor
    /// created and a session the terminal created are one list. No cursor is
    /// issued, which is why a cursor member is ignored rather than honoured: a
    /// token this adapter never handed out names no page it could serve.
    fn session_list(&mut self, id: Id, params: Value) {
        // A request with no params at all is the first page, the same as `{}`;
        // one with a member of the wrong type is a mistake worth reporting.
        let params: v1::SessionListParams = if params.is_null() {
            v1::SessionListParams::default()
        } else {
            match serde_json::from_value(params) {
                Ok(params) => params,
                Err(error) => return self.send_error(Some(&id), invalid_params(error)),
            }
        };
        if let Some(cursor) = params.cursor.as_deref() {
            log::debug!("ignoring the session/list cursor {cursor}: this agent pages nothing");
        }
        let cwd = self.workspace.display().to_string();
        // This adapter serves one workspace, so a `cwd` naming any other
        // directory has no sessions here: the empty page is the true answer.
        // The comparison canonicalizes, so a symlinked or oddly-spelled path
        // that means this workspace still lists it.
        let elsewhere = params.cwd.as_deref().is_some_and(|asked| {
            let asked = std::fs::canonicalize(asked).unwrap_or_else(|_| PathBuf::from(asked));
            asked != self.workspace
        });
        let sessions = if elsewhere {
            Vec::new()
        } else {
            match self.client.sessions() {
                Ok(sessions) => sessions,
                Err(error) => return self.send_error(Some(&id), client_error(error)),
            }
        };
        let result = v1::SessionListResult {
            sessions: sessions
                .into_iter()
                .map(|row| {
                    v1::SessionInfo::new(
                        row.session_id.to_string(),
                        cwd.clone(),
                        row.title,
                        row.updated_at.to_rfc3339(),
                        row.archived,
                    )
                })
                .collect(),
            next_cursor: None,
        };
        match serde_json::to_value(result) {
            Ok(result) => self.send_result(&id, result),
            Err(error) => self.send_error(Some(&id), internal(error)),
        }
    }

    /// Delete one session for good (`session/delete`).
    ///
    /// ACP deletes outright; the Host keeps a bin, and only empties it - a
    /// purge is what makes the document and its transcript unrecoverable. An
    /// editor cannot see that bin, so binning and purging are one command here
    /// and the session an editor deleted is gone for every client, the way the
    /// window's own bin-emptying takes it.
    fn session_delete(&mut self, id: Id, params: Value) {
        let params: v1::SessionIdParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return self.send_error(Some(&id), invalid_params(error)),
        };
        let Ok(session) = params.session_id.parse::<SessionId>() else {
            return self.send_error(Some(&id), unknown_session(&params.session_id));
        };
        let client = self.host(session).clone();
        match client.session(session) {
            Ok(Some(_)) => {}
            Ok(None) => return self.send_error(Some(&id), unknown_session(&params.session_id)),
            Err(error) => return self.send_error(Some(&id), client_error(error)),
        }
        // A session already in the bin refuses to be binned again, which is the
        // state the purge below wants; anything else it says - a turn still in
        // flight, most of all - is left to the purge's own answer.
        match client.trash_session(session) {
            Ok(CommandOutcome::Accepted { .. }) => {}
            Ok(CommandOutcome::Rejected { rejection, .. }) => {
                log::debug!("session {session} was not binned: {}", rejection.message);
            }
            Err(error) => return self.send_error(Some(&id), client_error(error)),
        }
        match client.purge_session(session) {
            Ok(CommandOutcome::Accepted { .. }) => {
                log::info!(
                    "the ACP client {} deleted session {session}",
                    self.connected_as
                );
                self.sessions.remove(&session);
                self.send_result(&id, serde_json::json!({}));
            }
            Ok(CommandOutcome::Rejected { rejection, .. }) => {
                self.send_error(Some(&id), rejection_error(&rejection.message));
            }
            Err(error) => self.send_error(Some(&id), client_error(error)),
        }
    }

    /// Release one session from this connection (`session/close`).
    ///
    /// Nothing is deleted: the Host keeps the session and its transcript, and
    /// another client - or this one, through `session/load` - picks it up
    /// unchanged. A close while a turn is in flight is refused, because the
    /// prompt request would otherwise never be answered; `session/cancel` first
    /// is the ordered way to stop one.
    fn session_close(&mut self, id: Id, params: Value) {
        let params: v1::SessionIdParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return self.send_error(Some(&id), invalid_params(error)),
        };
        let session = match self.known_session(&params.session_id) {
            Ok(session) => session,
            Err(error) => return self.send_error(Some(&id), error),
        };
        if self
            .sessions
            .get(&session)
            .and_then(|entry| entry.turn.as_ref())
            .is_some()
        {
            return self.send_error(
                Some(&id),
                RpcError::new(
                    REFUSED,
                    "this session has a turn in flight; cancel it before closing",
                )
                .with_data(serde_json::json!({ "code": "conflict" })),
            );
        }
        self.sessions.remove(&session);
        log::info!(
            "the ACP client {} released session {session}; the Host keeps it",
            self.connected_as
        );
        self.send_result(&id, serde_json::json!({}));
    }

    /// Switch one session's mode, i.e. the Host's permission mode.
    ///
    /// The change is a `ConfigureSession` command and nothing else: the mode is
    /// a fact the Host journals, so the window and the terminal see the mode an
    /// editor chose, and the `current_mode_update` a client receives travels on
    /// the Host's own `SessionConfigured` event rather than being echoed here.
    fn session_set_mode(&mut self, id: Id, params: Value) {
        let params: v1::SetSessionModeParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return self.send_error(Some(&id), invalid_params(error)),
        };
        let session = match self.known_session(&params.session_id) {
            Ok(session) => session,
            Err(error) => return self.send_error(Some(&id), error),
        };
        if !mode::all().contains(&params.mode_id.as_str()) {
            return self.send_error(
                Some(&id),
                RpcError::new(
                    INVALID_PARAMS,
                    format!(
                        "`{}` is not a mode of this agent; the modes are {}",
                        params.mode_id,
                        mode::all().join(", ")
                    ),
                )
                .with_data(serde_json::json!({
                    "code": "unsupported_mode",
                    "modeId": params.mode_id,
                })),
            );
        }
        let change = SessionConfigChange {
            permission: Some(params.mode_id.clone()),
            ..SessionConfigChange::default()
        };
        let client = self.host(session).clone();
        match client.configure_session(session, change) {
            Ok(CommandOutcome::Accepted { .. }) => {
                log::info!(
                    "the ACP client set session {session}'s mode to {}",
                    params.mode_id
                );
                self.send_result(&id, serde_json::json!({}));
            }
            Ok(CommandOutcome::Rejected { rejection, .. }) => {
                self.send_error(Some(&id), rejection_error(&rejection.message));
            }
            Err(error) => self.send_error(Some(&id), client_error(error)),
        }
    }

    /// Change one configuration option of a session.
    ///
    /// The only option this adapter publishes is the model selector, and the
    /// change is a `ConfigureSession` command to the Host: the session's model
    /// is a fact the Host journals and every other client of the same workspace
    /// reads, not adapter state.
    fn session_set_config_option(&mut self, id: Id, params: Value) {
        let params: v1::SetSessionConfigOptionParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return self.send_error(Some(&id), invalid_params(error)),
        };
        if params.config_id != config_option::MODEL {
            return self.send_error(
                Some(&id),
                RpcError::new(
                    INVALID_PARAMS,
                    format!(
                        "this agent publishes only the `{}` option, not `{}`",
                        config_option::MODEL,
                        params.config_id
                    ),
                )
                .with_data(serde_json::json!({
                    "code": "unsupported_config_option",
                    "configId": params.config_id,
                })),
            );
        }
        let session = match self.known_session(&params.session_id) {
            Ok(session) => session,
            Err(error) => return self.send_error(Some(&id), error),
        };
        let value = params.value.id();
        let Some(pin) = updates::model_pin(value) else {
            return self.send_error(
                Some(&id),
                RpcError::new(
                    INVALID_PARAMS,
                    format!("`{value}` is not a provider/model id"),
                )
                .with_data(serde_json::json!({ "code": "invalid_config_value" })),
            );
        };
        // The value must be one the selector offered: a client that invents an
        // id would otherwise arm a session with a model no picker shows.
        let Some(mut before) = self.config_options(session) else {
            return self.send_error(
                Some(&id),
                RpcError::new(
                    REFUSED,
                    "this Host offers no configuration options to change",
                )
                .with_data(serde_json::json!({ "code": "unsupported" })),
            );
        };
        let offered = before
            .iter()
            .any(|option| option.options.iter().any(|row| row.value == value));
        if !offered {
            return self.send_error(
                Some(&id),
                RpcError::new(
                    INVALID_PARAMS,
                    format!("`{value}` is not a model this Host's catalogue offers"),
                )
                .with_data(serde_json::json!({ "code": "unknown_model" })),
            );
        }
        let pinned = (Some(pin.provider), Some(pin.model));
        let change = SessionConfigChange {
            provider: pinned.0.clone(),
            model: pinned.1.clone(),
            ..SessionConfigChange::default()
        };
        let client = self.host(session).clone();
        match client.configure_session(session, change) {
            Ok(CommandOutcome::Accepted { .. }) => {
                log::info!("the ACP client set session {session}'s model to {value}");
                // The Host's projection is the record of what the next turn
                // runs; a catalogue that cannot be read back leaves the reply
                // a truthful echo rather than no answer at all.
                let options = self.config_options(session).unwrap_or_else(|| {
                    before[0].current_value = value.to_string();
                    before
                });
                let result = v1::SetSessionConfigOptionResult {
                    config_options: options.clone(),
                };
                // The update first, so a client that follows `session/update`
                // converges even if it ignores the answer's body.
                let update = SessionUpdate::ConfigOptionUpdate {
                    config_options: options,
                };
                // Remembered as already told, so the `SessionConfigured` event
                // this command causes is recognised as this client's own choice
                // rather than reported back to it a second time.
                if let Some(entry) = self.sessions.get_mut(&session) {
                    entry.told.model = Some(pinned);
                }
                let params = v1::session_update_params(&session.to_string(), &update);
                self.send_notification(v1::method::SESSION_UPDATE, params);
                match serde_json::to_value(result) {
                    Ok(result) => self.send_result(&id, result),
                    Err(error) => self.send_error(Some(&id), internal(error)),
                }
            }
            Ok(CommandOutcome::Rejected { rejection, .. }) => {
                self.send_error(Some(&id), rejection_error(&rejection.message));
            }
            Err(error) => self.send_error(Some(&id), client_error(error)),
        }
    }

    fn session_prompt(&mut self, id: Id, params: Value) {
        let params: SessionPromptParams = match serde_json::from_value(params) {
            Ok(params) => params,
            Err(error) => return self.send_error(Some(&id), invalid_params(error)),
        };
        let session = match self.known_session(&params.session_id) {
            Ok(session) => session,
            Err(error) => return self.send_error(Some(&id), error),
        };
        let client = self.host(session).clone();
        let content = match prompt_content(&params.prompt, prompt_frame_limit(&client)) {
            Ok(content) => content,
            Err(error) => return self.send_error(Some(&id), error),
        };
        if self
            .sessions
            .get(&session)
            .and_then(|session| session.turn.as_ref())
            .is_some()
        {
            return self.send_error(
                Some(&id),
                RpcError::new(REFUSED, "this session already has a turn in flight")
                    .with_data(serde_json::json!({ "code": "conflict" })),
            );
        }
        // Reserve the turn before the Host hears about it, so an activity frame
        // that arrives before `send_message` returns is attributed to it.
        if let Some(entry) = self.sessions.get_mut(&session) {
            entry.turn = Some(Turn {
                request: id.clone(),
                execution: None,
                cancel: false,
                streamed_text: false,
                streamed_reasoning: false,
                heard_at: Instant::now(),
            });
        }
        // A chat's own first prompt names it. The title is read from the words
        // the reader typed - not from a file the client embedded, which would
        // name the chat after a fence - here, before the text moves into the
        // command, and sent before the turn starts: the Host answers commands in
        // order, so a rename queued behind a running turn would reach the editor
        // only once the answer is finished, while one sent first is drawn for
        // the whole of it.
        let naming_source = if content.spoken.trim().is_empty() {
            content.attached.first()
        } else {
            Some(&content.spoken)
        };
        let naming = self
            .sessions
            .get(&session)
            .is_some_and(|entry| entry.title_pending)
            .then_some(naming_source)
            .flatten()
            .map(|text| crate::model::Session::title_from(text, crate::i18n::Lang::En));
        if let Some(title) = naming {
            self.name(session, title);
        }
        match client.send_message(session, content.text, content.images) {
            Ok(CommandOutcome::Accepted { operation_id, .. }) => {
                let execution = operation_id.as_str().parse::<ExecutionId>().ok();
                if let Some(turn) = self
                    .sessions
                    .get_mut(&session)
                    .and_then(|entry| entry.turn.as_mut())
                {
                    turn.execution = execution;
                }
            }
            Ok(CommandOutcome::Rejected { rejection, .. }) => {
                self.clear_turn(&session);
                self.send_error(Some(&id), rejection_error(&rejection.message));
            }
            Err(error) => {
                self.clear_turn(&session);
                self.send_error(Some(&id), client_error(error));
            }
        }
    }

    fn session_cancel(&mut self, params: Value) {
        let Ok(params) = serde_json::from_value::<v1::SessionCancelParams>(params) else {
            log::debug!("ignoring a cancel notification without a session id");
            return;
        };
        let Ok(session) = self.known_session(&params.session_id) else {
            log::debug!(
                "ignoring a cancel for the unknown session {}",
                params.session_id
            );
            return;
        };
        self.cancel(session);
    }

    /// Cancel one request by the id the client sent it with (`$/cancel_request`).
    ///
    /// This is the protocol-wide form of `session/cancel`: the id names the
    /// request, not the session, so a client that lost its own bookkeeping can
    /// still stop what it is waiting on. The only request this adapter leaves
    /// outstanding is a `session/prompt`, so the id names a turn and the turn
    /// ends exactly as `session/cancel` ends it.
    fn cancel_request(&mut self, params: Value) {
        let Ok(params) = serde_json::from_value::<v1::CancelRequestParams>(params) else {
            log::debug!("ignoring a $/cancel_request without a request id");
            return;
        };
        let target = self
            .sessions
            .iter()
            .find_map(|(session, entry)| match entry.turn.as_ref() {
                Some(turn) if turn.request == params.request_id => Some(*session),
                _ => None,
            });
        match target {
            Some(session) => self.cancel(session),
            None => log::debug!(
                "ignoring a $/cancel_request for {}: no turn answers it",
                params.request_id
            ),
        }
    }

    /// Mark the session's turn cancelled and ask the Host to stop it.
    fn cancel(&mut self, session: SessionId) {
        let Some(execution) = self.sessions.get_mut(&session).and_then(|entry| {
            entry.turn.as_mut().map(|turn| {
                turn.cancel = true;
                turn.execution
            })
        }) else {
            log::debug!("ignoring a cancel with no turn in flight");
            return;
        };
        // The prompt request is answered by `ExecutionCancelled`, not here.
        let Some(execution) = execution else {
            // No execution id yet, so there is nothing a cancel could name:
            // the flag is all this can record, and the turn ends whenever the
            // Host ends it.
            log::debug!("the turn has no execution id yet: only recording the cancel");
            return;
        };
        let client = self.host(session).clone();
        match client.cancel_execution(session, execution) {
            Ok(CommandOutcome::Accepted { .. }) => log::info!("turn cancelled by the ACP client"),
            Ok(CommandOutcome::Rejected { rejection, .. }) => {
                log::debug!("the Host already ended the turn: {}", rejection.message)
            }
            Err(error) => log::warn!("cannot forward the cancel to the Host: {error}"),
        }
    }

    // ---------------------------------------------------------------- events

    fn host_frame(&mut self, frame: ServerFrame) {
        match frame {
            ServerFrame::Event { event, .. } => self.event(*event),
            ServerFrame::Activity {
                session_id,
                execution_id,
                activity,
                ..
            } => self.activity(session_id, execution_id, activity),
            ServerFrame::ActivityReset { .. } => {
                log::debug!("ignoring an activity reset on the ACP connection")
            }
            ServerFrame::SubscriptionClosed { reason, .. } => {
                log::warn!("the ACP event subscription closed: {reason:?}")
            }
            ServerFrame::Response(_) => {
                log::debug!("ignoring a command response on the event subscription")
            }
        }
    }

    fn activity(
        &mut self,
        session: SessionId,
        execution: ExecutionId,
        activity: ExecutionActivity,
    ) {
        let params = {
            let Some(entry) = self.sessions.get_mut(&session) else {
                return;
            };
            let Some(turn) = entry.turn.as_mut() else {
                return;
            };
            match turn.execution {
                Some(current) if current != execution => return,
                Some(_) => {}
                None => turn.execution = Some(execution),
            }
            turn.heard_at = Instant::now();
            match &activity {
                ExecutionActivity::AssistantText { text } => {
                    turn.streamed_text |= !text.is_empty();
                }
                ExecutionActivity::AssistantReasoning { text } => {
                    turn.streamed_reasoning |= !text.is_empty();
                }
            }
            let update = updates::from_activity(&activity);
            v1::session_update_params(&session.to_string(), &update)
        };
        self.send_notification(v1::method::SESSION_UPDATE, params);
    }

    fn event(&mut self, envelope: EventEnvelope) {
        let Some(session) = envelope.session_id else {
            return;
        };
        if !self.sessions.contains_key(&session) {
            // The subscription is workspace-wide; events of sessions another
            // client owns are not this connection's to report.
            return;
        }
        // A change to the session itself is this connection's business even
        // between turns: the window or another editor may have switched the
        // mode or renamed the session, and a client that never heard would go
        // on drawing the old one. Both are reported as `session/update`, and
        // both are reported only when they say something new.
        match &envelope.payload {
            EventPayload::SessionConfigured { config, .. } => {
                return self.session_configured(session, config);
            }
            EventPayload::SessionRenamed { title, .. } => {
                return self.renamed(session, title);
            }
            _ => {}
        }
        if self
            .sessions
            .get(&session)
            .and_then(|entry| entry.turn.as_ref())
            .is_none()
        {
            // Everything else is a turn's progress, and a turn this connection
            // did not start is not its to report.
            return;
        }
        // Progress is what resets the silence bound: a turn that keeps saying
        // something is a turn this adapter keeps waiting for.
        self.touch(session);
        match &envelope.payload {
            EventPayload::ApprovalRequested { .. } => self.approval_requested(session, &envelope),
            EventPayload::ApprovalDecided { approval_id, .. } => self.forget_approval(*approval_id),
            EventPayload::TurnSucceeded {
                text, reasoning, ..
            } => {
                self.report_final(session, text, reasoning);
                self.finish_turn(session, TurnEnd::Stop(v1::stop_reason::END_TURN))
            }
            EventPayload::ExecutionCancelled { .. } => {
                self.finish_turn(session, TurnEnd::Stop(v1::stop_reason::CANCELLED))
            }
            EventPayload::TurnFailed { error } => {
                if self.turn_cancelled(session) {
                    self.finish_turn(session, TurnEnd::Stop(v1::stop_reason::CANCELLED));
                } else {
                    let message = updates::preview(error);
                    self.finish_turn(
                        session,
                        TurnEnd::Failed(
                            RpcError::new(INTERNAL_ERROR, message)
                                .with_data(serde_json::json!({ "code": "turn_failed" })),
                        ),
                    );
                }
            }
            EventPayload::ExecutionInterrupted { reason } => {
                let message = updates::preview(reason);
                self.finish_turn(
                    session,
                    TurnEnd::Failed(
                        RpcError::new(REFUSED, message)
                            .with_data(serde_json::json!({ "code": "interrupted" })),
                    ),
                );
            }
            _ => {
                let turn = self.turn_prefix(session, &envelope);
                let Some(update) = updates::from_event(&envelope, &turn) else {
                    return;
                };
                let params = v1::session_update_params(&session.to_string(), &update);
                self.send_notification(v1::method::SESSION_UPDATE, params);
            }
        }
    }

    /// Report a session change another client made.
    ///
    /// The Host journals the session's mode and model, so a change made in the
    /// window or the terminal reaches this connection as one event, between
    /// turns as well as during them. What the client already told this adapter
    /// is remembered, so the change this connection caused itself is not echoed
    /// back as news.
    fn session_configured(&mut self, session: SessionId, config: &SessionConfig) {
        let model = (config.provider.clone(), config.model.clone());
        let (mode_changed, model_changed) = {
            let Some(entry) = self.sessions.get_mut(&session) else {
                return;
            };
            let mode_changed = entry.told.permission.as_deref() != Some(config.permission.as_str());
            let model_changed = entry.told.model.as_ref() != Some(&model);
            entry.told.permission = Some(config.permission.clone());
            entry.told.model = Some(model);
            (mode_changed, model_changed)
        };
        if mode_changed {
            self.notify(
                session,
                SessionUpdate::CurrentModeUpdate {
                    current_mode_id: config.permission.clone(),
                },
            );
        }
        // The selector's current value is the model the Host resolves for this
        // session, so it is read the way `session/new` reads it; a Host with no
        // catalogue publishes no selector, and then there is nothing to update.
        if model_changed && let Some(config_options) = self.config_options(session) {
            self.notify(
                session,
                SessionUpdate::ConfigOptionUpdate { config_options },
            );
        }
    }

    /// Report a title the session now carries.
    fn renamed(&mut self, session: SessionId, title: &str) {
        self.notify(
            session,
            SessionUpdate::SessionInfoUpdate {
                title: Some(title.to_string()),
            },
        );
    }

    /// Name a chat from the prompt that opened it.
    ///
    /// The rename is a Host command rather than adapter bookkeeping: the title
    /// becomes a durable fact every client reads, and this connection's own
    /// [`Server::renamed`] turns the resulting event into `session_info_update`,
    /// the only way a title an editor never asked for reaches it. Left to the
    /// Host alone the editor would draw the untitled label for the life of the
    /// thread: the Host names its session document from the same first prompt,
    /// but journals no rename for it, and a title no event carries is one no
    /// client hears.
    ///
    /// It is sent before the turn, so the name is the one the editor draws
    /// while the answer runs, and so the Host's own first-prompt naming finds a
    /// titled session and leaves it alone.
    fn name(&mut self, session: SessionId, title: String) {
        let client = self.host(session).clone();
        match client.rename_session(session, title.clone()) {
            Ok(CommandOutcome::Accepted { .. }) => {
                if let Some(entry) = self.sessions.get_mut(&session) {
                    entry.title_pending = false;
                }
                log::debug!("named session {session} {title:?} from its first prompt");
            }
            Ok(CommandOutcome::Rejected { rejection, .. }) => log::warn!(
                "the Host refused the title for session {session}: {}",
                rejection.message
            ),
            // A title that cannot be sent leaves the label in place. The turn
            // is already running, and a naming failure is not its failure.
            Err(error) => log::warn!("cannot name session {session}: {error}"),
        }
    }

    /// Send one `session/update` about a session this connection holds.
    fn notify(&mut self, session: SessionId, update: SessionUpdate) {
        let params = v1::session_update_params(&session.to_string(), &update);
        self.send_notification(v1::method::SESSION_UPDATE, params);
    }

    fn approval_requested(&mut self, session: SessionId, envelope: &EventEnvelope) {
        let EventPayload::ApprovalRequested {
            approval_id,
            summary,
            action,
            action_digest,
            expires_at,
            scope,
            capability,
            requesting_agent,
            risk,
        } = &envelope.payload
        else {
            return;
        };
        self.next_request += 1;
        let id = Id::Text(format!("bsh-acp-permission-{}", self.next_request));
        let params = v1::PermissionRequestParams {
            session_id: session.to_string(),
            tool_call: v1::PermissionToolCall {
                tool_call_id: format!("approval-{approval_id}"),
                title: updates::preview(summary),
                kind: updates::tool_kind(&action.tool).to_string(),
                status: "pending".to_string(),
                raw_input: serde_json::json!({
                    "tool": action.tool,
                    "action": action.action,
                    "resource": action.resource,
                    "scope": scope,
                    "capability": capability,
                    "requestingAgent": requesting_agent,
                    "risk": risk,
                    "expiresAt": expires_at,
                }),
            },
            options: v1::PermissionOption::once_pair(),
        };
        let params = match serde_json::to_value(params) {
            Ok(params) => params,
            Err(error) => {
                log::error!("cannot build a permission request: {error}");
                return;
            }
        };
        self.pending.insert(
            id.key(),
            PendingPermission {
                session,
                approval: *approval_id,
                digest: action_digest.clone(),
                expires_at: *expires_at,
            },
        );
        self.send_request(&id, v1::method::SESSION_REQUEST_PERMISSION, params);
    }

    // ----------------------------------------------------------------- turns

    /// Answer the outstanding prompt request and clear the turn.
    fn finish_turn(&mut self, session: SessionId, end: TurnEnd) {
        let Some(turn) = self
            .sessions
            .get_mut(&session)
            .and_then(|entry| entry.turn.take())
        else {
            return;
        };
        match end {
            TurnEnd::Stop(stop_reason) => {
                match serde_json::to_value(v1::PromptResult::new(stop_reason)) {
                    Ok(result) => self.send_result(&turn.request, result),
                    Err(error) => self.send_error(Some(&turn.request), internal(error)),
                }
            }
            TurnEnd::Failed(error) => self.send_error(Some(&turn.request), error),
        }
    }

    /// Report the answer a turn's commit carries.
    ///
    /// A streaming executor already sent its text and reasoning as activity;
    /// the commit is where a non-streaming executor's answer is found, and a
    /// non-streaming executor is a real one (the echo executor, a test's).
    /// Only what the client has not seen is sent, so the IDE never shows the
    /// same paragraph twice.
    fn report_final(&mut self, session: SessionId, text: &str, reasoning: &str) {
        let Some((streamed_text, streamed_reasoning)) = self
            .sessions
            .get(&session)
            .and_then(|entry| entry.turn.as_ref())
            .map(|turn| (turn.streamed_text, turn.streamed_reasoning))
        else {
            return;
        };
        let mut updates = Vec::new();
        if !streamed_reasoning && !reasoning.trim().is_empty() {
            updates.push(SessionUpdate::AgentThoughtChunk {
                content: ContentChunk::text(reasoning),
            });
        }
        if !streamed_text && !text.trim().is_empty() {
            updates.push(SessionUpdate::AgentMessageChunk {
                content: ContentChunk::text(text),
            });
        }
        for update in updates {
            let params = v1::session_update_params(&session.to_string(), &update);
            self.send_notification(v1::method::SESSION_UPDATE, params);
        }
    }

    fn clear_turn(&mut self, session: &SessionId) {
        if let Some(entry) = self.sessions.get_mut(session) {
            entry.turn = None;
        }
    }

    /// The id prefix one turn's tool calls are named with.
    ///
    /// The Host's execution id, so a `tool_call` and the `tool_call_update`
    /// that follows it name the same call and a client can keep two turns of
    /// one session apart without the adapter holding a table.
    fn turn_prefix(&mut self, session: SessionId, envelope: &EventEnvelope) -> String {
        let own = envelope.execution_id;
        match self
            .sessions
            .get_mut(&session)
            .and_then(|entry| entry.turn.as_mut())
        {
            Some(turn) => {
                if turn.execution.is_none() {
                    turn.execution = own;
                }
                turn.execution
                    .map(|execution| execution.to_string())
                    .unwrap_or_default()
            }
            None => own
                .map(|execution| execution.to_string())
                .unwrap_or_default(),
        }
    }

    fn turn_cancelled(&self, session: SessionId) -> bool {
        self.sessions
            .get(&session)
            .and_then(|entry| entry.turn.as_ref())
            .is_some_and(|turn| turn.cancel)
    }

    /// Note that the Host said something about this session's turn.
    fn touch(&mut self, session: SessionId) {
        if let Some(turn) = self
            .sessions
            .get_mut(&session)
            .and_then(|entry| entry.turn.as_mut())
        {
            turn.heard_at = Instant::now();
        }
    }

    fn forget_approval(&mut self, approval: ApprovalId) {
        self.pending
            .retain(|_, pending| pending.approval != approval);
    }

    /// Forward the client's permission answer to the Host as the deciding
    /// command, which is the only way BSH records who allowed what.
    fn decide(&mut self, pending: PendingPermission, approved: bool) {
        let decision = if approved {
            ApprovalVerdict::Approve
        } else {
            ApprovalVerdict::Reject
        };
        let payload = ControlPayload::DecideApproval {
            approval_id: pending.approval,
            decision,
            action_digest: pending.digest,
            note: None,
        };
        let client = self.host(pending.session).clone();
        match client.control(Some(pending.session), payload) {
            Ok(CommandOutcome::Accepted { .. }) => {
                log::info!("approval {} decided by the ACP client", pending.approval)
            }
            Ok(CommandOutcome::Rejected { rejection, .. }) => log::warn!(
                "the Host refused the approval decision for {}: {}",
                pending.approval,
                rejection.message
            ),
            Err(error) => log::warn!("cannot decide the approval in the Host: {error}"),
        }
    }

    // --------------------------------------------------------------- helpers

    /// The Host a session's commands and frames belong to.
    ///
    /// This connection's own Host for a session of the folder it serves, and
    /// the session's folder's Host for one reached through [`Workspaces`]. Every
    /// per-session command goes through here, so a load that landed in another
    /// folder keeps answering from that folder instead of half-answering from
    /// this one.
    fn host(&self, session: SessionId) -> &RuntimeClient {
        match self
            .sessions
            .get(&session)
            .and_then(|entry| entry.home.as_ref())
        {
            Some(home) => &home.client,
            None => &self.client,
        }
    }

    /// Record one freshly created Host session as this connection's, and report
    /// the modes it runs under.
    ///
    /// The projection is read once: its permission mode is both what the client
    /// is told the next turn runs under and what the adapter remembers, so a
    /// later `SessionConfigured` event can tell a change from a repeat.
    fn adopt(&mut self, session: SessionId) -> Option<v1::SessionModeState> {
        self.sessions.insert(
            session,
            Session {
                turn: None,
                // A create answered by a projection is named by the same rule as
                // a load: the untitled label and no turn yet.
                title_pending: true,
                told: Told::default(),
                // `session/new` creates in the folder this connection serves,
                // so its own Host answers for the session.
                home: None,
            },
        );
        match self.client.session(session) {
            Ok(Some(projection)) => {
                let title_pending = owes_title(&projection);
                let config = projection.config;
                if let Some(entry) = self.sessions.get_mut(&session) {
                    entry.told.permission = Some(config.permission.clone());
                    entry.told.model = Some((config.provider.clone(), config.model.clone()));
                    entry.title_pending = title_pending;
                }
                Some(updates::mode_state(&config))
            }
            Ok(None) => {
                log::warn!("the Host does not know the session it just created: {session}");
                None
            }
            Err(error) => {
                log::warn!("cannot read the new session {session}: {error}");
                None
            }
        }
    }

    /// Announce the slash commands this session accepts.
    ///
    /// ACP carries a command list as a session update rather than a result
    /// member, and only the Host knows which skills this workspace registered,
    /// so the list follows the session it belongs to. A Host that cannot be
    /// asked, or a build that registered no skills, announces nothing: an empty
    /// list would tell the client the session takes no commands at all, which
    /// is a claim this adapter cannot make.
    fn announce_commands(&mut self, session: SessionId) {
        // The catalogue names the skills the session's own workspace registered,
        // so a session reached in another folder asks that folder's Host.
        let client = self.host(session).clone();
        let catalogue = match client.catalogue() {
            Ok(catalogue) => catalogue,
            Err(error) => {
                log::debug!("cannot read the Host's catalogue: no commands announced: {error}");
                return;
            }
        };
        if catalogue.skills.is_empty() {
            return;
        }
        let update = v1::SessionUpdate::AvailableCommandsUpdate {
            available_commands: updates::commands(&catalogue.skills),
        };
        let params = v1::session_update_params(&session.to_string(), &update);
        self.send_notification(v1::method::SESSION_UPDATE, params);
    }

    /// The configuration options one session may change, as the Host describes
    /// them.
    ///
    /// `None` when the Host cannot be asked or its catalogue offers no models:
    /// an IDE then draws no selector, rather than an empty one a reader can
    /// open and find nothing in.
    fn config_options(&self, session: SessionId) -> Option<Vec<v1::SessionConfigOption>> {
        let catalogue = match self.client.catalogue() {
            Ok(catalogue) => catalogue,
            Err(error) => {
                log::warn!("cannot read the Host's catalogue: {error}");
                return None;
            }
        };
        let config = match self.host(session).session(session) {
            Ok(Some(projection)) => projection.config,
            Ok(None) => {
                log::warn!("the Host does not know the session {session}");
                return None;
            }
            Err(error) => {
                log::warn!("cannot read the session's configuration: {error}");
                return None;
            }
        };
        updates::model_option(&catalogue, &config).map(|option| vec![option])
    }

    fn known_session(&self, text: &str) -> Result<SessionId, RpcError> {
        let session: SessionId = text.parse().map_err(|_| unknown_session(text))?;
        if self.sessions.contains_key(&session) {
            Ok(session)
        } else {
            Err(unknown_session(text))
        }
    }

    /// Refuse a session whose working directory is not the one this agent
    /// serves: the Host enforces that boundary anyway, and an explicit refusal
    /// says which directory would have worked.
    fn check_cwd(&self, cwd: &str) -> Result<(), RpcError> {
        self.check_cwd_in(&self.workspace, cwd)
    }

    /// [`Server::check_cwd`] against `root`, the folder the session's turns run
    /// in.
    ///
    /// `root` is this connection's folder for a session it holds, and the
    /// session's own folder for one reached elsewhere ([`Workspaces`]). The
    /// editor's own folder is accepted as well: a client that switched projects
    /// loads an old session with the cwd it has open, and refusing that would
    /// refuse the load this adapter exists to serve - while the turns still run
    /// in the session's folder, which is what the boundary is about.
    fn check_cwd_in(&self, root: &Path, cwd: &str) -> Result<(), RpcError> {
        if root.as_os_str().is_empty() {
            return Ok(());
        }
        let requested = std::fs::canonicalize(cwd).map_err(|error| {
            RpcError::new(
                INVALID_PARAMS,
                format!("the cwd {cwd} is not readable: {error}"),
            )
            .with_data(serde_json::json!({ "code": "invalid_cwd" }))
        })?;
        if requested.starts_with(root) || requested.starts_with(&self.workspace) {
            Ok(())
        } else {
            log::warn!(
                "refusing a session in {}: it would run in {}",
                requested.display(),
                root.display()
            );
            Err(RpcError::new(
                INVALID_PARAMS,
                format!(
                    "a session in {} runs in {}; neither holds it",
                    requested.display(),
                    root.display()
                ),
            )
            .with_data(serde_json::json!({
                "code": "unsupported_cwd",
                "workspace": root.display().to_string(),
            })))
        }
    }

    fn send_result(&mut self, id: &Id, result: Value) {
        if self.peer.result(id, result).is_err() {
            self.broken = true;
        }
    }

    fn send_error(&mut self, id: Option<&Id>, error: RpcError) {
        if self.peer.error(id, &error).is_err() {
            self.broken = true;
        }
    }

    fn send_notification(&mut self, method: &str, params: Value) {
        if self.peer.notify(method, params).is_err() {
            self.broken = true;
        }
    }

    fn send_request(&mut self, id: &Id, method: &str, params: Value) {
        if self.peer.request(id, method, params).is_err() {
            self.broken = true;
        }
    }
}

/// Run the agent until the client closes the connection.
///
/// `reader` is the peer's input (the IDE's end of the pipe), `writer` this
/// process's output. Both are generic so a test can drive the loop over
/// in-memory channels instead of the real stdio.
pub(crate) fn serve<R, W>(
    data_dir: &Path,
    workspace: PathBuf,
    workspaces: Box<dyn Workspaces>,
    reader: R,
    writer: W,
) -> Result<(), String>
where
    R: Read + Send + 'static,
    W: Write,
{
    let asked = std::fs::canonicalize(&workspace).unwrap_or(workspace);
    let (client, frames) = RuntimeClient::connect(data_dir, client_info())
        .map_err(|error| format!("cannot reach the Runtime Host: {error}"))?;
    // The Host is the authority on the folder it serves. This process either
    // started one for the folder it was launched in, or attached to the Host
    // another BSH surface already runs - and that one keeps serving its own
    // folder whatever this launch asked for. Taking the Host's answer is what
    // keeps `session/new` honest: the cwd an editor sends is checked against
    // the folder the turns really run in, not against a folder nothing serves.
    let workspace = adopted_workspace(asked.clone(), host_workspace(&client));
    if workspace != asked {
        log::warn!(
            "the Runtime Host this agent attached to serves {}; this launch asked for {}",
            workspace.display(),
            asked.display()
        );
    }
    client
        .subscribe(None)
        .map_err(|error| format!("cannot subscribe to the Runtime Host: {error}"))?;
    // The reader's bound is the same one a prompt is measured against, so a
    // frame this connection accepts is one the Host will read.
    let frame_limit = prompt_frame_limit(&client);
    let (inbox, events) = channel();
    transport::spawn_peer_reader(reader, inbox.clone(), frame_limit);
    transport::spawn_host_forwarder(frames, inbox.clone());
    let mut server = Server::new(client, Peer::new(writer), workspace, workspaces, inbox);
    // The loop also wakes on its own timer: a turn whose Host has gone silent is
    // this connection's to end, and silence is exactly what never puts a frame
    // in the inbox.
    let tick = expire_tick(server.turn_silence());
    loop {
        match events.recv_timeout(tick) {
            Ok(item) => {
                if !server.step(item) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if !server.expire() {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    // A deleted thread reaches this adapter only as `session/delete`, and an
    // editor that does not send it leaves the Host's session - and its row in
    // every other client's list - in place. Naming the client and the count on
    // the way out is what tells "the editor deleted it and the Host kept it"
    // apart from "the connection ended while the reader was still chatting",
    // and, with two editors attached, which of them left the session behind.
    log::info!(
        "ACP connection closed for {}: {} session(s) of this connection remain in the Host",
        server.connected_as,
        server.sessions.len()
    );
    Ok(())
}

/// How often the connection loop looks for a turn that has gone silent.
///
/// A quarter of the silence bound keeps the deadline accurate to within a
/// quarter, and the clamp keeps it from spinning on a tiny bound (a test's) or
/// sleeping a whole bound on a large one.
fn expire_tick(turn_silence: Duration) -> Duration {
    (turn_silence / 4).clamp(Duration::from_millis(50), Duration::from_secs(1))
}

/// The folder the Host this connection reached actually serves.
///
/// One Host serves one workspace, chosen when it opened, and a client that
/// attached to a Host another process started cannot learn it any other way.
/// The catalogue names the directory canonicalized, the same spelling a
/// `session/new` cwd is compared against.
fn host_workspace(client: &RuntimeClient) -> Option<PathBuf> {
    let root = PathBuf::from(client.catalogue().ok()?.workspace_root);
    if root.as_os_str().is_empty() {
        return None;
    }
    Some(std::fs::canonicalize(&root).unwrap_or(root))
}

/// The folder this agent serves: the Host's own, when it named one.
///
/// `asked` is what the launch resolved - `--workspace`, or the directory the
/// editor started this process in. It is the answer only when the Host named
/// nothing, which is the case of a Host that predates the field rather than one
/// that serves another folder.
fn adopted_workspace(asked: PathBuf, host_root: Option<PathBuf>) -> PathBuf {
    match host_root {
        Some(root) if !root.as_os_str().is_empty() => root,
        _ => asked,
    }
}

pub(super) fn client_info() -> ClientInfo {
    ClientInfo {
        name: "bsh-acp".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        kind: ClientKind::Cli,
    }
}

/// Refuse a session request that would put state outside the Host's own.
///
/// A second working directory is a boundary the Host does not police, and a
/// system prompt is a change to a turn's instructions the reader cannot see:
/// both are refused by name, with the field that carried them, so the client
/// learns what this Agent will not take instead of believing it was applied.
fn refuse_session_extras(
    additional_directories: &[String],
    system_prompt: Option<&Value>,
) -> Result<(), RpcError> {
    if !additional_directories.is_empty() {
        return Err(RpcError::new(
            REFUSED,
            "this agent works in the Host's one workspace root and takes no additional directories",
        )
        .with_data(serde_json::json!({
            "code": "unsupported_additional_directories",
            "field": "additionalDirectories",
        })));
    }
    if system_prompt.is_some() {
        return Err(RpcError::new(
            REFUSED,
            "this agent owns a turn's system prompt through the Host and takes none from the client",
        )
        .with_data(serde_json::json!({
            "code": "unsupported_system_prompt",
            "field": "systemPrompt",
        })));
    }
    Ok(())
}

/// Refuse MCP servers supplied by the ACP peer.
///
/// The Host owns its MCP configuration, and an ACP-supplied server would be an
/// executable configuration the reader never approved (RFC §9.3). Refused
/// rather than dropped, so the client knows its servers are not in use.
fn unsupported_mcp_servers() -> RpcError {
    RpcError::new(
        REFUSED,
        "this agent uses the Host's own MCP configuration and takes no servers from the client",
    )
    .with_data(serde_json::json!({ "code": "unsupported_mcp_servers" }))
}

/// Refuse `authenticate` and `logout`.
///
/// A stdio adapter runs as the local user the Host already authorized, so it
/// advertises no login methods; a client that sends one anyway is answered
/// with a refusal that names the reason instead of a protocol error.
fn unsupported_authentication() -> RpcError {
    RpcError::new(
        REFUSED,
        "this agent authenticates as the local user and offers no login methods",
    )
    .with_data(serde_json::json!({ "code": "unsupported_authentication" }))
}

/// The name a chat opens with before its first prompt names it.
///
/// ACP carries no title in `session/new`, and the window's untitled-chat label
/// is the one name the Host already replaces from the first prompt
/// ([`crate::model::Session::title_is_placeholder`]), so a chat an editor opened
/// reads as a new chat instead of as a copy of the folder it runs in.
fn untitled_title() -> String {
    crate::i18n::tr(crate::i18n::Lang::En, "row.newChat")
}

/// Whether a session's first prompt still owes it a name.
///
/// The untitled label is a placeholder, not a name, and only an untouched chat
/// can be named by the prompt that opens it: a chat that already has turns was
/// named - or deliberately left unnamed - by whoever made them, and retitling
/// it after a later prompt would put words in the reader's mouth.
fn owes_title(projection: &SessionProjection) -> bool {
    crate::model::Session::title_is_placeholder(&projection.title)
        && projection.loaded_from == 0
        && !projection
            .messages
            .iter()
            .any(|message| message.role == MessageRole::User)
}

/// What the log calls a client that sent no `clientInfo`.
///
/// ACP makes the name optional, and an adapter that logged an empty string
/// would leave "no name" and "a blank name" reading the same in the file an
/// editor's delete is diagnosed from.
const UNNAMED_CLIENT: &str = "an unnamed client";

/// Room a `session/prompt` command envelope takes on the wire beyond the
/// prompt's own text and pictures: the JSON-RPC id, the method name, the session
/// id and the command frame the Host reads. Generous on purpose - it is
/// subtracted from the Host's frame bound, and a turn measured just under the
/// bound must still fit.
const PROMPT_ENVELOPE_BYTES: usize = 4096;

/// The largest prompt frame this connection accepts, in bytes.
///
/// One prompt becomes one Host command frame, so the bound is the Host's own
/// frame bound (announced in its handshake, `runtime.max_frame_bytes`) plus the
/// envelope the adapter puts around the turn. Reading with the same number the
/// prompt is measured against keeps the two honest in both directions: a frame
/// that arrived is never refused for size afterwards, and a prompt the Host
/// would read is never cut off here first. Measuring against the compiled
/// default instead would refuse a picture the operator's own configuration
/// allows, while `promptCapabilities.image` advertised the feature.
pub(crate) fn prompt_frame_limit(client: &RuntimeClient) -> usize {
    client
        .max_frame_bytes()
        .saturating_add(PROMPT_ENVELOPE_BYTES)
        .max(transport::MAX_FRAME_BYTES)
}

/// What one prompt means to the Host: the turn's words and its pictures.
struct PromptContent {
    /// The turn's text, content block by content block.
    text: String,
    /// What the reader typed and the references they named, without any file
    /// the client embedded: a thread is named by the reader's own words, and a
    /// title read off that fenced text would name the chat after a fence.
    spoken: String,
    /// The files the client embedded, by the reader's own names for them. A
    /// prompt that carries nothing but attachments names its chat from the
    /// first one: `README.md` is a title, its fence is not.
    attached: Vec<String>,
    /// The turn's pictures, in the order the client sent them.
    images: Vec<ImageAttachment>,
}

/// The prompt as the Host's own message shape, or a refusal naming the block
/// that cannot be carried.
///
/// Text, links and embedded text become the turn's words; pictures - an `image`
/// block or a picture's embedded bytes - become the Host's attachments, which
/// is the channel the window's own paste uses, so the Host's ceilings - how
/// many, how large, whether the session's model reads them - still decide.
/// Every other block kind is refused by name rather than dropped, because a
/// prompt the reader believes carried something and did not is worse than a
/// prompt that failed.
fn prompt_content(
    blocks: &[v1::PromptContentBlock],
    frame_limit: usize,
) -> Result<PromptContent, RpcError> {
    let mut text = String::new();
    let mut spoken = String::new();
    let mut attached: Vec<String> = Vec::new();
    let mut images: Vec<ImageAttachment> = Vec::new();
    for block in blocks {
        match block.kind.as_str() {
            "text" => {
                let Some(body) = block.text.as_deref() else {
                    return Err(
                        RpcError::new(INVALID_PARAMS, "a text prompt block without text")
                            .with_data(serde_json::json!({ "code": "invalid_prompt" })),
                    );
                };
                push_line(&mut text, body);
                push_line(&mut spoken, body);
            }
            "resource_link" => {
                let Some(uri) = block.uri.as_deref() else {
                    return Err(RpcError::new(
                        INVALID_PARAMS,
                        "a resource_link prompt block without a uri",
                    )
                    .with_data(serde_json::json!({
                        "code": "invalid_prompt_block",
                        "kind": "resource_link",
                    })));
                };
                // A link is words once it reaches the Host: the model needs the
                // address to open it, and the reader's own name for it, so it is
                // written the way a markdown mention reads back.
                let label = block
                    .title
                    .as_deref()
                    .or(block.name.as_deref())
                    .unwrap_or(uri);
                let line = format!("[{label}]({uri})");
                push_line(&mut text, &line);
                push_line(&mut spoken, &line);
            }
            "resource" => embedded_block(block, &mut text, &mut attached, &mut images)?,
            "image" => images.push(image_block(block, images.len())?),
            other => {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    format!(
                        "prompt block `{other}` is not supported; this agent takes text, \
                         resource_link, resource and image blocks"
                    ),
                )
                .with_data(serde_json::json!({
                    "code": "unsupported_content_block",
                    "kind": other,
                })));
            }
        }
    }
    if text.trim().is_empty() && images.is_empty() {
        return Err(RpcError::new(INVALID_PARAMS, "the prompt is empty")
            .with_data(serde_json::json!({ "code": "invalid_prompt" })));
    }
    // The whole turn travels to the Host as one command frame, and a frame past
    // the Host's bound closes the connection instead of failing this request:
    // a client that pasted too much would take the session down with it. The
    // bound is measured here, before anything is sent, against the ceiling the
    // Host itself enforces.
    let measured = text
        .len()
        .saturating_add(images.iter().map(|image| image.base64.len()).sum::<usize>())
        .saturating_add(PROMPT_ENVELOPE_BYTES);
    if measured > frame_limit {
        return Err(RpcError::new(
            INVALID_PARAMS,
            format!(
                "this turn is {measured} bytes as one command frame, past the \
                 {frame_limit} bytes this Host reads in one frame; \
                 send fewer or smaller pictures"
            ),
        )
        .with_data(serde_json::json!({
            "code": "message_too_large",
            "bytes": measured,
            "maxBytes": frame_limit,
        })));
    }
    Ok(PromptContent {
        text,
        spoken,
        attached,
        images,
    })
}

/// One `resource` block: the editor's own context, carried into the turn.
///
/// An editor sends this instead of a link only when the agent advertises
/// `promptCapabilities.embeddedContext`, and it is the one channel for context
/// that is not a file on disk - a terminal selection, a buffer with unsaved
/// edits, a `zed://` reference no outside process can read. Refusing it leaves
/// the reader's own selection out of a turn they can see it attached to.
///
/// Text becomes the turn's words, fenced so the content cannot end its own
/// block; a picture's bytes become one of the Host's attachments, exactly as an
/// `image` block does; any other binary has no Host channel and is refused by
/// name rather than dropped.
fn embedded_block(
    block: &v1::PromptContentBlock,
    text: &mut String,
    attached: &mut Vec<String>,
    images: &mut Vec<ImageAttachment>,
) -> Result<(), RpcError> {
    let Some(resource) = block.resource.as_ref() else {
        return Err(
            RpcError::new(INVALID_PARAMS, "a resource prompt block without a resource").with_data(
                serde_json::json!({ "code": "invalid_prompt_block", "kind": "resource" }),
            ),
        );
    };
    let mime = resource.mime_type.as_deref().unwrap_or_default();
    match (resource.text.as_deref(), resource.blob.as_deref()) {
        (Some(body), _) => {
            attached.push(resource_label(&resource.uri).to_string());
            push_line(text, &attached_file(&resource.uri, mime, body));
        }
        (None, Some(data)) if is_sent_image_mime(mime) => {
            images.push(attachment(data, mime, images.len())?);
        }
        (None, Some(_)) => {
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!(
                    "the resource `{}` is `{mime}`, which this Host cannot carry; \
                     send text, or a picture as png, jpeg, webp or gif",
                    resource.uri
                ),
            )
            .with_data(serde_json::json!({
                "code": "unsupported_resource_blob",
                "kind": "resource",
                "mimeType": mime,
            })));
        }
        (None, None) => {
            return Err(RpcError::new(
                INVALID_PARAMS,
                format!(
                    "the resource `{}` carries neither text nor bytes",
                    resource.uri
                ),
            )
            .with_data(serde_json::json!({ "code": "invalid_prompt_block", "kind": "resource" })));
        }
    }
    Ok(())
}

/// One embedded resource as the turn's words.
///
/// The label line names the resource the way a `resource_link` does, so a turn
/// that carries both reads as one document; the fence is one backtick longer
/// than any run inside the content, so a file that itself contains a fence - a
/// markdown README, say - cannot close its own block early and spill the rest
/// of the turn out of the quotes.
fn attached_file(uri: &str, mime: &str, body: &str) -> String {
    let label = resource_label(uri);
    let mime = if mime.is_empty() {
        String::new()
    } else {
        format!(" ({mime})")
    };
    let fence = "`".repeat((longest_backtick_run(body) + 1).max(3));
    format!("[attached file: {label}{mime}]({uri})\n{fence}\n{body}\n{fence}")
}

/// The reader's own name for a resource: the last segment of its URI, or the
/// URI itself when it names no file (`zed:///agent/terminal-selection`).
fn resource_label(uri: &str) -> &str {
    match uri.rsplit('/').find(|segment| !segment.is_empty()) {
        Some(label) => label,
        None if uri.is_empty() => "embedded resource",
        None => uri,
    }
}

/// The longest run of backticks anywhere in `body`, or zero.
fn longest_backtick_run(body: &str) -> usize {
    let mut longest = 0;
    let mut run = 0;
    for byte in body.bytes() {
        if byte == b'`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    longest
}

/// One `image` block as the Host's attachment.
fn image_block(
    block: &v1::PromptContentBlock,
    position: usize,
) -> Result<ImageAttachment, RpcError> {
    let Some(data) = block.data.as_deref() else {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "an image prompt block without a base64 payload",
        )
        .with_data(serde_json::json!({ "code": "invalid_prompt_block", "kind": "image" })));
    };
    attachment(
        data,
        block.mime_type.as_deref().unwrap_or_default(),
        position,
    )
}

/// One picture as the Host's attachment.
///
/// The ceilings the Host applies to a message - how many pictures, how large,
/// whether the session's model reads them - still decide; this only gives the
/// Host the shape it takes from the window's own paste.
fn attachment(data: &str, mime: &str, position: usize) -> Result<ImageAttachment, RpcError> {
    if !is_sent_image_mime(mime) {
        return Err(RpcError::new(
            INVALID_PARAMS,
            format!(
                "`{mime}` is not a picture format this Host takes; send png, jpeg, webp or gif"
            ),
        )
        .with_data(serde_json::json!({ "code": "unsupported_image_type", "mimeType": mime })));
    }
    Ok(ImageAttachment {
        name: format!("image-{}.{}", position + 1, extension_of(mime)),
        mime: mime.to_string(),
        base64: data.to_string(),
    })
}

/// Append one line of prompt text.
fn push_line(text: &mut String, body: &str) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(body);
}

fn invalid_params(error: serde_json::Error) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        format!("the params do not match the method: {error}"),
    )
    .with_data(serde_json::json!({ "code": "invalid_params" }))
}

fn internal(error: serde_json::Error) -> RpcError {
    RpcError::new(INTERNAL_ERROR, format!("cannot encode the result: {error}"))
}

fn unknown_session(text: &str) -> RpcError {
    RpcError::new(
        REFUSED,
        format!("{text} is not a session of this connection"),
    )
    .with_data(serde_json::json!({ "code": "not_found" }))
}

/// A session that lives in a folder whose Host could not be reached.
///
/// Distinct from an unknown session: the folder does hold it, and the client can
/// try again once the Host is up, which is a different thing to tell an editor
/// than "no such session".
fn unreachable_host(message: &str) -> RpcError {
    log::warn!("cannot reach the Host of the session's own workspace: {message}");
    RpcError::new(
        INTERNAL_ERROR,
        format!(
            "the session belongs to another workspace, whose Runtime Host is unreachable: {message}"
        ),
    )
    .with_data(serde_json::json!({ "code": "host_unavailable" }))
}

fn rejection_error(message: &str) -> RpcError {
    RpcError::new(REFUSED, message.to_string()).with_data(serde_json::json!({ "code": "rejected" }))
}

fn client_error(error: ClientError) -> RpcError {
    log::warn!("the Runtime Host could not take the request: {error}");
    RpcError::new(
        INTERNAL_ERROR,
        format!("the Runtime Host is unreachable: {error}"),
    )
    .with_data(serde_json::json!({ "code": "host_unavailable" }))
}

#[cfg(test)]
mod tests;
