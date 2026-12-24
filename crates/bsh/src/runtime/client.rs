//! Blocking client for the Runtime Host over local IPC.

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
    ImageView, PrincipalView, ProtocolError, ProtocolErrorCode, QueryEnvelope, QueryPayload,
    QueryResult, Request, Response, ResponseFrame, ServerFrame, Subscribe, Target, Welcome,
};
use crate::runtime::endpoint::{Endpoint, EndpointError};
use crate::runtime::ids::{ClientInstanceId, CommandId, HostInstanceId, SessionId, WorkspaceId};
use crate::runtime::queue::{CLOSE_GRACE, Liveness, PEER_SILENCE, POLL_MAX, POLL_MIN, Queue};

/// How long one request may wait for its response.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The largest response this client accepts.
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
    /// The largest decoded image the Host admits, as the handshake reported it.
    max_image_bytes: usize,
    /// The most encoded image bytes one message may carry, as advertised.
    max_message_image_bytes: usize,
    /// The most images one message may carry, as advertised.
    max_message_images: usize,
}

/// A connected client of one Runtime Host.
#[derive(Clone)]
pub struct RuntimeClient {
    inner: Arc<Inner>,
}

impl RuntimeClient {
    /// Discover the Host that serves `data_dir`, connect and register.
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
        let hello_frame = encode_request(1, &hello, None)?;
        write_bytes(&mut write_half, &hello_frame)?;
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
            max_frame_bytes: welcome.max_frame_bytes.max(1024),
            max_image_bytes: welcome.max_image_bytes,
            max_message_image_bytes: welcome.max_message_image_bytes,
            max_message_images: welcome.max_message_images,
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
    #[must_use]
    pub fn max_frame_bytes(&self) -> usize {
        self.inner.max_frame_bytes
    }

    /// The largest payload one attached image may carry, in decoded bytes.
    #[must_use]
    pub fn max_image_bytes(&self) -> usize {
        self.inner.max_image_bytes
    }

    /// The most encoded image bytes one message may carry.
    #[must_use]
    pub fn max_message_image_bytes(&self) -> usize {
        self.inner.max_message_image_bytes
    }

    /// The most images one message may carry.
    #[must_use]
    pub fn max_message_images(&self) -> usize {
        self.inner.max_message_images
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
        // Encode and bound the frame before registering a waiter or writing a
        // byte, so a refused size leaves the command out of doubt.
        let bytes = encode_request(request_id, &request, Some(self.inner.max_frame_bytes))?;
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
            if let Err(error) = write_bytes(&mut writer, &bytes) {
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
    pub fn trash_session(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::TrashSession { session_id },
            CommandId::new(),
        )
    }

    /// Take one parked session back out of the bin.
    pub fn restore_session(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::RestoreSession { session_id },
            CommandId::new(),
        )
    }

    /// Drop one parked session for good.
    pub fn purge_session(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::PurgeSession { session_id },
            CommandId::new(),
        )
    }

    /// Pin one session ahead of the unpinned rows, or unpin it.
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
    pub fn send_message(
        &self,
        session_id: SessionId,
        text: impl Into<String>,
        images: Vec<ImageAttachment>,
    ) -> Result<CommandOutcome, ClientError> {
        self.send_message_with_id(session_id, text, images, CommandId::new())
    }

    /// Retry a user turn with the original idempotency key after an unknown outcome.
    pub fn send_message_with_id(
        &self,
        session_id: SessionId,
        text: impl Into<String>,
        images: Vec<ImageAttachment>,
        command_id: CommandId,
    ) -> Result<CommandOutcome, ClientError> {
        crate::runtime::contract::check_message_images(&images).map_err(|why| {
            ClientError::Rejected(crate::runtime::contract::Rejection {
                code: crate::runtime::contract::RejectionCode::InvalidRequest,
                message: why.to_string(),
            })
        })?;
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
    pub fn compact_session(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.command(
            Some(session_id),
            None,
            CommandPayload::CompactSession { session_id },
            CommandId::new(),
        )
    }

    /// Replace one session's goal with a single statement.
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

    /// Stop every running child agent of one conversation.
    pub fn stop_agents(&self, session_id: SessionId) -> Result<CommandOutcome, ClientError> {
        self.control(Some(session_id), ControlPayload::StopAgents)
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
    pub fn tasks(&self) -> Result<crate::runtime::contract::TaskBoardReport, ClientError> {
        match self.query(None, QueryPayload::Tasks)? {
            QueryResult::Tasks { report } => Ok(report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// One task's full record: the desktop Tasks card's expanded row.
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
    pub fn extensions(&self) -> Result<crate::runtime::contract::ExtensionsReport, ClientError> {
        match self.query(None, QueryPayload::Extensions)? {
            QueryResult::Extensions { report } => Ok(report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The federation node this build runs, its peers and their grants.
    pub fn federation(&self) -> Result<FederationReport, ClientError> {
        match self.query(None, QueryPayload::Federation)? {
            QueryResult::Federation { report } => Ok(report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// One session's latest sealed review: the desktop Review tab's data.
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
    pub fn browser(&self) -> Result<crate::runtime::contract::BrowserView, ClientError> {
        match self.query(None, QueryPayload::Browser)? {
            QueryResult::Browser { view } => Ok(*view),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// The Host's live background-job roster.
    pub fn jobs(
        &self,
        session_id: Option<SessionId>,
    ) -> Result<crate::runtime::contract::JobReport, ClientError> {
        match self.query(None, QueryPayload::Jobs { session_id })? {
            QueryResult::Jobs { report } => Ok(report),
            other => Err(ClientError::Contract(format!(
                "unexpected query result {other:?}"
            ))),
        }
    }

    /// One background job's captured output tail.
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
pub(crate) fn accepted(outcome: &CommandOutcome) -> Result<(), ClientError> {
    match outcome {
        CommandOutcome::Accepted { .. } => Ok(()),
        CommandOutcome::Rejected { rejection, .. } => Err(rejection_error(rejection.clone())),
    }
}

/// Serialize one request as a newline-terminated frame, refusing a frame past
/// the Host's advertised bound before any byte reaches the queue.
fn encode_request(
    request_id: u64,
    request: &Request,
    max_frame: Option<usize>,
) -> Result<Vec<u8>, ClientError> {
    let frame = ClientFrame {
        request_id,
        request: request.clone(),
    };
    let mut bytes = serde_json::to_vec(&frame)
        .map_err(|error| ClientError::Contract(format!("request cannot be encoded: {error}")))?;
    // One buffer, one write: the frame reaches the Host whole or the first
    // attempt publishes nothing, which is what lets a failure say which.
    bytes.push(b'\n');
    if let Some(limit) = max_frame
        && bytes.len() > limit
    {
        return Err(ClientError::Protocol(ProtocolError {
            code: ProtocolErrorCode::FrameTooLarge,
            message: format!(
                "request frame is {} bytes, past the {limit}-byte limit this Host reads; send fewer or smaller attachments",
                bytes.len()
            ),
        }));
    }
    Ok(bytes)
}

fn write_bytes(writer: &mut Conn, bytes: &[u8]) -> Result<(), ClientError> {
    writer.write_all(bytes).map_err(link_error)?;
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
        let mut chunk = [0u8; 8 * 1024];
        loop {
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

    #[test]
    fn a_request_frame_past_the_advertised_bound_is_refused_before_writing() {
        let request = super::Request::Ping;
        let encoded = super::encode_request(1, &request, None).expect("encodes");
        let limit = encoded.len();
        assert!(
            super::encode_request(1, &request, Some(limit)).is_ok(),
            "the exact bound is accepted"
        );
        let error = super::encode_request(1, &request, Some(limit - 1))
            .expect_err("one byte past the bound");
        assert!(
            matches!(
                &error,
                crate::runtime::client::ClientError::Protocol(protocol)
                    if protocol.code == crate::runtime::contract::ProtocolErrorCode::FrameTooLarge
            ),
            "{error:?}"
        );
        assert!(error.to_string().contains("frame_too_large"), "{error}");
    }

    #[test]
    fn a_largest_decoded_image_fits_the_default_frame() {
        use crate::runtime::contract::{
            CommandEnvelope, CommandPayload, DEFAULT_MAX_FRAME_BYTES, ImageAttachment,
            MAX_IMAGE_BYTES, Target,
        };
        use crate::runtime::ids::{ClientInstanceId, CommandId, SessionId, WorkspaceId};
        let decoded = MAX_IMAGE_BYTES;
        let len = decoded.div_ceil(3) * 4;
        let pad = match decoded % 3 {
            0 => 0,
            1 => 2,
            _ => 1,
        };
        let mut base64 = "A".repeat(len - pad);
        base64.push_str(&"=".repeat(pad));
        let request = super::Request::Command(CommandEnvelope {
            command_id: CommandId::new(),
            client_instance_id: ClientInstanceId::new(),
            target: Target {
                workspace_id: WorkspaceId::new(),
                session_id: None,
            },
            expected_version: None,
            payload: CommandPayload::SendMessage {
                session_id: SessionId::new(),
                text: "describe this".to_string(),
                images: vec![ImageAttachment {
                    name: "shot.png".to_string(),
                    mime: "image/png".to_string(),
                    base64,
                }],
            },
        });
        let bytes = super::encode_request(1, &request, Some(DEFAULT_MAX_FRAME_BYTES))
            .expect("an image at the documented limit rides the default frame");
        assert!(bytes.len() <= DEFAULT_MAX_FRAME_BYTES);
    }
}
