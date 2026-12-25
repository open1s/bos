//! Host behaviour tests: lifecycle, projections, idempotency, approvals,
//! cancellation and recovery.

use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;

use crate::model::ChatMessage;
use crate::runtime::authz::Principal;
use crate::runtime::config::RuntimeConfig;
use crate::runtime::contract::{
    ApprovalRequest, ApprovalTarget, ApprovalVerdict, CommandEnvelope, CommandOutcome,
    CommandPayload, ControlEnvelope, ControlPayload, Cursor, EventPayload, ExecutionActivity,
    ExecutionStatus, GoalState, HostActivity, HostPhase, HostStatus, ImageAttachment, ImageRef,
    JobOutputView, JobReport, JobRowView, MemoryReport, MemoryView, MessagePart, MessageRole,
    QueryEnvelope, QueryPayload, QueryResult, Rejection, RejectionCode, Request, Response,
    SessionConfig, SessionConfigChange, SessionProjection, SettingEdit, SettingsReport,
    SettingsRowView, SettingsSectionView, ShutdownMode, Subscribe, Target, TaskAttemptView,
    TaskBoardReport, TaskDetailReport, TaskRowView, TaskSectionView, ToolCallStatus,
    WorkspaceChangeView, WorkspaceDiffView, WorkspaceEntryView, WorkspaceReport,
};
use crate::runtime::executor::{TurnContext, TurnError, TurnExecutor, TurnOutput, TurnProgress};
use crate::runtime::host::{
    ApprovalGate, ApprovalHandle, ConnectionContext, MAX_FEEDBACK_NOTE, RuntimeHost,
};
use crate::runtime::ids::{
    ActionDigest, ClientInstanceId, CommandId, ExecutionId, MessageId, OperationId, PayloadHash,
    SessionId, WorkspaceId,
};
use crate::runtime::journal::EventDraft;

/// One Host in a temporary directory, with a connection context like the one
/// the IPC adapter mints after it proves the peer.
struct Fixture {
    host: RuntimeHost,
    ctx: ConnectionContext,
    // Dropped last, after the Host released its files in the directory.
    _dir: TempDir,
}

impl Fixture {
    async fn open() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = runtime_config(&dir);
        let host = RuntimeHost::open(config).await.unwrap();
        Self::new(host, dir)
    }

    /// The same fixture, with the Host running `executor` instead of choosing
    /// one from the configuration.
    async fn open_with(executor: Arc<dyn TurnExecutor>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = runtime_config(&dir);
        let host = RuntimeHost::open_with_executor(config, executor, "test executor".to_string())
            .await
            .unwrap();
        Self::new(host, dir)
    }

    fn new(host: RuntimeHost, dir: TempDir) -> Self {
        let ctx = host.connection(Principal::local(host.local_uid()));
        Self {
            host,
            ctx,
            _dir: dir,
        }
    }

    /// The folder the Host serves: where its desktop-format session store sits.
    fn workspace(&self) -> std::path::PathBuf {
        self._dir.path().join("workspace")
    }

    /// The session as a fresh Store reads it back - the way the window opens a
    /// chat a terminal wrote.
    fn stored_session(&self, id: &str) -> crate::model::Session {
        let mut store = crate::store::Store::open_at(crate::store::sessions_dir(&self.workspace()));
        assert!(
            store.rehydrate(id),
            "the store rehydrates the chat from its log"
        );
        store.session(id).expect("the chat is in the store").clone()
    }

    fn target(&self, session_id: Option<SessionId>) -> Target {
        Target {
            workspace_id: self.host.workspace_id(),
            session_id,
        }
    }

    fn send(&self, request: Request) -> Response {
        self.host.handle_request(&self.ctx, request).response
    }

    fn command(
        &self,
        session_id: Option<SessionId>,
        expected_version: Option<u64>,
        command_id: CommandId,
        payload: CommandPayload,
    ) -> CommandOutcome {
        let envelope = CommandEnvelope {
            command_id,
            client_instance_id: self.ctx.client_instance_id,
            target: self.target(session_id),
            expected_version,
            payload,
        };
        match self.send(Request::Command(envelope)) {
            Response::Command(outcome) => outcome,
            other => panic!("command answered with {other:?}"),
        }
    }

    fn control(&self, session_id: Option<SessionId>, payload: ControlPayload) -> CommandOutcome {
        let envelope = ControlEnvelope {
            command_id: CommandId::new(),
            client_instance_id: self.ctx.client_instance_id,
            target: self.target(session_id),
            expected_version: None,
            payload,
        };
        match self.send(Request::Control(envelope)) {
            Response::Command(outcome) => outcome,
            other => panic!("control answered with {other:?}"),
        }
    }

    fn query(&self, session_id: Option<SessionId>, payload: QueryPayload) -> QueryResult {
        let envelope = QueryEnvelope {
            target: self.target(session_id),
            payload,
        };
        match self.send(Request::Query(envelope)) {
            Response::Query(result) => result,
            other => panic!("query answered with {other:?}"),
        }
    }

    fn status(&self) -> HostStatus {
        match self.query(None, QueryPayload::HostStatus) {
            QueryResult::Host { status } => status,
            other => panic!("status answered with {other:?}"),
        }
    }

    fn session(&self, session_id: SessionId) -> Option<SessionProjection> {
        match self.query(Some(session_id), QueryPayload::Session { session_id }) {
            QueryResult::Session { session } => session.map(|session| *session),
            other => panic!("session answered with {other:?}"),
        }
    }

    /// The store a second interface would open over the folder this Host
    /// serves: another writer of the same chats (#530).
    fn other_writer(&self) -> crate::store::Store {
        let root = std::fs::canonicalize(self.workspace()).unwrap();
        crate::store::Store::open_over(
            &[(
                self.host.workspace_id().to_string(),
                root.display().to_string(),
            )],
            self._dir.path().join("quarantine"),
        )
    }

    /// A chat another writer left in the store, discovered by the Host's next
    /// list query: listed, but still metadata only until a request names it.
    fn cold_chat(&self, title: &str) -> SessionId {
        let mut session = crate::model::Session::new(&self.host.workspace_id().to_string(), title);
        session
            .messages
            .push(ChatMessage::user(format!("a row from {title}")));
        self.other_writer()
            .save(&session)
            .expect("the other writer saves the chat");
        let id: SessionId = session.id.parse().expect("a session id");
        let listed = match self.query(None, QueryPayload::ListSessions) {
            QueryResult::Sessions { sessions } => sessions,
            other => panic!("list answered with {other:?}"),
        };
        assert!(
            listed.iter().any(|row| row.session_id == id),
            "the other writer's chat is listed: {:?}",
            listed.iter().map(|row| &row.title).collect::<Vec<_>>()
        );
        id
    }

    /// The Session query one connection sends, as a thread runs it.
    fn session_request(&self, session_id: SessionId) -> Request {
        Request::Query(QueryEnvelope {
            target: Target {
                workspace_id: self.host.workspace_id(),
                session_id: Some(session_id),
            },
            payload: QueryPayload::Session { session_id },
        })
    }

    fn create_session(&self, title: &str) -> SessionId {
        let outcome = self.command(
            None,
            None,
            CommandId::new(),
            CommandPayload::CreateSession {
                title: title.to_string(),
            },
        );
        accepted(&outcome)
            .to_string()
            .parse()
            .expect("session operation names a uuid")
    }

    /// Commit a `TurnRequested` fact the way an accepted turn does, without
    /// spawning an executor. Used to model a Host that died mid-turn.
    fn request_turn(&self, session_id: SessionId, execution_id: ExecutionId, text: &str) {
        let command_id = CommandId::new();
        let payload = CommandPayload::SendMessage {
            session_id,
            text: text.to_string(),
            images: Vec::new(),
        };
        let mut inner = self.host.core.lock();
        let draft = EventDraft::new(EventPayload::TurnRequested {
            message_id: MessageId::new(),
            text: text.to_string(),
            command_id,
            images: Vec::new(),
            goal_round: false,
            payload_hash: PayloadHash::of(&payload),
        })
        .session(session_id)
        .execution(execution_id)
        .caused_by(command_id);
        self.host
            .core
            .append_and_apply(&mut inner, draft)
            .expect("journal accepts the turn");
        inner.executions.insert(
            execution_id,
            super::ExecutionRecord {
                session_id,
                message_id: MessageId::new(),
                status: ExecutionStatus::Running,
                handle: None,
                steer: super::SteerHandle::default(),
            },
        );
    }
}

fn runtime_config(dir: &TempDir) -> RuntimeConfig {
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace;
    config.echo = true;
    config.shutdown_grace = Duration::from_secs(1);
    config
}

/// An executor that carries a workspace store of one record, so a memory query
/// has an answer that only a real store could give.
struct MemoryExecutor;

#[async_trait::async_trait]
impl TurnExecutor for MemoryExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput {
            text: format!("[memory echo] {}", context.text),
            ..TurnOutput::default()
        })
    }

    fn memories(&self, query: Option<&str>) -> MemoryReport {
        let searching = query.is_some();
        MemoryReport {
            memories: vec![MemoryView {
                id: "memory-1".to_string(),
                content: "the release checklist lives in docs/release.md".to_string(),
                kind: "fact".to_string(),
                scope: "workspace".to_string(),
                scope_id: "w1".to_string(),
                lifecycle: "active".to_string(),
                source: "agent".to_string(),
                revision: 4,
                updated_at: chrono::Utc::now(),
                score: searching.then_some(0.75),
                reasons: if searching {
                    "keyword 0.75".to_string()
                } else {
                    String::new()
                },
            }],
            state: "ready".to_string(),
            error: None,
        }
    }
}

/// An executor that carries a real job registry, so a jobs query proves the
/// Host hands the roster to the client the executor owns rather than inventing
/// one, and a kill proves the control reaches the same object.
struct JobsExecutor {
    registry: Arc<agent::jobs::JobRegistry>,
    /// The job the Host asked this executor to stop, if any: a kill is proved
    /// without signalling a process the test never spawned.
    killed: std::sync::Mutex<Option<String>>,
    /// The session each stop-agents request named: `None` is a whole-roster
    /// stop, and the recorded entries prove the Host reached the registry.
    interrupted: std::sync::Mutex<Vec<Option<String>>>,
}

impl JobsExecutor {
    fn new() -> Self {
        Self {
            registry: Arc::new(agent::jobs::JobRegistry::new()),
            killed: std::sync::Mutex::new(None),
            interrupted: std::sync::Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl TurnExecutor for JobsExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput {
            text: format!("[jobs echo] {}", context.text),
            ..TurnOutput::default()
        })
    }

    fn jobs(&self, session: Option<&str>) -> JobReport {
        let roster = match session {
            Some(session) => self.registry.list_for_session(session),
            None => self.registry.list_all(),
        };
        let running = roster.iter().filter(|job| job.is_running()).count() as u64;
        JobReport {
            state: "ready".to_string(),
            jobs: roster
                .iter()
                .map(|job| JobRowView {
                    job_id: job.id.clone(),
                    tool: job.tool.clone(),
                    command: job.command.clone(),
                    status: job.status.as_str().to_string(),
                    exit_code: job.status.exit_code(),
                    duration_ms: job.duration_ms,
                    started_at: Some(chrono::DateTime::<chrono::Utc>::from(job.started_at_wall)),
                    finished_at: job
                        .finished_at_wall
                        .map(chrono::DateTime::<chrono::Utc>::from),
                    pid: job.pid,
                    output_len: job.output_len,
                    output_dropped: job.output_dropped,
                })
                .collect(),
            running,
            cap: self.registry.job_cap(),
            output_cap: self.registry.output_cap(),
        }
    }

    fn job_output(&self, id: &str, max_bytes: Option<usize>) -> JobOutputView {
        match self.registry.output_tail(id, max_bytes) {
            Some(output) => JobOutputView {
                job_id: id.to_string(),
                text: output.text,
                bytes: output.bytes,
                dropped: output.dropped,
                state: "ready".to_string(),
            },
            None => JobOutputView {
                job_id: id.to_string(),
                state: "unknown".to_string(),
                ..JobOutputView::default()
            },
        }
    }

    fn kill_job(&self, id: &str) -> Result<(), String> {
        if self.registry.job(id).is_none() {
            return Err(format!("no background job carries the id `{id}`"));
        }
        *self.killed.lock().unwrap() = Some(id.to_string());
        Ok(())
    }

    fn interrupt_agents(&self, session: Option<&str>) -> Result<usize, String> {
        self.interrupted
            .lock()
            .unwrap()
            .push(session.map(str::to_string));
        Ok(1)
    }
}

/// An executor that serves one directory, so a files query proves the Host hands
/// the path to the executor and returns its report unchanged.
struct FilesExecutor;

#[async_trait::async_trait]
impl TurnExecutor for FilesExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput {
            text: format!("[files echo] {}", context.text),
            ..TurnOutput::default()
        })
    }

    fn files(&self, path: &str) -> WorkspaceReport {
        if path.is_empty() {
            return WorkspaceReport {
                root: "/Users/me/bos".to_string(),
                state: "dir".to_string(),
                entries: vec![WorkspaceEntryView {
                    name: "src".to_string(),
                    dir: true,
                    size: 0,
                }],
                ..WorkspaceReport::default()
            };
        }
        WorkspaceReport {
            root: "/Users/me/bos".to_string(),
            path: path.to_string(),
            state: "file".to_string(),
            content: Some("// the executor's own text".to_string()),
            ..WorkspaceReport::default()
        }
    }
}

/// An executor whose defaults are distinctive, so a session's committed
/// configuration proves it came from the executor rather than from a constant.
struct ConfiguredExecutor;

#[async_trait::async_trait]
impl TurnExecutor for ConfiguredExecutor {
    async fn execute(&self, _context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput {
            text: "configured".to_string(),
            ..TurnOutput::default()
        })
    }

    fn default_config(&self) -> SessionConfig {
        SessionConfig {
            preset: Some("review".to_string()),
            permission: "read-only".to_string(),
            plan_mode: true,
            ..SessionConfig::default()
        }
    }
}

/// An executor that reports one tool call before it answers.
struct ToolProgressExecutor;

#[async_trait::async_trait]
impl TurnExecutor for ToolProgressExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        context.progress.emit(TurnProgress::ToolCallStarted {
            step: 1,
            tool: "shell".to_string(),
            summary: "ls -la".to_string(),
            args: "{\"command\":\"ls -la\"}".to_string(),
        });
        tokio::time::sleep(Duration::from_millis(5)).await;
        context.progress.emit(TurnProgress::ToolCallFinished {
            step: 1,
            tool: "shell".to_string(),
            ok: true,
            output: "total 0".to_string(),
            duration_ms: 5,
        });
        Ok(TurnOutput {
            text: "all done".to_string(),
            // The order a real turn records: the one line of text, then the
            // call it made. `turn_core` builds this for both interfaces.
            parts: vec![
                crate::model::TurnPart::Content("all done".len()),
                crate::model::TurnPart::Tool(0),
            ],
            ..TurnOutput::default()
        })
    }
}

/// An executor that reports one tool call, then keeps running long enough for
/// a flush of that call to be due while the turn is still live.
struct LongToolExecutor;

#[async_trait::async_trait]
impl TurnExecutor for LongToolExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        context.progress.emit(TurnProgress::ToolCallStarted {
            step: 1,
            tool: "shell".to_string(),
            summary: "ls".to_string(),
            args: "{\"command\":\"ls\"}".to_string(),
        });
        // The write cadence is one second for a small row, so the turn has to
        // outlive one interval before its call is due.
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        context.progress.emit(TurnProgress::ToolCallFinished {
            step: 1,
            tool: "shell".to_string(),
            ok: true,
            output: "a.txt".to_string(),
            duration_ms: 5,
        });
        // Long enough for the test to read the log before the turn settles.
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        Ok(TurnOutput {
            text: "all done".to_string(),
            parts: vec![
                crate::model::TurnPart::Content("all done".len()),
                crate::model::TurnPart::Tool(0),
            ],
            ..TurnOutput::default()
        })
    }
}

/// An executor that streams its answer in pieces before returning it.
struct StreamingExecutor;

#[async_trait::async_trait]
impl TurnExecutor for StreamingExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        // A thinking model reasons before it writes, and both streams are
        // activity: the terminal draws the trace above the answer.
        context.progress.emit(TurnProgress::AssistantReasoning {
            text: "streamed ".to_string(),
        });
        context.progress.emit(TurnProgress::AssistantReasoning {
            text: "thoughts".to_string(),
        });
        context.progress.emit(TurnProgress::AssistantText {
            text: "streamed ".to_string(),
        });
        context.progress.emit(TurnProgress::AssistantText {
            text: "answer".to_string(),
        });
        Ok(TurnOutput {
            text: "streamed answer".to_string(),
            reasoning: "streamed thoughts".to_string(),
            ..TurnOutput::default()
        })
    }
}

/// An executor that leaves a steer sink behind, the way the real one does.
struct SteersAndLeavesSink;

#[async_trait::async_trait]
impl TurnExecutor for SteersAndLeavesSink {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        let progress = context.progress.clone();
        let mailbox = Arc::new(agent::SteerMailbox::new());
        mailbox.set_sink(Some(Arc::new(move |_ticket: u64| {
            // The real sink reports the ticket to the Host; holding the sender
            // is what matters here.
            let _ = &progress;
        })));
        context.steer.attach(mailbox);
        Ok(TurnOutput {
            text: "answered".to_string(),
            ..TurnOutput::default()
        })
    }
}

/// A finished turn settles even though its steer slot outlived it.
#[tokio::test]
async fn a_turn_settles_even_though_its_steer_slot_outlives_it() {
    let fix = Fixture::open_with(Arc::new(SteersAndLeavesSink)).await;
    let session_id = fix.create_session("settles");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "hello".to_string(),
            images: Vec::new(),
        },
    );
    accepted(&outcome);
    wait_until("the turn to settle", || {
        fix.session(session_id).is_some_and(|session| {
            session
                .executions
                .iter()
                .any(|execution| execution.status == ExecutionStatus::Completed)
        })
    })
    .await;
    let session = fix.session(session_id).expect("the chat");
    assert!(
        session
            .messages
            .iter()
            .any(|message| message.text == "answered"),
        "the answer is the turn's"
    );
}

/// An executor that streams part of an answer and then keeps working, so a
/// cancel lands before the turn can commit.
struct HaltingStreamExecutor;

#[async_trait::async_trait]
impl TurnExecutor for HaltingStreamExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        context.progress.emit(TurnProgress::AssistantReasoning {
            text: "half a thought".to_string(),
        });
        context.progress.emit(TurnProgress::AssistantText {
            text: "half an ".to_string(),
        });
        context.progress.emit(TurnProgress::AssistantText {
            text: "answer".to_string(),
        });
        // Wait to be cancelled: this turn never reaches its own commit.
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(TurnOutput {
            text: "half an answer".to_string(),
            ..TurnOutput::default()
        })
    }
}

/// Cancelling a turn keeps the answer it had already streamed.
#[tokio::test]
async fn a_cancelled_turn_keeps_what_it_streamed() {
    let fix = Fixture::open_with(Arc::new(HaltingStreamExecutor)).await;
    let session_id = fix.create_session("stop mid answer");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "hello".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names an execution");
    wait_until("the streamed text to reach the Host", || {
        fix.host
            .core
            .lock()
            .live_text
            .get(&execution_id)
            .is_some_and(|text| text == "half an answer")
    })
    .await;

    accepted(&fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::CancelExecution { execution_id },
    ));
    wait_until("the turn to settle as cancelled", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Cancelled)
    })
    .await;

    let mut inner = fix.host.core.lock();
    let stored = inner
        .repo
        .snapshot_of(&session_id.to_string())
        .expect("the stored chat");
    assert_eq!(
        stored.messages[1].text, "half an answer",
        "the words that arrived outlive the stop"
    );
    assert_eq!(
        stored.messages[1].reasoning, "half a thought",
        "the thinking the reader watched outlives the stop too"
    );
    assert!(
        stored.messages[1]
            .meta
            .as_ref()
            .is_some_and(|meta| meta.cancelled),
        "the row still says the turn was stopped"
    );
    assert!(
        inner.live_text.is_empty() && inner.live_reasoning.is_empty(),
        "the live copy goes when the row is written"
    );
}

/// A steered message becomes a durable user row at the step the turn took it,
/// and the stored transcript keeps the same order.
#[tokio::test]
async fn a_steered_message_is_journaled_at_the_step_it_is_taken() {
    let fix = Fixture::open_with(Arc::new(SteerExecutor)).await;
    let session_id = fix.create_session("steer");
    let execution_id: ExecutionId = accepted(&fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "start".to_string(),
            images: Vec::new(),
        },
    ))
    .as_str()
    .parse()
    .expect("the accepted operation names the execution");

    // The executor publishes its mailbox just after the turn starts, so a
    // steer that arrives a moment early is retried, exactly as a client would.
    let mut accepted_steer = false;
    for _ in 0..400 {
        match fix.control(
            Some(session_id),
            ControlPayload::Steer {
                execution_id,
                text: "steer me".to_string(),
            },
        ) {
            CommandOutcome::Accepted { .. } => {
                accepted_steer = true;
                break;
            }
            CommandOutcome::Rejected { rejection, .. }
                if rejection.code == RejectionCode::Conflict =>
            {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            other => panic!("steer was refused: {other:?}"),
        }
    }
    assert!(accepted_steer, "the running turn accepted the steer");

    let mut session = None;
    for _ in 0..600 {
        let current = fix.session(session_id).expect("the session");
        let finished = current.executions.iter().any(|execution| {
            execution.execution_id == execution_id && execution.status == ExecutionStatus::Completed
        });
        if finished
            && current
                .messages
                .iter()
                .any(|message| message.text == "steer me")
        {
            session = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let session = session.expect("the turn completed with the steered row");
    let original = session
        .messages
        .iter()
        .position(|message| message.text == "start")
        .expect("the reader's first row");
    let steered = session
        .messages
        .iter()
        .position(|message| message.text == "steer me")
        .expect("the steered row");
    let answer = session
        .messages
        .iter()
        .position(|message| message.text == "steered answer")
        .expect("the answer row");
    assert!(
        original < steered && steered < answer,
        "{:?}",
        session.messages
    );

    let timeline = match fix.query(
        Some(session_id),
        QueryPayload::SessionTimeline {
            session_id,
            count: 32,
            known: None,
        },
    ) {
        QueryResult::Session {
            session: Some(session),
        } => *session,
        other => panic!("timeline answered with {other:?}"),
    };
    let stored = timeline
        .messages
        .iter()
        .position(|message| message.text == "steer me")
        .expect("the steered row is in the stored transcript");
    assert_eq!(
        timeline
            .messages
            .iter()
            .filter(|message| message.text == "steer me")
            .count(),
        1,
        "the row is written once"
    );
    assert!(stored > 0, "the steered row follows the first user row");
}

/// A bounded timeline is built from the store, which cannot carry a running
/// execution. The Host overlays the live projection, so the terminal sees the
/// turn it must queue behind or steer into.
#[tokio::test]
async fn a_timeline_page_carries_the_live_execution_state() {
    let fix = Fixture::open_with(Arc::new(SlowExecutor)).await;
    let session_id = fix.create_session("live timeline");
    let execution_id: ExecutionId = accepted(&fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "start".to_string(),
            images: Vec::new(),
        },
    ))
    .as_str()
    .parse()
    .expect("the accepted operation names the execution");

    let mut live = false;
    for _ in 0..400 {
        let view = match fix.query(
            Some(session_id),
            QueryPayload::SessionTimeline {
                session_id,
                count: 32,
                known: None,
            },
        ) {
            QueryResult::Session {
                session: Some(session),
            } => *session,
            other => panic!("timeline answered with {other:?}"),
        };
        if let Some(row) = view
            .executions
            .iter()
            .find(|row| row.execution_id == execution_id)
            && row.status == ExecutionStatus::Running
        {
            live = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        live,
        "the timeline page carries the running execution it was built beside"
    );
}

/// An executor that publishes a steer mailbox and reports the messages the
/// Host pushes at its next step.
struct SteerExecutor;

#[async_trait::async_trait]
impl TurnExecutor for SteerExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        let mailbox = Arc::new(agent::SteerMailbox::new());
        context.steer.attach(mailbox.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let taken = mailbox.take();
            if !taken.is_empty() {
                for message in taken {
                    context.progress.emit(TurnProgress::SteerTaken {
                        ticket: message.ticket,
                    });
                }
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        Ok(TurnOutput {
            text: "steered answer".to_string(),
            ..TurnOutput::default()
        })
    }
}

fn accepted(outcome: &CommandOutcome) -> OperationId {
    match outcome {
        CommandOutcome::Accepted { operation_id, .. } => operation_id.clone(),
        other => panic!("command was rejected: {other:?}"),
    }
}

/// A second turn in one chat is refused while the first is still writing,
/// including a writer in the other interface.
#[tokio::test]
async fn a_second_turn_in_one_session_is_refused_while_the_first_runs() {
    let fix = Fixture::open_with(Arc::new(SlowExecutor)).await;
    let session_id = fix.create_session("busy chat");
    let first = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "first".to_string(),
            images: Vec::new(),
        },
    );
    accepted(&first);
    let second = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "second".to_string(),
            images: Vec::new(),
        },
    );
    assert_eq!(
        rejection(&second).code,
        RejectionCode::Conflict,
        "the running turn owns the chat"
    );
    tokio::time::sleep(Duration::from_millis(650)).await;
    let third = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "third".to_string(),
            images: Vec::new(),
        },
    );
    accepted(&third);
}

/// A session's goal reaches the Host's build, so the goal tools the window
/// attaches are attached in the terminal too.
#[tokio::test]
async fn the_host_build_sees_the_sessions_goal() {
    let seen = Arc::new(std::sync::Mutex::new(None));
    let fix = Fixture::open_with(Arc::new(GoalCapture(Arc::clone(&seen)))).await;
    let session_id = fix.create_session("goal chat");
    let set = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SetGoal {
            session_id,
            objective: "finish the shared backend".to_string(),
        },
    );
    accepted(&set);
    let send = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "continue".to_string(),
            images: Vec::new(),
        },
    );
    accepted(&send);
    wait_until("the turn to record its goal", || {
        seen.lock().unwrap().is_some()
    })
    .await;
    let goal = seen
        .lock()
        .unwrap()
        .clone()
        .expect("the turn ran")
        .expect("the goal reached the build");
    assert_eq!(goal.objective, "finish the shared backend");
}

/// The Host applies the same change-then-verify gate the window applies to a
/// goal completion.
#[tokio::test]
async fn an_unverified_goal_completion_blocks_in_the_host() {
    let fix = Fixture::open_with(Arc::new(UnverifiedCompletionExecutor)).await;
    let session_id = fix.create_session("goal gate");
    let set = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SetGoal {
            session_id,
            objective: "finish it".to_string(),
        },
    );
    accepted(&set);
    let send = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "continue".to_string(),
            images: Vec::new(),
        },
    );
    accepted(&send);
    wait_until("the goal to settle", || {
        matches!(
            fix.query(Some(session_id), QueryPayload::Session { session_id }),
            QueryResult::Session { session: Some(session) }
                if session.goal.as_ref().is_some_and(|goal| goal.state == GoalState::Blocked)
        )
    })
    .await;
}

fn rejection(outcome: &CommandOutcome) -> Rejection {
    match outcome {
        CommandOutcome::Rejected { rejection, .. } => rejection.clone(),
        other => panic!("command was accepted: {other:?}"),
    }
}

/// A turn that stays live long enough to test a second writer.
struct SlowExecutor;

#[async_trait::async_trait]
impl TurnExecutor for SlowExecutor {
    async fn execute(&self, _context: TurnContext) -> Result<TurnOutput, TurnError> {
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(TurnOutput {
            text: "slow answer".to_string(),
            ..TurnOutput::default()
        })
    }
}

/// Captures the goal the Host hands a turn.
struct GoalCapture(Arc<std::sync::Mutex<Option<Option<crate::model::Goal>>>>);

#[async_trait::async_trait]
impl TurnExecutor for GoalCapture {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        *self.0.lock().unwrap() = Some(context.goal.clone());
        Ok(TurnOutput {
            text: "goal seen".to_string(),
            ..TurnOutput::default()
        })
    }
}

/// Claims the goal is complete without changing or checking anything.
struct UnverifiedCompletionExecutor;

#[async_trait::async_trait]
impl TurnExecutor for UnverifiedCompletionExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        let original = context.goal.clone().expect("the session goal");
        let fence = agent::tools::GoalStore::new(original.clone())
            .fence()
            .expect("a fence");
        let mut completed = original;
        assert!(completed.complete());
        Ok(TurnOutput {
            text: "done".to_string(),
            goal: Some(completed),
            goal_fence: Some(fence),
            verify_command: Some("cargo test".to_string()),
            verification_missing: Some("run the check first".to_string()),
            ..TurnOutput::default()
        })
    }
}

async fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn opening_the_host_reaches_ready_and_reports_a_consistent_status() {
    let fix = Fixture::open().await;
    let status = fix.status();
    assert_eq!(fix.host.phase(), HostPhase::Ready);
    assert_eq!(status.instance_id, fix.host.instance_id());
    assert_eq!(status.workspace_id, fix.host.workspace_id());
    assert_eq!(status.phase, HostPhase::Ready);
    assert_eq!(status.activity, HostActivity::Idle);
    assert_eq!(status.active_executions, 0);
    // Recovery always commits `HostReady`, even for a fresh journal.
    assert!(status.journal_head >= 1);
    // The executor is chosen at open and named there, so a reader checking
    // which configuration a Host took has one string to read.
    assert_eq!(fix.host.executor_label(), "echo (deterministic)");
}

#[tokio::test]
async fn an_accepted_turn_runs_to_completion_and_projects_both_messages() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("Session 10:00");

    let sessions = match fix.query(None, QueryPayload::ListSessions) {
        QueryResult::Sessions { sessions } => sessions,
        other => panic!("list answered with {other:?}"),
    };
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, session_id);
    assert_eq!(sessions[0].title, "Session 10:00");

    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "hello host".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("execution operation names a uuid");

    wait_until("the echo turn to finish", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Completed)
    })
    .await;

    let projection = fix.session(session_id).expect("session exists");
    assert_eq!(projection.messages.len(), 2);
    assert_eq!(
        projection.title, "hello host",
        "the first prompt names a placeholder chat"
    );
    assert_eq!(projection.audit.turns, 1, "the Host folds the turn's audit");
    assert_eq!(projection.messages[0].role, MessageRole::User);
    assert_eq!(projection.messages[0].text, "hello host");
    assert_eq!(projection.messages[0].execution_id, Some(execution_id));
    assert_eq!(projection.messages[1].role, MessageRole::Assistant);
    assert!(
        projection.messages[1]
            .text
            .starts_with(&format!("[host echo {execution_id}]")),
        "unexpected echo: {}",
        projection.messages[1].text
    );

    // The operation reference a client got at acceptance reports completion.
    match fix.query(
        None,
        QueryPayload::Operation {
            operation_id: OperationId::new(execution_id),
        },
    ) {
        QueryResult::Operation {
            operation: Some(operation),
        } => {
            assert_eq!(operation.kind, "execution");
            assert_eq!(operation.status, "completed");
            assert_eq!(operation.execution_id, Some(execution_id));
        }
        other => panic!("operation answered with {other:?}"),
    }

    // The committed event stream carries both boundaries in order.
    match fix.query(None, QueryPayload::Snapshot) {
        QueryResult::Snapshot { snapshot } => {
            assert_eq!(snapshot.head, fix.status().journal_head);
            assert_eq!(snapshot.sessions.len(), 1);
        }
        other => panic!("snapshot answered with {other:?}"),
    }
}

#[tokio::test]
async fn a_command_id_replays_its_outcome_and_conflicts_on_a_new_payload() {
    let fix = Fixture::open().await;
    let command_id = CommandId::new();
    let create = || CommandPayload::CreateSession {
        title: "idempotent".to_string(),
    };

    let first = fix.command(None, None, command_id, create());
    let replay = fix.command(None, None, command_id, create());
    assert_eq!(accepted(&first), accepted(&replay));

    let conflict = fix.command(
        None,
        None,
        command_id,
        CommandPayload::CreateSession {
            title: "different".to_string(),
        },
    );
    assert_eq!(rejection(&conflict).code, RejectionCode::Conflict);
    // The conflict did not create a second session.
    match fix.query(None, QueryPayload::ListSessions) {
        QueryResult::Sessions { sessions } => assert_eq!(sessions.len(), 1),
        other => panic!("list answered with {other:?}"),
    }
}

#[tokio::test]
async fn renaming_is_guarded_by_the_version_the_client_observed() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("draft");
    let observed = fix.session(session_id).expect("session exists").version;

    let stale = fix.command(
        Some(session_id),
        Some(observed.saturating_sub(1)),
        CommandId::new(),
        CommandPayload::RenameSession {
            session_id,
            title: "renamed".to_string(),
        },
    );
    assert_eq!(rejection(&stale).code, RejectionCode::Conflict);

    let rename = fix.command(
        Some(session_id),
        Some(observed),
        CommandId::new(),
        CommandPayload::RenameSession {
            session_id,
            title: "renamed".to_string(),
        },
    );
    accepted(&rename);
    assert_eq!(
        fix.session(session_id).expect("session exists").title,
        "renamed"
    );
}

#[tokio::test]
async fn unknown_sessions_and_foreign_workspaces_are_refused() {
    let fix = Fixture::open().await;

    let stray = SessionId::new();
    let missing = fix.command(
        Some(stray),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id: stray,
            text: "anyone home".to_string(),
            images: Vec::new(),
        },
    );
    assert_eq!(rejection(&missing).code, RejectionCode::NotFound);

    // A second workspace id is never served by this Host.
    let foreign = fix.send(Request::Command(CommandEnvelope {
        command_id: CommandId::new(),
        client_instance_id: fix.ctx.client_instance_id,
        target: Target {
            workspace_id: WorkspaceId::new(),
            session_id: None,
        },
        expected_version: None,
        payload: CommandPayload::CreateSession {
            title: "foreign".to_string(),
        },
    }));
    match foreign {
        Response::Command(CommandOutcome::Rejected { rejection, .. }) => {
            assert_eq!(rejection.code, RejectionCode::Unauthorized);
        }
        other => panic!("foreign workspace answered with {other:?}"),
    }

    // A client instance id that belongs to another connection is refused.
    let impostor = fix.send(Request::Command(CommandEnvelope {
        command_id: CommandId::new(),
        client_instance_id: ClientInstanceId::new(),
        target: fix.target(None),
        expected_version: None,
        payload: CommandPayload::CreateSession {
            title: "impostor".to_string(),
        },
    }));
    match impostor {
        Response::Command(CommandOutcome::Rejected { rejection, .. }) => {
            assert_eq!(rejection.code, RejectionCode::Unauthorized);
        }
        other => panic!("impostor answered with {other:?}"),
    }
}

#[tokio::test]
async fn cancelling_a_live_execution_commits_one_terminal_fact() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("cancel me");
    let execution_id = ExecutionId::new();
    fix.request_turn(session_id, execution_id, "never finishes");

    let cancel = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::CancelExecution { execution_id },
    );
    accepted(&cancel);
    let projection = fix.session(session_id).expect("session exists");
    assert_eq!(projection.executions[0].status, ExecutionStatus::Cancelled);

    // The execution already reached a terminal fact; a second cancel is
    // refused instead of committing a duplicate boundary.
    let again = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::CancelExecution { execution_id },
    );
    assert_eq!(rejection(&again).code, RejectionCode::ExecutionNotRunning);
}

#[tokio::test]
async fn an_operator_decision_must_echo_the_pending_digest_and_wakes_the_executor() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("approvals");
    let execution_id = ExecutionId::new();
    fix.request_turn(session_id, execution_id, "needs approval");

    let handle = ApprovalHandle::attached(ApprovalGate {
        core: Arc::clone(&fix.host.core),
        session_id,
        execution_id,
    });
    let request = ApprovalRequest {
        summary: "delete the build directory".to_string(),
        action: ApprovalTarget {
            tool: "shell".to_string(),
            action: "exec".to_string(),
            resource: Some("rm -rf target".to_string()),
        },
        scope: Some("workspace /repo · write target".to_string()),
        capability: Some("shell.exec".to_string()),
        requesting_agent: Some("bsh".to_string()),
        risk: "high".to_string(),
        expires_in_secs: 60,
    };
    let waiting = tokio::spawn(async move { handle.request(request).await });

    let approval = loop {
        match fix.query(
            Some(session_id),
            QueryPayload::PendingApprovals {
                session_id: Some(session_id),
            },
        ) {
            QueryResult::Approvals { approvals } if !approvals.is_empty() => {
                break approvals[0].clone();
            }
            _ => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    };
    assert_eq!(approval.execution_id, execution_id);
    assert_eq!(
        approval.scope.as_deref(),
        Some("workspace /repo · write target"),
        "the view carries the scope the operator is deciding"
    );
    assert_eq!(approval.capability.as_deref(), Some("shell.exec"));
    assert_eq!(approval.requesting_agent.as_deref(), Some("bsh"));
    assert_eq!(approval.risk, "high");
    assert_eq!(
        fix.session(session_id).expect("session exists").executions[0].status,
        ExecutionStatus::WaitingApproval
    );

    // Approving a different digest is a refusal, not a judgement call.
    let wrong = fix.control(
        Some(session_id),
        ControlPayload::DecideApproval {
            approval_id: approval.approval_id,
            decision: ApprovalVerdict::Approve,
            action_digest: ActionDigest::of(&"something else"),
            note: None,
        },
    );
    assert_eq!(
        rejection(&wrong).code,
        RejectionCode::ApprovalDigestMismatch
    );

    let decided = fix.control(
        Some(session_id),
        ControlPayload::DecideApproval {
            approval_id: approval.approval_id,
            decision: ApprovalVerdict::Approve,
            action_digest: approval.action_digest.clone(),
            note: Some("reviewed".to_string()),
        },
    );
    accepted(&decided);

    let outcome = waiting.await.expect("approval task did not panic");
    let outcome = outcome.expect("operator approved the action");
    assert!(outcome.is_approved());
    assert_eq!(outcome.approval_id, approval.approval_id);

    // Deciding again is refused: the approval already has its fact.
    let again = fix.control(
        Some(session_id),
        ControlPayload::DecideApproval {
            approval_id: approval.approval_id,
            decision: ApprovalVerdict::Reject,
            action_digest: approval.action_digest.clone(),
            note: None,
        },
    );
    assert_eq!(
        rejection(&again).code,
        RejectionCode::ApprovalAlreadyDecided
    );
}

#[tokio::test]
async fn drain_stops_the_host_and_refuses_new_work() {
    let fix = Fixture::open().await;
    fix.host.request_shutdown(ShutdownMode::Graceful);
    fix.host.drain().await;
    assert_eq!(fix.host.phase(), HostPhase::Stopped);

    let refused = fix.command(
        None,
        None,
        CommandId::new(),
        CommandPayload::CreateSession {
            title: "too late".to_string(),
        },
    );
    assert_eq!(rejection(&refused).code, RejectionCode::NotReady);
    // A query still works: a stopped Host explains itself instead of vanishing.
    assert_eq!(fix.status().phase, HostPhase::Stopped);
}

#[tokio::test]
async fn recovery_interrupts_a_turn_that_never_reached_a_terminal_fact() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace;
    config.echo = true;
    config.shutdown_grace = Duration::from_secs(1);

    let session_id;
    let execution_id = ExecutionId::new();
    {
        let host = RuntimeHost::open(config.clone()).await.unwrap();
        let ctx = host.connection(Principal::local(host.local_uid()));
        let fixture = Fixture {
            host,
            ctx,
            _dir: tempfile::tempdir().unwrap(),
        };
        session_id = fixture.create_session("crash mid-turn");
        fixture.request_turn(session_id, execution_id, "the Host died here");
    }

    // The lock, journal and audit log all belong to the dropped Host now.
    let host = RuntimeHost::open(config).await.unwrap();
    let ctx = host.connection(Principal::local(host.local_uid()));
    let fixture = Fixture {
        host,
        ctx,
        _dir: tempfile::tempdir().unwrap(),
    };
    let session = fixture.session(session_id).expect("session survived");
    assert_eq!(session.executions.len(), 1);
    assert_eq!(session.executions[0].execution_id, execution_id);
    assert_eq!(session.executions[0].status, ExecutionStatus::Interrupted);
    assert!(
        session.executions[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("unknown"))
    );
    assert_eq!(fixture.host.phase(), HostPhase::Ready);

    // Recovery is idempotent: a second open appends its own `HostReady` but no
    // second `ExecutionInterrupted` boundary.
    let head = fixture.status().journal_head;
    drop(fixture);
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = dir.path().join("workspace");
    config.echo = true;
    let host = RuntimeHost::open(config).await.unwrap();
    assert_eq!(host.phase(), HostPhase::Ready);
    assert_eq!(host.status().journal_head, head + 1);
}

/// A session's configuration is the executor's to resolve, not a constant in
/// the contract: a Host must record what the turn will actually run.
#[tokio::test]
async fn a_session_records_the_configuration_its_executor_resolves() {
    let fix = Fixture::open_with(Arc::new(ConfiguredExecutor)).await;
    let session_id = fix.create_session("configured");
    let session = fix.session(session_id).expect("session exists");
    assert_eq!(session.config, ConfiguredExecutor.default_config());
    assert_eq!(session.config.preset.as_deref(), Some("review"));
}

#[tokio::test]
async fn configuring_a_session_journals_the_patch_and_refuses_an_unknown_mode() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("configure me");
    assert_eq!(
        fix.session(session_id).expect("session exists").config,
        SessionConfig::default()
    );

    let change = SessionConfigChange {
        permission: Some("read-only".to_string()),
        plan_mode: Some(true),
        ..SessionConfigChange::default()
    };
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::ConfigureSession { session_id, change },
    );
    accepted(&outcome);
    let config = fix.session(session_id).expect("session exists").config;
    assert_eq!(config.permission, "read-only");
    assert!(config.plan_mode);
    // Fields the patch did not name kept their stored value.
    assert_eq!(config.provider, None);
    assert_eq!(config.model, None);

    // The executor refuses a mode the contract does not name, and the refusal
    // leaves the committed configuration untouched.
    let bad = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::ConfigureSession {
            session_id,
            change: SessionConfigChange {
                permission: Some("yolo".to_string()),
                ..SessionConfigChange::default()
            },
        },
    );
    let refusal = rejection(&bad);
    assert_eq!(refusal.code, RejectionCode::InvalidRequest);
    assert!(
        refusal.message.contains("unknown permission"),
        "the refusal names the value: {}",
        refusal.message
    );
    assert_eq!(
        fix.session(session_id)
            .expect("session exists")
            .config
            .permission,
        "read-only"
    );
}

/// A running turn's answer reaches subscribers as activity, and the journal
/// keeps no trace of the pieces: the commit carries the whole text.
#[tokio::test]
async fn a_live_answer_is_broadcast_to_subscribers_and_never_journaled() {
    let fix = Fixture::open_with(Arc::new(StreamingExecutor)).await;
    let session_id = fix.create_session("streaming");
    let head = fix.status().journal_head;
    let subscription = fix
        .host
        .handle_request(
            &fix.ctx,
            Request::Subscribe(Subscribe {
                cursor: Some(Cursor { sequence: head }),
            }),
        )
        .subscription
        .expect("subscribe returns a live subscription");
    let mut activity = subscription.activity;

    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "stream the answer".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("execution operation names a uuid");
    wait_until("the streamed turn to finish", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Completed)
    })
    .await;

    let mut streamed = String::new();
    let mut thought = String::new();
    let mut pieces = 0;
    while let Ok(frame) = activity.try_recv() {
        assert_eq!(frame.session_id, session_id);
        assert_eq!(frame.execution_id, execution_id);
        pieces += 1;
        match frame.activity {
            ExecutionActivity::AssistantText { text } => streamed.push_str(&text),
            ExecutionActivity::AssistantReasoning { text } => thought.push_str(&text),
        }
    }
    assert_eq!(pieces, 4, "every emitted piece reached the subscriber");
    assert_eq!(streamed, "streamed answer");
    assert_eq!(
        thought, "streamed thoughts",
        "the reasoning streams as its own fact, not as answer text"
    );

    // The pieces are not durable facts: the turn appended its request and its
    // terminal fact, and nothing else.
    let appended = fix
        .host
        .core
        .journal
        .all_events()
        .iter()
        .filter(|event| event.sequence > head)
        .count();
    assert_eq!(appended, 2, "activity must never reach the journal");

    let session = fix.session(session_id).expect("session exists");
    assert_eq!(
        session.messages.last().expect("assistant message").text,
        streamed,
        "the commit carries the whole answer the client streamed"
    );
    assert_eq!(
        session
            .messages
            .last()
            .expect("assistant message")
            .reasoning,
        thought,
        "the commit carries the trace the client streamed, and no more"
    );
}

/// Tool facts are durable before the turn's terminal fact, so a client that
/// reconnects after the turn still renders the calls it missed.
#[tokio::test]
async fn tool_progress_is_journaled_before_the_turns_terminal_fact() {
    let fix = Fixture::open_with(Arc::new(ToolProgressExecutor)).await;
    let session_id = fix.create_session("tools");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "list the files".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("execution operation names a uuid");

    wait_until("the tool turn to finish", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Completed)
    })
    .await;

    let session = fix.session(session_id).expect("session exists");
    assert_eq!(session.tool_calls.len(), 1);
    let call = &session.tool_calls[0];
    assert_eq!(call.execution_id, Some(execution_id));
    assert_eq!(call.step, 1);
    assert_eq!(call.tool, "shell");
    assert_eq!(call.status, ToolCallStatus::Completed);
    assert_eq!(call.output.as_deref(), Some("total 0"));
    assert_eq!(call.duration_ms, Some(5));

    let events = fix.host.core.journal.all_events();
    let started = events
        .iter()
        .position(|event| matches!(&event.payload, EventPayload::ToolCallStarted { .. }))
        .expect("a started fact was journaled");
    let finished = events
        .iter()
        .position(|event| matches!(&event.payload, EventPayload::ToolCallFinished { .. }))
        .expect("a finished fact was journaled");
    let terminal = events
        .iter()
        .position(|event| matches!(&event.payload, EventPayload::TurnSucceeded { .. }))
        .expect("a terminal fact was journaled");
    assert!(
        started < finished && finished < terminal,
        "tool facts must precede the terminal fact: {started} {finished} {terminal}"
    );
}

/// The shape the window replays a turn from: the timeline's Thinking/Content
/// byte counts cover the row's own reasoning and text, and every Tool part
/// names a call the row carries together with its result.
fn assert_window_timeline(row: &crate::model::ChatMessage) {
    assert!(!row.parts.is_empty(), "the turn recorded its order");
    let mut thinking = 0usize;
    let mut content = 0usize;
    for part in &row.parts {
        match *part {
            crate::model::TurnPart::Thinking(bytes) => thinking += bytes,
            crate::model::TurnPart::Content(bytes) => content += bytes,
            crate::model::TurnPart::Tool(index) => {
                assert!(
                    index < row.tools.len(),
                    "a Tool part names a stored call: {index} of {}",
                    row.tools.len()
                );
                assert!(
                    row.tools[index].output.is_some(),
                    "the call the part names keeps its result"
                );
            }
        }
    }
    assert_eq!(
        thinking,
        row.reasoning.len(),
        "the Thinking parts cover the reasoning"
    );
    assert_eq!(
        content,
        row.text.len(),
        "the Content parts cover the answer text"
    );
}

/// The same turn into a chat longer than the loaded window.
#[tokio::test]
async fn a_turn_into_a_long_chat_stores_its_answer_and_tool_calls() {
    let dir = tempfile::tempdir().unwrap();
    let workspace_root = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let workspace = "long-chat".to_string();
    // An earlier writer left a chat past the window before this Host ran.
    let seed_id = {
        let mut seed = crate::store::Store::open_at(crate::store::sessions_dir(&workspace_root));
        let mut session = crate::model::Session::new(&workspace, "a long chat");
        for index in 0..(crate::store::WINDOW + 64) {
            if index % 2 == 0 {
                session
                    .messages
                    .push(ChatMessage::user(format!("row {index}")));
            } else {
                let mut answer = ChatMessage::assistant();
                answer.text = format!("answer {index}");
                session.messages.push(answer);
            }
        }
        let id = session.id.clone();
        seed.save(&session).expect("the earlier chat");
        seed.insert(session);
        id
    };
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace_root;
    config.session_workspace = Some(workspace);
    config.echo = true;
    config.shutdown_grace = Duration::from_secs(1);
    let host = RuntimeHost::open_with_executor(
        config,
        Arc::new(ToolProgressExecutor),
        "test executor".to_string(),
    )
    .await
    .unwrap();
    let fix = Fixture::new(host, dir);
    let session_id: SessionId = seed_id.parse().expect("the seeded chat is a uuid");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "list them again".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("execution operation names a uuid");
    wait_until("the turn into the long chat to finish", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Completed)
    })
    .await;

    let stored = fix.stored_session(&seed_id);
    assert!(
        stored.loaded_from > 0,
        "the chat is longer than the loaded window"
    );
    let prompt = stored
        .messages
        .iter()
        .rposition(|row| row.text == "list them again")
        .expect("the prompt row is stored");
    let answer = stored.messages.last().expect("the answer row");
    assert_eq!(answer.role, crate::model::Role::Assistant);
    assert_eq!(answer.text, "all done");
    assert_eq!(
        answer.tools.len(),
        1,
        "the call is in the stored log of a long chat: {:?}",
        answer.tools
    );
    assert_eq!(answer.tools[0].name, "shell");
    assert_eq!(answer.tools[0].args, "{\"command\":\"ls -la\"}");
    assert_eq!(answer.tools[0].output.as_deref(), Some("total 0"));
    assert!(
        answer.tools[0].at.is_some() && answer.tools[0].ms == Some(5),
        "the trajectory timeline reads the call's own clock"
    );
    assert_window_timeline(answer);
    assert_eq!(
        prompt + 1,
        stored.messages.len() - 1,
        "the pair is adjacent"
    );

    let (calls, pages) = match fix.query(
        Some(session_id),
        QueryPayload::TrajectoryPage {
            session_id,
            page: 0,
        },
    ) {
        QueryResult::Trajectory { rows, pages } => (rows, pages),
        other => panic!("trajectory answered with {other:?}"),
    };
    assert!(pages >= 1, "the turn's call opens a trajectory page");
    assert_eq!(calls.len(), 1, "the call is in the trajectory: {calls:?}");
    assert_eq!(calls[0].name, "shell");
    assert_eq!(calls[0].output.as_deref(), Some("total 0"));
    assert_eq!(calls[0].ms, Some(5));
}

#[tokio::test]
async fn goal_verbs_commit_one_fact_each_and_guard_the_create_rule() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("pursue a goal");
    assert_eq!(fix.session(session_id).expect("session exists").goal, None);

    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SetGoal {
            session_id,
            objective: "  ship the parity slice  ".to_string(),
        },
    );
    accepted(&outcome);
    let goal = fix
        .session(session_id)
        .expect("session exists")
        .goal
        .expect("a goal landed");
    assert_eq!(goal.state, GoalState::Active);
    // The objective is trimmed and otherwise verbatim, the way the desktop's
    // goal store keeps the operator's own words.
    assert_eq!(goal.objective, "ship the parity slice");
    assert_eq!(goal.rounds, 0);
    assert_eq!(goal.max_rounds, 256);

    // An unfinished goal is edited, paused, resumed or cleared - never
    // replaced by a second `/goal <objective>`.
    let replaced = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SetGoal {
            session_id,
            objective: "something else".to_string(),
        },
    );
    let refusal = rejection(&replaced);
    assert_eq!(refusal.code, RejectionCode::Conflict);
    assert!(
        refusal.message.contains("active"),
        "the refusal names the state: {}",
        refusal.message
    );
    assert_eq!(
        fix.session(session_id).expect("session exists").goal,
        Some(goal.clone())
    );

    // Editing keeps the state and the rounds the goal already spent, so a
    // correction is not a fresh start.
    let edited = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::EditGoal {
            session_id,
            objective: "ship the whole slice".to_string(),
        },
    );
    accepted(&edited);
    let goal = fix
        .session(session_id)
        .expect("session exists")
        .goal
        .expect("the goal survived the edit");
    assert_eq!(goal.objective, "ship the whole slice");
    assert_eq!(goal.state, GoalState::Active);
    assert_eq!(goal.rounds, 0);

    let paused = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::PauseGoal { session_id },
    );
    accepted(&paused);
    assert_eq!(
        fix.session(session_id)
            .expect("session exists")
            .goal
            .map(|goal| goal.state),
        Some(GoalState::Paused)
    );
    // A paused goal is still a goal: pausing twice is a conflict, not a
    // second pause.
    let twice = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::PauseGoal { session_id },
    );
    assert_eq!(rejection(&twice).code, RejectionCode::Conflict);

    let resumed = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::ResumeGoal { session_id },
    );
    accepted(&resumed);
    assert_eq!(
        fix.session(session_id)
            .expect("session exists")
            .goal
            .map(|goal| goal.state),
        Some(GoalState::Active)
    );

    let cleared = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::ClearGoal { session_id },
    );
    accepted(&cleared);
    assert_eq!(fix.session(session_id).expect("session exists").goal, None);

    // Every verb needs a goal to act on, and says so instead of inventing one.
    let nothing_to_pause = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::PauseGoal { session_id },
    );
    let refusal = rejection(&nothing_to_pause);
    assert_eq!(refusal.code, RejectionCode::NotFound);
    assert!(refusal.message.contains("no goal"), "{}", refusal.message);

    // A blank objective is refused for its own shape, before the goal is read.
    let blank = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SetGoal {
            session_id,
            objective: "   ".to_string(),
        },
    );
    assert_eq!(rejection(&blank).code, RejectionCode::InvalidRequest);
}

/// `/feedback` is the desktop's session note, and it is durable Host state:
/// the note is trimmed, a blank one clears rather than stores an empty string,
/// and the cap refuses an oversized note instead of jamming every snapshot.
#[tokio::test]
async fn feedback_is_one_durable_note_and_blank_text_clears_it() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("record a note");
    assert_eq!(
        fix.session(session_id).expect("session exists").feedback,
        None
    );

    let saved = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SetFeedback {
            session_id,
            text: "  the transcript mirrors the desktop  ".to_string(),
        },
    );
    accepted(&saved);
    assert_eq!(
        fix.session(session_id).expect("session exists").feedback,
        Some("the transcript mirrors the desktop".to_string()),
        "the note is trimmed and otherwise verbatim"
    );

    // A second write replaces the whole note; there is one note, not a list.
    let replaced = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SetFeedback {
            session_id,
            text: "one note only".to_string(),
        },
    );
    accepted(&replaced);
    assert_eq!(
        fix.session(session_id).expect("session exists").feedback,
        Some("one note only".to_string())
    );

    let cleared = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SetFeedback {
            session_id,
            text: "   ".to_string(),
        },
    );
    accepted(&cleared);
    assert_eq!(
        fix.session(session_id).expect("session exists").feedback,
        None,
        "blank text clears the note instead of storing an empty one"
    );

    // A note over the cap is refused for its own shape, before it is stored.
    let oversized = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SetFeedback {
            session_id,
            text: "x".repeat(MAX_FEEDBACK_NOTE + 1),
        },
    );
    let refusal = rejection(&oversized);
    assert_eq!(refusal.code, RejectionCode::InvalidRequest);
    assert!(
        refusal.message.contains("limit"),
        "the refusal names the cap: {}",
        refusal.message
    );
}

/// The memory query is the executor's answer, not a Host-side invention: a
/// terminal that browses the store lists what the executor reports, and a Host
/// whose executor has no store says `unsupported` rather than an empty list that
/// would read like "nothing is remembered".
#[tokio::test]
async fn a_memory_query_returns_the_executors_report() {
    let fix = Fixture::open_with(Arc::new(MemoryExecutor)).await;
    let QueryResult::Memories { report } = fix.query(
        None,
        QueryPayload::Memories {
            query: Some("release".to_string()),
        },
    ) else {
        panic!("the Host answered a memory query with another projection")
    };
    assert_eq!(report.state, "ready");
    assert_eq!(report.memories.len(), 1);
    assert_eq!(report.memories[0].id, "memory-1");
    assert_eq!(report.memories[0].revision, 4);
    assert_eq!(
        report.memories[0].score,
        Some(0.75),
        "a search keeps its score all the way to the client"
    );

    // Listing omits the score: the same record, without a recall rank.
    let QueryResult::Memories { report } = fix.query(None, QueryPayload::Memories { query: None })
    else {
        panic!("the Host answered a memory query with another projection")
    };
    assert_eq!(report.memories[0].score, None);

    // The default executor never opened the kernel, and says exactly that.
    let fix = Fixture::open().await;
    let QueryResult::Memories { report } = fix.query(None, QueryPayload::Memories { query: None })
    else {
        panic!("the Host answered a memory query with another projection")
    };
    assert_eq!(report.state, "unsupported");
}

/// A jobs query is the executor's live roster, scoped the way the desktop's
/// header chip is scoped.
#[tokio::test]
async fn a_jobs_query_returns_the_executors_roster() {
    let executor = Arc::new(JobsExecutor::new());
    let session_a = SessionId::new();
    let session_b = SessionId::new();
    let mine = executor
        .registry
        .begin(session_a.to_string(), "bash", "cargo watch -x test");
    let theirs = executor
        .registry
        .begin(session_b.to_string(), "bash", "tail -f app.log");
    let fix = Fixture::open_with(executor.clone()).await;
    let QueryResult::Jobs { report } = fix.query(
        Some(session_a),
        QueryPayload::Jobs {
            session_id: Some(session_a),
        },
    ) else {
        panic!("the Host answered a jobs query with another result")
    };
    assert_eq!(report.state, "ready");
    assert_eq!(report.jobs.len(), 1, "the filter is the conversation");
    assert_eq!(report.jobs[0].job_id, mine);
    assert_eq!(report.jobs[0].tool, "bash");
    assert_eq!(report.jobs[0].command, "cargo watch -x test");
    assert_eq!(report.jobs[0].status, "running");
    assert_eq!(report.running, 1, "the count is the running rows");
    assert_eq!(report.cap, executor.registry.job_cap());
    assert_eq!(report.output_cap, executor.registry.output_cap());
    assert!(
        report.jobs[0].started_at.is_some(),
        "a roster row names when the process started"
    );

    // The Host's whole roster, which is what `/jobs all` asks for.
    let QueryResult::Jobs { report } = fix.query(None, QueryPayload::Jobs { session_id: None })
    else {
        panic!("the Host answered a jobs query with another result")
    };
    assert_eq!(report.jobs.len(), 2);
    assert!(report.jobs.iter().any(|job| job.job_id == theirs));
    assert_eq!(report.running, 2);

    // A conversation the registry never saw is an empty roster in `ready`,
    // which is a different fact from a build that cannot start a job at all.
    let session_c = SessionId::new();
    let QueryResult::Jobs { report } = fix.query(
        Some(session_c),
        QueryPayload::Jobs {
            session_id: Some(session_c),
        },
    ) else {
        panic!("the Host answered a jobs query with another result")
    };
    assert_eq!(report.state, "ready");
    assert!(report.jobs.is_empty());

    // The default echo executor carries no registry, and says so.
    let fix = Fixture::open().await;
    let QueryResult::Jobs { report } = fix.query(None, QueryPayload::Jobs { session_id: None })
    else {
        panic!("the Host answered a jobs query with another result")
    };
    assert_eq!(report.state, "unsupported");
}

/// A job's output is the executor's ring, and an id it never held is `unknown`
/// rather than an error: the roster dropped the job, and with it the bytes.
#[tokio::test]
async fn a_job_output_query_reads_the_ring_and_names_an_evicted_job() {
    let executor = Arc::new(JobsExecutor::new());
    let id = executor
        .registry
        .begin(SessionId::new().to_string(), "bash", "echo hi");
    executor.registry.append_output(&id, b"line one\n");
    let fix = Fixture::open_with(executor).await;

    let QueryResult::JobOutput { output } = fix.query(
        None,
        QueryPayload::JobOutput {
            job_id: id.clone(),
            max_bytes: None,
        },
    ) else {
        panic!("the Host answered an output query with another result")
    };
    assert_eq!(output.state, "ready");
    assert_eq!(output.text, "line one\n");
    assert_eq!(output.bytes, 9);
    assert_eq!(output.dropped, 0);

    // A tail is what the caller asked for, and what the ring kept is stated.
    let QueryResult::JobOutput { output } = fix.query(
        None,
        QueryPayload::JobOutput {
            job_id: id,
            max_bytes: Some(4),
        },
    ) else {
        panic!("the Host answered an output query with another result")
    };
    assert_eq!(output.text, "one\n");
    assert_eq!(output.bytes, 4);
    assert_eq!(output.dropped, 5, "the bytes the tail left out are counted");

    let QueryResult::JobOutput { output } = fix.query(
        None,
        QueryPayload::JobOutput {
            job_id: "never-was".to_string(),
            max_bytes: None,
        },
    ) else {
        panic!("the Host answered an output query with another result")
    };
    assert_eq!(output.state, "unknown");
    assert!(output.text.is_empty());
}

/// A kill is a control, not a query: it is authorized like a steer, it reaches
/// the executor that owns the registry, and an id the roster no longer holds is
/// refused as a conflict instead of accepted as a stop that never happened.
#[tokio::test]
async fn a_kill_job_control_reaches_the_executor_and_refuses_an_unknown_id() {
    let executor = Arc::new(JobsExecutor::new());
    let session_a = SessionId::new();
    let id = executor
        .registry
        .begin(session_a.to_string(), "bash", "sleep 60");
    let fix = Fixture::open_with(executor.clone()).await;

    let outcome = fix.control(
        Some(session_a),
        ControlPayload::KillJob { job_id: id.clone() },
    );
    let _ = accepted(&outcome);
    assert_eq!(
        executor.killed.lock().unwrap().as_deref(),
        Some(id.as_str()),
        "the Host handed the id to the executor rather than killing it itself"
    );

    let outcome = fix.control(
        Some(session_a),
        ControlPayload::KillJob {
            job_id: "never-was".to_string(),
        },
    );
    let refusal = rejection(&outcome);
    assert_eq!(refusal.code, RejectionCode::Conflict);
    assert!(
        refusal.message.contains("never-was"),
        "the refusal names the id: {}",
        refusal.message
    );
}

/// A stop-agents control is a control, not a query: it is authorized like a
/// kill, hands the conversation to the executor that owns the child registry,
/// and a target that names no conversation is refused rather than stopping the
/// Host's whole roster behind the reader's back.
#[tokio::test]
async fn a_stop_agents_control_reaches_the_executor_with_its_session() {
    let executor = Arc::new(JobsExecutor::new());
    let session_a = SessionId::new();
    let fix = Fixture::open_with(executor.clone()).await;

    let outcome = fix.control(Some(session_a), ControlPayload::StopAgents);
    let _ = accepted(&outcome);
    assert_eq!(
        executor.interrupted.lock().unwrap().clone(),
        vec![Some(session_a.to_string())],
        "the Host handed the conversation to the executor rather than stopping runs itself"
    );

    let outcome = fix.control(None, ControlPayload::StopAgents);
    let refusal = rejection(&outcome);
    assert_eq!(refusal.code, RejectionCode::InvalidRequest);
    assert!(
        refusal.message.contains("requires a session"),
        "the refusal says what the target is missing: {}",
        refusal.message
    );
    assert_eq!(
        executor.interrupted.lock().unwrap().len(),
        1,
        "a refused control never reaches the registry"
    );
}

/// A files query is the desktop's Workspace Files browser as a protocol
/// surface: the Host hands the client's path to the executor, which owns what a
/// path means, and returns the report unchanged - a listing with rows, a
/// document with its text.
#[tokio::test]
async fn a_files_query_returns_the_executors_report() {
    let fix = Fixture::open_with(Arc::new(FilesExecutor)).await;
    let QueryResult::Files { report } = fix.query(
        None,
        QueryPayload::Files {
            path: String::new(),
        },
    ) else {
        panic!("the Host answered a files query with another projection")
    };
    assert_eq!(report.state, "dir");
    assert_eq!(report.root, "/Users/me/bos");
    assert_eq!(report.entries.len(), 1);
    assert!(report.entries[0].dir);

    // A child path comes back as a document: the Host did not decide what the
    // path meant, it asked.
    let QueryResult::Files { report } = fix.query(
        None,
        QueryPayload::Files {
            path: "src/main.rs".to_string(),
        },
    ) else {
        panic!("the Host answered a files query with another projection")
    };
    assert_eq!(report.state, "file");
    assert_eq!(report.path, "src/main.rs");
    assert_eq!(
        report.content.as_deref(),
        Some("// the executor's own text")
    );

    // A Host whose executor has no workspace surface says so, rather than
    // listing an empty directory.
    let fix = Fixture::open().await;
    let QueryResult::Files { report } = fix.query(
        None,
        QueryPayload::Files {
            path: String::new(),
        },
    ) else {
        panic!("the Host answered a files query with another projection")
    };
    assert_eq!(report.state, "unsupported");
}

/// An executor that compares one path, so a diff query proves the Host hands
/// the client's path to the executor and returns its view unchanged.
struct DiffExecutor;

#[async_trait::async_trait]
impl TurnExecutor for DiffExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput {
            text: format!("[diff echo] {}", context.text),
            ..TurnOutput::default()
        })
    }

    fn diff(&self, path: &str) -> WorkspaceDiffView {
        let changes = vec![WorkspaceChangeView {
            path: "src/main.rs".to_string(),
            letter: "M".to_string(),
            label: "Modified".to_string(),
        }];
        if path.is_empty() {
            return WorkspaceDiffView {
                root: "/Users/me/bos".to_string(),
                state: "listed".to_string(),
                vcs: "git".to_string(),
                changes,
                ..WorkspaceDiffView::default()
            };
        }
        WorkspaceDiffView {
            root: "/Users/me/bos".to_string(),
            state: "patch".to_string(),
            vcs: "git".to_string(),
            changes,
            path: path.to_string(),
            patch: Some("@@ -1 +1 @@\n-old\n+new".to_string()),
            ..WorkspaceDiffView::default()
        }
    }
}

/// A diff query is the desktop Diff tab as a protocol surface: no path asks what
/// the working copy changed, a path asks for that comparison, and the Host
/// returns whatever the executor answered without deciding either way itself.
#[tokio::test]
async fn a_diff_query_returns_the_executors_comparison() {
    let fix = Fixture::open_with(Arc::new(DiffExecutor)).await;
    let QueryResult::Diff { view } = fix.query(
        None,
        QueryPayload::Diff {
            path: String::new(),
        },
    ) else {
        panic!("the Host answered a diff query with another projection")
    };
    assert_eq!(view.state, "listed");
    assert_eq!(view.vcs, "git");
    assert_eq!(view.changes.len(), 1);
    assert_eq!(view.changes[0].letter, "M");

    // A path comes back as that path's comparison: the Host did not decide
    // which file the reader meant, it asked.
    let QueryResult::Diff { view } = fix.query(
        None,
        QueryPayload::Diff {
            path: "src/main.rs".to_string(),
        },
    ) else {
        panic!("the Host answered a diff query with another projection")
    };
    assert_eq!(view.state, "patch");
    assert_eq!(view.path, "src/main.rs");
    assert_eq!(view.patch.as_deref(), Some("@@ -1 +1 @@\n-old\n+new"));

    // A Host whose executor has no workspace surface says so, rather than
    // reporting a clean working copy nobody compared.
    let fix = Fixture::open().await;
    let QueryResult::Diff { view } = fix.query(
        None,
        QueryPayload::Diff {
            path: String::new(),
        },
    ) else {
        panic!("the Host answered a diff query with another projection")
    };
    assert_eq!(view.state, "unsupported");
}

/// An executor that serves a board, so a tasks query proves the Host hands the
/// ask to the executor and returns its report unchanged.
struct TasksExecutor;

#[async_trait::async_trait]
impl TurnExecutor for TasksExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput {
            text: format!("[tasks echo] {}", context.text),
            ..TurnOutput::default()
        })
    }

    fn tasks(&self) -> TaskBoardReport {
        TaskBoardReport {
            root: "/Users/me/bos".to_string(),
            state: "ready".to_string(),
            sections: vec![TaskSectionView {
                section: "running".to_string(),
                rows: vec![TaskRowView {
                    id: "task-1".to_string(),
                    title: "ship the release".to_string(),
                    tier: "turn".to_string(),
                    status: "running".to_string(),
                    host: "local".to_string(),
                    session: "s1".to_string(),
                    parent: String::new(),
                    deps: Vec::new(),
                    created_ms: 1_700_000_000_000,
                    next_fire_ms: None,
                    attempts: 2,
                    verification: "not_requested".to_string(),
                }],
            }],
            error: None,
        }
    }

    /// The record behind the row, with the id the query named echoed back: the
    /// Host must not answer a detail query with the board it already holds.
    fn task_detail(&self, id: &str) -> TaskDetailReport {
        TaskDetailReport {
            root: "/Users/me/bos".to_string(),
            state: "ready".to_string(),
            id: id.to_string(),
            title: "ship the release".to_string(),
            intent: "cut the release branch".to_string(),
            tier: "turn".to_string(),
            status: "running".to_string(),
            host: "local".to_string(),
            trigger: "now".to_string(),
            created_ms: 1_700_000_000_000,
            updated_ms: 1_700_000_060_000,
            deps: vec!["build".to_string()],
            max_steps: 20,
            max_tokens: 200_000,
            deadline_ms: 600_000,
            retry: "manual".to_string(),
            max_attempts: 3,
            verification: "not_requested".to_string(),
            verification_contract: "none".to_string(),
            attempts: vec![TaskAttemptView {
                id: format!("{id}-1"),
                tier: "turn".to_string(),
                status: "succeeded".to_string(),
                result: "pushed the tag".to_string(),
                change_set: "cs-17".to_string(),
                ..TaskAttemptView::default()
            }],
            ..TaskDetailReport::default()
        }
    }
}

/// The task board is the executor's answer, not a Host-side invention: a Host
/// whose executor carries the platform's store lists those records, and a Host
/// whose executor carries no task surface says `unsupported` rather than drawing
/// four empty sections that would read like "the workspace has no tasks".
#[tokio::test]
async fn a_task_board_query_returns_the_executors_report() {
    let fix = Fixture::open_with(Arc::new(TasksExecutor)).await;
    let QueryResult::Tasks { report } = fix.query(None, QueryPayload::Tasks) else {
        panic!("the Host answered a tasks query with another projection")
    };
    assert_eq!(report.state, "ready");
    assert_eq!(report.root, "/Users/me/bos");
    assert_eq!(report.sections.len(), 1);
    assert_eq!(report.sections[0].section, "running");
    assert_eq!(report.sections[0].rows.len(), 1);
    assert_eq!(report.sections[0].rows[0].title, "ship the release");
    assert_eq!(
        report.sections[0].rows[0].attempts, 2,
        "the attempt count travels with the row"
    );

    let fix = Fixture::open().await;
    let QueryResult::Tasks { report } = fix.query(None, QueryPayload::Tasks) else {
        panic!("the Host answered a tasks query with another projection")
    };
    assert_eq!(report.state, "unsupported");
}

/// A detail query is the executor's record for the id the client named, and a
/// Host whose executor carries no task surface answers `unsupported` rather
/// than an empty record that would read like a task with nothing in it.
#[tokio::test]
async fn a_task_detail_query_returns_the_record_for_the_named_id() {
    let fix = Fixture::open_with(Arc::new(TasksExecutor)).await;
    let QueryResult::TaskDetail { report } = fix.query(
        None,
        QueryPayload::TaskDetail {
            id: "task-1".to_string(),
        },
    ) else {
        panic!("the Host answered a task detail query with another projection")
    };
    assert_eq!(report.state, "ready");
    assert_eq!(
        report.id, "task-1",
        "the id the client named is the record's id"
    );
    assert_eq!(report.intent, "cut the release branch");
    assert_eq!(report.deps, ["build"]);
    assert_eq!(report.attempts[0].id, "task-1-1");
    assert_eq!(report.attempts[0].result, "pushed the tag");

    let fix = Fixture::open().await;
    let QueryResult::TaskDetail { report } = fix.query(
        None,
        QueryPayload::TaskDetail {
            id: "task-1".to_string(),
        },
    ) else {
        panic!("the Host answered a task detail query with another projection")
    };
    assert_eq!(report.state, "unsupported");
    assert!(report.attempts.is_empty(), "no attempts are invented");
}

/// Parking is a visibility fact, not a deletion: the chat leaves the session
/// list and the snapshot a reconnecting client reconciles against, its rows stay
/// folded, the bin is the one reader that shows it, and a restore puts it back.
#[tokio::test]
async fn a_parked_session_leaves_the_lists_and_comes_back_on_restore() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("keep me");

    accepted(&fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::TrashSession { session_id },
    ));

    let QueryResult::Sessions { sessions } = fix.query(None, QueryPayload::ListSessions) else {
        panic!("the session list answered with another projection")
    };
    assert!(sessions.is_empty(), "a parked chat is out of the list");
    let QueryResult::Snapshot { snapshot } = fix.query(None, QueryPayload::Snapshot) else {
        panic!("the snapshot answered with another projection")
    };
    assert!(
        !snapshot
            .sessions
            .iter()
            .any(|session| session.session_id == session_id),
        "a parked chat is out of the snapshot"
    );

    let QueryResult::Sessions { sessions } = fix.query(None, QueryPayload::Trash) else {
        panic!("the bin answered with another projection")
    };
    assert_eq!(sessions.len(), 1, "the bin is where the chat is now");
    assert_eq!(sessions[0].title, "keep me");
    assert!(
        fix.session(session_id)
            .expect("the fold kept the parked session")
            .trashed
    );

    // A second park is a refusal rather than a second fact.
    let again = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::TrashSession { session_id },
    );
    assert_eq!(rejection(&again).code, RejectionCode::InvalidRequest);

    accepted(&fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::RestoreSession { session_id },
    ));
    let QueryResult::Sessions { sessions } = fix.query(None, QueryPayload::ListSessions) else {
        panic!("the session list answered with another projection")
    };
    assert_eq!(sessions.len(), 1, "restore puts the chat back in the list");
    assert!(
        !fix.session(session_id)
            .expect("the restored session answers")
            .trashed
    );
    let QueryResult::Sessions { sessions } = fix.query(None, QueryPayload::Trash) else {
        panic!("the bin answered with another projection")
    };
    assert!(sessions.is_empty(), "the bin is empty after the restore");
}

/// A turn in flight is the one thing parking refuses: a parked chat whose
/// approval is still running would hide it behind an overlay every client treats
/// as history.
#[tokio::test]
async fn parking_waits_for_a_turn_in_flight_to_settle() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("busy");
    fix.request_turn(session_id, ExecutionId::new(), "still working");

    let refused = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::TrashSession { session_id },
    );
    let rejection = rejection(&refused);
    assert_eq!(rejection.code, RejectionCode::InvalidRequest);
    assert!(
        rejection.message.contains("in flight"),
        "the refusal names the reason: {}",
        rejection.message
    );
    assert!(
        !fix.session(session_id)
            .expect("the session is still there")
            .trashed
    );
}

/// Pinning is a sort key, archiving is the sidebar's filter: a starred chat
/// sorts first in `ListSessions`, an archived one leaves it without dropping a
/// row, and unarchiving returns the same chat with the same star.
#[tokio::test]
async fn a_pinned_session_sorts_first_and_an_archived_one_leaves_the_list() {
    let fix = Fixture::open().await;
    let starred = fix.create_session("starred");
    let other = fix.create_session("other");

    accepted(&fix.command(
        Some(starred),
        None,
        CommandId::new(),
        CommandPayload::PinSession {
            session_id: starred,
            pinned: true,
        },
    ));
    let QueryResult::Sessions { sessions } = fix.query(None, QueryPayload::ListSessions) else {
        panic!("the session list answered with another projection")
    };
    assert_eq!(sessions.len(), 2, "pinning keeps both chats in the list");
    assert_eq!(
        sessions[0].session_id, starred,
        "the pinned chat sorts ahead of the newer one"
    );
    assert!(sessions[0].pinned, "the summary carries the star");
    assert!(!sessions[0].archived);

    // A second pin is a refusal rather than a second fact, because a client
    // asks for the state it wants instead of sending a toggle.
    let again = fix.command(
        Some(starred),
        None,
        CommandId::new(),
        CommandPayload::PinSession {
            session_id: starred,
            pinned: true,
        },
    );
    assert_eq!(rejection(&again).code, RejectionCode::InvalidRequest);

    accepted(&fix.command(
        Some(starred),
        None,
        CommandId::new(),
        CommandPayload::ArchiveSession {
            session_id: starred,
            archived: true,
        },
    ));
    let QueryResult::Sessions { sessions } = fix.query(None, QueryPayload::ListSessions) else {
        panic!("the session list answered with another projection")
    };
    assert_eq!(sessions.len(), 1, "an archived chat leaves the list");
    assert_eq!(sessions[0].session_id, other);
    let QueryResult::Snapshot { snapshot } = fix.query(None, QueryPayload::Snapshot) else {
        panic!("the snapshot answered with another projection")
    };
    assert!(
        !snapshot
            .sessions
            .iter()
            .any(|session| session.session_id == starred),
        "an archived chat is out of the snapshot too"
    );
    let QueryResult::Sessions { sessions } = fix.query(None, QueryPayload::Archived) else {
        panic!("the archived filter answered with another projection")
    };
    assert_eq!(sessions.len(), 1, "the archived filter is where it is now");
    assert_eq!(sessions[0].session_id, starred);
    assert!(
        sessions[0].pinned,
        "archiving hides the chat without clearing its star"
    );
    assert!(sessions[0].archived);
    assert!(
        fix.session(starred)
            .expect("the fold kept the archived session")
            .archived
    );

    accepted(&fix.command(
        Some(starred),
        None,
        CommandId::new(),
        CommandPayload::ArchiveSession {
            session_id: starred,
            archived: false,
        },
    ));
    let QueryResult::Sessions { sessions } = fix.query(None, QueryPayload::ListSessions) else {
        panic!("the session list answered with another projection")
    };
    assert_eq!(sessions.len(), 2, "unarchiving puts the chat back");
    assert_eq!(sessions[0].session_id, starred, "with its star intact");
    let QueryResult::Sessions { sessions } = fix.query(None, QueryPayload::Archived) else {
        panic!("the archived filter answered with another projection")
    };
    assert!(sessions.is_empty(), "the archived filter is empty again");
}

/// A star is a sort key and nothing else, so it lands on a chat that is still
/// running; archiving waits for the turn to settle, for the reason parking does.
#[tokio::test]
async fn a_star_lands_on_a_running_chat_and_archiving_waits_for_it() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("busy");
    fix.request_turn(session_id, ExecutionId::new(), "still working");

    accepted(&fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::PinSession {
            session_id,
            pinned: true,
        },
    ));
    assert!(
        fix.session(session_id)
            .expect("the running session answers")
            .pinned,
        "a running chat can be starred"
    );

    let refused = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::ArchiveSession {
            session_id,
            archived: true,
        },
    );
    let rejection = rejection(&refused);
    assert_eq!(rejection.code, RejectionCode::InvalidRequest);
    assert!(
        rejection.message.contains("in flight"),
        "the refusal names the reason: {}",
        rejection.message
    );
    assert!(
        !fix.session(session_id)
            .expect("the session is still there")
            .archived,
        "the refusal changed nothing"
    );
}

/// Purge is the bin's second decision and the only irreversible one.
#[tokio::test]
async fn purge_drops_the_chat_for_good_and_only_from_the_bin() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("gone");

    // A chat that was never parked is not purgeable: the bin is the gate.
    let direct = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::PurgeSession { session_id },
    );
    assert_eq!(
        rejection(&direct).code,
        RejectionCode::InvalidRequest,
        "purge refuses a chat that was never parked"
    );
    assert!(
        fix.session(session_id).is_some(),
        "the refusal changed nothing"
    );

    accepted(&fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::TrashSession { session_id },
    ));
    accepted(&fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::PurgeSession { session_id },
    ));

    assert!(
        fix.session(session_id).is_none(),
        "a purged session stops answering"
    );
    let QueryResult::Sessions { sessions } = fix.query(None, QueryPayload::Trash) else {
        panic!("the bin answered with another projection")
    };
    assert!(sessions.is_empty(), "nothing is left to restore");

    let restore = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::RestoreSession { session_id },
    );
    assert_eq!(rejection(&restore).code, RejectionCode::NotFound);
}

/// the Host hands the ask to the executor and returns its report unchanged.
struct ExtensionsExecutor;

#[async_trait::async_trait]
impl TurnExecutor for ExtensionsExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput {
            text: format!("[extensions echo] {}", context.text),
            ..TurnOutput::default()
        })
    }

    fn extensions(&self) -> crate::runtime::contract::ExtensionsReport {
        crate::runtime::contract::ExtensionsReport {
            state: "ready".to_string(),
            extensions: vec![crate::runtime::contract::ExtensionView {
                id: "com.example.hosted".to_string(),
                name: "Hosted".to_string(),
                version: "1.0.0".to_string(),
                versions: vec!["1.0.0".to_string()],
                runtime: "declarative".to_string(),
                trust: "workspace".to_string(),
                signature: "unsigned".to_string(),
                source: "local".to_string(),
                state: "active".to_string(),
                health: "healthy".to_string(),
                configured: true,
                applied: true,
                tools: vec!["com.example.hosted.echo".to_string()],
                commands: Vec::new(),
                panels: Vec::new(),
                capabilities: Vec::new(),
                error: None,
            }],
            error: None,
        }
    }
}

/// The extension roster is the executor's answer, not a Host-side invention:
/// a Host whose executor carries the platform's extension host lists the
/// packages it reports, and a Host whose executor carries none says
/// `unsupported` rather than drawing an empty roster that would read like "no
/// package is installed".
#[tokio::test]
async fn an_extensions_query_returns_the_executors_report() {
    let fix = Fixture::open_with(Arc::new(ExtensionsExecutor)).await;
    let QueryResult::Extensions { report } = fix.query(None, QueryPayload::Extensions) else {
        panic!("the Host answered an extensions query with another projection")
    };
    assert_eq!(report.state, "ready");
    assert_eq!(report.extensions.len(), 1);
    let row = &report.extensions[0];
    assert_eq!(row.id, "com.example.hosted");
    assert_eq!(row.name, "Hosted");
    assert_eq!(row.health, "healthy");
    assert!(row.applied && row.configured);
    assert_eq!(
        row.tools,
        ["com.example.hosted.echo"],
        "the qualified tool name travels with the row"
    );

    let fix = Fixture::open().await;
    let QueryResult::Extensions { report } = fix.query(None, QueryPayload::Extensions) else {
        panic!("the Host answered an extensions query with another projection")
    };
    assert_eq!(report.state, "unsupported");
}

/// A Host whose executor carries a browser, so the pane's query is proved to
/// reach it rather than answering from the Host's own memory.
struct BrowserExecutor;

#[async_trait::async_trait]
impl TurnExecutor for BrowserExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput {
            text: format!("[browser echo] {}", context.text),
            ..TurnOutput::default()
        })
    }

    fn browser(&self) -> crate::runtime::contract::BrowserView {
        crate::runtime::contract::BrowserView {
            status: "ready".to_string(),
            address: "https://example.com/docs".to_string(),
            title: "Docs".to_string(),
            url: "https://example.com/docs".to_string(),
            can_back: true,
            text: "Read the release checklist.".to_string(),
            text_chars: 27,
            text_total_chars: 27,
            elements: vec![crate::runtime::contract::BrowserElementView {
                reference: "e1".to_string(),
                kind: "link".to_string(),
                label: "Changelog".to_string(),
                href: Some("https://example.com/changelog".to_string()),
                ..crate::runtime::contract::BrowserElementView::default()
            }],
            elements_total: 1,
            ..crate::runtime::contract::BrowserView::default()
        }
    }
}

/// The page a turn read is the page `/browser` opens: the query reaches the
/// executor's browser, and a Host whose executor carries none says so instead
/// of drawing an empty pane the reader could type into.
#[tokio::test]
async fn a_browser_query_returns_the_executors_view() {
    let fix = Fixture::open_with(Arc::new(BrowserExecutor)).await;
    let QueryResult::Browser { view } = fix.query(None, QueryPayload::Browser) else {
        panic!("the Host answered a browser query with another projection")
    };
    assert_eq!(view.status, "ready");
    assert_eq!(view.address, "https://example.com/docs");
    assert_eq!(view.title, "Docs");
    assert!(view.can_back && !view.can_forward);
    assert_eq!(view.text, "Read the release checklist.");
    assert_eq!(view.elements_total, 1, "the element list travels whole");
    assert_eq!(view.elements[0].reference, "e1");
    assert_eq!(
        view.elements[0].href.as_deref(),
        Some("https://example.com/changelog"),
        "a link's target travels with its row"
    );

    let fix = Fixture::open().await;
    let QueryResult::Browser { view } = fix.query(None, QueryPayload::Browser) else {
        panic!("the Host answered a browser query with another projection")
    };
    assert_eq!(view.status, "unsupported");
    assert!(
        view.error
            .as_deref()
            .is_some_and(|reason| !reason.is_empty()),
        "an executor with no browser states why instead of an empty page"
    );
}

/// An executor that serves a rail and records the edits it was handed, so a
/// settings command proves the Host asks the executor to write: the Host itself
/// persists no setting, it hands the patch to the owner of the documents.
#[derive(Default)]
struct SettingsExecutor {
    writes: std::sync::Mutex<Vec<Vec<SettingEdit>>>,
}

#[async_trait::async_trait]
impl TurnExecutor for SettingsExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput {
            text: format!("[settings echo] {}", context.text),
            ..TurnOutput::default()
        })
    }

    fn settings(&self, _section: Option<&str>) -> SettingsReport {
        SettingsReport {
            sections: vec![SettingsSectionView {
                section: "model".to_string(),
                rows: vec![SettingsRowView {
                    label: "temperature".to_string(),
                    value: "0.2".to_string(),
                    source: "workspace".to_string(),
                    key: Some("temperature".to_string()),
                }],
            }],
            state: "ready".to_string(),
            error: None,
        }
    }

    fn update_settings(&self, edits: &[SettingEdit]) -> Result<SettingsReport, String> {
        self.writes
            .lock()
            .expect("the write log is not poisoned")
            .push(edits.to_vec());
        Ok(self.settings(None))
    }
}

/// The settings query is the executor's resolution and the settings command is
/// the executor's write. The Host adds exactly two rules of its own: a write
/// names the workspace and not a chat, and a Host whose executor owns no
/// documents refuses instead of pretending the value landed.
#[tokio::test]
async fn a_settings_query_and_write_are_the_executors_own() {
    let executor = Arc::new(SettingsExecutor::default());
    let observed = Arc::clone(&executor);
    let fix = Fixture::open_with(executor).await;

    let QueryResult::Settings { report } = fix.query(
        None,
        QueryPayload::Settings {
            section: Some("MODEL".to_string()),
        },
    ) else {
        panic!("the Host answered a settings query with another projection")
    };
    assert_eq!(report.state, "ready");
    assert_eq!(report.sections.len(), 1);
    assert_eq!(report.sections[0].section, "model");
    assert_eq!(
        report.sections[0].rows[0].key.as_deref(),
        Some("temperature")
    );

    // The command carries the key exactly as the row spelled it, and the answer
    // is the executor's resolution rather than a Host-side echo.
    let edits = vec![SettingEdit {
        key: "temperature".to_string(),
        value: "0.4".to_string(),
    }];
    let outcome = fix.command(
        None,
        None,
        CommandId::new(),
        CommandPayload::UpdateSettings {
            edits: edits.clone(),
        },
    );
    accepted(&outcome);
    assert_eq!(
        observed.writes.lock().expect("the write log").as_slice(),
        [edits],
        "the Host handed the patch to the executor unchanged"
    );

    let session = fix.create_session("settings");
    let outcome = fix.command(
        Some(session),
        None,
        CommandId::new(),
        CommandPayload::UpdateSettings {
            edits: vec![SettingEdit {
                key: "temperature".to_string(),
                value: "0.6".to_string(),
            }],
        },
    );
    let refusal = rejection(&outcome);
    assert_eq!(refusal.code, RejectionCode::InvalidRequest);
    assert!(
        refusal.message.contains("takes no session"),
        "the refusal says which target is wrong: {}",
        refusal.message
    );
    assert_eq!(
        observed.writes.lock().expect("the write log").len(),
        1,
        "a refused target never reaches the writer"
    );

    let fix = Fixture::open().await;
    let outcome = fix.command(
        None,
        None,
        CommandId::new(),
        CommandPayload::UpdateSettings {
            edits: vec![SettingEdit {
                key: "temperature".to_string(),
                value: "0.4".to_string(),
            }],
        },
    );
    let refusal = rejection(&outcome);
    assert_eq!(refusal.code, RejectionCode::InvalidRequest);
    assert!(
        refusal.message.contains("no settings"),
        "the refusal names the missing surface: {}",
        refusal.message
    );
}

/// The chat a terminal wrote is a document the window's own store reads.
#[tokio::test]
async fn a_terminal_turn_is_written_to_the_desktop_session_store() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("shared chat");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "hello from the terminal".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names an execution");
    wait_until("the echo turn to finish", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Completed)
    })
    .await;

    // Open the window's store exactly as the shell does: the workspace's id,
    // the workspace's root. It must find the chat the terminal just wrote.
    let root = std::fs::canonicalize(&fix.host.config().workspace_root).expect("canonical root");
    let workspace = fix
        .host
        .config()
        .session_workspace
        .clone()
        .unwrap_or_else(|| WorkspaceId::derived(&root.display().to_string()).to_string());
    let mut store = crate::store::Store::open_over(
        &[(workspace, root.display().to_string())],
        fix._dir.path().join("quarantine"),
    );
    let id = session_id.to_string();
    store.ensure_document(&id);
    store.rehydrate(&id);
    let session = store
        .session(&id)
        .expect("the desktop store lists the chat");
    assert_eq!(session.title, "shared chat");
    assert_eq!(session.messages.len(), 2, "the turn's two rows are on disk");
    assert_eq!(session.messages[0].text, "hello from the terminal");
    assert!(
        session.messages[1]
            .text
            .starts_with(&format!("[host echo {execution_id}]")),
        "the answer is the one the turn produced: {}",
        session.messages[1].text
    );
}

/// A chat the window wrote is a session a terminal lists and replays.
#[tokio::test]
async fn a_desktop_chat_is_served_to_the_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let workspace_root = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let root = std::fs::canonicalize(&workspace_root).unwrap();
    let workspace = "shared-workspace".to_string();
    // The window writes its chat before any Host exists for this directory.
    {
        let mut store = crate::store::Store::open_over(
            &[(workspace.clone(), root.display().to_string())],
            dir.path().join("quarantine"),
        );
        let mut session = crate::model::Session::new(&workspace, "written by the window");
        session
            .messages
            .push(crate::model::ChatMessage::user("hello from the window"));
        store
            .save(&session)
            .expect("the window's store accepts the chat");
        store.insert(session);
        assert_eq!(store.sessions.len(), 1, "the store lists its chat");
    }

    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace_root;
    config.echo = true;
    config.session_workspace = Some(workspace);
    let host = RuntimeHost::open(config).await.expect("the Host opens");
    let ctx = host.connection(Principal::local(host.local_uid()));
    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: None,
    };
    let response = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target,
            payload: QueryPayload::ListSessions,
        }),
    );
    let Response::Query(QueryResult::Sessions { sessions }) = response.response else {
        panic!("the list query was refused");
    };
    assert_eq!(sessions.len(), 1, "the window's chat is the Host's list");
    assert_eq!(sessions[0].title, "written by the window");

    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: Some(sessions[0].session_id),
    };
    let response = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target,
            payload: QueryPayload::Session {
                session_id: sessions[0].session_id,
            },
        }),
    );
    let Response::Query(QueryResult::Session {
        session: Some(session),
    }) = response.response
    else {
        panic!("the session query was refused");
    };
    assert_eq!(session.messages.len(), 1);
    assert_eq!(session.messages[0].text, "hello from the window");
}

/// A turn survives a Host restart because it is written to the shared store.
#[tokio::test]
async fn a_restarted_host_replays_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let workspace_root = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace_root;
    config.echo = true;
    config.session_workspace = Some("restart-workspace".to_string());

    let session_id = {
        let host = RuntimeHost::open(config.clone()).await.expect("first open");
        let ctx = host.connection(Principal::local(host.local_uid()));
        let target = Target {
            workspace_id: host.workspace_id(),
            session_id: None,
        };
        let response = host.handle_request(
            &ctx,
            Request::Command(CommandEnvelope {
                command_id: CommandId::new(),
                client_instance_id: ctx.client_instance_id,
                target,
                expected_version: None,
                payload: CommandPayload::CreateSession {
                    title: "survives a restart".to_string(),
                },
            }),
        );
        let Response::Command(outcome) = response.response else {
            panic!("the creation was refused");
        };
        let session_id: SessionId = accepted(&outcome)
            .to_string()
            .parse()
            .expect("the operation names a session");
        let target = Target {
            workspace_id: host.workspace_id(),
            session_id: Some(session_id),
        };
        let response = host.handle_request(
            &ctx,
            Request::Command(CommandEnvelope {
                command_id: CommandId::new(),
                client_instance_id: ctx.client_instance_id,
                target,
                expected_version: None,
                payload: CommandPayload::SendMessage {
                    session_id,
                    text: "before the restart".to_string(),
                    images: Vec::new(),
                },
            }),
        );
        let Response::Command(_) = response.response else {
            panic!("the turn was refused");
        };
        wait_until("the turn to finish", || {
            host.core
                .lock()
                .projections
                .session(session_id)
                .and_then(|session| session.executions.first().map(|execution| execution.status))
                == Some(ExecutionStatus::Completed)
        })
        .await;
        drop(host);
        session_id
    };

    let host = RuntimeHost::open(config).await.expect("second open");
    let ctx = host.connection(Principal::local(host.local_uid()));
    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: Some(session_id),
    };
    let response = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target,
            payload: QueryPayload::Session { session_id },
        }),
    );
    let Response::Query(QueryResult::Session {
        session: Some(session),
    }) = response.response
    else {
        panic!("the restarted Host does not list the chat");
    };
    assert_eq!(session.title, "survives a restart");
    assert_eq!(session.messages.len(), 2, "the transcript survived");
    assert_eq!(session.messages[0].text, "before the restart");
    assert!(session.messages[1].text.starts_with("[host echo "));
}

/// One turn, one clock: the prompt row and the answer row it opens carry the
/// same start, so the transcript reads in order.
#[tokio::test]
async fn a_turn_stamps_its_clock_on_both_rows() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("one clock");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "hello".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names an execution");
    wait_until("the turn to finish", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Completed)
    })
    .await;

    let mut inner = fix.host.core.lock();
    let stored = inner
        .repo
        .snapshot_of(&session_id.to_string())
        .expect("the stored chat");
    let started = |row: &crate::model::ChatMessage| row.timing().and_then(|timing| timing.start);
    let prompt = started(&stored.messages[0]).expect("the prompt carries its turn's clock");
    assert_eq!(
        started(&stored.messages[1]),
        Some(prompt),
        "the answer shares the prompt's clock"
    );
    assert!(
        prompt >= stored.created_at,
        "the clock is the turn's, not the chat's: {prompt} < {}",
        stored.created_at
    );
    assert!(
        stored.messages[2..]
            .iter()
            .all(|row| started(row).is_none_or(|at| at >= prompt)),
        "no later row reads earlier than the turn that opened it"
    );
}

/// A chat the reader deleted is not re-created by the next launch.
#[tokio::test]
async fn a_deleted_chat_is_not_recreated_by_the_next_launch() {
    let dir = tempfile::tempdir().unwrap();
    let workspace_root = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace_root.clone();
    config.echo = true;
    config.session_workspace = Some("deleted-workspace".to_string());

    let session_id = {
        let host = RuntimeHost::open(config.clone()).await.expect("first open");
        let ctx = host.connection(Principal::local(host.local_uid()));
        let response = host.handle_request(
            &ctx,
            Request::Command(CommandEnvelope {
                command_id: CommandId::new(),
                client_instance_id: ctx.client_instance_id,
                target: Target {
                    workspace_id: host.workspace_id(),
                    session_id: None,
                },
                expected_version: None,
                payload: CommandPayload::CreateSession {
                    title: "deleted before the restart".to_string(),
                },
            }),
        );
        let Response::Command(outcome) = response.response else {
            panic!("the creation was refused");
        };
        let session_id: SessionId = accepted(&outcome)
            .to_string()
            .parse()
            .expect("the operation names a session");
        wait_until("the document to land", || {
            crate::store::sessions_dir(&workspace_root)
                .join(format!("{session_id}.json"))
                .is_file()
        })
        .await;
        drop(host);
        session_id
    };

    // The reader deletes the workspace's state: `rm -rf .bsh`.
    std::fs::remove_dir_all(workspace_root.join(".bsh")).expect("the state folder");

    let host = RuntimeHost::open(config).await.expect("second open");
    let ctx = host.connection(Principal::local(host.local_uid()));
    let response = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target: Target {
                workspace_id: host.workspace_id(),
                session_id: None,
            },
            payload: QueryPayload::ListSessions,
        }),
    );
    let Response::Query(QueryResult::Sessions { sessions }) = response.response else {
        panic!("the session list was refused");
    };
    assert!(
        sessions.is_empty(),
        "the deleted chat is gone, not re-created: {sessions:?}"
    );
    assert!(
        !crate::store::sessions_dir(&workspace_root)
            .join(format!("{session_id}.json"))
            .exists(),
        "recovery wrote no document back"
    );
    assert!(
        host.core.lock().projections.session(session_id).is_none(),
        "the fold dropped the deleted chat"
    );
}

/// A parked chat is moved into the shared bin and comes back whole.
#[tokio::test]
async fn a_parked_chat_round_trips_through_the_shared_bin() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("bin round trip");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "remember me".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names an execution");
    wait_until("the turn to finish", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Completed)
    })
    .await;

    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::TrashSession { session_id },
    );
    accepted(&outcome);
    assert!(
        fix.session(session_id).expect("the fold keeps it").trashed,
        "the journal marks the chat parked"
    );
    let bin = fix._dir.path().join("runtime").join("trash");
    let parked: Vec<_> = std::fs::read_dir(&bin)
        .expect("the shared bin exists")
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    assert_eq!(parked.len(), 1, "one envelope for the parked chat");
    let envelope: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(parked[0].path()).expect("the envelope"))
            .expect("the envelope parses");
    assert_eq!(envelope["payload"]["id"], session_id.to_string());
    assert_eq!(envelope["name"], "bin round trip");

    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::RestoreSession { session_id },
    );
    accepted(&outcome);
    let restored = fix.session(session_id).expect("the chat comes back");
    assert!(!restored.trashed, "the journal marks it visible again");
    assert_eq!(restored.title, "bin round trip");
    assert_eq!(restored.messages.len(), 2, "the transcript came back too");
    assert_eq!(restored.messages[0].text, "remember me");
}

/// A turn whose answer carries the display rows a window draws.
struct RichAnswerExecutor;

#[async_trait::async_trait]
impl TurnExecutor for RichAnswerExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        context.progress.emit(TurnProgress::ToolCallStarted {
            step: 1,
            tool: "shell".to_string(),
            summary: "ls -la".to_string(),
            args: "{\"command\":\"ls -la\"}".to_string(),
        });
        context.progress.emit(TurnProgress::ToolCallFinished {
            step: 1,
            tool: "shell".to_string(),
            ok: true,
            output: "total 0".to_string(),
            duration_ms: 5,
        });
        Ok(TurnOutput {
            text: "the answer".to_string(),
            reasoning: "the thinking".to_string(),
            parts: vec![
                crate::model::TurnPart::Thinking("the thinking".len()),
                crate::model::TurnPart::Tool(0),
                crate::model::TurnPart::Content("the answer".len()),
            ],
            usage: Some(crate::runtime::contract::TurnUsage {
                prompt_tokens: 11,
                completion_tokens: 7,
                cached_tokens: 3,
                ..Default::default()
            }),
            first_output: Some(1_700_000_000),
            model: "test/fast".to_string(),
            ..TurnOutput::default()
        })
    }
}

#[tokio::test]
async fn a_turn_stores_the_rows_a_window_draws() {
    let fix = Fixture::open_with(Arc::new(RichAnswerExecutor)).await;
    let session_id = fix.create_session("rich answer");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "explain".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names an execution");
    wait_until("the turn to finish", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Completed)
    })
    .await;

    let root = std::fs::canonicalize(&fix.host.config().workspace_root).expect("canonical root");
    let workspace = fix
        .host
        .config()
        .session_workspace
        .clone()
        .unwrap_or_else(|| WorkspaceId::derived(&root.display().to_string()).to_string());
    let mut store = crate::store::Store::open_over(
        &[(workspace, root.display().to_string())],
        fix._dir.path().join("quarantine"),
    );
    let id = session_id.to_string();
    store.ensure_document(&id);
    store.rehydrate(&id);
    let session = store.session(&id).expect("the chat is stored");
    let answer = session.messages.last().expect("the answer row");
    assert_eq!(answer.text, "the answer");
    assert_eq!(answer.reasoning, "the thinking");
    assert_eq!(answer.parts.len(), 3);
    assert!(matches!(
        answer.parts[0],
        crate::model::TurnPart::Thinking(len) if len == "the thinking".len()
    ));
    assert!(matches!(answer.parts[1], crate::model::TurnPart::Tool(0)));
    assert_eq!(
        answer.tools.len(),
        1,
        "the call the order names is stored beside it: {:?}",
        answer.tools
    );
    assert_eq!(answer.tools[0].name, "shell");
    assert_eq!(answer.tools[0].output.as_deref(), Some("total 0"));
    assert!(
        answer.tools[0].at.is_some() && answer.tools[0].ms == Some(5),
        "the call carries the clock its timeline slot needs"
    );
    let usage = answer
        .meta
        .as_ref()
        .and_then(|meta| meta.usage.as_ref())
        .expect("the turn's usage is stored");
    assert_eq!(usage.prompt_tokens, 11);
    assert_eq!(usage.model, "test/fast", "the per-turn model is stored");
    assert_eq!(
        answer.timing().and_then(|timing| timing.first_output),
        Some(1_700_000_000),
        "the window's time-to-first-output is stored"
    );
    assert_window_timeline(answer);
}

/// The terminal's first page is the journal's projection, and it must draw the
/// same Thinking disclosure the window reads off the stored document.
#[tokio::test]
async fn a_terminal_page_draws_the_reasoning_the_window_draws() {
    let fix = Fixture::open_with(Arc::new(RichAnswerExecutor)).await;
    let session_id = fix.create_session("rich answer");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "explain".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names an execution");
    wait_until("the turn to finish", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Completed)
    })
    .await;

    let timeline = match fix.query(
        Some(session_id),
        QueryPayload::SessionTimeline {
            session_id,
            count: 0,
            known: None,
        },
    ) {
        QueryResult::Session { session } => session.map(|session| *session),
        other => panic!("timeline answered with {other:?}"),
    }
    .expect("the session exists");
    let answer = timeline.messages.last().expect("the answer row");
    assert_eq!(answer.role, MessageRole::Assistant);
    assert_eq!(
        answer.reasoning, "the thinking",
        "the terminal's page carries the answer's reasoning: {answer:?}"
    );
    // The commit is the fold's fact, not a re-read of the document: the store
    // and the page have to agree, or the two interfaces drew different turns.
    let stored = fix.stored_session(&session_id.to_string());
    assert_eq!(
        stored.messages.last().map(|row| row.text.as_str()),
        Some("the answer")
    );
    assert_eq!(
        stored.messages.last().map(|row| row.reasoning.as_str()),
        Some(answer.reasoning.as_str())
    );
    let stored_parts: Vec<MessagePart> = stored
        .messages
        .last()
        .map(|row| row.parts.iter().map(MessagePart::from).collect())
        .unwrap_or_default();
    assert_eq!(
        answer.parts, stored_parts,
        "the terminal's page carries the turn's order: {answer:?}"
    );
    assert_eq!(
        answer
            .parts
            .iter()
            .filter(|part| matches!(part, MessagePart::Thinking(_)))
            .count(),
        1,
        "the fixture thought once"
    );
}

/// A chat the WINDOW wrote opens in the terminal with the same reasoning.
#[tokio::test]
async fn a_chat_the_window_wrote_opens_in_the_terminal_with_its_reasoning() {
    let fix = Fixture::open().await;
    let root =
        std::fs::canonicalize(fix.host.config().workspace_root.as_path()).expect("canonical root");
    let workspace = fix
        .host
        .config()
        .session_workspace
        .clone()
        .unwrap_or_else(|| WorkspaceId::derived(&root.display().to_string()).to_string());
    let id = {
        let store = crate::store::Store::open_over(
            &[(workspace.clone(), root.display().to_string())],
            fix._dir.path().join("window-quarantine"),
        );
        let mut session = crate::model::Session::new(&workspace, "the window's chat");
        session
            .messages
            .push(crate::model::ChatMessage::user("explain"));
        let mut answer = crate::model::ChatMessage::assistant();
        answer.text = "the answer".to_string();
        answer.reasoning = "the thinking".to_string();
        // The window records the order its turn streamed in, so a turn that
        // thought after a call draws in that order in the terminal too.
        answer.parts = vec![
            crate::model::TurnPart::Thinking("the thinking".len()),
            crate::model::TurnPart::Content("the answer".len()),
        ];
        session.messages.push(answer);
        let id = session.id.clone();
        store.save(&session).expect("the window saves its turn");
        id
    };
    let session_id: SessionId = id.parse().expect("the document names a session");
    let timeline = match fix.query(
        Some(session_id),
        QueryPayload::SessionTimeline {
            session_id,
            count: 0,
            known: None,
        },
    ) {
        QueryResult::Session { session } => session.map(|session| *session),
        other => panic!("timeline answered with {other:?}"),
    }
    .expect("the window's chat is listed");
    let answer = timeline.messages.last().expect("the answer row");
    assert_eq!(answer.text, "the answer");
    assert_eq!(
        answer.reasoning, "the thinking",
        "the chat the window wrote carries its reasoning into the terminal: {answer:?}"
    );
    assert_eq!(
        answer.parts,
        vec![
            MessagePart::Thinking("the thinking".len()),
            MessagePart::Content("the answer".len())
        ],
        "and the order it streamed in: {answer:?}"
    );
}

/// A turn the terminal ran is on the stored answer row, and the window's
/// Trajectory tab draws it from those rows.
#[tokio::test]
async fn a_terminal_turn_draws_tool_rows_in_the_window_trajectory() {
    let fix = Fixture::open_with(Arc::new(RichAnswerExecutor)).await;
    let session_id = fix.create_session("rich answer");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "explain".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names an execution");
    wait_until("the turn to finish", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Completed)
    })
    .await;
    let stored = fix.stored_session(&session_id.to_string());
    let events = crate::session_access::trajectory_events(&stored, false, crate::i18n::Lang::En);
    let tools: Vec<_> = events
        .iter()
        .filter(|event| event.kind == crate::session_view::Kind::Tool)
        .map(|event| (event.title.clone(), event.at, event.ms))
        .collect();
    assert_eq!(tools.len(), 1, "the tab draws the call: {tools:?}");
}

/// A call a running turn made is in the log before the turn settles, so the
/// window's chat log and trajectory show it while the turn still runs.
#[tokio::test]
async fn a_running_turn_flushes_its_call_into_the_log() {
    let fix = Fixture::open_with(Arc::new(LongToolExecutor)).await;
    let session_id = fix.create_session("long tool");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "go".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names an execution");
    wait_until("the running turn's call to reach the log", || {
        let stored = fix.stored_session(&session_id.to_string());
        stored
            .messages
            .last()
            .is_some_and(|answer| answer.tools.iter().any(|tool| tool.output.is_some()))
    })
    .await;
    let status = fix.session(session_id).and_then(|session| {
        session
            .executions
            .iter()
            .find(|execution| execution.execution_id == execution_id)
            .map(|execution| execution.status)
    });
    assert_eq!(
        status,
        Some(ExecutionStatus::Running),
        "the log was written while the turn was still running"
    );
}

/// A chat whose answer row lost its calls - the shape an older writer, or a
/// crash at the end of a turn, left behind - gets them back when a Host opens
/// over that directory.
#[tokio::test]
async fn a_store_row_written_without_its_calls_is_repaired_from_the_journal() {
    let dir = tempfile::tempdir().unwrap();
    let config = runtime_config(&dir);
    let workspace = config.workspace_root.clone();
    let executor: Arc<dyn TurnExecutor> = Arc::new(RichAnswerExecutor);
    let session_id;
    {
        let host = RuntimeHost::open_with_executor(
            config.clone(),
            executor.clone(),
            "test executor".to_string(),
        )
        .await
        .unwrap();
        let ctx = host.connection(Principal::local(host.local_uid()));
        let fix = Fixture {
            host,
            ctx,
            _dir: tempfile::tempdir().unwrap(),
        };
        session_id = fix.create_session("lost trail");
        let outcome = fix.command(
            Some(session_id),
            None,
            CommandId::new(),
            CommandPayload::SendMessage {
                session_id,
                text: "explain".to_string(),
                images: Vec::new(),
            },
        );
        let execution_id: ExecutionId = accepted(&outcome)
            .to_string()
            .parse()
            .expect("the operation names an execution");
        wait_until("the turn to finish", || {
            fix.session(session_id).and_then(|session| {
                session
                    .executions
                    .iter()
                    .find(|execution| execution.execution_id == execution_id)
                    .map(|execution| execution.status)
            }) == Some(ExecutionStatus::Completed)
        })
        .await;
    }
    // The first Host is gone; the store on disk is what it wrote.

    // What an older writer left: the answer and its order, no calls.
    let id = session_id.to_string();
    {
        let mut store = crate::store::Store::open_at(crate::store::sessions_dir(&workspace));
        assert!(store.rehydrate(&id), "the chat loads");
        let session = store.session_mut(&id).expect("the chat");
        for message in session.messages.iter_mut() {
            message.tools.clear();
            message.parts.clear();
        }
        // A save of an unchanged session writes nothing; the row this test
        // models is the one an older writer left, so the write has to happen.
        session.updated_at = session.updated_at.saturating_add(1);
        let session = session.clone();
        store.save(&session).expect("the older row is written");
    }
    let drawn = |session: &crate::model::Session| {
        crate::session_access::trajectory_events(session, false, crate::i18n::Lang::En)
            .iter()
            .filter(|event| event.kind == crate::session_view::Kind::Tool)
            .count()
    };
    let lost = {
        let mut store = crate::store::Store::open_at(crate::store::sessions_dir(&workspace));
        assert!(store.rehydrate(&id), "the chat loads");
        store.session(&id).cloned().expect("the chat")
    };
    assert_eq!(drawn(&lost), 0, "the chat starts with no trail to draw");

    // A second launch: recovery reconciles the store with the journal the
    // first Host left, the same way every `bsh host` and `bsh tui` opens.
    let host = RuntimeHost::open_with_executor(config, executor, "test executor".to_string())
        .await
        .unwrap();
    let ctx = host.connection(Principal::local(host.local_uid()));
    let fix = Fixture {
        host,
        ctx,
        _dir: dir,
    };

    let repaired = fix.stored_session(&id);
    let answer = repaired.messages.last().expect("the answer row");
    assert_eq!(
        answer.tools.len(),
        1,
        "the journal's call is back on the row: {:?}",
        answer.tools
    );
    assert_eq!(answer.tools[0].name, "shell");
    assert_eq!(answer.tools[0].output.as_deref(), Some("total 0"));
    assert!(
        answer.parts.iter().any(|part| matches!(
            part,
            crate::model::TurnPart::Tool(index) if *index < answer.tools.len()
        )),
        "the order names the call the row stores: {:?}",
        answer.parts
    );
    assert_eq!(
        drawn(&repaired),
        1,
        "the window's trajectory draws the repaired call"
    );
    let store = crate::store::Store::open_at(crate::store::sessions_dir(&workspace));
    let (rows, pages) = store.trajectory_page(&id, 0);
    assert!(pages >= 1, "the trajectory log has its page");
    assert_eq!(
        rows.len(),
        1,
        "the side file holds the restored call: {rows:?}"
    );
    assert_eq!(rows[0].name, "shell");
}

/// A turn that received auto-injected context: the executor reports the
/// blocks the runtime prepared, the way the real turn core does.
struct InjectsContextExecutor;

#[async_trait::async_trait]
impl TurnExecutor for InjectsContextExecutor {
    async fn execute(&self, _context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput {
            text: "answer".to_string(),
            injections: vec![crate::model::ContextInjection {
                kind: "context".to_string(),
                content: "workspace: bos".to_string(),
                source: "runtime-context".to_string(),
            }],
            ..TurnOutput::default()
        })
    }
}

/// The context a turn was given rides its commit, so a terminal that reads the
/// journal - not the desktop's live events - still draws what the model saw.
/// It hangs on the prompt that opened the turn; the answer is not the row the
/// request was given.
#[tokio::test]
async fn a_committed_turn_journals_the_context_it_was_given() {
    let fix = Fixture::open_with(Arc::new(InjectsContextExecutor)).await;
    let session_id = fix.create_session("injected context");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "what is in the workspace?".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names an execution");
    wait_until("the turn to finish", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Completed)
    })
    .await;

    let projection = fix.session(session_id).expect("the session");
    let prompt = projection.messages.first().expect("the prompt row");
    assert_eq!(prompt.role, MessageRole::User);
    assert_eq!(
        prompt.injections.len(),
        1,
        "the journal carries the injection: {:?}",
        prompt.injections
    );
    assert_eq!(prompt.injections[0].source, "runtime-context");
    assert_eq!(prompt.injections[0].content, "workspace: bos");
    let answer = projection.messages.last().expect("the answer row");
    assert_eq!(answer.role, MessageRole::Assistant);
    assert!(
        answer.injections.is_empty(),
        "the request was given to the prompt, not the answer"
    );
}

/// A turn that reports the context it was given and then fails before writing
/// anything. Its commit carries no list, so a transcript that still shows the
/// injected block can only have got it from the live fact.
struct InjectsThenFailsExecutor;

#[async_trait::async_trait]
impl TurnExecutor for InjectsThenFailsExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        context.progress.emit(TurnProgress::ContextInjected {
            injections: vec![crate::model::ContextInjection {
                kind: "context".to_string(),
                content: "workspace: bos".to_string(),
                source: "runtime-context".to_string(),
            }],
        });
        Err(TurnError::new("the provider refused the request"))
    }
}

/// The context a running turn was given is journaled before its commit, on the
/// prompt row that opened it - the fact a terminal draws while the turn runs.
#[tokio::test]
async fn a_running_turn_journals_the_context_its_request_was_given() {
    let fix = Fixture::open_with(Arc::new(InjectsThenFailsExecutor)).await;
    let session_id = fix.create_session("live injected context");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "what is in the workspace?".to_string(),
            images: Vec::new(),
        },
    );
    let execution_id: ExecutionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names an execution");
    wait_until("the turn to settle", || {
        fix.session(session_id).and_then(|session| {
            session
                .executions
                .iter()
                .find(|execution| execution.execution_id == execution_id)
                .map(|execution| execution.status)
        }) == Some(ExecutionStatus::Failed)
    })
    .await;

    // Nothing was committed with an answer: the fold still owns the fact.
    let projection = fix.session(session_id).expect("the session");
    let prompt = projection.messages.first().expect("the prompt row");
    assert_eq!(prompt.role, MessageRole::User);
    assert_eq!(
        prompt.injections.len(),
        1,
        "the live fact alone landed the injection: {:?}",
        prompt.injections
    );
    assert_eq!(prompt.injections[0].source, "runtime-context");
    assert_eq!(
        projection.messages.len(),
        1,
        "a failed turn wrote no answer row"
    );

    // The store carries it too: a timeline page is built from the stored
    // transcript, not from the fold, and the terminal's refresh reads that.
    let timeline = match fix.query(
        Some(session_id),
        QueryPayload::SessionTimeline {
            session_id,
            count: 32,
            known: None,
        },
    ) {
        QueryResult::Session { session } => session.map(|session| *session),
        other => panic!("timeline answered with {other:?}"),
    }
    .expect("the session exists");
    let stored = timeline.messages.first().expect("the stored prompt");
    assert_eq!(
        stored.injections.len(),
        1,
        "the stored prompt carries the block: {:?}",
        stored.injections
    );
    assert_eq!(stored.injections[0].source, "runtime-context");
}

/// A turn that fails after the model has written something.
struct FailingAfterOutputExecutor;

#[async_trait::async_trait]
impl TurnExecutor for FailingAfterOutputExecutor {
    async fn execute(&self, _context: TurnContext) -> Result<TurnOutput, TurnError> {
        Err(
            TurnError::new("the provider closed the stream").with_partial(TurnOutput {
                text: "half a reply".to_string(),
                reasoning: "a thought".to_string(),
                parts: vec![
                    crate::model::TurnPart::Thinking("a thought".len()),
                    crate::model::TurnPart::Content("half a reply".len()),
                ],
                ..TurnOutput::default()
            }),
        )
    }
}

#[tokio::test]
async fn a_failed_turn_keeps_the_output_it_already_wrote() {
    let fix = Fixture::open_with(Arc::new(FailingAfterOutputExecutor)).await;
    let session_id = fix.create_session("failed after output");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "try".to_string(),
            images: Vec::new(),
        },
    );
    accepted(&outcome);
    wait_until("the turn to fail", || {
        fix.session(session_id)
            .and_then(|session| session.executions.first().map(|execution| execution.status))
            == Some(ExecutionStatus::Failed)
    })
    .await;

    let root = std::fs::canonicalize(&fix.host.config().workspace_root).expect("canonical root");
    let workspace = fix
        .host
        .config()
        .session_workspace
        .clone()
        .unwrap_or_else(|| WorkspaceId::derived(&root.display().to_string()).to_string());
    let mut store = crate::store::Store::open_over(
        &[(workspace, root.display().to_string())],
        fix._dir.path().join("quarantine"),
    );
    let id = session_id.to_string();
    store.ensure_document(&id);
    store.rehydrate(&id);
    let answer = store
        .session(&id)
        .expect("the chat is stored")
        .messages
        .last()
        .expect("the answer row");
    assert_eq!(answer.text, "half a reply", "the partial answer survives");
    assert_eq!(answer.reasoning, "a thought");
    assert_eq!(
        answer.error.as_deref(),
        Some("the provider closed the stream")
    );
    assert_eq!(answer.parts.len(), 2);
}

/// A chat created by the window while the Host runs is listed without a restart.
#[tokio::test]
async fn a_session_created_while_the_host_runs_is_discovered() {
    let dir = tempfile::tempdir().unwrap();
    let workspace_root = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let root = std::fs::canonicalize(&workspace_root).unwrap();
    let workspace = "running-workspace".to_string();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace_root;
    config.echo = true;
    config.session_workspace = Some(workspace.clone());
    let host = RuntimeHost::open(config).await.expect("the Host opens");
    let ctx = host.connection(Principal::local(host.local_uid()));
    {
        let mut store = crate::store::Store::open_over(
            &[(workspace.clone(), root.display().to_string())],
            dir.path().join("quarantine"),
        );
        let mut session = crate::model::Session::new(&workspace, "written after the Host opened");
        session
            .messages
            .push(crate::model::ChatMessage::user("hello from the window"));
        store
            .save(&session)
            .expect("the window's store accepts the chat");
        store.insert(session);
    }
    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: None,
    };
    let response = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target,
            payload: QueryPayload::ListSessions,
        }),
    );
    let Response::Query(QueryResult::Sessions { sessions }) = response.response else {
        panic!("the list query was refused");
    };
    assert_eq!(sessions.len(), 1, "the new chat is listed");
    assert_eq!(sessions[0].title, "written after the Host opened");
}

/// A chat another writer changed while the Host runs is re-read on the next query.
#[tokio::test]
async fn a_session_changed_while_the_host_runs_is_refreshed() {
    let dir = tempfile::tempdir().unwrap();
    let workspace_root = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let root = std::fs::canonicalize(&workspace_root).unwrap();
    let workspace = "refresh-workspace".to_string();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace_root;
    config.echo = true;
    config.session_workspace = Some(workspace.clone());
    let host = RuntimeHost::open(config).await.expect("the Host opens");
    let ctx = host.connection(Principal::local(host.local_uid()));
    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: None,
    };
    let response = host.handle_request(
        &ctx,
        Request::Command(CommandEnvelope {
            command_id: CommandId::new(),
            client_instance_id: ctx.client_instance_id,
            target,
            expected_version: None,
            payload: CommandPayload::CreateSession {
                title: "before the other writer".to_string(),
            },
        }),
    );
    let Response::Command(outcome) = response.response else {
        panic!("the creation was refused");
    };
    let session_id: SessionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names a session");
    {
        let mut store = crate::store::Store::open_over(
            &[(workspace, root.display().to_string())],
            dir.path().join("quarantine"),
        );
        let id = session_id.to_string();
        store.ensure_document(&id);
        store.rehydrate(&id);
        let mut session = store.session(&id).expect("the chat").clone();
        session.title = "renamed by the other writer".to_string();
        session.messages.push(crate::model::ChatMessage::user(
            "a row from the other writer",
        ));
        session.updated_at = crate::runtime::clock::now() + 10;
        store.save(&session).expect("the other writer saves");
    }
    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: Some(session_id),
    };
    let response = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target,
            payload: QueryPayload::Session { session_id },
        }),
    );
    let Response::Query(QueryResult::Session {
        session: Some(session),
    }) = response.response
    else {
        panic!("the session query was refused");
    };
    assert_eq!(session.title, "renamed by the other writer");
    assert_eq!(session.messages.len(), 1);
    assert_eq!(session.messages[0].text, "a row from the other writer");
}

/// A chat purged by another writer leaves every list.
#[tokio::test]
async fn a_session_purged_elsewhere_leaves_the_host_lists() {
    let dir = tempfile::tempdir().unwrap();
    let workspace_root = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let root = std::fs::canonicalize(&workspace_root).unwrap();
    let workspace = "purge-workspace".to_string();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace_root;
    config.echo = true;
    config.session_workspace = Some(workspace.clone());
    let host = RuntimeHost::open(config).await.expect("the Host opens");
    let ctx = host.connection(Principal::local(host.local_uid()));
    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: None,
    };
    let response = host.handle_request(
        &ctx,
        Request::Command(CommandEnvelope {
            command_id: CommandId::new(),
            client_instance_id: ctx.client_instance_id,
            target,
            expected_version: None,
            payload: CommandPayload::CreateSession {
                title: "purged elsewhere".to_string(),
            },
        }),
    );
    let Response::Command(outcome) = response.response else {
        panic!("the creation was refused");
    };
    let session_id: SessionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names a session");
    {
        let mut store = crate::store::Store::open_over(
            &[(workspace.clone(), root.display().to_string())],
            dir.path().join("quarantine"),
        );
        store.remove(&session_id.to_string());
    }
    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: None,
    };
    let response = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target,
            payload: QueryPayload::ListSessions,
        }),
    );
    let Response::Query(QueryResult::Sessions { sessions }) = response.response else {
        panic!("the list query was refused");
    };
    assert!(sessions.is_empty(), "a purged chat is not listed");
}

/// A chat parked by another writer moves into this Host's bin.
#[tokio::test]
async fn a_session_trashed_elsewhere_lands_in_the_host_bin() {
    let dir = tempfile::tempdir().unwrap();
    let workspace_root = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let root = std::fs::canonicalize(&workspace_root).unwrap();
    let workspace = "trash-workspace".to_string();
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace_root;
    config.echo = true;
    config.session_workspace = Some(workspace.clone());
    let host = RuntimeHost::open(config).await.expect("the Host opens");
    let ctx = host.connection(Principal::local(host.local_uid()));
    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: None,
    };
    let response = host.handle_request(
        &ctx,
        Request::Command(CommandEnvelope {
            command_id: CommandId::new(),
            client_instance_id: ctx.client_instance_id,
            target,
            expected_version: None,
            payload: CommandPayload::CreateSession {
                title: "trashed elsewhere".to_string(),
            },
        }),
    );
    let Response::Command(outcome) = response.response else {
        panic!("the creation was refused");
    };
    let session_id: SessionId = accepted(&outcome)
        .to_string()
        .parse()
        .expect("the operation names a session");
    {
        let mut store = crate::store::Store::open_over(
            &[(workspace.clone(), root.display().to_string())],
            dir.path().join("quarantine"),
        );
        let id = session_id.to_string();
        store.ensure_document(&id);
        store.rehydrate(&id);
        let session = store.session(&id).expect("the chat").clone();
        let session_dir = store.dir_for_id(&id);
        let log = crate::history::History::dir_for(&session_dir, &id);
        crate::trash::park_session(
            &session,
            &workspace,
            &dir.path().join("runtime").join("trash"),
            &log,
        )
        .expect("the other writer parks the chat");
        store.remove(&id);
    }
    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: None,
    };
    let response = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target,
            payload: QueryPayload::ListSessions,
        }),
    );
    let Response::Query(QueryResult::Sessions { sessions }) = response.response else {
        panic!("the list query was refused");
    };
    assert!(sessions.is_empty(), "a parked chat leaves the list");

    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: None,
    };
    let response = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target,
            payload: QueryPayload::Trash,
        }),
    );
    let Response::Query(QueryResult::Sessions { sessions }) = response.response else {
        panic!("the bin query was refused");
    };
    assert_eq!(sessions.len(), 1, "the bin lists the parked chat");
    assert_eq!(sessions[0].session_id, session_id);
}

/// A chat the window tagged under its own id is still listed when the Host
/// resolved a different id for the same workspace directory.
#[tokio::test]
async fn a_window_tagged_session_is_listed_by_its_directory() {
    let dir = tempfile::tempdir().unwrap();
    let workspace_root = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace_root).unwrap();
    let root = std::fs::canonicalize(&workspace_root).unwrap();
    let window_workspace = "window-workspace".to_string();
    let host_workspace = "host-workspace".to_string();
    let id = {
        let mut store = crate::store::Store::open_over(
            &[(window_workspace.clone(), root.display().to_string())],
            dir.path().join("window-quarantine"),
        );
        let mut session = crate::model::Session::new(&window_workspace, "the window's chat");
        session
            .messages
            .push(crate::model::ChatMessage::user("hello from the window"));
        let id = session.id.clone();
        store.save(&session).expect("the window saves");
        store.insert(session);
        id
    };
    let mut config = RuntimeConfig::with_data_dir(dir.path().join("runtime"));
    config.workspace_root = workspace_root;
    config.echo = true;
    config.session_workspace = Some(host_workspace);
    let host = RuntimeHost::open(config).await.expect("the Host opens");
    let ctx = host.connection(Principal::local(host.local_uid()));
    let response = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target: Target {
                workspace_id: host.workspace_id(),
                session_id: None,
            },
            payload: QueryPayload::ListSessions,
        }),
    );
    let Response::Query(QueryResult::Sessions { sessions }) = response.response else {
        panic!("the list query was refused");
    };
    assert_eq!(sessions.len(), 1, "the window's chat is listed");
    assert_eq!(sessions[0].session_id.to_string(), id);
    assert_eq!(sessions[0].title, "the window's chat");
}

/// The Host answers the same older page the window's Store applies.
#[tokio::test]
async fn loading_older_moves_the_projected_window() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let sessions = crate::store::sessions_dir(&workspace);
    std::fs::create_dir_all(&sessions).unwrap();
    let mut store = crate::store::Store::open_at(sessions);
    let mut session = crate::model::Session::new("", "long chat");
    for index in 0..(crate::store::WINDOW + 8) {
        session
            .messages
            .push(crate::model::ChatMessage::user(format!("row {index}")));
    }
    let id = session.id.clone();
    store.save(&session).expect("the long chat");
    store.insert(session);

    let config = runtime_config(&dir);
    let host = RuntimeHost::open(config).await.expect("the Host opens");
    let ctx = host.connection(Principal::local(host.local_uid()));
    let session_id: SessionId = id.parse().expect("the session id");
    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: Some(session_id),
    };
    let first = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target,
            payload: QueryPayload::Session { session_id },
        }),
    );
    let Response::Query(QueryResult::Session {
        session: Some(first),
    }) = first.response
    else {
        panic!("the session query was refused");
    };
    assert!(first.loaded_from > 0, "only the tail is loaded");

    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: Some(session_id),
    };
    let older = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target,
            payload: QueryPayload::LoadOlder {
                session_id,
                count: 100,
            },
        }),
    );
    let Response::Query(QueryResult::Session {
        session: Some(older),
    }) = older.response
    else {
        panic!("the older query was refused");
    };
    assert!(
        older.loaded_from < first.loaded_from,
        "the window moved back"
    );
    assert!(
        older.messages.len() > first.messages.len(),
        "older rows were prepended"
    );
    assert!(
        older.messages.len() - first.messages.len() <= 100,
        "no more than the requested page"
    );
}

/// The timeline form answers a session with call previews, its page form
/// answers the same way, and the detail query names a call whole. A terminal
/// opens a chat through exactly these three.
#[tokio::test]
async fn a_timeline_projection_and_a_call_detail_answer_their_queries() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("timeline");
    let timeline = match fix.query(
        Some(session_id),
        QueryPayload::SessionTimeline {
            session_id,
            count: 0,
            known: None,
        },
    ) {
        QueryResult::Session { session } => session.map(|session| *session),
        other => panic!("timeline answered with {other:?}"),
    }
    .expect("the session exists");
    assert_eq!(timeline.session_id, session_id);
    assert!(timeline.tool_calls.is_empty(), "a new chat has no calls");
    let call = match fix.query(
        Some(session_id),
        QueryPayload::CallDetail {
            session_id,
            index: 0,
        },
    ) {
        QueryResult::CallDetail { call } => call,
        other => panic!("detail answered with {other:?}"),
    };
    assert!(call.is_none(), "a chat with no calls has no first call");
    let page = match fix.query(
        Some(session_id),
        QueryPayload::LoadOlderTimeline {
            session_id,
            count: 0,
        },
    ) {
        QueryResult::Session { session } => session.map(|session| *session),
        other => panic!("page answered with {other:?}"),
    };
    assert!(page.is_some(), "the page form answers the same session");
}

/// A timeline page is the rows the load prepended, not the whole widened
/// window.
#[tokio::test]
async fn a_timeline_page_is_the_rows_the_load_prepended() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let sessions = crate::store::sessions_dir(&workspace);
    std::fs::create_dir_all(&sessions).unwrap();
    let mut store = crate::store::Store::open_at(sessions);
    let mut session = crate::model::Session::new("", "long chat");
    for index in 0..(crate::store::WINDOW + 8) {
        session
            .messages
            .push(crate::model::ChatMessage::user(format!("row {index}")));
    }
    let id = session.id.clone();
    store.save(&session).expect("the long chat");
    store.insert(session);

    let config = runtime_config(&dir);
    let host = RuntimeHost::open(config).await.expect("the Host opens");
    let ctx = host.connection(Principal::local(host.local_uid()));
    let session_id: SessionId = id.parse().expect("the session id");
    let target = Target {
        workspace_id: host.workspace_id(),
        session_id: Some(session_id),
    };
    let first = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target: Target {
                workspace_id: host.workspace_id(),
                session_id: Some(session_id),
            },
            payload: QueryPayload::SessionTimeline {
                session_id,
                count: 0,
                known: None,
            },
        }),
    );
    let Response::Query(QueryResult::Session {
        session: Some(first),
    }) = first.response
    else {
        panic!("the timeline query was refused");
    };
    assert!(first.loaded_from > 0, "only the stored window is loaded");
    assert_eq!(
        first.messages.len(),
        crate::store::WINDOW,
        "the whole stored window, in one frame"
    );

    let older = host.handle_request(
        &ctx,
        Request::Query(QueryEnvelope {
            target,
            payload: QueryPayload::LoadOlderTimeline {
                session_id,
                count: 5,
            },
        }),
    );
    let Response::Query(QueryResult::Session {
        session: Some(older),
    }) = older.response
    else {
        panic!("the page query was refused");
    };
    assert_eq!(older.messages.len(), 5, "the page is what the load added");
    assert_eq!(
        older.loaded_from + 5,
        first.loaded_from,
        "the page ends where the held window begins"
    );
    assert_eq!(
        older.tool_offset, 0,
        "a page that starts where the document starts offsets nothing"
    );
    let last_row = older.loaded_from + older.messages.len() as u64 - 1;
    let expected = format!("row {last_row}");
    assert_eq!(
        older.messages.last().map(|message| &message.text),
        Some(&expected),
        "the page is the rows directly above the held window"
    );
    assert_eq!(
        older.messages.last().map(|message| message.message_id),
        Some(MessageId::derived(&format!("{session_id}:{last_row}"))),
        "and their row identities are the stored rows' own"
    );
}

/// A timeline page cached before a command is not the answer after it.
#[tokio::test]
async fn a_changed_session_is_not_answered_from_a_stale_timeline_page() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("before the rename");
    let before = match fix.query(
        Some(session_id),
        QueryPayload::SessionTimeline {
            session_id,
            count: 32,
            known: None,
        },
    ) {
        QueryResult::Session {
            session: Some(session),
        } => *session,
        other => panic!("timeline answered with {other:?}"),
    };
    assert_eq!(before.title, "before the rename");

    accepted(&fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::RenameSession {
            session_id,
            title: "after the rename".to_string(),
        },
    ));

    let after = match fix.query(
        Some(session_id),
        QueryPayload::SessionTimeline {
            session_id,
            count: 32,
            known: Some(before.version),
        },
    ) {
        QueryResult::Session {
            session: Some(session),
        } => *session,
        other => panic!("the refresh answered with {other:?}"),
    };
    assert_eq!(
        after.title, "after the rename",
        "a page built at the old revision cannot answer the new one"
    );
    assert!(
        after.version > before.version,
        "the refreshed page carries the new revision"
    );
}

/// The stored trajectory log is served page by page, the same rows the
/// window's Trajectory tab reads.
#[tokio::test]
async fn a_trajectory_page_answers_the_stored_log() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("trajectory");
    let (rows, pages) = match fix.query(
        Some(session_id),
        QueryPayload::TrajectoryPage {
            session_id,
            page: 0,
        },
    ) {
        QueryResult::Trajectory { rows, pages } => (rows, pages),
        other => panic!("trajectory answered with {other:?}"),
    };
    assert!(rows.is_empty(), "a chat with no calls has no rows");
    assert_eq!(pages, 0, "a chat with no calls has no pages");
}

/// A turn a terminal ran is in the store a window opens: the same workspace
/// root, the same session document and the same Parquet transcript. This is the
/// seam behind "start a chat in the terminal, continue it in the window".
#[tokio::test]
async fn a_terminal_turn_is_in_the_store_a_window_opens() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("shared chat");
    accepted(&fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "hello from the terminal".to_string(),
            images: Vec::new(),
        },
    ));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let projection = fix.session(session_id).expect("the session exists");
        let settled = projection.executions.iter().all(|execution| {
            !matches!(
                execution.status,
                ExecutionStatus::Queued
                    | ExecutionStatus::Running
                    | ExecutionStatus::WaitingApproval
            )
        });
        if settled && !projection.messages.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the turn never settled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let root = fix._dir.path().join("workspace");
    let store = crate::store::Store::open_over(
        &[(
            fix.host.workspace_id().to_string(),
            root.display().to_string(),
        )],
        root.join("trash"),
    );
    let document = store
        .session(&session_id.to_string())
        .expect("the window lists the chat the terminal made");
    assert_eq!(document.title, "shared chat");
    let dir = crate::history::History::dir_for(
        &crate::store::sessions_dir(&root),
        &session_id.to_string(),
    );
    let history = crate::history::History::open(dir);
    let rows = history
        .reader()
        .messages(0, 10)
        .expect("the stored transcript");
    assert!(
        rows.iter()
            .any(|message| message.text.contains("hello from the terminal")),
        "the terminal's turn is in the transcript a window reads: {:?}",
        rows.iter().map(|message| &message.text).collect::<Vec<_>>()
    );
}

/// A chat whose log is too large to project at discovery is still listed from
/// the store's index, and its transcript is built only when the session
/// itself is asked for.
#[tokio::test]
async fn a_large_chat_is_listed_before_its_transcript_is_projected() {
    let fix = Fixture::open().await;
    let seed = fix.create_session("seed");
    let big = SessionId::new();
    let mut inner = fix.host.core.lock();
    let mut session = inner
        .repo
        .snapshot_of(&seed.to_string())
        .expect("the seed chat");
    session.id = big.to_string();
    session.title = "huge chat".to_string();
    session.messages.clear();
    // Varied text, so the Parquet log really is over the deferral bound.
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    for turn in 0..12 {
        let mut text = String::with_capacity(600_000);
        for _ in 0..600_000 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            text.push(char::from(b'a' + (state >> 33) as u8 % 26));
        }
        let message = if turn % 2 == 0 {
            ChatMessage::user(text)
        } else {
            let mut message = ChatMessage::assistant();
            message.text = text;
            message
        };
        session.messages.push(message);
    }
    inner.repo.save(&session).expect("the big log");
    drop(inner);

    let listed = match fix.query(None, QueryPayload::ListSessions) {
        QueryResult::Sessions { sessions } => sessions,
        other => panic!("list answered with {other:?}"),
    };
    assert!(
        listed.iter().any(|row| row.title == "huge chat"),
        "a deferred chat still has a list row: {:?}",
        listed.iter().map(|row| &row.title).collect::<Vec<_>>()
    );
    {
        let inner = fix.host.core.lock();
        assert!(
            inner.projections.deferred(big),
            "the big chat is indexed, not projected"
        );
        assert!(
            inner.projections.session(big).is_none(),
            "no transcript was built for the list"
        );
    }
    let projection = fix
        .session(big)
        .expect("the transcript is built when the session is asked for");
    assert!(
        projection.messages.len() >= 12,
        "the deferred transcript is real"
    );
}

/// One attached picture, as a client sends it: a name, a MIME type and the
/// base64 payload the providers decode.
fn picture(name: &str, mime: &str, base64: &str) -> ImageAttachment {
    ImageAttachment {
        name: name.to_string(),
        mime: mime.to_string(),
        base64: base64.to_string(),
    }
}

/// An executor that records what each turn was handed, so a test can prove
/// what the Host SENT rather than only what it journalled.
#[derive(Default)]
struct RecordsTurns {
    seen: std::sync::Mutex<Vec<(String, Vec<String>)>>,
}

impl RecordsTurns {
    fn turns(&self) -> Vec<(String, Vec<String>)> {
        self.seen.lock().expect("the turn log").clone()
    }
}

#[async_trait::async_trait]
impl TurnExecutor for RecordsTurns {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        self.seen
            .lock()
            .expect("the turn log")
            .push((context.text.clone(), context.images.clone()));
        Ok(TurnOutput {
            text: format!("[picture echo] {}", context.text),
            ..TurnOutput::default()
        })
    }
}

/// An executor whose configured model declares text input only.
struct TextOnlyModel;

#[async_trait::async_trait]
impl TurnExecutor for TextOnlyModel {
    fn accepts_images(&self, _config: &SessionConfig) -> Option<bool> {
        Some(false)
    }

    async fn execute(&self, _context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput::default())
    }
}

/// A picture the reader attached is one request, not two: the Host journals the
/// prompt row with the pictures NAMED, writes the picture itself to the stored
/// row, and hands the executor the data URL a replay reads.
#[tokio::test]
async fn an_attached_picture_reaches_the_turn_and_the_prompt_row() {
    let executor = Arc::new(RecordsTurns::default());
    let fix = Fixture::open_with(executor.clone()).await;
    let session_id = fix.create_session("pictures");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "what is this?".to_string(),
            images: vec![picture("screen.png", "image/png", "Zg==")],
        },
    );
    accepted(&outcome);
    wait_until("the picture turn to settle", || {
        fix.session(session_id).is_some_and(|session| {
            session
                .executions
                .iter()
                .any(|execution| execution.status == ExecutionStatus::Completed)
        })
    })
    .await;
    let projection = fix.session(session_id).expect("the session exists");
    let prompt = projection
        .messages
        .iter()
        .find(|message| message.role == MessageRole::User)
        .expect("the prompt row");
    assert_eq!(prompt.text, "what is this?");
    assert_eq!(
        prompt.images,
        vec![ImageRef {
            name: "screen.png".to_string(),
            mime: "image/png".to_string(),
            bytes: 1,
        }]
    );
    // The turn ran with the picture: the executor saw the stored data URL.
    let turns = executor.turns();
    assert_eq!(turns.len(), 1, "one turn ran");
    assert_eq!(turns[0].1, vec!["data:image/png;base64,Zg==".to_string()]);
    // The stored row keeps the bytes, which is what a later turn replays.
    let stored = {
        let mut inner = fix.host.core.lock();
        inner.repo.snapshot_of(&session_id.to_string())
    };
    let stored = stored.expect("the prompt row is in the store");
    assert_eq!(
        stored.messages[0].images,
        vec!["data:image/png;base64,Zg==".to_string()]
    );
    // The journal names the picture and never carries it.
    let journaled = fix
        .host
        .core
        .journal
        .all_events()
        .into_iter()
        .find_map(|event| match event.payload {
            EventPayload::TurnRequested { images, .. } => Some(images),
            _ => None,
        })
        .expect("a turn was requested");
    assert_eq!(journaled.len(), 1);
    assert_eq!(journaled[0].name, "screen.png");
    assert_eq!(journaled[0].mime, "image/png");
}

/// A prompt may be pictures alone: the window's own composer sends the draft's
/// images with no words, and the Host accepts the same turn.
#[tokio::test]
async fn a_turn_of_pictures_alone_is_accepted() {
    let executor = Arc::new(RecordsTurns::default());
    let fix = Fixture::open_with(executor.clone()).await;
    let session_id = fix.create_session("a screenshot");
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: String::new(),
            images: vec![picture("shot.png", "image/png", "Zg==")],
        },
    );
    accepted(&outcome);
    wait_until("the picture-only turn to settle", || {
        fix.session(session_id).is_some_and(|session| {
            session
                .executions
                .iter()
                .any(|execution| execution.status == ExecutionStatus::Completed)
        })
    })
    .await;
    let turns = executor.turns();
    assert_eq!(turns.len(), 1);
    assert!(turns[0].0.is_empty(), "the prompt carried no words");
    assert_eq!(turns[0].1.len(), 1, "the picture was the turn");
}

/// The composer's own ceiling is the Host's: a client that never drew one
/// cannot attach one picture more than the window would.
#[tokio::test]
async fn more_pictures_than_the_composer_allows_is_refused() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("too many");
    let images = (0..=crate::runtime::contract::MAX_MESSAGE_IMAGES)
        .map(|index| picture(&format!("shot{index}.png"), "image/png", "Zg=="))
        .collect();
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "every screenshot".to_string(),
            images,
        },
    );
    let CommandOutcome::Rejected { rejection, .. } = outcome else {
        panic!("a message over the picture ceiling was accepted");
    };
    assert_eq!(rejection.code, RejectionCode::InvalidRequest);
    assert!(
        rejection.message.contains("at most"),
        "the refusal names the ceiling: {}",
        rejection.message
    );
}

/// A picture the session's model does not read is refused before anything is
/// journalled, the way the window refuses it before it queues the attachment.
#[tokio::test]
async fn a_picture_the_model_does_not_read_is_refused() {
    let fix = Fixture::open_with(Arc::new(TextOnlyModel)).await;
    let session_id = fix.create_session("text only");
    let before = fix.status().journal_head;
    let outcome = fix.command(
        Some(session_id),
        None,
        CommandId::new(),
        CommandPayload::SendMessage {
            session_id,
            text: "read this".to_string(),
            images: vec![picture("screen.png", "image/png", "Zg==")],
        },
    );
    let CommandOutcome::Rejected { rejection, .. } = outcome else {
        panic!("a picture reached a text-only model");
    };
    assert_eq!(rejection.code, RejectionCode::InvalidRequest);
    assert!(
        rejection.message.contains("does not accept images"),
        "the refusal says why: {}",
        rejection.message
    );
    assert_eq!(fix.status().journal_head, before, "nothing was journalled");
}

/// A payload no provider decodes is refused here rather than by a provider that
/// answers 400.
#[tokio::test]
async fn a_picture_below_the_transport_is_refused_before_the_journal() {
    let fix = Fixture::open().await;
    let session_id = fix.create_session("bad payload");
    let before = fix.status().journal_head;
    for images in [
        vec![picture("scan.tiff", "image/tiff", "Zg==")],
        vec![picture("screen.png", "image/png", "not base64")],
        vec![picture("a/b.png", "image/png", "Zg==")],
    ] {
        let outcome = fix.command(
            Some(session_id),
            None,
            CommandId::new(),
            CommandPayload::SendMessage {
                session_id,
                text: "look".to_string(),
                images,
            },
        );
        let CommandOutcome::Rejected { rejection, .. } = outcome else {
            panic!("a payload bsh does not send was accepted");
        };
        assert_eq!(rejection.code, RejectionCode::InvalidRequest);
    }
    assert_eq!(fix.status().journal_head, before, "nothing was journalled");
}

/// A start is the one moment a served folder is known to be idle: the review
/// store a process died in the middle of writing is tidied then, and the sweep
/// runs off the launch path so a start never waits on a long history.
#[tokio::test]
async fn a_start_tidies_the_review_store_a_dead_process_left_dirty() {
    let dir = tempfile::tempdir().unwrap();
    let config = runtime_config(&dir);
    let stale = config
        .workspace_root
        .join(".bsh")
        .join("review")
        .join("changesets")
        .join("0190-interrupted.tmp-0190-not-renamed");
    std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
    std::fs::write(&stale, "half a manifest").unwrap();
    let host = RuntimeHost::open(config).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while stale.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !stale.exists(),
        "a start removes the write an interrupted capture left behind"
    );
    host.request_shutdown(ShutdownMode::Graceful);
    host.drain().await;
}

/// A cold session's document and transcript are decoded with the Host state
/// lock released: another client's request is served while one read is still
/// on its way, and the read itself lands intact (#530).
#[tokio::test]
async fn a_cold_session_read_does_not_hold_the_host_lock() {
    let fix = Fixture::open().await;
    let cold = fix.cold_chat("cold chat");
    {
        let inner = fix.host.core.lock();
        assert!(
            inner.repo.cold_read(&cold.to_string()).is_some(),
            "the chat is indexed but its document is still on disk"
        );
    }
    let held = crate::store::cold_gate::hold(&cold.to_string());

    let host = fix.host.clone();
    let ctx = fix.ctx.clone();
    let request = fix.session_request(cold);
    let reader = std::thread::spawn(move || host.handle_request(&ctx, request).response);
    held.wait_entered();

    // The read is inside its disk work; an unrelated request is answered
    // anyway, which it could not be if the lock were held across the read.
    let (answered, reply) = std::sync::mpsc::channel();
    let host = fix.host.clone();
    let ctx = fix.ctx.clone();
    let unrelated = std::thread::spawn(move || {
        let response = host
            .handle_request(
                &ctx,
                Request::Query(QueryEnvelope {
                    target: Target {
                        workspace_id: host.workspace_id(),
                        session_id: None,
                    },
                    payload: QueryPayload::ListSessions,
                }),
            )
            .response;
        let _ = answered.send(matches!(
            response,
            Response::Query(QueryResult::Sessions { .. })
        ));
    });
    let answered = reply
        .recv_timeout(Duration::from_secs(10))
        .expect("an unrelated request is served while a cold read is held");
    assert!(answered, "the list query was answered");
    unrelated.join().expect("the unrelated request finished");

    held.release();
    let response = reader.join().expect("the cold read finished");
    let Response::Query(QueryResult::Session {
        session: Some(session),
    }) = response
    else {
        panic!("the session query was refused");
    };
    assert_eq!(session.title, "cold chat");
    assert!(
        session
            .messages
            .iter()
            .any(|message| message.text == "a row from cold chat"),
        "the cold window reached the projection: {:?}",
        session.messages.iter().map(|m| &m.text).collect::<Vec<_>>()
    );
    drop(held);
}

/// A document another writer moved while a cold read was on its way is read
/// again instead of installed over the newer state (#530).
#[tokio::test]
async fn a_document_that_moved_during_a_cold_read_is_not_installed() {
    let fix = Fixture::open().await;
    let cold = fix.cold_chat("cold chat");
    let held = crate::store::cold_gate::hold(&cold.to_string());

    let host = fix.host.clone();
    let ctx = fix.ctx.clone();
    let request = fix.session_request(cold);
    let reader = std::thread::spawn(move || host.handle_request(&ctx, request).response);
    held.wait_entered();

    // The read has decoded the document it was planned from; another writer
    // now moves that document.
    {
        let mut store = fix.other_writer();
        let id = cold.to_string();
        store.ensure_document(&id);
        store.rehydrate(&id);
        let mut session = store.session(&id).expect("the chat").clone();
        session.title = "renamed mid-read".to_string();
        session.messages.push(ChatMessage::user(
            "a row written while the read was on its way",
        ));
        session.updated_at = crate::runtime::clock::now() + 10;
        store.save(&session).expect("the other writer saves");
    }

    held.release();
    let response = reader.join().expect("the cold read finished");
    let Response::Query(QueryResult::Session {
        session: Some(session),
    }) = response
    else {
        panic!("the session query was refused");
    };
    assert_eq!(
        session.title, "renamed mid-read",
        "the newer document is what the client is handed"
    );
    assert!(
        session
            .messages
            .iter()
            .any(|message| message.text == "a row written while the read was on its way"),
        "the newer transcript row is in the projection: {:?}",
        session.messages.iter().map(|m| &m.text).collect::<Vec<_>>()
    );
    drop(held);
}
