//! Blocking client for the Runtime Host over local IPC.
//!
//! One client is one connection: a queue file this process creates in the
//! Host's directory, whose read side a thread owns, routing responses to the
//! request that asked for them and forwarding committed events to the caller's
//! frame channel. A client is a *view*: it never owns execution, so dropping it
//! (or crashing) cannot stop a turn.
//!
//! The TUI is the first consumer. The same client is the shape the GUI
//! migration (RFC-028) will use once it stops owning execution itself.

use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::runtime::contract::{
    ClientFrame, ClientInfo, ClientKind, CommandEnvelope, CommandOutcome, CommandPayload,
    ControlEnvelope, ControlPayload, Cursor, FederationReport, HostStatus, ImageAttachment,
    ImageView, PrincipalView, QueryEnvelope, QueryPayload, QueryResult, Request, Response,
    ResponseFrame, ServerFrame, Subscribe, Target, Welcome,
};
use crate::runtime::endpoint::{Endpoint, EndpointError};
use crate::runtime::ids::{ClientInstanceId, CommandId, HostInstanceId, SessionId, WorkspaceId};
use crate::runtime::queue::{CLOSE_GRACE, Liveness, PEER_SILENCE, POLL_MAX, POLL_MIN, Queue};

/// How long one request may wait for its response.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The largest response this client accepts.
///
/// Request frames stay at the protocol's 1 MiB bound, but a `Session` response
/// carries a transcript; one long chat can exceed a megabyte. The limit is a
/// memory guard for one connection, not a statement that a chat is small.
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Client failures.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// No Host published a record.
    #[error(transparent)]
    Discovery(#[from] EndpointError),
    /// The endpoint exists but cannot be reached.
    #[error("cannot connect to {path}: {source}")]
    Connect {
        /// Socket path.
        path: String,
        /// OS error.
        #[source]
        source: std::io::Error,
    },
    /// The connection failed mid-request.
    #[error("runtime connection: {0}")]
    Io(#[from] std::io::Error),
    /// The Host answered with a protocol error.
    #[error("{}: {}", .0.code.as_str(), .0.message)]
    Protocol(crate::runtime::contract::ProtocolError),
    /// The Host rejected the request; nothing was mutated.
    #[error("{}: {}", .0.code.as_str(), .0.message)]
    Rejected(crate::runtime::contract::Rejection),
    /// A mutation conflicts with the current Host version or state.
    #[error("conflict: {}", .0.message)]
    Conflict(crate::runtime::contract::Rejection),
    /// The Host refused access; no protected projection was disclosed.
    #[error("forbidden: {}", .0.message)]
    Forbidden(crate::runtime::contract::Rejection),
    /// The Host closed the connection while a request was outstanding.
    #[error("the Runtime Host closed the connection")]
    Closed,
    /// A mutation may have committed, but its acknowledgement did not arrive.
    ///
    /// The command id is safe to retry with the identical envelope: the Host's
    /// durable command ledger deduplicates it. A caller must never generate a
    /// new id and blindly repeat an operation with external side effects.
    #[error("outcome unknown for command {command_id}; reconcile with the Host before retrying")]
    OutcomeUnknown {
        command_id: crate::runtime::ids::CommandId,
    },
    /// The Host's answer did not match what this client speaks.
    #[error("runtime contract mismatch: {0}")]
    Contract(String),
    /// A response arrived that this client could not attribute.
    #[error("unexpected response for request {0}")]
    Unexpected(u64),
}

impl ClientError {
    /// Whether the failure means the Host is gone rather than the request bad.
    #[must_use]
    pub fn is_disconnected(&self) -> bool {
        matches!(
            self,
            Self::Closed | Self::Connect { .. } | Self::Discovery(_)
        )
    }
}

struct Pending {
    waiters: Mutex<HashMap<u64, Sender<Response>>>,
    closed: AtomicBool,
}

struct Inner {
    writer: Mutex<Conn>,
    pending: Arc<Pending>,
    next_request: AtomicU64,
    client_instance_id: ClientInstanceId,
    principal: PrincipalView,
    endpoint: Endpoint,
    /// The largest frame the Host reads, as the handshake reported it.
    max_frame_bytes: usize,
}

/// A connected client of one Runtime Host.
#[derive(Clone)]
pub struct RuntimeClient {
    inner: Arc<Inner>,
}

impl RuntimeClient {
    /// Discover the Host that serves `data_dir`, connect and register.
    ///
    /// Returns the client and the frame channel. `frames` carries only the
    /// asynchronous side (committed events and subscription closures).
    pub fn connect(
        data_dir: &Path,
        info: ClientInfo,
    ) -> Result<(Self, Receiver<ServerFrame>), ClientError> {
        let endpoint = Endpoint::discover(data_dir)?;
        let link = Link::open(&endpoint)?;
        let pending = Arc::new(Pending {
            waiters: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        });
        let (frame_tx, frame_rx) = channel::<ServerFrame>();

        let hello = Request::Hello(crate::runtime::contract::Hello {
            protocol_version: crate::runtime::contract::PROTOCOL_VERSION,
            client: info.clone(),
        });
        // Both halves are the one queue: the reader thread takes a clone so a
        // response can be consumed while a request is being written.
        let (mut write_half, mut read_half) = (link.clone(), link);
        write_request(&mut write_half, 1, &hello)?;
        // One reader for the whole connection: a read can carry the welcome and
        // the head of the next frame, so the handshake and the thread below must
        // share the buffer that keeps the tail.
        let mut frames = FrameReader::default();
        let welcome = read_welcome(&mut frames, &mut read_half)?;
        if welcome.instance_id != endpoint.instance_id {
            return Err(ClientError::Contract(format!(
                "endpoint names instance {}, Host answered as {}",
                endpoint.instance_id, welcome.instance_id
            )));
        }
        if welcome.workspace_id != endpoint.workspace_id {
            return Err(ClientError::Contract(format!(
                "endpoint names workspace {}, Host serves {}",
                endpoint.workspace_id, welcome.workspace_id
            )));
        }

        // The reader thread owns the read half from here on.
        let pending_for_reader = Arc::clone(&pending);
        std::thread::Builder::new()
            .name("bsh-runtime-client".to_string())
            .spawn(move || {
                let max_frame = MAX_RESPONSE_BYTES;
                loop {
                    match frames.next(&mut read_half, max_frame) {
                        Ok(Some(bytes)) => match serde_json::from_slice::<ServerFrame>(&bytes) {
                            Ok(ServerFrame::Response(ResponseFrame {
                                request_id,
                                response,
                            })) => {
                                log::debug!("runtime client response {request_id}");
                                let waiter = pending_for_reader
                                    .waiters
                                    .lock()
                                    .expect("pending lock")
                                    .remove(&request_id);
                                if let Some(waiter) = waiter {
                                    let _ = waiter.send(response);
                                }
                            }
                            Ok(frame) => {
                                if frame_tx.send(frame).is_err() {
                                    break;
                                }
                            }
                            Err(error) => {
                                log::warn!("runtime client dropped a malformed frame: {error}");
                            }
                        },
                        Ok(None) => {
                            log::debug!("runtime client saw EOF");
                            break;
                        }
                        Err(error) => {
                            log::warn!("runtime client read failed: {error}");
                            break;
                        }
                    }
                }
                pending_for_reader.closed.store(true, Ordering::SeqCst);
            })
            .map_err(ClientError::Io)?;

        let inner = Arc::new(Inner {
            writer: Mutex::new(write_half),
            pending,
            next_request: AtomicU64::new(2),
            client_instance_id: welcome.client_instance_id,
            principal: welcome.principal,
            endpoint,
            // A Host that named no bound is the compiled default, which is what
            // the deserializer already substituted; the floor keeps a nonsense
            // value (zero) from refusing every frame this client sends.
            max_frame_bytes: welcome.max_frame_bytes.max(1024),
        });
        Ok((Self { inner }, frame_rx))
    }

    /// The Host process this client is connected to.
    #[must_use]
    pub fn instance_id(&self) -> HostInstanceId {
        self.inner.endpoint.instance_id
    }

    /// The workspace the Host serves.
    #[must_use]
    pub fn workspace_id(&self) -> WorkspaceId {
        self.inner.endpoint.workspace_id
    }

    /// The identity the Host derived for this connection.
    #[must_use]
    pub fn principal(&self) -> &PrincipalView {
        &self.inner.principal
    }

    /// The largest frame this Host reads from this connection, in bytes.
    ///
    /// A caller that wraps values in a command frame - the ACP adapter, whose
    /// prompt becomes one - measures against this rather than
    /// [`crate::runtime::contract::DEFAULT_MAX_FRAME_BYTES`], so an operator who
    /// raised `runtime.max_frame_bytes` is not held to the compiled default.
    #[must_use]
    pub fn max_frame_bytes(&self) -> usize {
        self.inner.max_frame_bytes
    }

    /// The discovery record this client validated.
    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.inner.endpoint
    }

    fn target(&self, session_id: Option<SessionId>) -> Target {
        Target {
            workspace_id: self.inner.endpoint.workspace_id,
            session_id,
        }
    }

    /// Send one request and wait for its response.
    pub fn request(&self, request: Request) -> Result<Response, ClientError> {
        self.request_within(request, REQUEST_TIMEOUT)
    }

    /// Send one request and wait at most `timeout`.
    pub fn request_within(
        &self,
        request: Request,
        timeout: Duration,
    ) -> Result<Response, ClientError> {
        let request_id = self.inner.next_request.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = channel();
        self.inner
            .pending
            .waiters
            .lock()
            .expect("pending lock")
            .insert(request_id, tx);
        if self.inner.pending.closed.load(Ordering::SeqCst) {
            self.inner
                .pending
                .waiters
                .lock()
                .expect("pending lock")
                .remove(&request_id);
            return Err(ClientError::Closed);
        }
        {
            let mut writer = self.inner.writer.lock().expect("client writer");
            if let Err(error) = write_request(&mut writer, request_id, &request) {
                self.inner
                    .pending
                    .waiters
                    .lock()
                    .expect("pending lock")
                    .remove(&request_id);
                // A closed link published nothing, so even a command with an
                // idempotency key is not in doubt: it never left this process.
                if matches!(error, ClientError::Closed) {
                    return Err(error);
                }
                if let Some(command_id) = command_id(&request) {
                    return Err(ClientError::OutcomeUnknown { command_id });
                }
                return Err(error);
            }
        }
        match rx.recv_timeout(timeout) {
            Ok(response) => classify(response),
            Err(RecvTimeoutError::Timeout) => {
                self.inner
                    .pending
                    .waiters
                    .lock()
                    .expect("pending lock")
                    .remove(&request_id);
                if let Some(command_id) = command_id(&request) {
                    Err(ClientError::OutcomeUnknown { command_id })
                } else {
                    Err(ClientError::Closed)
                }
            }
            Err(RecvTimeoutError::Disconnected) => match command_id(&request) {
                Some(command_id) => Err(ClientError::OutcomeUnknown { command_id }),
                None => Err(ClientError::Closed),
            },
        }
    }

    /// Create a session and return its id.
    pub fn create_session(&self, title: impl Into<String>) -> Result<SessionId, ClientError> {
        let command_id = CommandId::new();
        let outcome = self.command(
            None,
            None,
            CommandPayload::CreateSession {
                title: title.into(),
            },
            command_id,
        )?;
        accepted_operation(&outcome).and_then(|operation| {
            operation
                .parse()
                .map_err(|_| ClientError::Contract("session id is not a uuid".to_string()))
        })
    }

    /// Fork one session into a new chat that opens with its transcript.
    ///
    /// The branch is a durable fact of the Host's, so a second client opens the
    /// same fork and a reconnect folds it back. The answer is the fork's own
    /// session id, published as the operation id the way a creation publishes
    /// one, which is what lets the caller open the chat it just made.
    pub fn fork_session(&self, session_id: SessionId) -> Result<SessionId, ClientError> {
        let command_id = CommandId::new();
        let outcome = self.command(
            Some(session_id),
            None,
            CommandPayload::ForkSession { session_id },
            command_id,
        )?;
        accepted_operation(&outcome).and_then(|operation| {
            operation
                .parse()
                .map_err(|_| ClientError::Contract("forked session id is not a uuid".to_string()))
        })
    }

    /// Rename one session.
    ///
    /// The title is a durable fact the Host journals, so a second client sees
    /// the new name without being told: the answer is the same accepted
    /// outcome every other command returns.
    pub fn rename_session(
        &self,
        session_id: SessionId,
        title: impl Into<String>,
    ) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::RenameSession {
                session_id,
                title: title.into(),
            },
            CommandId::new(),
        )
    }

    /// Park one session in the workspace's bin.
    ///
    /// Parking is a durable visibility fact, so the answer is only an accepted
    /// outcome: the chat leaves every list and the snapshot a reconnecting
    /// client reconciles against, and every client reads the same
    /// `SessionTrashChanged` fact.
    pub fn trash_session(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::TrashSession { session_id },
            CommandId::new(),
        )
    }

    /// Take one parked session back out of the bin.
    ///
    /// The fold kept every row while the chat was parked, so a restore returns
    /// it with the transcript, calls, plan and goal it had.
    pub fn restore_session(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::RestoreSession { session_id },
            CommandId::new(),
        )
    }

    /// Drop one parked session for good.
    ///
    /// The bin's only irreversible decision, so the Host refuses it for a
    /// session that is not parked and a client only offers it from `/trash`.
    pub fn purge_session(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::PurgeSession { session_id },
            CommandId::new(),
        )
    }

    /// Pin one session ahead of the unpinned rows, or unpin it.
    ///
    /// The flag only decides where the row sorts, so the answer is an accepted
    /// outcome: `ListSessions` answers with the new order, and every client
    /// reads the same `SessionPinChanged` fact.
    pub fn pin_session(
        &self,
        session_id: SessionId,
        pinned: bool,
    ) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::PinSession { session_id, pinned },
            CommandId::new(),
        )
    }

    /// Archive one session out of the list, or return it to it.
    ///
    /// Archiving hides the chat from `ListSessions` without dropping a row,
    /// which is the one thing that separates it from parking in the bin: the
    /// transcript, calls, plan and goal all stay folded for the unarchive.
    pub fn archive_session(
        &self,
        session_id: SessionId,
        archived: bool,
    ) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::ArchiveSession {
                session_id,
                archived,
            },
            CommandId::new(),
        )
    }

    /// Send a user turn to a session.
    ///
    /// `images` are the pictures the reader attached, in the order they
    /// attached them; empty for a text-only turn. A turn may be pictures
    /// alone, in which case `text` is empty.
    pub fn send_message(
        &self,
        session_id: SessionId,
        text: impl Into<String>,
        images: Vec<ImageAttachment>,
    ) -> Result<CommandOutcome, ClientError> {
        self.send_message_with_id(session_id, text, images, CommandId::new())
    }

    /// Retry a user turn with the original idempotency key after an unknown outcome.
    ///
    /// The same text, pictures and command id return the Host's original
    /// outcome if it already accepted the turn, and submit it once if the first
    /// request never reached the Host.
    pub fn send_message_with_id(
        &self,
        session_id: SessionId,
        text: impl Into<String>,
        images: Vec<ImageAttachment>,
        command_id: CommandId,
    ) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::SendMessage {
                session_id,
                text: text.into(),
                images,
            },
            command_id,
        )
    }

    /// Write settings fields the Settings query marked editable.
    ///
    /// The edit is a patch keyed by the rows the Host reported, and the answer
    /// carries the resolution the next turn will use - the caller does not have
    /// to guess what the Host stored. A refused value comes back as a rejection
    /// and neither document is touched.
    pub fn update_settings(
        &self,
        edits: Vec<crate::runtime::contract::SettingEdit>,
    ) -> Result<crate::runtime::contract::SettingsReport, ClientError> {
        let outcome = self.command(
            None,
            None,
            CommandPayload::UpdateSettings { edits },
            CommandId::new(),
        )?;
        match outcome {
            crate::runtime::contract::CommandOutcome::Accepted { .. } => self.settings(None),
            other => Err(ClientError::Contract(format!(
                "settings write answered with {other:?}"
            ))),
        }
    }

    /// Replace fields of one session's configuration.
    ///
    /// The Host validates the patch against the executor that will run the
    /// turn, so a refused value comes back as a rejection and nothing is
    /// journalled.
    pub fn configure_session(
        &self,
        session_id: SessionId,
        change: crate::runtime::contract::SessionConfigChange,
    ) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::ConfigureSession { session_id, change },
            CommandId::new(),
        )
    }

    /// Fold one session's older history into a checkpoint.
    ///
    /// The summary is produced by the Host's executor, so the outcome arrives
    /// as an event rather than in this answer: the command only asks for it.
    pub fn compact_session(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::CompactSession { session_id },
            CommandId::new(),
        )
    }

    /// Replace one session's goal with a single statement.
    ///
    /// A goal is durable Host state, so the answer is only an accepted outcome:
    /// the whole goal comes back as a `GoalChanged` event, and a client renders
    /// what the Host journalled rather than what it sent.
    pub fn set_goal(
        &self,
        session_id: SessionId,
        objective: impl Into<String>,
    ) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::SetGoal {
                session_id,
                objective: objective.into(),
            },
            CommandId::new(),
        )
    }

    /// Drop one session's goal; a session with no goal has nothing to clear.
    pub fn clear_goal(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::ClearGoal { session_id },
            CommandId::new(),
        )
    }

    /// Rewrite one session's goal without restarting it.
    ///
    /// The state and round count stay, so a corrected objective is not charged
    /// for the rounds already worked.
    pub fn edit_goal(
        &self,
        session_id: SessionId,
        objective: impl Into<String>,
    ) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::EditGoal {
                session_id,
                objective: objective.into(),
            },
            CommandId::new(),
        )
    }

    /// Record the reader's note about one session; blank text clears it.
    ///
    /// The note is durable Host state, so the answer is only an accepted
    /// outcome: the stored note comes back as a `FeedbackChanged` event.
    pub fn set_feedback(
        &self,
        session_id: SessionId,
        text: impl Into<String>,
    ) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::SetFeedback {
                session_id,
                text: text.into(),
            },
            CommandId::new(),
        )
    }

    /// Stop one session's goal; its objective and rounds are kept.
    pub fn pause_goal(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::PauseGoal { session_id },
            CommandId::new(),
        )
    }

    /// Arm a paused or blocked goal again, when its round cap still has room.
    pub fn resume_goal(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::ResumeGoal { session_id },
            CommandId::new(),
        )
    }

    /// Start one goal round: the agent continues the open goal by itself.
    ///
    /// A goal round is an ordinary turn with no reader prompt - its answer
    /// streams into the chat the same way, and the round ends when the turn
    /// ends. The caller keeps pursuing by asking again while the goal stays
    /// active, which is what a client's own goal loop does.
    pub fn advance_goal(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::AdvanceGoal { session_id },
            CommandId::new(),
        )
    }

    /// Cancel one execution.
    pub fn cancel_execution(
        &self,
        session_id: SessionId,
        execution_id: crate::runtime::ids::ExecutionId,
    ) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::CancelExecution { execution_id },
            CommandId::new(),
        )
    }

    /// Put one text into a running turn's next-step inbox.
    pub fn steer(
        &self,
        session_id: SessionId,
        execution_id: crate::runtime::ids::ExecutionId,
        text: String,
    ) -> Result<CommandOutcome, ClientError> {
        self.control(
            Some(session_id),
            ControlPayload::Steer { execution_id, text },
        )
    }

    /// Approve or reject a pending approval, echoing the digest the operator saw.
    pub fn decide_approval(
        &self,
        session_id: SessionId,
        approval: &crate::runtime::contract::ApprovalView,
        approve: bool,
        note: Option<String>,
    ) -> Result<CommandOutcome, ClientError> {
        self.control(
            Some(session_id),
            ControlPayload::DecideApproval {
                approval_id: approval.approval_id,
                decision: if approve {
                    crate::runtime::contract::ApprovalVerdict::Approve
                } else {
                    crate::runtime::contract::ApprovalVerdict::Reject
                },
                action_digest: approval.action_digest.clone(),
                note,
            },
        )
    }

    /// Stop one background job the Host's turns started.
    ///
    /// A kill is a control, not a query, because it ends a process: the
    /// Host's audit record and its authorization both apply, and a client
    /// that could only read the roster could never free a machine the model
    /// left busy. The outcome is a conflict when the job already settled or
    /// the roster never held it, which the pane reports rather than retries.
    pub fn kill_job(
        &self,
        session_id: Option<SessionId>,
        job_id: &str,
    ) -> Result<CommandOutcome, ClientError> {
        self.control(
            session_id,
            ControlPayload::KillJob {
                job_id: job_id.to_string(),
            },
        )
    }

    /// Ask the Host to drain and stop.
    pub fn shutdown(
        &self,
        mode: crate::runtime::contract::ShutdownMode,
    ) -> Result<CommandOutcome, ClientError> {
        self.control(None, ControlPayload::Shutdown { mode })
    }

    /// Send one command.
    pub fn command(
        &self,
        session_id: Option<SessionId>,
        expected_version: Option<u64>,
        payload: CommandPayload,
        command_id: CommandId,
    ) -> Result<CommandOutcome, ClientError> {
        let target = self.target(session_id);
        let envelope = CommandEnvelope {
            command_id,
            client_instance_id: self.inner.client_instance_id,
            target,
            expected_version,
            payload,
        };
        match self.request(Request::Command(envelope))? {
            Response::Command(outcome) => Ok(outcome),
            other => Err(ClientError::Contract(format!(
                "command answered with {other:?}"
            ))),
        }
    }

    /// Send one privileged control.
    pub fn control(
        &self,
        session_id: Option<SessionId>,
        payload: ControlPayload,
    ) -> Result<CommandOutcome, ClientError> {
        let target = self.target(session_id);
        let envelope = ControlEnvelope {
            command_id: CommandId::new(),
            client_instance_id: self.inner.client_instance_id,
            target,
            expected_version: None,
            payload,
        };
        match self.request(Request::Control(envelope))? {
            Response::Command(outcome) => Ok(outcome),
            other => Err(ClientError::Contract(format!(
                "control answered with {other:?}"
            ))),
        }
    }

    /// Read one projection.
    pub fn query(
        &self,
        session_id: Option<SessionId>,
        payload: QueryPayload,
    ) -> Result<QueryResult, ClientError> {
        self.query_within(session_id, payload, REQUEST_TIMEOUT)
    }

    /// Read one projection, waiting at most `timeout`.
    pub fn query_within(
        &self,
        session_id: Option<SessionId>,
        payload: QueryPayload,
        timeout: Duration,
    ) -> Result<QueryResult, ClientError> {
        let envelope = QueryEnvelope {
            target: self.target(session_id),
            payload,
        };
        match self.request_within(Request::Query(envelope), timeout)? {
            Response::Query(result) => Ok(result),
            Response::QueryRejected(rejection) => Err(rejection_error(rejection)),
            other => Err(ClientError::Contract(format!(
                "query answered with {other:?}"
            ))),
        }
    }

    /// Every session summary, newest activity first.
    pub fn sessions(&self) -> Result<Vec<crate::runtime::contract::SessionSummary>, ClientError> {
        match self.query(None, QueryPayload::ListSessions)? {
            QueryResult::Sessions { sessions } => Ok(sessions),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The workspace's bin: the parked sessions, newest activity first.
    pub fn trash(&self) -> Result<Vec<crate::runtime::contract::SessionSummary>, ClientError> {
        match self.query(None, QueryPayload::Trash)? {
            QueryResult::Sessions { sessions } => Ok(sessions),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The workspace's archived sessions: the sidebar's Archived filter,
    /// newest activity first.
    pub fn archived(&self) -> Result<Vec<crate::runtime::contract::SessionSummary>, ClientError> {
        match self.query(None, QueryPayload::Archived)? {
            QueryResult::Sessions { sessions } => Ok(sessions),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// One session's full projection, `None` when it does not exist.
    pub fn session(
        &self,
        session_id: SessionId,
    ) -> Result<Option<crate::runtime::contract::SessionProjection>, ClientError> {
        match self.query(Some(session_id), QueryPayload::Session { session_id })? {
            QueryResult::Session { session } => Ok(session.map(|session| *session)),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// One session's projection sized for a timeline.
    ///
    /// Same projection as [`Self::session`] with each tool call's arguments and
    /// output cut to a preview. A client that paints one compact row per call -
    /// the terminal transcript - never reads a long run's tool text, and
    /// shipping it is what made a cold open of a big chat take tens of
    /// seconds. The full record is one [`Self::call_detail`] away.
    ///
    /// A Host that predates the timeline form answers the full projection
    /// instead: slower on a huge session, never wrong.
    pub fn session_timeline(
        &self,
        session_id: SessionId,
    ) -> Result<Option<crate::runtime::contract::SessionProjection>, ClientError> {
        self.session_timeline_within(session_id, REQUEST_TIMEOUT)
    }

    /// The timeline form of a session, waiting at most `timeout`.
    pub(crate) fn session_timeline_page(
        &self,
        session_id: SessionId,
        count: u64,
        known: Option<u64>,
        timeout: Duration,
    ) -> Result<Option<crate::runtime::contract::SessionProjection>, ClientError> {
        match self.query_within(
            Some(session_id),
            QueryPayload::SessionTimeline {
                session_id,
                count,
                known,
            },
            timeout,
        ) {
            Ok(QueryResult::Session { session }) => Ok(session.map(|session| *session)),
            Ok(other) => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn session_timeline_within(
        &self,
        session_id: SessionId,
        timeout: Duration,
    ) -> Result<Option<crate::runtime::contract::SessionProjection>, ClientError> {
        match self.query_within(
            Some(session_id),
            QueryPayload::SessionTimeline {
                session_id,
                count: 0,
                known: None,
            },
            timeout,
        ) {
            Ok(QueryResult::Session { session }) => Ok(session.map(|session| *session)),
            Ok(other) => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
            Err(error) if older_host(&error) => self.session(session_id),
            Err(error) => Err(error),
        }
    }

    /// One tool call's complete record, previews and all.
    ///
    /// The timeline projection carries a preview; a reader who opens the call's
    /// detail pane asks for the record itself. `None` when the call is gone or
    /// the Host predates the query, in which case the preview is what the pane
    /// shows.
    pub fn call_detail(
        &self,
        session_id: SessionId,
        index: usize,
    ) -> Result<Option<crate::runtime::contract::ToolCallView>, ClientError> {
        match self.query(
            Some(session_id),
            QueryPayload::CallDetail { session_id, index },
        ) {
            Ok(QueryResult::CallDetail { call }) => Ok(call.map(|call| *call)),
            Ok(other) => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
            Err(error) if older_host(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// One stored picture: the bytes a timeline row only labels.
    ///
    /// The timeline ships a name and a size per picture; a reader who opens one
    /// row asks for that picture alone, and the answer is the store's own data
    /// URL. `None` when the Host predates the query, which leaves the row's
    /// label as the whole of what this client can draw.
    pub fn image(
        &self,
        session_id: SessionId,
        row: usize,
        index: usize,
    ) -> Result<Option<ImageView>, ClientError> {
        match self.query(
            Some(session_id),
            QueryPayload::Image {
                session_id,
                row,
                index,
            },
        ) {
            Ok(QueryResult::Image { image }) => Ok(Some(image)),
            Ok(other) => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
            Err(error) if older_host(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// One page of a session's stored trajectory log, newest page first.
    ///
    /// The window's Trajectory tab pages the same Parquet rows; a terminal
    /// reads them here so it can show the log beyond the message window it
    /// holds.
    pub fn trajectory_page(
        &self,
        session_id: SessionId,
        page: usize,
    ) -> Result<(Vec<crate::runtime::contract::TrajectoryRowView>, usize), ClientError> {
        match self.query(
            Some(session_id),
            QueryPayload::TrajectoryPage { session_id, page },
        )? {
            QueryResult::Trajectory { rows, pages } => Ok((rows, pages)),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// Load one older page of a session's stored transcript.
    pub fn load_older(
        &self,
        session_id: SessionId,
        count: usize,
    ) -> Result<Option<crate::runtime::contract::SessionProjection>, ClientError> {
        match self.query(
            Some(session_id),
            QueryPayload::LoadOlder { session_id, count },
        )? {
            QueryResult::Session { session } => Ok(session.map(|session| *session)),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// Load one older page in the timeline form: previews, not whole calls.
    ///
    /// A Host that predates the form answers the full page instead.
    pub fn load_older_timeline(
        &self,
        session_id: SessionId,
        count: usize,
    ) -> Result<Option<crate::runtime::contract::SessionProjection>, ClientError> {
        match self.query(
            Some(session_id),
            QueryPayload::LoadOlderTimeline { session_id, count },
        ) {
            Ok(QueryResult::Session { session }) => Ok(session.map(|session| *session)),
            Ok(other) => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
            Err(error) if older_host(&error) => self.load_older(session_id, count),
            Err(error) => Err(error),
        }
    }

    /// Models and presets a session on this Host may be configured with.
    pub fn catalogue(&self) -> Result<crate::runtime::contract::CatalogueView, ClientError> {
        match self.query(None, QueryPayload::Catalogue)? {
            QueryResult::Catalogue { catalogue } => Ok(catalogue),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The workspace's durable memories, listed or recalled.
    ///
    /// `None` lists the records newest first, the way the desktop Memory pane
    /// opens; text runs the kernel's hybrid recall, which is the same ranking a
    /// turn's context assembly asks for.
    pub fn memories(
        &self,
        query: Option<&str>,
    ) -> Result<crate::runtime::contract::MemoryReport, ClientError> {
        let payload = QueryPayload::Memories {
            query: query.map(str::to_string),
        };
        match self.query(None, payload)? {
            QueryResult::Memories { report } => Ok(report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// One directory of the workspace the Host serves, or one file in it.
    ///
    /// The path is relative to the Host's root and resolved there, so a client
    /// never joins a path itself and the Host classifies a file before it reads
    /// it: the terminal refuses exactly what the desktop editor refuses.
    pub fn files(
        &self,
        path: &str,
    ) -> Result<crate::runtime::contract::WorkspaceReport, ClientError> {
        let payload = QueryPayload::Files {
            path: path.to_string(),
        };
        match self.query(None, payload)? {
            QueryResult::Files { report } => Ok(report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The workspace's changed files, or one path's comparison.
    ///
    /// This is the desktop Diff tab's two answers in one query: no path asks
    /// what the working copy changed, and a path asks for that file's unified
    /// comparison. Both are read by the Host's own VCS call, against the same
    /// baseline its Files tree badges, so a terminal never computes a diff of
    /// its own.
    pub fn diff(
        &self,
        path: &str,
    ) -> Result<crate::runtime::contract::WorkspaceDiffView, ClientError> {
        let payload = QueryPayload::Diff {
            path: path.to_string(),
        };
        match self.query(None, payload)? {
            QueryResult::Diff { view } => Ok(view),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The delegated child runs one conversation started, or every run this
    /// Host holds when no conversation is named.
    ///
    /// The desktop reads the same registry directly, through its task graph
    /// and header; a client that attached to this Host has no way to see it, so
    /// the answer travels.
    pub fn subagents(
        &self,
        session_id: Option<SessionId>,
    ) -> Result<crate::runtime::contract::SubagentReport, ClientError> {
        match self.query(None, QueryPayload::Subagents { session_id })? {
            QueryResult::Subagents { report } => Ok(report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The workspace's durable task board: the desktop Tasks card's data.
    ///
    /// The board is workspace-wide, not session-wide, exactly as it is on the
    /// desktop: a scheduled task outlives the session that created it, so
    /// scoping the rows to the open session would hide the work still to come.
    pub fn tasks(&self) -> Result<crate::runtime::contract::TaskBoardReport, ClientError> {
        match self.query(None, QueryPayload::Tasks)? {
            QueryResult::Tasks { report } => Ok(report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// One task's full record: the desktop Tasks card's expanded row.
    ///
    /// The board row is the summary; this asks for the record behind it - the
    /// objective, the dependencies, the caps and the attempt history - so a
    /// terminal opens the task the desktop opens instead of re-reading a
    /// one-line row. The Host answers `unknown` for an id no record carries,
    /// which is a fact the pane shows rather than an error this client raises.
    pub fn task_detail(
        &self,
        id: &str,
    ) -> Result<crate::runtime::contract::TaskDetailReport, ClientError> {
        match self.query(None, QueryPayload::TaskDetail { id: id.to_string() })? {
            QueryResult::TaskDetail { report } => Ok(*report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The settings the Host's turns resolve from, as a settings pane reads
    /// them.
    ///
    /// `section` names one rail cell; `None` lists every section. The report is
    /// the Host's own resolution of its settings documents, so a terminal and
    /// the desktop settings dialog read the same value for the same row instead
    /// of two reads that could drift.
    pub fn settings(
        &self,
        section: Option<&str>,
    ) -> Result<crate::runtime::contract::SettingsReport, ClientError> {
        let payload = QueryPayload::Settings {
            section: section.map(str::to_string),
        };
        match self.query(None, payload)? {
            QueryResult::Settings { report } => Ok(*report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The extensions this build installed, and whether each is in force.
    ///
    /// The roster is the extension host's own status rows, so a terminal and
    /// the desktop settings list cannot disagree about which package is active
    /// or which tool each one added.
    pub fn extensions(&self) -> Result<crate::runtime::contract::ExtensionsReport, ClientError> {
        match self.query(None, QueryPayload::Extensions)? {
            QueryResult::Extensions { report } => Ok(report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The federation node this build runs, its peers and their grants.
    ///
    /// The report is the desktop Federation tab's data: the same identity file
    /// and the same peer store, read through the executor that serves this Host.
    pub fn federation(&self) -> Result<FederationReport, ClientError> {
        match self.query(None, QueryPayload::Federation)? {
            QueryResult::Federation { report } => Ok(report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// One session's latest sealed review: the desktop Review tab's data.
    ///
    /// `change` names the change whose prepared diff the report should carry -
    /// the id the list printed, or the path a reader typed. Passing `None`
    /// lists the changeset without building any diff.
    pub fn review(
        &self,
        session_id: SessionId,
        change: Option<&str>,
    ) -> Result<crate::runtime::contract::ReviewReport, ClientError> {
        let payload = QueryPayload::Review {
            session_id,
            change: change.map(str::to_string),
        };
        match self.query(Some(session_id), payload)? {
            QueryResult::Review { report } => Ok(*report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The browser's page: what the agent's browser tools last read.
    ///
    /// The browser belongs to the Host process, not to a session, so the query
    /// names no session and a client shows the same page whichever chat is
    /// open - the way one desktop window's Browser tab serves every chat.
    pub fn browser(&self) -> Result<crate::runtime::contract::BrowserView, ClientError> {
        match self.query(None, QueryPayload::Browser)? {
            QueryResult::Browser { view } => Ok(*view),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The Host's live background-job roster.
    ///
    /// `session_id` filters to one conversation's jobs, which is the desktop
    /// header chip's own scope; `None` reads every job the Host holds. The
    /// roster lives in the executor's memory and is not journalled, so an
    /// `unsupported` state means this build carries no job registry - not an
    /// empty roster.
    pub fn jobs(
        &self,
        session_id: Option<SessionId>,
    ) -> Result<crate::runtime::contract::JobReport, ClientError> {
        // The envelope carries no session, the way the child-run roster's
        // does not: the filter is the payload's, and a query that named a
        // conversation in the target would also pull this client into the
        // Host's discovery sweep for a chat it is not displaying.
        match self.query(None, QueryPayload::Jobs { session_id })? {
            QueryResult::Jobs { report } => Ok(report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// One background job's captured output tail.
    ///
    /// `max_bytes` bounds the answer: `None` reads the whole ring, which is
    /// already bounded by the registry. An id the roster no longer holds
    /// answers `unknown`, a fact the pane shows instead of an error.
    pub fn job_output(
        &self,
        job_id: &str,
        max_bytes: Option<usize>,
    ) -> Result<crate::runtime::contract::JobOutputView, ClientError> {
        match self.query(
            None,
            QueryPayload::JobOutput {
                job_id: job_id.to_string(),
                max_bytes,
            },
        )? {
            QueryResult::JobOutput { output } => Ok(*output),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// Host lifecycle and activity.
    pub fn status(&self) -> Result<HostStatus, ClientError> {
        match self.query(None, QueryPayload::HostStatus)? {
            QueryResult::Host { status } => Ok(status),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// Pending approvals for one session.
    pub fn pending_approvals(
        &self,
        session_id: Option<SessionId>,
    ) -> Result<Vec<crate::runtime::contract::ApprovalView>, ClientError> {
        match self.query(session_id, QueryPayload::PendingApprovals { session_id })? {
            QueryResult::Approvals { approvals } => Ok(approvals),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// Subscribe to committed events from `cursor` (or from the head).
    ///
    /// A `CursorExpired` answer carries the reconciliation snapshot; the caller
    /// replaces its state with it and resubscribes from `head`.
    pub fn subscribe(&self, cursor: Option<Cursor>) -> Result<Response, ClientError> {
        self.request(Request::Subscribe(Subscribe { cursor }))
    }

    /// Drop one subscription.
    pub fn unsubscribe(&self, subscription_id: u64) -> Result<Response, ClientError> {
        self.request(Request::Unsubscribe { subscription_id })
    }

    /// Liveness check.
    pub fn ping(&self) -> Result<Response, ClientError> {
        self.request(Request::Ping)
    }
}

/// The idempotency key on a mutation whose response may be lost in transit.
fn command_id(request: &Request) -> Option<crate::runtime::ids::CommandId> {
    match request {
        Request::Command(envelope) => Some(envelope.command_id),
        Request::Control(envelope) => Some(envelope.command_id),
        _ => None,
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.pending.closed.store(true, Ordering::SeqCst);
        // The reader thread holds its own clone of the queue, so dropping this
        // half would not end the connection: the Host would keep serving a
        // client that is gone until the heartbeat stopped. Closing this end is
        // what tells it, and the reader thread then reads end of stream and
        // releases the last mapping.
        if let Ok(writer) = self.writer.lock() {
            writer.close();
        }
    }
}

/// A client registration for the terminal interface.
#[must_use]
pub fn tui_info() -> ClientInfo {
    ClientInfo {
        name: "bsh-tui".to_string(),
        kind: ClientKind::Tui,
        version: env!("CARGO_PKG_VERSION").to_string(),
    }
}

fn classify(response: Response) -> Result<Response, ClientError> {
    match response {
        Response::Error(error) => Err(ClientError::Protocol(error)),
        Response::QueryRejected(rejection) => Err(rejection_error(rejection)),
        other => Ok(other),
    }
}

/// Keep contract error classes visible to application clients.
fn rejection_error(rejection: crate::runtime::contract::Rejection) -> ClientError {
    use crate::runtime::contract::RejectionCode;
    match rejection.code {
        RejectionCode::Conflict
        | RejectionCode::ApprovalDigestMismatch
        | RejectionCode::ApprovalExpired
        | RejectionCode::ApprovalAlreadyDecided => ClientError::Conflict(rejection),
        RejectionCode::Unauthorized => ClientError::Forbidden(rejection),
        _ => ClientError::Rejected(rejection),
    }
}

fn accepted_operation(outcome: &CommandOutcome) -> Result<String, ClientError> {
    match outcome {
        CommandOutcome::Accepted { operation_id, .. } => Ok(operation_id.to_string()),
        CommandOutcome::Rejected { rejection, .. } => Err(rejection_error(rejection.clone())),
    }
}

/// The outcome of a mutation, read as the success path its caller needs.
///
/// A refusal travels back as an `Ok` outcome that carries a rejection, because
/// nothing was mutated and the answer is still an answer. A terminal that
/// renders a command's effect therefore has to ask this question first:
/// `Ok(_)` alone says the Host replied, not that it accepted.
pub(crate) fn accepted(outcome: &CommandOutcome) -> Result<(), ClientError> {
    match outcome {
        CommandOutcome::Accepted { .. } => Ok(()),
        CommandOutcome::Rejected { rejection, .. } => Err(rejection_error(rejection.clone())),
    }
}

fn write_request(writer: &mut Conn, request_id: u64, request: &Request) -> Result<(), ClientError> {
    let frame = ClientFrame {
        request_id,
        request: request.clone(),
    };
    let mut bytes = serde_json::to_vec(&frame)
        .map_err(|error| ClientError::Contract(format!("request cannot be encoded: {error}")))?;
    // One buffer, one write: the frame reaches the Host whole or the first
    // attempt publishes nothing, which is what lets a failure say which.
    bytes.push(b'\n');
    writer.write_all(&bytes).map_err(link_error)?;
    writer.flush()?;
    Ok(())
}

/// A transport failure, in the classes this client promises its callers.
fn link_error(error: std::io::Error) -> ClientError {
    match error.kind() {
        // The Host's end is closed or silent: this is the disconnection a
        // broken socket was, and the caller's retry story is the same one.
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::TimedOut => ClientError::Closed,
        _ => ClientError::Io(error),
    }
}

fn read_welcome(frames: &mut FrameReader, reader: &mut Conn) -> Result<Welcome, ClientError> {
    let bytes = frames
        .next(reader, MAX_RESPONSE_BYTES)?
        .ok_or(ClientError::Closed)?;
    match serde_json::from_slice::<ServerFrame>(&bytes) {
        Ok(ServerFrame::Response(ResponseFrame {
            response: Response::Welcome(welcome),
            ..
        })) => Ok(welcome),
        Ok(ServerFrame::Response(ResponseFrame { response, .. })) => match classify(response) {
            Err(error) => Err(error),
            Ok(other) => Err(ClientError::Contract(format!(
                "registration answered with {other:?}"
            ))),
        },
        Ok(other) => Err(ClientError::Contract(format!(
            "registration answered with {other:?}"
        ))),
        Err(error) => Err(ClientError::Contract(format!(
            "malformed registration answer: {error}"
        ))),
    }
}

/// The client's end of the connection queue (RFC-015).
///
/// `Read` and `Write` are the blocking shape the rest of this file already
/// speaks, and they keep the two facts a socket gave: a read returns 0 only
/// after the Host closed its end and the ring is drained, and a write either
/// lands or fails with a broken pipe. What changed is the cost - a frame is a
/// copy into shared memory rather than a write syscall - and the failure the
/// first one carries: a Host that died without closing is noticed by its
/// heartbeat stopping, not by a signal.
pub(crate) struct Link {
    queue: Arc<Queue>,
    liveness: Liveness,
    /// How long the next idle wait sleeps, doubling up to [`POLL_MAX`].
    poll: Duration,
}

impl Link {
    /// Create this client's queue in the Host's connection directory.
    fn open(endpoint: &Endpoint) -> Result<Self, ClientError> {
        let queue =
            Queue::create_in(&endpoint.queue_dir).map_err(|error| ClientError::Connect {
                path: endpoint.queue_dir.display().to_string(),
                source: std::io::Error::other(error.to_string()),
            })?;
        Ok(Self::from_queue(queue))
    }

    fn from_queue(queue: Queue) -> Self {
        let liveness = Liveness::new(&queue);
        Self {
            queue: Arc::new(queue),
            liveness,
            poll: POLL_MIN,
        }
    }

    fn from_shared(queue: Arc<Queue>) -> Self {
        let liveness = Liveness::new(&queue);
        Self {
            queue,
            liveness,
            poll: POLL_MIN,
        }
    }

    /// Tell the Host this end is done; it reads end of stream after draining.
    fn close(&self) {
        self.queue.close();
    }

    /// Whether the Host's heartbeat stopped moving.
    fn peer_gone(&mut self) -> bool {
        self.liveness.stale(&self.queue, PEER_SILENCE)
    }

    /// Wait one poll interval, publishing this end's heartbeat on the way.
    fn idle(&mut self) {
        self.queue.beat();
        std::thread::sleep(self.poll);
        self.poll = (self.poll * 2).min(POLL_MAX);
    }
}

impl Clone for Link {
    fn clone(&self) -> Self {
        Self::from_shared(Arc::clone(&self.queue))
    }
}

impl std::io::Read for Link {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let mut closed_for = Duration::ZERO;
        loop {
            let read = self.queue.read(out);
            if read > 0 {
                self.poll = POLL_MIN;
                return Ok(read);
            }
            if self.queue.peer_closed() {
                // The close and the last frame are two separate stores, so an
                // end that already closed may still have published a frame
                // this round read. Only an empty ring for the whole grace
                // window is the end of stream.
                if closed_for >= CLOSE_GRACE {
                    return Ok(0);
                }
            } else if self.peer_gone() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the Runtime Host stopped answering",
                ));
            }
            let waiting_since = std::time::Instant::now();
            self.idle();
            if self.queue.peer_closed() {
                closed_for += waiting_since.elapsed();
            } else {
                closed_for = Duration::ZERO;
            }
        }
    }
}

impl std::io::Write for Link {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        loop {
            // Before the ring, never after: a frame this end cannot deliver
            // must not look like one it published.
            if self.queue.peer_closed() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "the Runtime Host closed the connection",
                ));
            }
            let written = self.queue.write(bytes);
            if written > 0 {
                self.poll = POLL_MIN;
                return Ok(written);
            }
            if self.peer_gone() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "the Runtime Host stopped answering",
                ));
            }
            self.idle();
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        // A write is visible to the Host the moment the ring's position is
        // published, so there is nothing left to flush.
        Ok(())
    }
}

/// The connection this client holds: the queue, read and written in place.
type Conn = Link;

/// Newline-delimited frame reader over the connection.
#[derive(Default)]
struct FrameReader {
    buf: Vec<u8>,
    /// Bytes at the front of `buf` already searched for this frame's newline.
    scanned: usize,
}

impl FrameReader {
    fn next<R: std::io::Read>(
        &mut self,
        reader: &mut R,
        limit: usize,
    ) -> Result<Option<Vec<u8>>, std::io::Error> {
        // self.buf owns every byte read past the previous newline: one read can
        // carry the tail of this frame and the head of the next, and a buffer
        // rebuilt per call would throw that tail away.
        let mut chunk = [0u8; 8 * 1024];
        loop {
            // Only the bytes appended since the last pass can hold the newline.
            // Searching the whole buffer on every read made one frame quadratic
            // in its own size: a 3.7 MB timeline frame arrives in ~460 socket
            // reads, and re-scanning what was already searched cost seconds
            // before the reader ever got to decode it.
            let newline = self.buf[self.scanned..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map(|offset| self.scanned + offset);
            if let Some(end) = newline {
                // Hand the frame out and keep the tail in place: the bytes
                // after the newline move once, the frame itself not at all.
                let tail = self.buf.split_off(end + 1);
                let mut frame = std::mem::replace(&mut self.buf, tail);
                frame.truncate(end);
                self.scanned = 0;
                return Ok(Some(frame));
            }
            self.scanned = self.buf.len();
            if self.buf.len() > limit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("frame exceeds the {limit}-byte limit"),
                ));
            }
            let read = reader.read(&mut chunk)?;
            if read == 0 {
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "frame ended without a newline",
                    ))
                };
            }
            self.buf.extend_from_slice(&chunk[..read]);
        }
    }
}

/// Whether an error is a Host that does not speak a newer query.
///
/// An older Host answers a query it never knew with a protocol rejection;
/// anything else - a closed socket, a refused access - is a real failure and is
/// not retried through a second call.
fn older_host(error: &ClientError) -> bool {
    matches!(error, ClientError::Protocol(_) | ClientError::Rejected(_))
}

#[cfg(test)]
mod tests {
    use super::{FrameReader, MAX_RESPONSE_BYTES};
    use std::io::{Read, Result as IoResult};

    /// A source that hands out at most `chunk` bytes per read, the way a ring
    /// returns a multi-megabyte frame in pieces.
    struct Trickle {
        bytes: Vec<u8>,
        at: usize,
        chunk: usize,
        stall_after: Option<usize>,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
            if self.stall_after.is_some_and(|limit| self.at >= limit) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "the peer stopped sending mid-frame",
                ));
            }
            let len = self.chunk.min(buf.len()).min(self.bytes.len() - self.at);
            buf[..len].copy_from_slice(&self.bytes[self.at..self.at + len]);
            self.at += len;
            Ok(len)
        }
    }

    fn trickle(bytes: Vec<u8>, chunk: usize) -> Trickle {
        Trickle {
            bytes,
            at: 0,
            chunk,
            stall_after: None,
        }
    }

    #[test]
    fn a_frame_spanning_many_reads_arrives_whole() {
        // Larger than several 8 KiB reads, the shape of a cold session open.
        let frame = vec![b'x'; 200_000];
        let mut wire = frame.clone();
        wire.push(b'\n');
        wire.extend_from_slice(b"next\n");
        let mut source = trickle(wire, 700);
        let mut frames = FrameReader::default();
        let first = frames.next(&mut source, MAX_RESPONSE_BYTES).expect("frame");
        assert_eq!(first, Some(frame));
        // The byte after the newline is the next frame, not a re-read of the tail.
        let second = frames.next(&mut source, MAX_RESPONSE_BYTES).expect("frame");
        assert_eq!(second, Some(b"next".to_vec()));
        assert_eq!(
            frames.next(&mut source, MAX_RESPONSE_BYTES).expect("eof"),
            None
        );
    }

    #[test]
    fn a_frame_that_is_not_whole_keeps_every_byte_searched_once() {
        // The reader never re-walks bytes it already searched for the newline:
        // after a read it does not use, `scanned` is the whole buffer.
        let mut source = trickle(vec![b'x'; 40_000], 1_000);
        source.stall_after = Some(10_000);
        let mut frames = FrameReader::default();
        assert!(
            frames.next(&mut source, MAX_RESPONSE_BYTES).is_err(),
            "a peer that stops mid-frame is an error, not a short frame"
        );
        assert_eq!(frames.buf.len(), 10_000);
        assert_eq!(
            frames.scanned,
            frames.buf.len(),
            "every byte held is already searched, so the next read scans only what it appends"
        );
    }

    #[test]
    fn an_oversized_frame_is_refused_before_it_is_buffered_whole() {
        let mut source = trickle(vec![b'x'; 20_000], 1_000);
        let mut frames = FrameReader::default();
        let error = frames.next(&mut source, 4_000).expect_err("limit");
        assert!(error.to_string().contains("frame exceeds"));
    }

    /// A refusal arrives as an `Ok` outcome that carries the rejection, so a
    /// client that renders a command's effect must ask [`accepted`] rather than
    /// match `Ok(_)`: matching `Ok(_)` would report a mutation the Host never
    /// made, and would drop the message that says why it did not.
    #[test]
    fn a_rejected_outcome_is_not_an_acceptance() {
        use super::{ClientError, accepted};
        use crate::runtime::contract::{CommandOutcome, Rejection, RejectionCode};
        use crate::runtime::ids::{CommandId, OperationId};

        let done = CommandOutcome::Accepted {
            command_id: CommandId::new(),
            operation_id: OperationId::new("op-1"),
            accepted_at: chrono::Utc::now(),
        };
        assert!(accepted(&done).is_ok(), "an acceptance is the success path");

        let refused = CommandOutcome::Rejected {
            command_id: CommandId::new(),
            rejection: Rejection {
                code: RejectionCode::Conflict,
                message: "session already has a goal in state active".to_string(),
            },
        };
        let error = accepted(&refused).expect_err("a refusal is not an acceptance");
        assert!(
            matches!(error, ClientError::Conflict(_)),
            "the refusal keeps its contract class: {error:?}"
        );
        assert!(
            error.to_string().contains("already has a goal"),
            "the Host's reason survives: {error}"
        );
    }
}
