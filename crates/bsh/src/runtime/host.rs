//! Standalone Runtime Host (RFC-011 … RFC-016).
//!
//! The Host owns execution, session state, approvals, recovery and durable
//! state. Clients send transport-neutral requests and receive domain outcomes;
//! none of them can mutate state directly, and none of them can outlive the
//! work they started.
//!
//! # Ownership model
//!
//! - One `Core` behind an `Arc`; every request path is a short critical
//!   section over one `Mutex<Inner>`.
//! - A mutation appends its durable event, folds it into the projections and
//!   publishes it, in that order, while holding that one lock. A snapshot, the
//!   head sequence and the read models are therefore mutually consistent, and
//!   a subscriber never observes a projection that lags the event it received.
//! - Model work runs in a spawned task the Host owns. A client disconnect
//!   removes a subscriber, never a turn.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::runtime::audit::{AuditLog, AuditRecord};
use crate::runtime::authz::{Access, Authz, Principal};
use crate::runtime::config::RuntimeConfig;
use crate::runtime::contract::{
    ApprovalDecision, ApprovalRequest, ApprovalStatus, ApprovalTarget, ApprovalView, CatalogueView,
    CommandEnvelope, CommandOutcome, CommandPayload, ControlEnvelope, ControlPayload, Cursor,
    CursorExpired, EventEnvelope, EventPayload, ExecutionActivity, ExecutionStatus, GoalState,
    HostActivity, HostPhase, HostStatus, ImageAttachment, ImageRef, ImageView, MAX_IMAGE_BYTES,
    MAX_MESSAGE_IMAGE_BYTES, MAX_MESSAGE_IMAGES, MessageRole, PlanItemStatus, PlanItemView,
    PrincipalView, ProtocolError, ProtocolErrorCode, QueryEnvelope, QueryPayload, QueryResult,
    Rejection, RejectionCode, Request, Response, SessionConfig, SessionGoalView, SessionProjection,
    SessionSummary, ShutdownMode, Snapshot, Subscribe, Subscribed, TrajectoryRowView,
};
use crate::runtime::executor::{
    CompactContext, HistoryMessage, ProgressHandle, SteerHandle, SteerRefusal, TurnContext,
    TurnError, TurnExecutor, TurnOutput, TurnProgress,
};
use crate::runtime::ids::{
    ActionDigest, ApprovalId, ClientInstanceId, CommandId, ExecutionId, HostInstanceId, MessageId,
    OperationId, PayloadHash, SessionId, WorkspaceId,
};
use crate::runtime::journal::{EventDraft, Journal, SubscriptionError};
use crate::runtime::projection::Projections;
use crate::runtime::session_repo::{SessionRepo, session_from_projection};

/// How much live turn activity one subscription may fall behind before the
/// transport resets it.
///
/// Activity is not durable, so the bound is about memory per connection, not
/// recovery: a client that misses frames is told to drop partial text and keep
/// showing committed state.
const ACTIVITY_BUFFER: usize = 256;

/// Ceiling on a goal objective the Host accepts, matching the desktop's goal
/// store so a goal set from a client lands with the same bound it would have
/// had in the GUI.
const MAX_GOAL_OBJECTIVE: usize = 2000;

/// Longest feedback note the Host records. The desktop's note editor has no
/// visible cap, but a note is session state that every snapshot carries, so the
/// Host bounds it the way it bounds a goal objective.
pub(crate) const MAX_FEEDBACK_NOTE: usize = 2000;

/// Logs larger than this are indexed, not projected, until opened.
const DEFERRED_LOG_BYTES: u64 = 4_000_000;

/// A goal state's name in the spelling a client prints: lower case, the way
/// the contract serializes it.
fn goal_state_label(state: GoalState) -> String {
    format!("{state:?}").to_lowercase()
}

/// Failures that stop a Host from starting.
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// Another live Host owns this data directory.
    #[error("another Runtime Host owns {path}; one Host per data root")]
    AlreadyRunning {
        /// The lock path involved.
        path: String,
    },
    /// The durable journal cannot be opened or recovered.
    #[error("runtime journal: {0}")]
    Storage(String),
    /// The configuration is unusable.
    #[error("runtime configuration: {0}")]
    Config(String),
    /// The execution backend cannot be constructed.
    #[error("execution backend: {0}")]
    Executor(String),
}

/// One authenticated connection, as the transport established it.
#[derive(Debug, Clone)]
pub(crate) struct ConnectionContext {
    /// Principal the Host derived; never supplied by the client.
    pub principal: Principal,
    /// Client instance id minted for this connection.
    pub client_instance_id: ClientInstanceId,
}

/// A response plus the live side of a subscription, when one was created.
pub(crate) struct HostReply {
    /// The application response.
    pub response: Response,
    /// Live events to forward to the connection.
    pub subscription: Option<LiveSubscription>,
}

/// The live half of a subscription.
pub(crate) struct LiveSubscription {
    /// Subscription handle reported to the client.
    pub id: u64,
    /// Committed events from the journal.
    pub receiver: mpsc::Receiver<EventEnvelope>,
    /// Non-durable activity from running turns.
    pub activity: broadcast::Receiver<ActivityEvent>,
}

/// One non-durable fact, fanned out to every subscription of this workspace.
///
/// The Host broadcasts activity rather than filtering per subscription: a
/// workspace has one set of running turns, and a client discards the turns it
/// does not show.
#[derive(Debug, Clone)]
pub(crate) struct ActivityEvent {
    /// Session whose turn reported it.
    pub session_id: SessionId,
    /// Execution whose turn reported it.
    pub execution_id: ExecutionId,
    /// What the turn reported.
    pub activity: ExecutionActivity,
}

struct LedgerEntry {
    payload_hash: PayloadHash,
    outcome: CommandOutcome,
}

struct ExecutionRecord {
    session_id: SessionId,
    /// The projected id of the prompt row that opened this turn, so a fact
    /// about that row - the context it was given - is journaled against it.
    message_id: MessageId,
    status: ExecutionStatus,
    handle: Option<JoinHandle<()>>,
    /// The running turn's steer slot; the executor attaches the mailbox once
    /// its agent is built, and a control pushes through it.
    steer: SteerHandle,
}

/// One steered message the Host has queued but the turn has not taken yet.
struct PendingSteer {
    execution_id: ExecutionId,
    session_id: SessionId,
    text: String,
}

struct ApprovalRecord {
    session_id: SessionId,
    execution_id: ExecutionId,
    action_digest: ActionDigest,
    expires_at: DateTime<Utc>,
    decided: Option<ApprovalDecision>,
    waiter: Option<oneshot::Sender<ApprovalDecision>>,
}

/// The session a request names, when it names one.
fn request_session(request: &Request) -> Option<SessionId> {
    match request {
        Request::Command(envelope) => envelope.target.session_id,
        Request::Control(envelope) => envelope.target.session_id,
        Request::Query(envelope) => envelope.target.session_id,
        _ => None,
    }
}

/// Add the live execution and approval state a stored timeline cannot carry.
///
/// The store owns messages, calls and configuration, but a running execution
/// and a pending approval exist only in the Host's projection. The bounded
/// timeline is built from the store, so without this overlay a terminal would
/// see no running turn: quick input would race the Host and a steer would have
/// no execution to address.
fn with_live_state(
    inner: &Inner,
    session_id: SessionId,
    mut view: SessionProjection,
) -> SessionProjection {
    if let Some(live) = inner.projections.session(session_id) {
        view.executions = live.executions.clone();
        view.approvals = live.approvals.clone();
    }
    view
}

/// The list rows for deferred sessions, built from the store's index.
fn deferred_summaries(inner: &Inner) -> Vec<SessionSummary> {
    inner
        .projections
        .deferred_ids()
        .into_iter()
        .filter(|id| inner.projections.session(*id).is_none())
        .filter_map(|id| inner.repo.summary_of(&id.to_string()))
        .collect()
}

/// One timing line for the BSH_TUI_TRACE log, when it names a file.
pub(crate) fn host_trace(message: String) {
    use std::io::Write;
    let Some(path) = std::env::var_os("BSH_TUI_TRACE") else {
        return;
    };
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{millis} host {message}");
    }
}

struct Inner {
    phase: HostPhase,
    projections: Projections,
    /// The desktop's session store. Sessions live here; the journal keeps the
    /// runtime facts about them (executions, approvals, tool progress), so a
    /// chat is one document both interfaces read.
    repo: SessionRepo,
    /// Where a running turn's answer row sits in the stored transcript, so a
    /// tool fact lands on the row the turn is writing.
    turn_rows: HashMap<ExecutionId, TurnRow>,
    /// The answer text each live turn has streamed so far.
    ///
    /// Activity frames are broadcast, never journalled, so this is the only
    /// copy of a reply that has not committed yet. A turn stopped before its
    /// commit writes it into the answer row, which is why cancelling no longer
    /// erases the words the reader already saw.
    live_text: HashMap<ExecutionId, String>,
    /// The reasoning each live turn has streamed so far.
    ///
    /// Held beside the answer for the same reason and for a second one: a turn
    /// that is stopped while it is still thinking has no committed trace
    /// either, and the row it closes should carry what the reader watched
    /// instead of a turn that silently never thought.
    live_reasoning: HashMap<ExecutionId, String>,
    /// The live executions that are GOAL rounds instead of reader prompts.
    ///
    /// A round that ends badly has to stop the loop rather than spend the cap,
    /// and only the round's own record says it was one: the stored transcript
    /// of a round looks like any other answer.
    goal_rounds: HashSet<ExecutionId>,
    /// Steered messages by ticket, until the turn takes or hands them back.
    pending_steers: HashMap<u64, PendingSteer>,
    /// The next ticket handed to a steer; it identifies the message in the
    /// turn's progress facts.
    next_steer_ticket: u64,
    ledger: HashMap<CommandId, LedgerEntry>,
    executions: HashMap<ExecutionId, ExecutionRecord>,
    approvals: HashMap<ApprovalId, ApprovalRecord>,
    /// The cross-process turn lock held by each live Host turn.
    ///
    /// The window writes the same lock file, so one chat cannot have a window
    /// turn and a terminal turn writing its transcript at once.
    turn_locks: HashMap<SessionId, hostkit::coord::FileLock>,
    /// Policy decisions the executor recorded, when it keeps them.
    policy_log: Option<Arc<std::sync::Mutex<Vec<agent::policy::PolicyAuditEntry>>>>,
    /// The last built audit view, with the session version it describes.
    audit: Option<(SessionId, u64, crate::runtime::audit_view::AuditView)>,
    /// The whole session's audit totals, kept beside the pages.
    audit_totals: Option<(SessionId, u64, crate::runtime::audit_view::AuditTotals)>,
    audit_page: Option<(SessionId, u64, usize, crate::runtime::audit_view::AuditView)>,
    degraded: bool,
}

/// The stored transcript row one execution is filling in.
#[derive(Debug, Clone, Copy)]
struct TurnRow {
    session_id: SessionId,
    row: usize,
    /// When the running turn's rows last reached the log.
    flushed: std::time::Instant,
}

impl Inner {
    fn activity(&self) -> HostActivity {
        if self.degraded {
            HostActivity::Degraded
        } else if self.projections.active_execution_count() > 0 {
            HostActivity::Active
        } else {
            HostActivity::Idle
        }
    }

    /// Put a running turn's rows on disk when the write cadence says so.
    ///
    /// The turn's answer row grows in place - a tool call, its result - so the
    /// committed transcript lags the turn until it settles. A flush replaces
    /// that row in the log, which costs the row and not the history, so the
    /// turn is durable while it runs instead of only at its end. The cadence
    /// rises with the row's size and stops at [`turn_io::HUGE_BYTES`]: past
    /// that, serializing the row on the event path is itself the cost, and the
    /// terminal save still writes the final state.
    fn flush_running_turn(&mut self, execution_id: &ExecutionId, base: usize) {
        let Some(turn) = self.turn_rows.get(execution_id).copied() else {
            return;
        };
        let id = turn.session_id.to_string();
        let Some(session) = self.repo.session(&id).cloned() else {
            return;
        };
        let bytes = crate::runtime::turn_io::tail_bytes(&session, base);
        if crate::runtime::turn_io::too_large(bytes)
            || turn.flushed.elapsed() < crate::runtime::turn_io::interval(bytes)
        {
            return;
        }
        self.repo.flush_turn(&session, base);
        if let Some(turn) = self.turn_rows.get_mut(execution_id) {
            turn.flushed = std::time::Instant::now();
        }
    }
}

struct Core {
    instance_id: HostInstanceId,
    workspace_id: WorkspaceId,
    config: RuntimeConfig,
    journal: Journal,
    authz: Authz,
    audit: AuditLog,
    executor: Arc<dyn TurnExecutor>,
    /// Which executor this Host chose, for the banner its owner prints.
    executor_label: String,
    /// Fanout of non-durable activity from running turns. Sending is dropped
    /// when nobody listens, which is why a Host with no client reads nothing.
    activity_tx: broadcast::Sender<ActivityEvent>,
    started_at: DateTime<Utc>,
    phase_tx: watch::Sender<HostPhase>,
    next_connection: AtomicU64,
    inner: Mutex<Inner>,
    // Held for the lifetime of the Host: the OS releases it on crash, so a
    // stale process never blocks a restart.
    _instance_lock: hostkit::coord::FileLock,
    /// Raised when the Host drains: the stop signal of the review store timer,
    /// which has no other way to learn that the folder is no longer served.
    review_stop: Arc<std::sync::atomic::AtomicBool>,
}

/// A standalone BSH Runtime Host.
#[derive(Clone)]
pub struct RuntimeHost {
    core: Arc<Core>,
}

impl RuntimeHost {
    /// Open (or recover) the Host that owns `config.data_dir`.
    ///
    /// Recovery rebuilds every projection from the journal and marks executions
    /// that never reached a terminal fact as `Interrupted` before the lifecycle
    /// reaches `Ready`. No mutation is accepted before that.
    pub async fn open(config: RuntimeConfig) -> Result<Self, HostError> {
        let (executor, executor_label) = select_executor(&config)?;
        Self::open_with_executor(config, executor, executor_label).await
    }

    /// Open a Host around an executor the caller chose.
    ///
    /// Everything else - the instance lock, recovery, the journal and the
    /// phase machine - is exactly [`Self::open`]. Tests use this to drive a
    /// turn whose tool work is known; an embedding can use it to serve the
    /// desktop's agent over its own seam.
    pub(crate) async fn open_with_executor(
        config: RuntimeConfig,
        executor: Arc<dyn TurnExecutor>,
        executor_label: String,
    ) -> Result<Self, HostError> {
        std::fs::create_dir_all(&config.data_dir).map_err(|error| {
            HostError::Config(format!("{}: {error}", config.data_dir.display()))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&config.data_dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| {
                    HostError::Config(format!("{}: {error}", config.data_dir.display()))
                })?;
        }

        // One execution authority per data root: the lock, not the PID, is the
        // ownership proof.
        let instance_lock = hostkit::coord::FileLock::try_acquire(&config.lock_path()).map_err(
            |error| match error {
                hostkit::durable::DurableError::Locked { path } => {
                    HostError::AlreadyRunning { path }
                }
                other => HostError::Config(format!("{}: {other}", config.lock_path().display())),
            },
        )?;

        let workspace_root = config.canonical_workspace();
        let workspace_id = WorkspaceId::derived(&workspace_root.display().to_string());
        // The session store is the desktop's: same directory, same document,
        // same Parquet transcript. A real launch passes the registry's
        // workspace id, so the chats this Host writes sit under the window's own
        // workspace row; a scratch launch (a test, `--echo`) derives one, which
        // keeps its sessions out of any registry the reader owns.
        let workspace_key = config
            .session_workspace
            .clone()
            .filter(|workspace| !workspace.trim().is_empty())
            .unwrap_or_else(|| workspace_id.to_string());
        let workspace_name = if config.session_workspace_name.trim().is_empty() {
            workspace_root
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| workspace_root.display().to_string())
        } else {
            config.session_workspace_name.clone()
        };
        // The folder this data directory serves, recorded where the directory
        // outlives the Host: `runtime.json` goes away when the Host drains, and
        // a session resumed after that still has to be traced back to the folder
        // whose `.bsh/sessions` holds it. A failure here costs that lookup, not
        // the Host, so it is logged and not fatal.
        let served = crate::runtime::workspace_record::WorkspaceRecord {
            root: workspace_root.clone(),
            name: workspace_name.clone(),
        };
        if let Err(error) = served.write(&config.data_dir) {
            log::warn!(
                "cannot record which folder {} serves: {error}",
                config.data_dir.display()
            );
        }
        // The review store under `<root>/.bsh/review` only ever gains: every turn
        // adds captured images, and a process that died mid-capture leaves the
        // half-written manifest nobody renames. A review no one opens again never
        // notices, so the Host keeps it: one sweep at start - the moment this
        // folder is served again - and one every sweep interval for as long as it
        // runs, so a session that never ends cannot grow a store for the whole of
        // it. Both happen on a thread of their own, off the launch path: a
        // workspace with a long history would otherwise read every manifest of it
        // before the first request. A plain thread, unlike a blocking pool task,
        // needs no reactor to exist.
        let review_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let repo = SessionRepo::open(
            workspace_key,
            workspace_name,
            &workspace_root,
            config.data_dir.join("sessions"),
            config
                .session_trash_dir
                .clone()
                .unwrap_or_else(|| config.data_dir.join("trash")),
            config.session_secrets.clone(),
        );
        let journal = Journal::open(
            config.journal_path(),
            workspace_id,
            config.replay_window,
            config.subscription_buffer,
        )
        .map_err(|error| HostError::Storage(error.to_string()))?;
        let audit = AuditLog::open(config.audit_path()).map_err(|error| {
            HostError::Config(format!("{}: {error}", config.audit_path().display()))
        })?;

        // Bound only what one subscriber may miss; committed events have their
        // own buffer and their own recovery story.
        let (activity_tx, _) = broadcast::channel(ACTIVITY_BUFFER);
        let policy_log = executor.policy_log();
        let core = Arc::new(Core {
            instance_id: HostInstanceId::new(),
            workspace_id,
            journal,
            authz: Authz::new(workspace_id),
            audit,
            executor,
            executor_label,
            activity_tx,
            started_at: Utc::now(),
            phase_tx: watch::Sender::new(HostPhase::Initializing),
            next_connection: AtomicU64::new(1),
            inner: Mutex::new(Inner {
                phase: HostPhase::Initializing,
                projections: Projections::new(),
                repo,
                turn_rows: HashMap::new(),
                live_text: HashMap::new(),
                live_reasoning: HashMap::new(),
                goal_rounds: HashSet::new(),
                pending_steers: HashMap::new(),
                next_steer_ticket: 1,
                ledger: HashMap::new(),
                executions: HashMap::new(),
                approvals: HashMap::new(),
                turn_locks: HashMap::new(),
                policy_log,
                audit: None,
                audit_totals: None,
                audit_page: None,
                degraded: false,
            }),
            config,
            _instance_lock: instance_lock,
            review_stop: Arc::clone(&review_stop),
        });
        core.recover()?;
        // Only a Host that opened serves the folder, so only that one installs
        // the timer: the store of a folder nobody serves is not this process's
        // to walk.
        {
            let review_workspace = workspace_root.clone();
            let review_stop = review_stop.clone();
            let _ = std::thread::Builder::new()
                .name("bsh-review-sweep".to_string())
                .spawn(move || crate::review::maintain(&review_workspace, &review_stop));
        }
        Ok(Self { core })
    }

    /// Identity of this Host process.
    #[must_use]
    pub fn instance_id(&self) -> HostInstanceId {
        self.core.instance_id
    }

    /// Which executor this Host runs, as its banner names it.
    ///
    /// The label is decided at open, where the shell settings, `host.toml` and
    /// the echo flag are all in one place; a reader checking which
    /// configuration a running Host took reads this rather than re-deriving it.
    #[must_use]
    pub fn executor_label(&self) -> &str {
        &self.core.executor_label
    }

    /// Workspace this Host serves.
    #[must_use]
    pub fn workspace_id(&self) -> WorkspaceId {
        self.core.workspace_id
    }

    /// Configuration in force.
    #[must_use]
    pub fn config(&self) -> &RuntimeConfig {
        &self.core.config
    }

    /// The OS user this Host runs as; the only principal Stage 1 trusts.
    #[must_use]
    pub fn local_uid(&self) -> u32 {
        self.core.authz.local_uid()
    }

    /// Lifecycle phase.
    #[must_use]
    pub fn phase(&self) -> HostPhase {
        *self.core.phase_tx.borrow()
    }

    /// Watch the lifecycle phase; the transport uses it to stop accepting
    /// connections when the Host starts draining.
    #[must_use]
    pub fn watch_phase(&self) -> watch::Receiver<HostPhase> {
        self.core.phase_tx.subscribe()
    }

    /// Current status projection.
    #[must_use]
    pub fn status(&self) -> HostStatus {
        let inner = self.core.lock();
        self.core.status(&inner)
    }

    /// Begin draining. Idempotent.
    pub fn request_shutdown(&self, mode: ShutdownMode) {
        self.core.begin_draining(mode);
    }

    /// Finish draining: let in-flight turns run for the configured grace,
    /// interrupt the rest, drop subscribers and record `Stopped`.
    pub async fn drain(&self) {
        self.core.drain().await;
    }

    /// Mint the context for one freshly authenticated connection.
    pub(crate) fn connection(&self, principal: Principal) -> ConnectionContext {
        ConnectionContext {
            principal,
            client_instance_id: ClientInstanceId::new(),
        }
    }

    /// Handle one application request. Transport adapters call exactly this.
    ///
    /// `Hello` is answered by the adapter (it owns registration and the
    /// `Welcome` frame); a repeat here is a protocol error.
    pub(crate) fn handle_request(&self, ctx: &ConnectionContext, request: Request) -> HostReply {
        // A request that names a session makes the indexed row real first: a
        // deferred chat's transcript is built here, not in the list query.
        if let Some(session_id) = request_session(&request) {
            // A timeline request builds its own bounded view; projecting the
            // full call text first would copy megabytes the client never sees.
            let timeline_only = match &request {
                Request::Query(envelope) => {
                    matches!(envelope.payload, QueryPayload::SessionTimeline { .. })
                }
                _ => false,
            };
            host_trace(format!("session request timeline_only={timeline_only}"));
            let mut inner = self.core.lock();
            if !timeline_only {
                self.core.ensure_projected(&mut inner, session_id);
            }
        }
        match request {
            Request::Hello(_) => HostReply {
                response: Response::Error(ProtocolError {
                    code: ProtocolErrorCode::BadRequest,
                    message: "connection is already registered".to_string(),
                }),
                subscription: None,
            },
            Request::Ping => HostReply {
                response: Response::Pong,
                subscription: None,
            },
            Request::Command(envelope) => HostReply {
                response: Response::Command(self.core.command(ctx, envelope)),
                subscription: None,
            },
            Request::Control(envelope) => HostReply {
                response: Response::Command(self.core.control(ctx, envelope)),
                subscription: None,
            },
            Request::Query(envelope) => HostReply {
                response: self.core.query(ctx, envelope),
                subscription: None,
            },
            Request::Subscribe(subscribe) => self.core.subscribe(subscribe),
            Request::Unsubscribe { subscription_id } => {
                self.core.journal.unsubscribe(subscription_id);
                HostReply {
                    response: Response::Unsubscribed { subscription_id },
                    subscription: None,
                }
            }
        }
    }
}

/// Choose the executor from the configuration, in order of explicitness.
///
/// The deterministic echo of a smoke run, a provider block written into
/// `host.toml` (the Stage-1 seam, kept for a deployment that pins its own
/// endpoint), and the shell's own agent - the desktop's whole tool surface,
/// resolved from the same settings and vault a `bsh` window reads.
fn select_executor(config: &RuntimeConfig) -> Result<(Arc<dyn TurnExecutor>, String), HostError> {
    if config.echo {
        return Ok((
            Arc::new(crate::runtime::executor::EchoExecutor),
            "echo (deterministic)".to_string(),
        ));
    }
    // The shell's own agent is the default: it reads the settings and vault a
    // `bsh` window reads, so a terminal turn and a window turn send one
    // request through one tool surface. `host.toml` decides only where the
    // shell resolves no model at all - a Host started against a scratch data
    // directory.
    let agent = crate::runtime::agent_exec::AgentExecutor::open(&config.workspace_root);
    if agent.has_model() {
        let label = agent.describe();
        return Ok((Arc::new(agent), label));
    }
    if config.provider.is_configured() {
        let label = format!("model (react) {}", config.provider.model);
        return Ok((
            Arc::new(crate::runtime::executor::ReactExecutor::new(
                config.provider.clone(),
            )),
            label,
        ));
    }
    Err(HostError::Executor(format!(
        "no model configured; choose a model in bsh, name a provider and default model in settings.toml, add [agent] model/base_url to {}, or run `bsh config` to write both templates; `bsh tui --echo` runs without a model",
        config.config_path().display()
    )))
}

impl Core {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("host state lock")
    }

    fn status(&self, inner: &Inner) -> HostStatus {
        HostStatus {
            instance_id: self.instance_id,
            workspace_id: self.workspace_id,
            protocol_version: crate::runtime::contract::PROTOCOL_VERSION,
            phase: inner.phase,
            activity: inner.activity(),
            journal_head: self.journal.head(),
            started_at: self.started_at,
            active_executions: inner.projections.active_execution_count(),
        }
    }

    fn recover(&self) -> Result<(), HostError> {
        let events = self.journal.all_events();
        let mut inner = self.lock();
        inner.phase = HostPhase::Recovering;
        let _ = self.phase_tx.send_replace(HostPhase::Recovering);
        inner.projections = Projections::from_events(&events);
        inner.ledger = rebuild_ledger(&events);
        // The journal folds runtime facts; the shared store owns the chats.
        // Reconcile the two before recovery decides which executions are live,
        // so a chat the window wrote while this Host was down is a session the
        // terminal lists, and a chat only the journal knew is written down once
        // for both.
        self.reconcile_session_store(&mut inner)?;

        // Anything that never reached a terminal fact was in flight when the
        // previous process died. Its external side effects are unknown, so it
        // is interrupted and never retried automatically (RFC-014).
        let interrupted: Vec<(SessionId, ExecutionId)> = inner
            .projections
            .sessions()
            .iter()
            .flat_map(|session| {
                let session_id = session.session_id;
                session
                    .executions
                    .iter()
                    .filter(|execution| is_live(execution.status))
                    .map(move |execution| (session_id, execution.execution_id))
            })
            .collect();
        for (session_id, execution_id) in interrupted {
            let draft = EventDraft::new(EventPayload::ExecutionInterrupted {
                reason: "Host restarted while this execution was live; external side effects are unknown"
                    .to_string(),
            })
            .session(session_id)
            .execution(execution_id)
            .caused_by("recovery");
            self.append_and_apply(&mut inner, draft)
                .map_err(|error| HostError::Storage(error.to_string()))?;
            // The row the dead process left open is closed here: recovery has
            // no turn row to address, so the last unanswered answer row is the
            // one it abandoned.
            inner.repo.cancel_last_turn(&session_id.to_string());
        }

        let draft = EventDraft::new(EventPayload::HostReady {
            instance_id: self.instance_id,
        })
        .caused_by("recovery");
        self.append_and_apply(&mut inner, draft)
            .map_err(|error| HostError::Storage(error.to_string()))?;
        self.journal.trim_to_window();
        inner.phase = HostPhase::Ready;
        let _ = self.phase_tx.send_replace(HostPhase::Ready);
        self.audit.try_record(&AuditRecord::new(
            "host",
            "host_ready",
            self.workspace_id,
            "allowed",
            format!(
                "instance {} recovered {} events",
                self.instance_id,
                events.len()
            ),
        ));
        Ok(())
    }

    /// Bring the journal-folded sessions and the shared store together.
    ///
    /// The shared store - the workspace's `.bsh/sessions` - is the authority for
    /// which chats EXIST, and the journal is the authority for what the runtime
    /// did. So the direction is one way: a session the store holds is installed
    /// into the fold, replacing the journal's copy of its content while keeping
    /// the execution and approval records the fold produced. A chat the window
    /// edited - a rename, a new turn, a goal - is therefore what the terminal
    /// reads.
    ///
    /// A session the journal folded and the store does not hold was deleted.
    /// It used to be imported back ("the one-time migration for a Host that
    /// predates the shared store"), which made every delete temporary and, once
    /// the journal outlived the store, re-created the whole list on the next
    /// launch: removing the workspace's `.bsh` produced the same chats again
    /// the moment a Host started, and the reader saw sessions they had deleted
    /// appear on startup. Nothing legitimate lives only in the journal - a
    /// chat's document is written when it is created, before any turn - so a
    /// missing document means the reader removed it, and the fold drops the row.
    fn reconcile_session_store(&self, inner: &mut Inner) -> Result<(), HostError> {
        let journal_sessions = inner.projections.sessions();
        for projection in journal_sessions {
            // A parked chat is intentionally out of the store; it stays in the
            // fold so the Host's own bin can still name it.
            if projection.trashed {
                continue;
            }
            let id = projection.session_id.to_string();
            if inner.repo.session(&id).is_some() {
                continue;
            }
            // Dropped, never written back: the store is the list of chats the
            // reader has, and a launch that re-creates one is a launch that
            // undoes a delete.
            inner.projections.remove(projection.session_id);
            log::debug!("session {id}: absent from the store; dropped from the recovered fold");
        }

        let ids: Vec<String> = inner
            .repo
            .sessions()
            .iter()
            .map(|session| session.id.clone())
            .collect();
        for id in ids {
            let Some(mut session) = inner.repo.snapshot_of(&id) else {
                continue;
            };
            let Ok(session_id) = id.parse::<SessionId>() else {
                log::warn!("session store row {id} is not a runtime session id; leaving it alone");
                continue;
            };
            let existing = inner.projections.session(session_id).cloned();
            // A turn's calls are a runtime fact, and the journal holds every
            // one of them. A row the store wrote without them - a Host from
            // before calls landed on the answer row, or a turn whose last
            // calls a crash cut off - is repaired here, BEFORE the store's
            // copy replaces the fold below: the repair then lands in both the
            // window's trajectory and this Host's own fold.
            if let Some(journal) = existing.as_ref()
                && crate::runtime::session_repo::backfill_tools(&mut session, journal)
                && let Err(error) = inner.repo.save(&session)
            {
                log::warn!("session {id}: the journal's tool calls were not stored: {error}");
            }
            let permission = existing
                .as_ref()
                .map(|projection| projection.config.permission.clone())
                .unwrap_or_else(|| self.executor.default_config().permission);
            let version = existing.as_ref().map_or(0, |projection| projection.version);
            let projection = inner.repo.project(&session, &permission, version);
            inner.projections.install(projection);
        }
        // The desktop keeps the permission on the workspace, so a restart
        // resolves it once and every session reads the same value. A journal
        // entry that remembered a different per-session mode is superseded by
        // the document the window edits.
        let permission = self.executor.default_config().permission;
        inner.projections.set_permission(&permission);
        Ok(())
    }

    /// Append a fact, fold it into the projections, then publish it.
    ///
    /// Must be called while holding [`Core::inner`]: the projection fold and
    /// the head advance have to be one step from a query's point of view.
    fn append_and_apply(
        &self,
        inner: &mut Inner,
        draft: EventDraft,
    ) -> Result<EventEnvelope, crate::runtime::journal::JournalError> {
        let event = self.journal.append(draft)?;
        inner.projections.apply(&event);
        self.journal.publish(&event);
        Ok(event)
    }

    fn rejected(command_id: CommandId, rejection: Rejection) -> CommandOutcome {
        CommandOutcome::Rejected {
            command_id,
            rejection,
        }
    }

    fn refuse(code: RejectionCode, message: impl Into<String>) -> Rejection {
        Rejection {
            code,
            message: message.into(),
        }
    }

    /// Admit the pictures one `SendMessage` carries, or say why the turn cannot
    /// carry them.
    ///
    /// The window's composer ceilings are enforced here as well, because the
    /// Host is the party that decides what a session's turn may carry: a client
    /// that never drew a limit cannot attach one picture more than the window
    /// would, and a picture the model cannot read is refused before anything is
    /// journalled rather than at a provider that answers 400.
    ///
    /// The model check is the executor's: only it has the settings that
    /// resolved this session's model, and its `None` means it cannot say - a
    /// Host with no settings has no declaration to read - so the turn is
    /// accepted and the request builder decides.
    fn admit_images(
        &self,
        inner: &Inner,
        session_id: SessionId,
        images: Vec<ImageAttachment>,
    ) -> Result<Vec<ImageAttachment>, String> {
        if images.is_empty() {
            return Ok(images);
        }
        if images.len() > MAX_MESSAGE_IMAGES {
            return Err(format!(
                "a message carries at most {MAX_MESSAGE_IMAGES} images; {} were attached",
                images.len()
            ));
        }
        let mut encoded = 0usize;
        for image in &images {
            // A name is what the attachment row draws, and the payload has to
            // be base64 of a MIME type both providers decode.
            if !image.is_well_formed() {
                return Err(format!(
                    "`{}` is not an image bsh sends: a file name and a png, jpeg, webp or gif payload are required",
                    image.name
                ));
            }
            if image.decoded_len() > MAX_IMAGE_BYTES {
                return Err(format!(
                    "`{}` is {} bytes; one image carries at most {MAX_IMAGE_BYTES}",
                    image.name,
                    image.decoded_len()
                ));
            }
            encoded = encoded.saturating_add(image.base64.len());
        }
        // The transport bound, checked before the frame is cut in half: one
        // command carries one turn, and a turn's pictures are the largest
        // command a client sends.
        if encoded > MAX_MESSAGE_IMAGE_BYTES {
            return Err(format!(
                "the images total {encoded} encoded bytes; one message carries at most {MAX_MESSAGE_IMAGE_BYTES}"
            ));
        }
        let config = inner
            .projections
            .session(session_id)
            .map(|session| session.config.clone())
            .unwrap_or_else(|| self.executor.default_config());
        if self.executor.accepts_images(&config) == Some(false) {
            return Err(
                "the model this session runs does not accept images; choose one that reads them"
                    .to_string(),
            );
        }
        Ok(images)
    }

    fn accepted(command_id: CommandId, operation_id: OperationId) -> CommandOutcome {
        CommandOutcome::Accepted {
            command_id,
            operation_id,
            accepted_at: Utc::now(),
        }
    }

    fn record_ledger(
        inner: &mut Inner,
        command_id: CommandId,
        payload_hash: &PayloadHash,
        outcome: &CommandOutcome,
    ) {
        inner.ledger.insert(
            command_id,
            LedgerEntry {
                payload_hash: payload_hash.clone(),
                outcome: outcome.clone(),
            },
        );
    }

    /// Journal failure: fail closed instead of accepting work whose durability
    /// is unknown.
    fn fail_closed(&self, inner: &mut Inner, error: &crate::runtime::journal::JournalError) {
        inner.phase = HostPhase::Failed;
        inner.degraded = true;
        let _ = self.phase_tx.send_replace(HostPhase::Failed);
        // A failed Host serves nothing either, so its store timer stops with it.
        self.review_stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.audit.try_record(&AuditRecord::new(
            "host",
            "journal_failure",
            self.workspace_id,
            "failed",
            error.to_string(),
        ));
    }

    fn journal_rejection(
        &self,
        inner: &mut Inner,
        error: &crate::runtime::journal::JournalError,
    ) -> Rejection {
        self.fail_closed(inner, error);
        Self::refuse(RejectionCode::Internal, format!("journal failure: {error}"))
    }

    fn check_phase(inner: &Inner) -> Result<(), Rejection> {
        if inner.phase == HostPhase::Ready {
            Ok(())
        } else {
            Err(Self::refuse(
                RejectionCode::NotReady,
                format!("Host is {:?} and is not accepting mutations", inner.phase),
            ))
        }
    }

    fn authorize(
        &self,
        ctx: &ConnectionContext,
        envelope_client: ClientInstanceId,
        target: &crate::runtime::contract::Target,
        access: Access,
    ) -> Result<(), Rejection> {
        if envelope_client != ctx.client_instance_id {
            return Err(Self::refuse(
                RejectionCode::Unauthorized,
                "client_instance_id does not belong to this connection",
            ));
        }
        self.authz.authorize(&ctx.principal, target, access)
    }

    fn query(&self, ctx: &ConnectionContext, envelope: QueryEnvelope) -> Response {
        let query_started = std::time::Instant::now();
        let mut inner = self.lock();
        if let Err(rejection) = self
            .authz
            .authorize(&ctx.principal, &envelope.target, Access::Read)
        {
            return Response::QueryRejected(rejection);
        }
        // A chat another interface created, changed, trashed or purged while
        // this Host runs is followed on the next session-bearing query.
        if matches!(
            &envelope.payload,
            QueryPayload::ListSessions
                | QueryPayload::Session { .. }
                | QueryPayload::SessionTimeline { .. }
                | QueryPayload::LoadOlderTimeline { .. }
                | QueryPayload::CallDetail { .. }
                | QueryPayload::Image { .. }
                | QueryPayload::TrajectoryPage { .. }
                | QueryPayload::Audit { .. }
                | QueryPayload::Snapshot
                | QueryPayload::Trash
                | QueryPayload::Archived
        ) {
            self.refresh_discovered_sessions(&mut inner);
        }

        // A page can be asked for in either form; the scan below answers with
        // the widened window and only the reply differs.
        let timeline = matches!(&envelope.payload, QueryPayload::LoadOlderTimeline { .. });
        let result = match envelope.payload {
            QueryPayload::ListSessions => QueryResult::Sessions {
                sessions: inner.projections.summaries_with(deferred_summaries(&inner)),
            },
            QueryPayload::Session { session_id } => QueryResult::Session {
                session: inner.projections.session(session_id).cloned().map(Box::new),
            },
            // The timeline form of the same projection: a client that paints
            // one compact row per call is served previews of the call text, so
            // a long run opens without shipping its whole trajectory.
            QueryPayload::SessionTimeline {
                session_id,
                count,
                known,
            } => {
                // A poll that names the version it already holds gets nothing
                // back: an unchanged chat transfers no rows.
                let current = inner
                    .projections
                    .session(session_id)
                    .map(|projection| projection.version)
                    .or_else(|| inner.projections.cached_timeline_version(session_id))
                    .unwrap_or_else(|| inner.projections.revision(session_id));
                if known == Some(current) {
                    return Response::Query(QueryResult::Session { session: None });
                }
                let view = if count == 0 && inner.projections.session(session_id).is_some() {
                    let started = std::time::Instant::now();
                    let view = inner.projections.timeline(session_id);
                    host_trace(format!("timeline {}ms", started.elapsed().as_millis()));
                    view
                } else if count > 0 {
                    // A page already widened by the client's own scroll wins;
                    // rebuilding would drop the rows above it. It wins only at
                    // the revision it was built from: a cached view older than
                    // `current` would answer a changed chat with its old rows,
                    // and then keep doing so on every refresh - the reader's
                    // `/goal set`, `/rename` or `/model` would be accepted and
                    // never appear.
                    if let Some(view) = inner.projections.cached_timeline(session_id)
                        && inner.projections.cached_timeline_version(session_id) == Some(current)
                    {
                        let view = with_live_state(&inner, session_id, view);
                        return Response::Query(QueryResult::Session {
                            session: Some(Box::new(view)),
                        });
                    }
                    let id = session_id.to_string();
                    let permission = self.executor.default_config().permission;
                    // The gate's version, so a revision bumped by discovery
                    // changes the next page instead of resurrecting the old one.
                    let version = current;
                    inner.repo.snapshot_of(&id).map(|session| {
                        let view = with_live_state(
                            &inner,
                            session_id,
                            inner.repo.timeline_page(
                                &session,
                                &permission,
                                version,
                                count as usize,
                            ),
                        );
                        inner
                            .projections
                            .remember_timeline(session_id, version, view.clone());
                        view
                    })
                } else {
                    inner.projections.cached_timeline(session_id).or_else(|| {
                        let id = session_id.to_string();
                        let started = std::time::Instant::now();
                        let session = inner.repo.snapshot_of(&id)?;
                        host_trace(format!("snapshot {}ms", started.elapsed().as_millis()));
                        let permission = self.executor.default_config().permission;
                        let version = inner
                            .projections
                            .session(session_id)
                            .map_or(0, |projection| projection.version);
                        let started = std::time::Instant::now();
                        let view = inner.repo.timeline_of(&session, &permission, version);
                        host_trace(format!("timeline_of {}ms", started.elapsed().as_millis()));
                        inner
                            .projections
                            .remember_timeline(session_id, version, view.clone());
                        Some(view)
                    })
                };
                QueryResult::Session {
                    session: view.map(Box::new),
                }
            }
            QueryPayload::LoadOlder { session_id, count }
            | QueryPayload::LoadOlderTimeline { session_id, count } => {
                let id = session_id.to_string();
                // Zero asks for the Store's own window, which is the page the
                // desktop transcript loads; a client that names a count gets
                // that count instead.
                let count = if count == 0 {
                    crate::store::WINDOW
                } else {
                    count
                };
                inner.repo.hydrate(&id);
                let added = inner.repo.load_older(&id, count);
                let session = inner.repo.snapshot_of(&id);
                let version = inner
                    .projections
                    .session(session_id)
                    .map_or(0, |projection| projection.version);
                let permission = self.executor.default_config().permission;
                let projection = session.map(|session| {
                    if timeline {
                        // The rows the load prepended, not the whole widened
                        // window: the client holds the rows below this page
                        // already and only prepends what it lacks.
                        with_live_state(
                            &inner,
                            session_id,
                            inner
                                .repo
                                .timeline_front(&session, &permission, version, added),
                        )
                    } else {
                        inner.repo.project(&session, &permission, version)
                    }
                });
                // A timeline page is not cached: the cached view stands for a
                // whole window, and a refresh that read it would take a page
                // for one. The next refresh builds its tail from the repo.
                if !timeline && let Some(projection) = projection.clone() {
                    inner.projections.install(projection);
                }
                QueryResult::Session {
                    session: projection.map(Box::new),
                }
            }
            // One call's complete record: the timeline shipped a preview, and
            // the reader opened the pane that shows the rest.
            QueryPayload::CallDetail { session_id, index } => {
                let id = session_id.to_string();
                inner.repo.hydrate(&id);
                let call = inner
                    .repo
                    .snapshot_of(&id)
                    .and_then(|session| super::session_repo::call_at(&session, index));
                QueryResult::CallDetail {
                    call: call.map(Box::new),
                }
            }
            // One stored picture: the timeline named it and the reader opened
            // the row, so the bytes of that one picture travel here - never
            // with the page that labels it.
            QueryPayload::Image {
                session_id,
                row,
                index,
            } => {
                let id = session_id.to_string();
                inner.repo.hydrate(&id);
                let image = inner.repo.snapshot_of(&id).map_or_else(
                    || ImageView {
                        state: "unknown".to_string(),
                        error: format!("session {id} is not in this workspace"),
                        ..ImageView::default()
                    },
                    |session| super::session_repo::image_at(&session, row, index),
                );
                QueryResult::Image { image }
            }
            QueryPayload::Audit { session_id, page } => {
                let id = session_id.to_string();
                let denials = inner
                    .policy_log
                    .as_ref()
                    .map(|log| log.lock().expect("policy log").clone())
                    .unwrap_or_default();
                let mcp = self.executor.mcp_namespaces();
                let view = if let Some(page) = page {
                    // One page: only that window's calls are materialised.
                    const PER: usize = crate::runtime::contract::AUDIT_PAGE;
                    let version = inner
                        .projections
                        .session(session_id)
                        .map(|projection| projection.version)
                        .unwrap_or(0);
                    let cached = match &inner.audit_page {
                        Some((id, cached_version, cached_page, view))
                            if *id == session_id
                                && *cached_version == version
                                && *cached_page == page as usize =>
                        {
                            Some(Box::new(view.clone()))
                        }
                        _ => None,
                    };
                    if let Some(view) = cached {
                        Some(view)
                    } else {
                        let started = std::time::Instant::now();
                        let shared_totals = match inner.audit_totals.as_ref() {
                            Some((id, cached, totals))
                                if *id == session_id && *cached == version =>
                            {
                                Some(*totals)
                            }
                            _ => None,
                        };
                        let view = inner.repo.snapshot_of(&id).map(|session| {
                            // u64::MAX names the newest page: the terminal
                            // opens at the tail of the log.
                            let first = if page == u64::MAX {
                                let turns = session
                                    .messages
                                    .iter()
                                    .filter(|message| {
                                        message.role == crate::model::Role::User
                                            && !message.steering
                                    })
                                    .count()
                                    .max(1);
                                turns.div_ceil(PER).saturating_sub(1) * PER
                            } else {
                                (page as usize).saturating_mul(PER)
                            };
                            crate::runtime::audit_view::AuditView::build_window(
                                &session,
                                &denials,
                                &mcp,
                                first,
                                PER,
                                true,
                                shared_totals,
                            )
                        });
                        host_trace(format!("audit build {}ms", started.elapsed().as_millis()));
                        if let Some(view) = &view {
                            inner.audit_page =
                                Some((session_id, version, page as usize, view.clone()));
                            if inner.audit_totals.as_ref().is_none_or(|(id, cached, _)| {
                                *id != session_id || *cached != version
                            }) {
                                inner.audit_totals = Some((session_id, version, view.totals));
                            }
                        }
                        view.map(Box::new)
                    }
                } else {
                    // The whole view (the desktop's form) is built once and kept
                    // until the session's version moves.
                    let version = inner
                        .projections
                        .session(session_id)
                        .map(|projection| projection.version)
                        .unwrap_or(0);
                    let cached = matches!(
                        inner.audit.as_ref(),
                        Some((cached_id, cached_version, _))
                            if *cached_id == session_id && *cached_version == version
                    );
                    if !cached {
                        let started = std::time::Instant::now();
                        let snapshot = inner.repo.snapshot_of(&id);
                        host_trace(format!(
                            "audit snapshot {}ms",
                            started.elapsed().as_millis()
                        ));
                        let built = snapshot.map(|session| {
                            let build = std::time::Instant::now();
                            let view = crate::runtime::audit_view::AuditView::build(
                                &session, &denials, &mcp,
                            );
                            host_trace(format!(
                                "audit build {}ms turns={} calls={}",
                                build.elapsed().as_millis(),
                                view.totals.turns,
                                view.totals.calls
                            ));
                            view
                        });
                        if let Some(view) = &built {
                            inner.audit = Some((session_id, version, view.clone()));
                        }
                    }
                    inner
                        .audit
                        .as_ref()
                        .filter(|(cached_id, _, _)| *cached_id == session_id)
                        .map(|(_, _, view)| Box::new(view.clone()))
                };
                let view = view.map(|view| match self.executor.policy_audit() {
                    Some(snapshot) => {
                        let allows = crate::runtime::audit_view::AuditAllows {
                            total: snapshot.allows.total,
                            reads: snapshot.allows.reads,
                            writes: snapshot.allows.writes,
                            egress: snapshot.allows.egress,
                            spawns: snapshot.allows.spawns,
                            capabilities: snapshot.allows.capabilities,
                        };
                        let policy = crate::runtime::audit_view::AuditPolicy {
                            permission: snapshot.permission,
                            evaluator: snapshot.evaluator,
                            error: snapshot.error,
                            preset: snapshot.preset,
                            presets_disabled: snapshot.presets_disabled,
                            allows,
                            denials_total: snapshot.denials_total,
                            ..Default::default()
                        };
                        Box::new((*view).with_policy(policy))
                    }
                    None => view,
                });
                QueryResult::Audit { view }
            }
            // The stored trajectory log, page by page: the same Parquet rows
            // the window's Trajectory tab reads, so a terminal shows the log
            // beyond the message window it holds.
            QueryPayload::TrajectoryPage { session_id, page } => {
                let (rows, pages) = inner.repo.trajectory_page(&session_id.to_string(), page);
                QueryResult::Trajectory {
                    rows: rows
                        .into_iter()
                        .map(|row| TrajectoryRowView {
                            name: row.name,
                            args: row.args,
                            output: row.output,
                            ms: row.ms,
                        })
                        .collect(),
                    pages,
                }
            }
            // The bin is the one reader that asks for parked sessions: every
            // other list and the snapshot skip them, so a client reconciles
            // against the workspace it can see.
            QueryPayload::Trash => QueryResult::Sessions {
                sessions: inner.projections.trashed(),
            },
            // The Archived filter is the one reader that still lists a chat
            // the sidebar hid: every other list and the snapshot skip it, so
            // a client reconciles against the workspace it can see.
            QueryPayload::Archived => QueryResult::Sessions {
                sessions: inner.projections.archived_with(deferred_summaries(&inner)),
            },
            QueryPayload::PendingApprovals { session_id } => QueryResult::Approvals {
                approvals: inner
                    .projections
                    .approvals(session_id)
                    .into_iter()
                    .filter(|approval| approval.status == ApprovalStatus::Pending)
                    .collect(),
            },
            QueryPayload::HostStatus => QueryResult::Host {
                status: self.status(&inner),
            },
            QueryPayload::Operation { operation_id } => QueryResult::Operation {
                operation: inner.projections.operation(&operation_id),
            },
            QueryPayload::Snapshot => QueryResult::Snapshot {
                snapshot: Box::new(self.snapshot(&inner)),
            },
            QueryPayload::Catalogue => QueryResult::Catalogue {
                // The folder this Host serves is the one its turns run in, and
                // it is the one fact a client that attached to a Host it did not
                // start cannot learn any other way: the executor's catalogue
                // knows providers, not where they will be asked to work.
                catalogue: CatalogueView {
                    workspace_root: self.config.canonical_workspace().display().to_string(),
                    ..self.executor.catalogue()
                },
            },
            QueryPayload::Memories { query } => QueryResult::Memories {
                report: self.executor.memories(query.as_deref()),
            },
            QueryPayload::Files { path } => QueryResult::Files {
                report: self.executor.files(&path),
            },
            QueryPayload::Diff { path } => QueryResult::Diff {
                view: self.executor.diff(&path),
            },
            QueryPayload::Tasks => QueryResult::Tasks {
                report: self.executor.tasks(),
            },
            QueryPayload::TaskDetail { id } => QueryResult::TaskDetail {
                report: Box::new(self.executor.task_detail(&id)),
            },
            QueryPayload::Extensions => QueryResult::Extensions {
                report: self.executor.extensions(),
            },
            QueryPayload::Federation => QueryResult::Federation {
                report: self.executor.federation(),
            },
            // The registry is the executor's, and the filter is the
            // conversation: a terminal that opened a chat asks for that
            // lineage, and one that asked for the Host's whole roster gets
            // every run it holds.
            // Jobs are the executor's live roster: it is the registry the
            // turns wrote, so a terminal that asks for a chat's jobs lists the
            // jobs the desktop's header chip lists. The filter is the
            // conversation, and a query with none named reads the whole Hold.
            QueryPayload::Jobs { session_id } => {
                let session = session_id.map(|id| id.to_string());
                QueryResult::Jobs {
                    report: self.executor.jobs(session.as_deref()),
                }
            }
            QueryPayload::JobOutput { job_id, max_bytes } => QueryResult::JobOutput {
                output: Box::new(self.executor.job_output(&job_id, max_bytes)),
            },
            QueryPayload::Subagents { session_id } => QueryResult::Subagents {
                report: self
                    .executor
                    .subagents(session_id.map(|id| id.to_string()).as_deref()),
            },
            QueryPayload::Review { session_id, change } => QueryResult::Review {
                report: Box::new(
                    self.executor
                        .review(session_id.to_string().as_str(), change.as_deref()),
                ),
            },
            // The browser is process-wide, so this query names no session: one
            // browser serves every chat the Host runs, the way the desktop
            // window's tab serves every conversation it opened.
            QueryPayload::Browser => QueryResult::Browser {
                view: Box::new(self.executor.browser()),
            },
            // The settings are read from the executor that runs the turns, so
            // the rows a client lists are the values a turn will resolve from
            // rather than a second read of the file that could drift.
            QueryPayload::Settings { section } => QueryResult::Settings {
                report: Box::new(self.executor.settings(section.as_deref())),
            },
        };
        host_trace(format!("query {}ms", query_started.elapsed().as_millis()));
        Response::Query(result)
    }

    /// Re-read the shared store's new, changed and missing chats.
    ///
    /// A window can create, change, trash or purge a chat while this Host runs;
    /// the next session-bearing query follows it. A chat this Host is still
    /// running owns its row until the turn settles.
    fn refresh_discovered_sessions(&self, inner: &mut Inner) {
        let (added, changed, missing) = inner.repo.refresh_sessions();
        if added.is_empty() && changed.is_empty() && missing.is_empty() {
            return;
        }
        let permission = self.executor.default_config().permission;
        for metadata in added {
            let Ok(session_id) = metadata.id.parse::<SessionId>() else {
                continue;
            };
            // A chat restored from the bin is an added document, but its
            // trashed projection is still here: the new row makes it visible.
            if inner
                .projections
                .session(session_id)
                .is_some_and(|projection| !projection.trashed)
            {
                continue;
            }
            // A discovered chat is indexed, not projected: a projection is
            // built when a client actually asks for it, so opening the
            // terminal never pays for every chat's transcript at once.
            if inner.projections.session(session_id).is_none() {
                inner.projections.defer(session_id);
                continue;
            }
            let Some(session) = inner.repo.snapshot_of(&metadata.id) else {
                continue;
            };
            let projection = inner.repo.project(&session, &permission, 0);
            inner.projections.install(projection);
        }
        for id in changed {
            let Ok(session_id) = id.parse::<SessionId>() else {
                continue;
            };
            // A deferred chat has no projection to refresh.
            if inner.projections.deferred(session_id) {
                continue;
            }
            // A chat no client holds needs no projection: index it and let the
            // timeline request build its own bounded view.
            if inner.projections.session(session_id).is_none()
                && inner.repo.history_bytes(&id) > DEFERRED_LOG_BYTES
            {
                host_trace(format!("discovery defer {id}"));
                inner.projections.bump(session_id);
                inner.projections.forget_timeline(session_id);
                inner.projections.defer(session_id);
                continue;
            }
            if inner
                .executions
                .values()
                .any(|record| record.session_id == session_id && is_live(record.status))
            {
                continue;
            }
            inner.repo.reload_session(&id);
            let Some(session) = inner.repo.snapshot_of(&id) else {
                continue;
            };
            let version = inner
                .projections
                .session(session_id)
                .map_or(0, |projection| projection.version)
                .saturating_add(1);
            let started = std::time::Instant::now();
            let projection = inner.repo.project(&session, &permission, version);
            host_trace(format!(
                "discovery project {}ms bytes={}",
                started.elapsed().as_millis(),
                inner.repo.history_bytes(&id)
            ));
            inner.projections.install(projection);
        }
        if !missing.is_empty() {
            // A document no directory holds was trashed or purged elsewhere.
            // The bin says which; the store row goes either way so a list can
            // never offer a chat that no longer exists.
            let binned: std::collections::HashSet<String> = inner
                .repo
                .trash()
                .into_iter()
                .filter_map(|entry| {
                    entry
                        .envelope
                        .payload
                        .get("id")
                        .and_then(|id| id.as_str())
                        .map(str::to_string)
                })
                .collect();
            for id in missing {
                let Ok(session_id) = id.parse::<SessionId>() else {
                    continue;
                };
                inner.projections.undefer(session_id);
                if inner
                    .executions
                    .values()
                    .any(|record| record.session_id == session_id && is_live(record.status))
                {
                    continue;
                }
                if binned.contains(&id) {
                    inner.projections.set_trashed(session_id, true);
                } else {
                    inner.projections.remove(session_id);
                }
                inner.repo.forget_session(&id);
            }
        }
    }

    /// Project a deferred session before a request that names it.
    fn ensure_projected(&self, inner: &mut Inner, session_id: SessionId) {
        if !inner.projections.deferred(session_id) {
            return;
        }
        let started = std::time::Instant::now();
        let id = session_id.to_string();
        let Some(session) = inner.repo.snapshot_of(&id) else {
            return;
        };
        let permission = self.executor.default_config().permission;
        let version = inner
            .projections
            .session(session_id)
            .map_or(0, |projection| projection.version);
        let projection = inner.repo.project(&session, &permission, version);
        inner.projections.install(projection);
        host_trace(format!(
            "ensure_projected {}ms",
            started.elapsed().as_millis()
        ));
    }

    fn snapshot(&self, inner: &Inner) -> Snapshot {
        Snapshot {
            head: self.journal.head(),
            generated_at: Utc::now(),
            sessions: inner.projections.snapshot(),
            status: self.status(inner),
        }
    }

    fn subscribe(&self, subscribe: Subscribe) -> HostReply {
        let inner = self.lock();
        let cursor = subscribe.cursor.map(|cursor| cursor.sequence);
        match self.journal.subscribe(cursor) {
            Ok(subscription) => HostReply {
                response: Response::Subscribed(Subscribed {
                    subscription_id: subscription.id,
                    replay: subscription.replay,
                    next_cursor: Cursor {
                        sequence: subscription.next_cursor,
                    },
                }),
                subscription: Some(LiveSubscription {
                    id: subscription.id,
                    receiver: subscription.receiver,
                    activity: self.activity_tx.subscribe(),
                }),
            },
            Err(SubscriptionError::Expired { head, .. }) => HostReply {
                response: Response::CursorExpired(CursorExpired {
                    head,
                    snapshot: self.snapshot(&inner),
                }),
                subscription: None,
            },
            Err(SubscriptionError::Invalid { requested, head }) => HostReply {
                response: Response::Error(ProtocolError {
                    code: ProtocolErrorCode::BadRequest,
                    message: format!("cursor {requested} is ahead of journal head {head}"),
                }),
                subscription: None,
            },
        }
    }

    fn command(
        self: &Arc<Self>,
        ctx: &ConnectionContext,
        envelope: CommandEnvelope,
    ) -> CommandOutcome {
        let payload_hash = PayloadHash::of(&envelope.payload);
        let mut prepared = None;
        let outcome = {
            let mut inner = self.lock();
            let command_id = envelope.command_id;
            if let Err(rejection) = Self::check_phase(&inner) {
                return Self::rejected(command_id, rejection);
            }
            // Same command id + same payload returns the prior outcome; the
            // same id with a different payload is a client bug, not a retry.
            if let Some(entry) = inner.ledger.get(&command_id) {
                return if entry.payload_hash == payload_hash {
                    entry.outcome.clone()
                } else {
                    Self::rejected(
                        command_id,
                        Self::refuse(
                            RejectionCode::Conflict,
                            "command_id was already used with a different payload",
                        ),
                    )
                };
            }
            if let Err(rejection) = self.authorize(
                ctx,
                envelope.client_instance_id,
                &envelope.target,
                Access::Mutate,
            ) {
                return Self::rejected(command_id, rejection);
            }
            match self.apply_command(&mut inner, &envelope, &payload_hash) {
                Ok((outcome, turn)) => {
                    Self::record_ledger(&mut inner, command_id, &payload_hash, &outcome);
                    prepared = Some(turn);
                    outcome
                }
                Err(rejection) => Self::rejected(command_id, rejection),
            }
        };
        if let Some(Some(work)) = prepared {
            self.spawn_work(work);
        }
        outcome
    }

    /// The goal a session holds right now, as its projection last saw it.
    fn current_goal(inner: &Inner, session_id: SessionId) -> Option<SessionGoalView> {
        inner
            .projections
            .session(session_id)
            .and_then(|session| session.goal.clone())
    }

    /// Trim one objective to the shape a goal can hold.
    ///
    /// A blank objective is refused rather than stored: a goal with no text
    /// would spend rounds working toward nothing. Overlength is refused too, with
    /// the limit and the actual count, the way the desktop's goal store reports
    /// it - silently cutting an objective would change what the work is for.
    fn goal_objective(objective: &str) -> Result<String, Rejection> {
        let objective = objective.trim();
        if objective.is_empty() {
            return Err(Self::refuse(
                RejectionCode::InvalidRequest,
                "goal objective is empty",
            ));
        }
        let actual = objective.chars().count();
        if actual > MAX_GOAL_OBJECTIVE {
            return Err(Self::refuse(
                RejectionCode::InvalidRequest,
                format!("goal objective is {actual} characters; the limit is {MAX_GOAL_OBJECTIVE}"),
            ));
        }
        Ok(objective.to_string())
    }

    /// Validate one feedback note, trimmed and otherwise verbatim.
    ///
    /// `None` is a clear rather than an empty note: the desktop's own note
    /// editor treats a blank draft as "nothing recorded", and a session with no
    /// note must stay distinguishable from one with a blank one.
    fn feedback_note(text: &str) -> Result<Option<String>, Rejection> {
        let note = text.trim();
        if note.is_empty() {
            return Ok(None);
        }
        let actual = note.chars().count();
        if actual > MAX_FEEDBACK_NOTE {
            return Err(Self::refuse(
                RejectionCode::InvalidRequest,
                format!("feedback note is {actual} characters; the limit is {MAX_FEEDBACK_NOTE}"),
            ));
        }
        Ok(Some(note.to_string()))
    }

    /// Journal one goal fact and answer the command that asked for it.
    ///
    /// Every goal verb travels as the same `GoalChanged` event carrying the
    /// whole goal, so a replay rebuilds the same state from one fact and a
    /// client renders one shape no matter which verb moved it.
    fn commit_goal(
        &self,
        inner: &mut Inner,
        session_id: SessionId,
        goal: Option<SessionGoalView>,
        command_id: CommandId,
        payload_hash: &PayloadHash,
    ) -> Result<(CommandOutcome, Option<PreparedWork>), Rejection> {
        let stored_goal = goal.clone();
        let draft = EventDraft::new(EventPayload::GoalChanged {
            goal,
            command_id: Some(command_id),
            payload_hash: Some(payload_hash.clone()),
        })
        .session(session_id)
        .caused_by(command_id);
        self.append_and_apply(inner, draft)
            .map_err(|error| self.journal_rejection(inner, &error))?;
        // A goal is session state, not a client memory: the window's `/goal`
        // panel reads the same record from the chat document.
        inner
            .repo
            .set_goal(&session_id.to_string(), stored_goal.as_ref());
        Ok((
            Self::accepted(command_id, OperationId::new(session_id)),
            None,
        ))
    }

    #[allow(clippy::type_complexity)]
    fn apply_command(
        &self,
        inner: &mut Inner,
        envelope: &CommandEnvelope,
        payload_hash: &PayloadHash,
    ) -> Result<(CommandOutcome, Option<PreparedWork>), Rejection> {
        let command_id = envelope.command_id;
        match &envelope.payload {
            CommandPayload::CreateSession { title } => {
                if envelope.target.session_id.is_some() {
                    return Err(Self::refuse(
                        RejectionCode::InvalidRequest,
                        "CreateSession must not name a session in its target",
                    ));
                }
                if title.trim().is_empty() {
                    return Err(Self::refuse(
                        RejectionCode::InvalidRequest,
                        "session title is empty",
                    ));
                }
                // A session is created with the configuration the executor can
                // actually run, recorded as a durable fact: a client reading
                // the session later sees what its first turn used, not what
                // today's settings would have chosen.
                let config = self.executor.default_config();
                // The store mints the identity, so the chat exists as a
                // document before the fact that created it is published: a
                // client that reacts to the event can already open the chat.
                let stored = inner.repo.create(title, &config);
                let session_id = stored
                    .id
                    .parse::<SessionId>()
                    .unwrap_or_else(|_| SessionId::new());
                let draft = EventDraft::new(EventPayload::SessionCreated {
                    title: title.clone(),
                    config,
                    forked_from: None,
                    command_id,
                    payload_hash: payload_hash.clone(),
                })
                .session(session_id)
                .caused_by(command_id);
                self.append_and_apply(inner, draft)
                    .map_err(|error| self.journal_rejection(inner, &error))?;
                Ok((
                    Self::accepted(command_id, OperationId::new(session_id)),
                    None,
                ))
            }
            CommandPayload::ForkSession { session_id } => {
                self.require_session(inner, envelope, *session_id)?;
                // Read the source's title and configuration out before the
                // append takes a mutable borrow of the same state.
                let Some(source) = inner.projections.session(*session_id) else {
                    return Err(Self::refuse(
                        RejectionCode::NotFound,
                        format!("session {session_id} does not exist"),
                    ));
                };
                if source.trashed {
                    return Err(Self::refuse(
                        RejectionCode::InvalidRequest,
                        "session is in the bin; restore it before forking it",
                    ));
                }
                let (title, config) = (source.title.clone(), source.config.clone());
                // The fork is a fresh chat with the source's history, so it is
                // created with the configuration the source's next turn used:
                // a branch a reader continues must run like the one it branched
                // from, not like today's defaults. The store copies the whole
                // log, not only the window this client loaded.
                let forked_id = inner
                    .repo
                    .fork(&session_id.to_string())
                    .and_then(|session| session.id.parse::<SessionId>().ok())
                    .unwrap_or_default();
                let draft = EventDraft::new(EventPayload::SessionCreated {
                    title,
                    config,
                    forked_from: Some(*session_id),
                    command_id,
                    payload_hash: payload_hash.clone(),
                })
                .session(forked_id)
                .caused_by(command_id);
                self.append_and_apply(inner, draft)
                    .map_err(|error| self.journal_rejection(inner, &error))?;
                Ok((
                    Self::accepted(command_id, OperationId::new(forked_id)),
                    None,
                ))
            }
            CommandPayload::RenameSession { session_id, title } => {
                self.require_session(inner, envelope, *session_id)?;
                if title.trim().is_empty() {
                    return Err(Self::refuse(
                        RejectionCode::InvalidRequest,
                        "session title is empty",
                    ));
                }
                let draft = EventDraft::new(EventPayload::SessionRenamed {
                    title: title.clone(),
                    command_id,
                    payload_hash: payload_hash.clone(),
                })
                .session(*session_id)
                .caused_by(command_id);
                self.append_and_apply(inner, draft)
                    .map_err(|error| self.journal_rejection(inner, &error))?;
                // The document is renamed too, not only the fold: the window
                // lists the session by its document's title.
                inner.repo.rename(&session_id.to_string(), title);
                Ok((
                    Self::accepted(command_id, OperationId::new(session_id)),
                    None,
                ))
            }
            CommandPayload::SendMessage {
                session_id,
                text,
                images,
            } => {
                self.require_session(inner, envelope, *session_id)?;
                if text.trim().is_empty() && images.is_empty() {
                    return Err(Self::refuse(
                        RejectionCode::InvalidRequest,
                        "message text is empty",
                    ));
                }
                // The composer's own ceilings, enforced here as well: a client
                // that never drew a limit must not attach one picture more
                // than the window would, and a picture the model cannot read
                // is refused before anything is journalled rather than at a
                // provider that answers 400.
                let images = self
                    .admit_images(inner, *session_id, images.clone())
                    .map_err(|why| Self::refuse(RejectionCode::InvalidRequest, why))?;
                let data_urls: Vec<String> = images.iter().map(ImageAttachment::data_url).collect();
                let refs: Vec<ImageRef> = images.iter().map(ImageRef::of).collect();
                // The window writes this same lock file. Refuse rather than
                // queue behind a turn another process is writing.
                let Some(turn_lock) = inner.repo.try_turn_lock(&session_id.to_string()) else {
                    return Err(Self::refuse(
                        RejectionCode::Conflict,
                        "session is running a turn in the other interface",
                    ));
                };
                let execution_id = ExecutionId::new();
                let message_id = MessageId::new();
                let config = inner
                    .projections
                    .session(*session_id)
                    .map(|session| session.config.clone())
                    .unwrap_or_default();
                // The transcript the model reads is the stored one, so a chat
                // the window wrote and a chat the terminal wrote replay the
                // same history. The projection is the fallback for a session
                // the store has not adopted yet (a legacy journal row).
                let stored = inner.repo.snapshot_of(&session_id.to_string());
                // The request rebuilds the compacted boundary the same way the
                // window does: a checkpoint summary replaces the folded span,
                // then the retained tail follows.
                let transcript = stored
                    .as_ref()
                    .map(crate::runtime::transcript::request_transcript)
                    .unwrap_or_default();
                let goal = stored.as_ref().and_then(|session| session.goal.clone());
                let history = stored
                    .as_ref()
                    .map(|_| {
                        transcript
                            .iter()
                            .map(|message| HistoryMessage {
                                role: match message.role {
                                    crate::model::Role::User => MessageRole::User,
                                    crate::model::Role::Assistant => MessageRole::Assistant,
                                },
                                text: message.text.clone(),
                            })
                            .collect()
                    })
                    .unwrap_or_else(|| {
                        inner
                            .projections
                            .session(*session_id)
                            .map(|session| {
                                session
                                    .messages
                                    .iter()
                                    .map(|message| HistoryMessage {
                                        role: message.role,
                                        text: message.text.clone(),
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    });
                // Write the reader's turn and an empty answer row before the
                // model is asked anything. The row is what a restart resumes
                // from and what a tool fact lands on while the turn runs.
                let store_row = match inner.repo.begin_turn(
                    &session_id.to_string(),
                    text,
                    &data_urls,
                ) {
                    Ok(base) => {
                        if let Some(session) = inner.repo.snapshot_of(&session_id.to_string()) {
                            inner
                                .projections
                                .set_title(*session_id, session.title.clone());
                        }
                        Some(base + 1)
                    }
                    Err(error) => {
                        log::warn!(
                            "session {session_id}: the turn was not written to the store: {error}"
                        );
                        None
                    }
                };
                let draft = EventDraft::new(EventPayload::TurnRequested {
                    message_id,
                    text: text.clone(),
                    images: refs,
                    // A reader's message opens its own prompt row; only a goal
                    // round continues the work without one.
                    goal_round: false,
                    command_id,
                    payload_hash: payload_hash.clone(),
                })
                .session(*session_id)
                .execution(execution_id)
                .caused_by(command_id);
                self.append_and_apply(inner, draft)
                    .map_err(|error| self.journal_rejection(inner, &error))?;
                inner.executions.insert(
                    execution_id,
                    ExecutionRecord {
                        session_id: *session_id,
                        message_id,
                        status: ExecutionStatus::Queued,
                        handle: None,
                        steer: SteerHandle::default(),
                    },
                );
                inner.turn_locks.insert(*session_id, turn_lock);
                Ok((
                    Self::accepted(command_id, OperationId::new(execution_id)),
                    Some(PreparedWork::Turn(PreparedTurn {
                        execution_id,
                        session_id: *session_id,
                        text: text.clone(),
                        images: data_urls,
                        history,
                        transcript,
                        config,
                        store_row,
                        goal,
                    })),
                ))
            }
            CommandPayload::CancelExecution { execution_id } => {
                let Some(session_id) = envelope.target.session_id else {
                    return Err(Self::refuse(
                        RejectionCode::InvalidRequest,
                        "CancelExecution requires a session in its target",
                    ));
                };
                let Some(record) = inner.executions.get(execution_id) else {
                    return Err(Self::refuse(
                        RejectionCode::ExecutionNotRunning,
                        "execution is not running",
                    ));
                };
                if record.session_id != session_id {
                    return Err(Self::refuse(
                        RejectionCode::InvalidRequest,
                        "execution does not belong to the named session",
                    ));
                }
                if !is_live(record.status) {
                    return Err(Self::refuse(
                        RejectionCode::ExecutionNotRunning,
                        "execution is not running",
                    ));
                }
                self.cancel_execution(inner, *execution_id, &session_id, command_id, payload_hash)?;
                Ok((
                    Self::accepted(command_id, OperationId::new(execution_id)),
                    None,
                ))
            }
            CommandPayload::ConfigureSession { session_id, change } => {
                self.require_session(inner, envelope, *session_id)?;
                // The executor owns what a value means, so the Host asks it
                // before it journals the change: a model this build cannot
                // call is refused here rather than at the first turn.
                let current = inner
                    .projections
                    .session(*session_id)
                    .map(|session| session.config.clone())
                    .unwrap_or_default();
                let config = self
                    .executor
                    .configure(&current, change)
                    .map_err(|message| Self::refuse(RejectionCode::InvalidRequest, message))?;
                // The window keeps the permission on the workspace, so a
                // terminal's change is written there before it is journaled: a
                // value this Host remembered but the next window turn did not
                // run under would be the same drift in the other direction.
                if let Some(permission) = change.permission.as_deref() {
                    self.executor
                        .set_permission(permission)
                        .map_err(|message| Self::refuse(RejectionCode::InvalidRequest, message))?;
                }
                let permission = config.permission.clone();
                let draft = EventDraft::new(EventPayload::SessionConfigured {
                    config: config.clone(),
                    command_id,
                    payload_hash: payload_hash.clone(),
                })
                .session(*session_id)
                .caused_by(command_id);
                self.append_and_apply(inner, draft)
                    .map_err(|error| self.journal_rejection(inner, &error))?;
                // The model, preset and plan mode live on the chat document in
                // the window too; a switch made in the terminal is a switch the
                // next window turn reads.
                inner.repo.configure(&session_id.to_string(), &config);
                // The permission is one workspace value: every session this
                // Host serves now shows and runs under it.
                inner.projections.set_permission(&permission);
                Ok((
                    Self::accepted(command_id, OperationId::new(*session_id)),
                    None,
                ))
            }
            CommandPayload::CompactSession { session_id } => {
                self.require_session(inner, envelope, *session_id)?;
                let Some(session) = inner.projections.session(*session_id) else {
                    return Err(Self::refuse(
                        RejectionCode::NotFound,
                        format!("session {session_id} does not exist"),
                    ));
                };
                // Folding a transcript a live turn is still appending to would
                // drop messages that turn already reads, so compaction waits
                // for the transcript to stand still.
                let running = inner
                    .executions
                    .values()
                    .any(|record| record.session_id == *session_id && is_live(record.status));
                if running {
                    return Err(Self::refuse(
                        RejectionCode::Conflict,
                        "session is running a turn; compact it after the turn ends",
                    ));
                }
                if session.messages.is_empty() {
                    return Err(Self::refuse(
                        RejectionCode::InvalidRequest,
                        "session has no history to compact",
                    ));
                }
                let history = session
                    .messages
                    .iter()
                    .map(|message| HistoryMessage {
                        role: message.role,
                        text: message.text.clone(),
                    })
                    .collect();
                let config = session.config.clone();
                inner.repo.begin_compact_command(&session_id.to_string());
                Ok((
                    Self::accepted(command_id, OperationId::new(*session_id)),
                    Some(PreparedWork::Compaction(PreparedCompaction {
                        session_id: *session_id,
                        config,
                        history,
                        command_id,
                        payload_hash: payload_hash.clone(),
                    })),
                ))
            }
            CommandPayload::SetGoal {
                session_id,
                objective,
            } => {
                self.require_session(inner, envelope, *session_id)?;
                // Validate the objective before looking at the goal, the way the
                // desktop's goal store does: a malformed command is refused for
                // its own shape even when a goal exists to conflict with.
                let objective = Self::goal_objective(objective)?;
                // The desktop's create rule: an unfinished goal must be edited,
                // paused, resumed, blocked or cleared before another takes its
                // place. A completed goal is work that is over, so a fresh one
                // replaces it with a fresh identity and round count.
                if let Some(current) = Self::current_goal(inner, *session_id)
                    && current.state != GoalState::Completed
                {
                    return Err(Self::refuse(
                        RejectionCode::Conflict,
                        format!(
                            "session already has a goal in state {}; use /goal edit, pause, resume or clear",
                            goal_state_label(current.state)
                        ),
                    ));
                }
                self.commit_goal(
                    inner,
                    *session_id,
                    Some(SessionGoalView::active(objective)),
                    command_id,
                    payload_hash,
                )
            }
            CommandPayload::EditGoal {
                session_id,
                objective,
            } => {
                self.require_session(inner, envelope, *session_id)?;
                let objective = Self::goal_objective(objective)?;
                let Some(current) = Self::current_goal(inner, *session_id) else {
                    return Err(Self::refuse(
                        RejectionCode::NotFound,
                        "session has no goal to edit",
                    ));
                };
                // Editing keeps the phase and the rounds the goal already
                // spent: the operator corrected the words, not the work. A
                // completed goal is replaced instead, so the fresh goal starts
                // with the whole cap.
                let goal = if current.state == GoalState::Completed {
                    SessionGoalView::active(objective)
                } else {
                    SessionGoalView {
                        objective,
                        ..current
                    }
                };
                self.commit_goal(inner, *session_id, Some(goal), command_id, payload_hash)
            }
            CommandPayload::PauseGoal { session_id } => {
                self.require_session(inner, envelope, *session_id)?;
                let Some(goal) = Self::current_goal(inner, *session_id) else {
                    return Err(Self::refuse(
                        RejectionCode::NotFound,
                        "session has no goal to pause",
                    ));
                };
                if goal.state != GoalState::Active {
                    return Err(Self::refuse(
                        RejectionCode::Conflict,
                        format!(
                            "goal is {} and cannot be paused",
                            goal_state_label(goal.state)
                        ),
                    ));
                }
                let goal = SessionGoalView {
                    state: GoalState::Paused,
                    ..goal
                };
                self.commit_goal(inner, *session_id, Some(goal), command_id, payload_hash)
            }
            CommandPayload::ResumeGoal { session_id } => {
                self.require_session(inner, envelope, *session_id)?;
                let Some(goal) = Self::current_goal(inner, *session_id) else {
                    return Err(Self::refuse(
                        RejectionCode::NotFound,
                        "session has no goal to resume",
                    ));
                };
                if goal.state == GoalState::Active {
                    return Err(Self::refuse(
                        RejectionCode::Conflict,
                        "goal is already active",
                    ));
                }
                if goal.state == GoalState::Completed {
                    return Err(Self::refuse(
                        RejectionCode::Conflict,
                        "goal is completed; set a new one with /goal <objective>",
                    ));
                }
                // A resumable goal still needs cap left: resuming an exhausted
                // goal would only spend a round the Host refuses to count.
                if goal.rounds >= goal.max_rounds {
                    return Err(Self::refuse(
                        RejectionCode::Conflict,
                        format!("goal round cap {} is spent", goal.max_rounds),
                    ));
                }
                let goal = SessionGoalView {
                    state: GoalState::Active,
                    blocked_reason: None,
                    ..goal
                };
                self.commit_goal(inner, *session_id, Some(goal), command_id, payload_hash)
            }
            CommandPayload::ClearGoal { session_id } => {
                self.require_session(inner, envelope, *session_id)?;
                if Self::current_goal(inner, *session_id).is_none() {
                    return Err(Self::refuse(
                        RejectionCode::NotFound,
                        "session has no goal to clear",
                    ));
                }
                self.commit_goal(inner, *session_id, None, command_id, payload_hash)
            }
            CommandPayload::AdvanceGoal { session_id } => {
                self.require_session(inner, envelope, *session_id)?;
                let Some(goal) = Self::current_goal(inner, *session_id) else {
                    return Err(Self::refuse(
                        RejectionCode::NotFound,
                        "session has no goal to advance",
                    ));
                };
                // Only an open goal takes a round. A paused or settled one is
                // the reader's to move - the client offers resume or a fresh
                // goal - so this command never revives it behind their back.
                if !goal.state.is_open() {
                    return Err(Self::refuse(
                        RejectionCode::Conflict,
                        format!(
                            "goal is {} and cannot advance",
                            goal_state_label(goal.state)
                        ),
                    ));
                }
                // The cap edge is the window's driver's: an armed goal with no
                // rounds left is BLOCKED with the stable code instead of being
                // left active and silently stalled.
                if goal.rounds >= goal.max_rounds {
                    let blocked = SessionGoalView {
                        state: GoalState::Blocked,
                        blocked_reason: Some(format!(
                            "round-limit: the goal round cap {} is spent",
                            goal.max_rounds
                        )),
                        ..goal
                    };
                    return self.commit_goal(
                        inner,
                        *session_id,
                        Some(blocked),
                        command_id,
                        payload_hash,
                    );
                }
                let id = session_id.to_string();
                // What the round reads is the transcript as it stands: the
                // answer row the round opens is the turn's own, so the model is
                // never handed its own empty placeholder as history.
                let Some(stored) = inner.repo.snapshot_of(&id) else {
                    return Err(Self::refuse(
                        RejectionCode::NotFound,
                        "session is not in the workspace store",
                    ));
                };
                let transcript = crate::runtime::transcript::request_transcript(&stored);
                let history = transcript
                    .iter()
                    .map(|message| HistoryMessage {
                        role: match message.role {
                            crate::model::Role::User => MessageRole::User,
                            crate::model::Role::Assistant => MessageRole::Assistant,
                        },
                        text: message.text.clone(),
                    })
                    .collect();
                let config = inner
                    .projections
                    .session(*session_id)
                    .map(|session| session.config.clone())
                    .unwrap_or_default();
                // The window writes this same lock file. A round cannot run
                // beside a turn somebody already started in this chat.
                let Some(turn_lock) = inner.repo.try_turn_lock(&id) else {
                    return Err(Self::refuse(
                        RejectionCode::Conflict,
                        "session is running a turn in the other interface",
                    ));
                };
                let (store_row, goal) = match inner.repo.begin_goal_round(&id) {
                    Ok(opened) => opened,
                    Err(error) => {
                        return Err(Self::refuse(RejectionCode::Internal, error.to_string()));
                    }
                };
                let text =
                    crate::state::goal_round_input(&goal.objective, goal.rounds, goal.max_rounds);
                let message_id = MessageId::new();
                let execution_id = ExecutionId::new();
                let draft = EventDraft::new(EventPayload::TurnRequested {
                    message_id,
                    // The round's instruction is the model's input, not a
                    // reader's message: it is not in the transcript, and it is
                    // not carried here either, so a client that ignores
                    // `goal_round` still cannot draw it as somebody typing.
                    text: String::new(),
                    images: Vec::new(),
                    goal_round: true,
                    command_id,
                    payload_hash: payload_hash.clone(),
                })
                .session(*session_id)
                .execution(execution_id)
                .caused_by(command_id);
                self.append_and_apply(inner, draft)
                    .map_err(|error| self.journal_rejection(inner, &error))?;
                inner.executions.insert(
                    execution_id,
                    ExecutionRecord {
                        session_id: *session_id,
                        message_id,
                        status: ExecutionStatus::Queued,
                        handle: None,
                        steer: SteerHandle::default(),
                    },
                );
                inner.turn_locks.insert(*session_id, turn_lock);
                inner.goal_rounds.insert(execution_id);
                Ok((
                    Self::accepted(command_id, OperationId::new(execution_id)),
                    Some(PreparedWork::Turn(PreparedTurn {
                        execution_id,
                        session_id: *session_id,
                        text,
                        images: Vec::new(),
                        history,
                        transcript,
                        config,
                        store_row: Some(store_row),
                        goal: Some(goal),
                    })),
                ))
            }
            CommandPayload::SetFeedback { session_id, text } => {
                self.require_session(inner, envelope, *session_id)?;
                let note = Self::feedback_note(text)?;
                let stored_note = note.clone();
                let draft = EventDraft::new(EventPayload::FeedbackChanged {
                    feedback: note,
                    command_id,
                    payload_hash: payload_hash.clone(),
                })
                .session(*session_id)
                .caused_by(command_id);
                self.append_and_apply(inner, draft)
                    .map_err(|error| self.journal_rejection(inner, &error))?;
                inner
                    .repo
                    .set_feedback(&session_id.to_string(), stored_note.as_deref());
                Ok((
                    Self::accepted(command_id, OperationId::new(*session_id)),
                    None,
                ))
            }
            // Parking and restoring are the same fact with one field flipped:
            // one helper owns the requirement (a known session, not already in
            // the state asked for, no turn in flight) so the two directions
            // cannot drift apart.
            CommandPayload::TrashSession { session_id } => {
                self.park(inner, envelope, command_id, payload_hash, *session_id, true)?;
                Ok((
                    Self::accepted(command_id, OperationId::new(session_id)),
                    None,
                ))
            }
            CommandPayload::RestoreSession { session_id } => {
                self.park(
                    inner,
                    envelope,
                    command_id,
                    payload_hash,
                    *session_id,
                    false,
                )?;
                Ok((
                    Self::accepted(command_id, OperationId::new(session_id)),
                    None,
                ))
            }
            CommandPayload::PurgeSession { session_id } => {
                self.require_session(inner, envelope, *session_id)?;
                let Some(session) = inner.projections.session(*session_id) else {
                    return Err(Self::refuse(
                        RejectionCode::NotFound,
                        format!("session {session_id} does not exist"),
                    ));
                };
                if !session.trashed {
                    return Err(Self::refuse(
                        RejectionCode::InvalidRequest,
                        "purge only drops a session that is in the bin",
                    ));
                }
                if session
                    .executions
                    .iter()
                    .any(|execution| is_live(execution.status))
                {
                    return Err(Self::refuse(
                        RejectionCode::InvalidRequest,
                        "session has a turn in flight; purge it after it settles",
                    ));
                }
                let draft = EventDraft::new(EventPayload::SessionPurged {
                    command_id,
                    payload_hash: payload_hash.clone(),
                })
                .session(*session_id)
                .caused_by(command_id);
                self.append_and_apply(inner, draft)
                    .map_err(|error| self.journal_rejection(inner, &error))?;
                // Purging is the one irreversible fact. The bin entry holds the
                // only copy of the document and its transcript, so it has to go
                // too - on the desktop's own purge path, not a local unlink.
                if !inner.repo.purge_by_id(&session_id.to_string()) {
                    log::warn!("session {session_id}: no bin entry to purge");
                }
                Ok((
                    Self::accepted(command_id, OperationId::new(session_id)),
                    None,
                ))
            }
            CommandPayload::PinSession { session_id, pinned } => {
                self.pin(
                    inner,
                    envelope,
                    command_id,
                    payload_hash,
                    *session_id,
                    *pinned,
                )?;
                Ok((
                    Self::accepted(command_id, OperationId::new(session_id)),
                    None,
                ))
            }
            CommandPayload::ArchiveSession {
                session_id,
                archived,
            } => {
                self.archive(
                    inner,
                    envelope,
                    command_id,
                    payload_hash,
                    *session_id,
                    *archived,
                )?;
                Ok((
                    Self::accepted(command_id, OperationId::new(session_id)),
                    None,
                ))
            }
            CommandPayload::UpdateSettings { edits } => {
                // Settings belong to the workspace, not to a chat: a client that
                // names a session here is asking to configure one thing with a
                // field that belongs to another. Refusing says so instead of
                // quietly editing every session of this workspace.
                if envelope.target.session_id.is_some() {
                    return Err(Self::refuse(
                        RejectionCode::InvalidRequest,
                        "UpdateSettings targets the workspace; it takes no session",
                    ));
                }
                // The executor owns the documents a turn reads, so it owns the
                // write: a value this Host persisted but could not apply would
                // make the next turn disagree with the pane that wrote it.
                match self.executor.update_settings(edits) {
                    Ok(_report) => {
                        // A settings write can change the workspace permission
                        // (the window's own form does), so every projection is
                        // refreshed from the resolution the next turn uses.
                        let permission = self.executor.default_config().permission;
                        inner.projections.set_permission(&permission);
                        Ok((
                            Self::accepted(command_id, OperationId::new("settings")),
                            None,
                        ))
                    }
                    Err(message) => Err(Self::refuse(RejectionCode::InvalidRequest, message)),
                }
            }
        }
    }

    /// Park one session in the bin (`trashed`) or take it back out.
    ///
    /// A session with a turn in flight is refused in both directions: parking
    /// it would hide a running approval behind an overlay every client treats
    /// as history, and restoring it would put a chat the reader cannot act on
    /// back in the list.
    fn park(
        &self,
        inner: &mut Inner,
        envelope: &CommandEnvelope,
        command_id: CommandId,
        payload_hash: &PayloadHash,
        session_id: SessionId,
        trashed: bool,
    ) -> Result<(), Rejection> {
        self.require_session(inner, envelope, session_id)?;
        let Some(session) = inner.projections.session(session_id) else {
            return Err(Self::refuse(
                RejectionCode::NotFound,
                format!("session {session_id} does not exist"),
            ));
        };
        if session.trashed == trashed {
            return Err(Self::refuse(
                RejectionCode::InvalidRequest,
                if trashed {
                    "session is already in the bin"
                } else {
                    "session is not in the bin"
                },
            ));
        }
        if session
            .executions
            .iter()
            .any(|execution| is_live(execution.status))
        {
            return Err(Self::refuse(
                RejectionCode::InvalidRequest,
                "session has a turn in flight; settle it first",
            ));
        }
        let draft = EventDraft::new(EventPayload::SessionTrashChanged {
            trashed,
            command_id,
            payload_hash: payload_hash.clone(),
        })
        .session(session_id)
        .caused_by(command_id);
        self.append_and_apply(inner, draft)
            .map_err(|error| self.journal_rejection(inner, &error))?;
        // The journal says which list the chat is in; the store says where the
        // chat IS. Parking moves the document and its transcript pages into the
        // desktop's bin, so the window's bin and the terminal's are one bin.
        let id = session_id.to_string();
        if trashed {
            if inner.repo.session(&id).is_none()
                && let Some(projection) = inner.projections.session(session_id).cloned()
            {
                let session = session_from_projection(&projection, inner.repo.workspace());
                let _ = inner.repo.adopt(session);
            }
            if let Err(error) = inner.repo.park(&id) {
                log::warn!("session {session_id}: could not be parked in the bin: {error}");
            }
        } else if let Err(error) = inner.repo.restore_by_id(&id) {
            // A journal-only bin entry (a Host that predates the shared store)
            // has no files to move back; the document is rebuilt from the fold.
            log::warn!("session {session_id}: no bin entry to restore: {error}");
            if let Some(projection) = inner.projections.session(session_id).cloned() {
                let session = session_from_projection(&projection, inner.repo.workspace());
                let _ = inner.repo.adopt(session);
            }
        }
        Ok(())
    }

    fn require_session(
        &self,
        inner: &Inner,
        envelope: &CommandEnvelope,
        session_id: SessionId,
    ) -> Result<(), Rejection> {
        if envelope.target.session_id != Some(session_id) {
            return Err(Self::refuse(
                RejectionCode::InvalidRequest,
                "target.session_id must name the session the payload acts on",
            ));
        }
        let Some(session) = inner.projections.session(session_id) else {
            return Err(Self::refuse(
                RejectionCode::NotFound,
                format!("session {session_id} does not exist"),
            ));
        };
        if let Some(expected) = envelope.expected_version
            && expected != session.version
        {
            return Err(Self::refuse(
                RejectionCode::Conflict,
                format!(
                    "session {session_id} moved from version {expected} to {}",
                    session.version
                ),
            ));
        }
        Ok(())
    }

    /// Pin one session (`pinned`) or unpin it.
    ///
    /// A turn in flight is allowed in both directions: the flag only decides
    /// where the row sorts, and the desktop's star works on a streaming chat,
    /// so refusing here would be a second rule about the same click.
    fn pin(
        &self,
        inner: &mut Inner,
        envelope: &CommandEnvelope,
        command_id: CommandId,
        payload_hash: &PayloadHash,
        session_id: SessionId,
        pinned: bool,
    ) -> Result<(), Rejection> {
        self.require_session(inner, envelope, session_id)?;
        let Some(session) = inner.projections.session(session_id) else {
            return Err(Self::refuse(
                RejectionCode::NotFound,
                format!("session {session_id} does not exist"),
            ));
        };
        if session.pinned == pinned {
            return Err(Self::refuse(
                RejectionCode::InvalidRequest,
                if pinned {
                    "session is already pinned"
                } else {
                    "session is not pinned"
                },
            ));
        }
        let draft = EventDraft::new(EventPayload::SessionPinChanged {
            pinned,
            command_id,
            payload_hash: payload_hash.clone(),
        })
        .session(session_id)
        .caused_by(command_id);
        self.append_and_apply(inner, draft)
            .map_err(|error| self.journal_rejection(inner, &error))?;
        // The star is a property of the chat document: the window's sort reads
        // the file, not this journal.
        inner.repo.set_pinned(&session_id.to_string(), pinned);
        Ok(())
    }

    /// Archive one session (`archived`) or return it to the list.
    ///
    /// A session with a turn in flight is refused in both directions, for the
    /// reason parking refuses one: a chat hidden from the list must not be
    /// hiding a live approval, and returning one would put a chat the reader
    /// cannot act on back in the list.
    fn archive(
        &self,
        inner: &mut Inner,
        envelope: &CommandEnvelope,
        command_id: CommandId,
        payload_hash: &PayloadHash,
        session_id: SessionId,
        archived: bool,
    ) -> Result<(), Rejection> {
        self.require_session(inner, envelope, session_id)?;
        let Some(session) = inner.projections.session(session_id) else {
            return Err(Self::refuse(
                RejectionCode::NotFound,
                format!("session {session_id} does not exist"),
            ));
        };
        if session.archived == archived {
            return Err(Self::refuse(
                RejectionCode::InvalidRequest,
                if archived {
                    "session is already archived"
                } else {
                    "session is not archived"
                },
            ));
        }
        if session
            .executions
            .iter()
            .any(|execution| is_live(execution.status))
        {
            return Err(Self::refuse(
                RejectionCode::InvalidRequest,
                "session has a turn in flight; settle it first",
            ));
        }
        let draft = EventDraft::new(EventPayload::SessionArchivedChanged {
            archived,
            command_id,
            payload_hash: payload_hash.clone(),
        })
        .session(session_id)
        .caused_by(command_id);
        self.append_and_apply(inner, draft)
            .map_err(|error| self.journal_rejection(inner, &error))?;
        // The Archived filter is the chat document's own timestamp in the
        // window, so the document is what is written here.
        inner.repo.set_archived(&session_id.to_string(), archived);
        Ok(())
    }

    /// Cancel one live execution: pending approvals first, then the execution
    /// fact, then the task itself. The durable facts land before the abort so a
    /// crash cannot leave an unclassified duplicate side effect.
    fn cancel_execution(
        &self,
        inner: &mut Inner,
        execution_id: ExecutionId,
        session_id: &SessionId,
        command_id: CommandId,
        payload_hash: &PayloadHash,
    ) -> Result<(), Rejection> {
        let pending: Vec<(ApprovalId, ActionDigest)> = inner
            .approvals
            .iter()
            .filter(|(_, record)| record.execution_id == execution_id && record.decided.is_none())
            .map(|(id, record)| (*id, record.action_digest.clone()))
            .collect();
        for (approval_id, digest) in pending {
            let draft = EventDraft::new(EventPayload::ApprovalDecided {
                approval_id,
                decision: ApprovalDecision::Cancelled,
                action_digest: digest,
                command_id: None,
            })
            .session(*session_id)
            .execution(execution_id);
            self.append_and_apply(inner, draft)
                .map_err(|error| self.journal_rejection(inner, &error))?;
            if let Some(record) = inner.approvals.get_mut(&approval_id) {
                record.decided = Some(ApprovalDecision::Cancelled);
                if let Some(waiter) = record.waiter.take() {
                    let _ = waiter.send(ApprovalDecision::Cancelled);
                }
            }
        }
        let draft = EventDraft::new(EventPayload::ExecutionCancelled {
            command_id,
            payload_hash: payload_hash.clone(),
        })
        .session(*session_id)
        .execution(execution_id)
        .caused_by(command_id);
        self.append_and_apply(inner, draft)
            .map_err(|error| self.journal_rejection(inner, &error))?;
        if let Some(record) = inner.executions.get_mut(&execution_id) {
            record.status = ExecutionStatus::Cancelled;
            if let Some(handle) = record.handle.take() {
                handle.abort();
            }
        }
        // The stored answer row closes too: a cancelled turn is a stopped row
        // in the transcript both interfaces read, not a row still streaming.
        if let Some(row) = inner.turn_rows.remove(&execution_id) {
            // What the executor had already streamed belongs to the answer: a
            // stop closes the row, it does not erase it.
            let streamed = inner.live_text.remove(&execution_id).unwrap_or_default();
            let thought = inner
                .live_reasoning
                .remove(&execution_id)
                .unwrap_or_default();
            inner.repo.cancel_turn(
                &row.session_id.to_string(),
                row.row,
                (!streamed.trim().is_empty()).then_some(streamed.as_str()),
                (!thought.trim().is_empty()).then_some(thought.as_str()),
            );
        }
        inner.turn_locks.remove(session_id);
        Ok(())
    }

    /// Put one message into a live turn's next-step inbox.
    ///
    /// The Host mints the ticket and keeps the text until the turn reports it
    /// taken or handed back: the ticket is what lets a progress fact name the
    /// message without repeating it on the wire.
    fn steer_execution(
        &self,
        inner: &mut Inner,
        session_id: Option<SessionId>,
        execution_id: ExecutionId,
        text: &str,
    ) -> Result<(), Rejection> {
        let Some(session_id) = session_id else {
            return Err(Self::refuse(
                RejectionCode::InvalidRequest,
                "steer must name a session",
            ));
        };
        if text.trim().is_empty() {
            return Err(Self::refuse(
                RejectionCode::InvalidRequest,
                "steered message is empty",
            ));
        }
        let Some(record) = inner.executions.get(&execution_id) else {
            return Err(Self::refuse(
                RejectionCode::NotFound,
                "no such execution to steer",
            ));
        };
        if record.session_id != session_id {
            return Err(Self::refuse(
                RejectionCode::Conflict,
                "execution belongs to another session",
            ));
        }
        if !is_live(record.status) {
            return Err(Self::refuse(
                RejectionCode::Conflict,
                "the turn has ended; /queue keeps the message for the next turn",
            ));
        }
        let steer = record.steer.clone();
        let ticket = inner.next_steer_ticket;
        inner.next_steer_ticket = ticket.saturating_add(1);
        match steer.steer(text.to_string(), ticket) {
            Ok(()) => {
                inner.pending_steers.insert(
                    ticket,
                    PendingSteer {
                        execution_id,
                        session_id,
                        text: text.to_string(),
                    },
                );
                Ok(())
            }
            Err(SteerRefusal::NotRunning) => Err(Self::refuse(
                RejectionCode::Conflict,
                "the turn is still starting; /queue keeps the message",
            )),
            Err(SteerRefusal::Full) => Err(Self::refuse(
                RejectionCode::Conflict,
                "the running turn's inbox is full; it will take the messages it holds first",
            )),
        }
    }

    fn control(&self, ctx: &ConnectionContext, envelope: ControlEnvelope) -> CommandOutcome {
        let payload_hash = PayloadHash::of(&envelope.payload);
        let mut inner = self.lock();
        let command_id = envelope.command_id;
        if let Err(rejection) = Self::check_phase(&inner) {
            return Self::rejected(command_id, rejection);
        }
        if let Some(entry) = inner.ledger.get(&command_id) {
            return if entry.payload_hash == payload_hash {
                entry.outcome.clone()
            } else {
                Self::rejected(
                    command_id,
                    Self::refuse(
                        RejectionCode::Conflict,
                        "command_id was already used with a different payload",
                    ),
                )
            };
        }
        let access = match &envelope.payload {
            ControlPayload::DecideApproval { .. } => Access::Approve,
            ControlPayload::Steer { .. } => Access::Mutate,
            // Stopping a process a turn started is a runtime mutation, the
            // same class as steering a turn: it changes work this Host is
            // already doing and grants no new authority.
            ControlPayload::KillJob { .. } => Access::Mutate,
            ControlPayload::Shutdown { .. } => Access::Shutdown,
        };
        if let Err(rejection) =
            self.authorize(ctx, envelope.client_instance_id, &envelope.target, access)
        {
            return Self::rejected(command_id, rejection);
        }
        let outcome = match &envelope.payload {
            ControlPayload::DecideApproval {
                approval_id,
                decision,
                action_digest,
                note,
            } => match self.decide_approval(
                &mut inner,
                command_id,
                *approval_id,
                *decision,
                action_digest,
                note.as_deref(),
                &ctx.principal.view,
                envelope.expected_version,
            ) {
                Ok(outcome) => outcome,
                Err(rejection) => Self::rejected(command_id, rejection),
            },
            ControlPayload::Steer { execution_id, text } => match self.steer_execution(
                &mut inner,
                envelope.target.session_id,
                *execution_id,
                text,
            ) {
                Ok(()) => Self::accepted(command_id, OperationId::new(execution_id)),
                Err(rejection) => Self::rejected(command_id, rejection),
            },
            ControlPayload::KillJob { job_id } => match self.executor.kill_job(job_id) {
                Ok(()) => {
                    let session = envelope
                        .target
                        .session_id
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| String::from("the Host's whole roster"));
                    self.audit.try_record(&AuditRecord::new(
                        ctx.principal.view.id.clone(),
                        "job_kill",
                        self.workspace_id,
                        "allowed",
                        format!(
                            "background job {job_id} stopped by {} in conversation {session}",
                            ctx.principal.view.display
                        ),
                    ));
                    Self::accepted(command_id, OperationId::new(job_id.clone()))
                }
                // A kill that reached no process is a conflict, not a
                // malformed command: the id was well formed and the job it
                // names is gone or already settled.
                Err(error) => {
                    Self::rejected(command_id, Self::refuse(RejectionCode::Conflict, error))
                }
            },
            ControlPayload::Shutdown { mode } => {
                let operation = OperationId::new("host");
                if inner.phase == HostPhase::Ready {
                    let draft = EventDraft::new(EventPayload::HostDraining { mode: *mode })
                        .caused_by(command_id);
                    match self.append_and_apply(&mut inner, draft) {
                        Ok(_) => {
                            inner.phase = HostPhase::Draining;
                            let _ = self.phase_tx.send_replace(HostPhase::Draining);
                            self.audit.try_record(&AuditRecord::new(
                                ctx.principal.view.id.clone(),
                                "host_shutdown",
                                self.workspace_id,
                                "allowed",
                                format!(
                                    "{mode:?} shutdown requested by {}",
                                    ctx.principal.view.display
                                ),
                            ));
                            Self::accepted(command_id, operation)
                        }
                        Err(error) => {
                            Self::rejected(command_id, self.journal_rejection(&mut inner, &error))
                        }
                    }
                } else {
                    // Already draining or stopped: the intent is satisfied.
                    Self::accepted(command_id, operation)
                }
            }
        };
        Self::record_ledger(&mut inner, command_id, &payload_hash, &outcome);
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_approval(
        &self,
        inner: &mut Inner,
        command_id: CommandId,
        approval_id: ApprovalId,
        verdict: crate::runtime::contract::ApprovalVerdict,
        action_digest: &ActionDigest,
        note: Option<&str>,
        principal: &PrincipalView,
        expected_version: Option<u64>,
    ) -> Result<CommandOutcome, Rejection> {
        let Some((session_id, _execution_id, recorded_digest, expires_at, decided)) =
            inner.approvals.get(&approval_id).map(|record| {
                (
                    record.session_id,
                    record.execution_id,
                    record.action_digest.clone(),
                    record.expires_at,
                    record.decided,
                )
            })
        else {
            return Err(Self::refuse(
                RejectionCode::NotFound,
                format!("approval {approval_id} does not exist"),
            ));
        };
        if let Some(decided) = decided {
            return Err(Self::refuse(
                RejectionCode::ApprovalAlreadyDecided,
                format!("approval {approval_id} was already decided: {decided:?}"),
            ));
        }
        if let Some(expected) = expected_version
            && inner
                .projections
                .session(session_id)
                .is_some_and(|session| session.version != expected)
        {
            return Err(Self::refuse(
                RejectionCode::Conflict,
                "session version moved since the operator read the approval",
            ));
        }
        // The digest binds the decision to this approval, this action, this
        // scope and this deadline. A client cannot approve something else.
        if action_digest != &recorded_digest {
            self.audit.try_record(
                &AuditRecord::new(
                    principal.id.clone(),
                    "approval_decision",
                    self.workspace_id,
                    "denied",
                    format!("digest mismatch for approval {approval_id}"),
                )
                .session(session_id),
            );
            return Err(Self::refuse(
                RejectionCode::ApprovalDigestMismatch,
                "action_digest does not match the pending approval",
            ));
        }
        if Utc::now() >= expires_at {
            self.settle_approval(inner, approval_id, ApprovalDecision::Expired, None)?;
            return Err(Self::refuse(
                RejectionCode::ApprovalExpired,
                "approval expired before a decision",
            ));
        }
        let decision = match verdict {
            crate::runtime::contract::ApprovalVerdict::Approve => ApprovalDecision::Approved,
            crate::runtime::contract::ApprovalVerdict::Reject => ApprovalDecision::Rejected,
        };
        self.settle_approval(inner, approval_id, decision, Some(command_id))?;
        let detail = match note {
            Some(note) => format!("{:?} by {}: {note}", decision, principal.display),
            None => format!("{:?} by {}", decision, principal.display),
        };
        self.audit.try_record(
            &AuditRecord::new(
                principal.id.clone(),
                "approval_decision",
                self.workspace_id,
                "allowed",
                detail,
            )
            .session(session_id),
        );
        Ok(Self::accepted(command_id, OperationId::new(approval_id)))
    }

    /// Commit one approval decision and wake the waiting executor.
    fn settle_approval(
        &self,
        inner: &mut Inner,
        approval_id: ApprovalId,
        decision: ApprovalDecision,
        command_id: Option<CommandId>,
    ) -> Result<(), Rejection> {
        let Some((session_id, execution_id, action_digest)) =
            inner.approvals.get(&approval_id).map(|record| {
                (
                    record.session_id,
                    record.execution_id,
                    record.action_digest.clone(),
                )
            })
        else {
            return Err(Self::refuse(
                RejectionCode::NotFound,
                format!("approval {approval_id} does not exist"),
            ));
        };
        let draft = EventDraft::new(EventPayload::ApprovalDecided {
            approval_id,
            decision,
            action_digest: action_digest.clone(),
            command_id,
        })
        .session(session_id)
        .execution(execution_id);
        let draft = match command_id {
            Some(command_id) => draft.caused_by(command_id),
            None => draft,
        };
        self.append_and_apply(inner, draft)
            .map_err(|error| self.journal_rejection(inner, &error))?;
        if let Some(record) = inner.approvals.get_mut(&approval_id) {
            record.decided = Some(decision);
            if let Some(waiter) = record.waiter.take() {
                let _ = waiter.send(decision);
            }
        }
        if let Some(record) = inner.executions.get_mut(&execution_id)
            && record.status == ExecutionStatus::WaitingApproval
        {
            record.status = ExecutionStatus::Running;
        }
        Ok(())
    }

    fn spawn_work(self: &Arc<Self>, work: PreparedWork) {
        match work {
            PreparedWork::Turn(turn) => self.spawn_turn(turn),
            PreparedWork::Compaction(compaction) => self.spawn_compaction(compaction),
        }
    }

    /// Fold one accepted session's history through the executor, then commit
    /// the checkpoint as a durable fact.
    ///
    /// The model call runs off the request path, so a slow summarizer never
    /// holds the lock the Host serves every other request with.
    fn spawn_compaction(self: &Arc<Self>, work: PreparedCompaction) {
        let core = Arc::clone(self);
        let context = CompactContext {
            workspace_id: self.workspace_id,
            session_id: work.session_id,
            config: work.config,
            history: work.history,
        };
        tokio::spawn(async move {
            let outcome = core.executor.compact(context).await;
            core.finish_compaction(
                work.session_id,
                work.command_id,
                &work.payload_hash,
                outcome,
            );
        });
    }

    /// Commit one compaction result. A failed attempt journals its failure and
    /// leaves the transcript alone: the client sees why history did not move.
    fn finish_compaction(
        &self,
        session_id: SessionId,
        command_id: CommandId,
        payload_hash: &PayloadHash,
        outcome: Result<crate::runtime::executor::CompactionOutput, TurnError>,
    ) {
        let mut landed = None;
        let mut failure = None;
        let draft = match outcome {
            Ok(output) => {
                landed = Some((output.folded, output.summary.clone()));
                EventDraft::new(EventPayload::SessionCompacted {
                    summary: output.summary,
                    folded: output.folded,
                    command_id,
                    payload_hash: payload_hash.clone(),
                })
            }
            Err(error) => {
                failure = Some(error.message.clone());
                EventDraft::new(EventPayload::SessionCompactionFailed {
                    error: error.message,
                    command_id,
                    payload_hash: payload_hash.clone(),
                })
            }
        };
        let draft = draft.session(session_id).caused_by(command_id);
        let mut inner = self.lock();
        // A compaction that cannot be journaled is a storage failure, not a
        // property of the attempt: the Host fails closed like any other append
        // the journal refuses.
        match self.append_and_apply(&mut inner, draft) {
            Ok(_) => {
                // The checkpoint is part of the chat's own history: the
                // window's marker and the trajectory read the record from the
                // document, not from this journal.
                if let Some((folded, summary)) = landed {
                    let id = session_id.to_string();
                    inner.repo.record_compaction(&id, folded as usize, &summary);
                    // The marker the record installs replaces the command row,
                    // exactly as the window's land_manual_compaction does.
                    inner.repo.clear_compact_command(&id);
                }
                if let Some(message) = failure {
                    inner
                        .repo
                        .fail_compact_command(&session_id.to_string(), message);
                }
            }
            Err(error) => self.fail_closed(&mut inner, &error),
        }
    }

    fn spawn_turn(self: &Arc<Self>, turn: PreparedTurn) {
        // Tool facts are journaled by a pump, not by the executor: the
        // executor reports them, and the Host alone decides what a durable
        // fact is. An unbounded queue keeps a slow journal from stalling the
        // tool loop itself.
        let (progress_tx, progress_rx) = mpsc::unbounded_channel();
        let steer = SteerHandle::default();
        let context = TurnContext {
            workspace_id: self.workspace_id,
            session_id: turn.session_id,
            execution_id: turn.execution_id,
            text: turn.text,
            images: turn.images,
            history: turn.history,
            transcript: turn.transcript,
            config: turn.config,
            goal: turn.goal,
            approvals: ApprovalHandle::attached(ApprovalGate {
                core: Arc::clone(self),
                session_id: turn.session_id,
                execution_id: turn.execution_id,
            }),
            progress: ProgressHandle::attached(progress_tx),
            steer: steer.clone(),
        };
        let execution_id = turn.execution_id;
        let session_id = turn.session_id;
        let core = Arc::clone(self);
        // Queued -> Running under the same lock that owns the ledger, so a
        // cancel that lands before the task is polled still sees it live.
        let mut inner = self.lock();
        let Some(record) = inner.executions.get_mut(&execution_id) else {
            return;
        };
        if !is_live(record.status) {
            return;
        }
        record.status = ExecutionStatus::Running;
        record.steer = steer;
        if let Some(row) = turn.store_row {
            inner.turn_rows.insert(
                execution_id,
                TurnRow {
                    session_id: turn.session_id,
                    row,
                    flushed: std::time::Instant::now(),
                },
            );
        }
        let handle = tokio::spawn(async move {
            let pump = core.pump_progress(session_id, execution_id, progress_rx);
            let outcome = core.executor.execute(context).await;
            // Nothing can steer this turn any more, so its slot goes back now.
            // The slot is the agent's mailbox, the mailbox carries the steer
            // sink, and that sink holds a sender for this turn's progress
            // channel: while the record keeps the mailbox, the channel stays
            // open, the pump never finishes, and the turn sits at Running with
            // a complete answer on screen until the reader cancels it.
            if let Some(record) = core.lock().executions.get(&execution_id) {
                record.steer.detach();
            }
            // The executor dropped its progress handle when it answered, so
            // the pump drains and stops here. Waiting for it is what keeps a
            // tool result out of the journal after the turn's terminal fact.
            let _ = pump.await;
            core.finish_turn(execution_id, session_id, outcome);
        });
        if let Some(record) = inner.executions.get_mut(&execution_id) {
            record.handle = Some(handle);
        }
    }

    /// Journal one turn's tool facts until the executor stops reporting.
    ///
    /// The pump holds the same lock every mutation does, per fact, so a
    /// projection never sees a tool call the journal does not have. A turn
    /// that was cancelled or interrupted stops being live, and the pump exits:
    /// a terminal fact is never followed by tool traffic from that turn.
    fn pump_progress(
        self: &Arc<Self>,
        session_id: SessionId,
        execution_id: ExecutionId,
        mut receiver: mpsc::UnboundedReceiver<TurnProgress>,
    ) -> JoinHandle<()> {
        let core = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(progress) = receiver.recv().await {
                // A steered message becomes a durable user row at the step that
                // took it. It is handled before the generic progress mapping
                // because it also inserts the stored row and shifts the answer
                // row index the rest of the pump writes through.
                if let TurnProgress::SteerTaken { ticket } = &progress {
                    let mut inner = core.lock();
                    let Some(pending) = inner.pending_steers.remove(ticket) else {
                        continue;
                    };
                    if let Some(row) = inner.turn_rows.get(&pending.execution_id).copied() {
                        let id = row.session_id.to_string();
                        match inner.repo.insert_steer(&id, row.row, &pending.text) {
                            Ok(()) => {
                                if let Some(row) = inner.turn_rows.get_mut(&pending.execution_id) {
                                    row.row = row.row.saturating_add(1);
                                }
                            }
                            Err(error) => {
                                log::warn!(
                                    "session {session_id}: the steered row was not stored: {error}"
                                );
                            }
                        }
                    }
                    let draft = EventDraft::new(EventPayload::SteerTaken {
                        message_id: MessageId::new(),
                        text: pending.text,
                    })
                    .session(pending.session_id)
                    .execution(pending.execution_id)
                    .caused_by("executor");
                    if let Err(error) = core.append_and_apply(&mut inner, draft) {
                        core.fail_closed(&mut inner, &error);
                        break;
                    }
                    continue;
                }
                if let TurnProgress::SteerWithdrawn { ticket } = &progress {
                    let mut inner = core.lock();
                    let Some(pending) = inner.pending_steers.remove(ticket) else {
                        continue;
                    };
                    let draft =
                        EventDraft::new(EventPayload::SteerWithdrawn { text: pending.text })
                            .session(pending.session_id)
                            .execution(pending.execution_id)
                            .caused_by("executor");
                    if let Err(error) = core.append_and_apply(&mut inner, draft) {
                        core.fail_closed(&mut inner, &error);
                        break;
                    }
                    continue;
                }
                // A turn's request is assembled before its first token, and the
                // context it was given is a fact the moment it is known. The
                // store keeps it on the prompt row - a terminal reads its
                // transcript from the store - and the journal hands it to every
                // client watching, so the injected blocks appear while the turn
                // runs rather than when it settles.
                if let TurnProgress::ContextInjected { injections } = &progress {
                    let mut inner = core.lock();
                    let Some(record) = inner.executions.get(&execution_id) else {
                        break;
                    };
                    if !is_live(record.status) {
                        // A settled turn's injections ride its commit; this
                        // fact is stale, and a terminal fact is never followed
                        // by traffic from that turn.
                        break;
                    }
                    let message_id = record.message_id;
                    if let Some(row) = inner.turn_rows.get(&execution_id).copied() {
                        let id = row.session_id.to_string();
                        if let Err(error) = inner
                            .repo
                            .record_prompt_injections(&id, row.row, injections)
                        {
                            log::warn!(
                                "session {session_id}: the injected context was not stored: {error}"
                            );
                        }
                    }
                    let draft = EventDraft::new(EventPayload::ContextInjected {
                        message_id,
                        injections: injections
                            .iter()
                            .map(crate::runtime::session_repo::injection_view)
                            .collect(),
                    })
                    .session(session_id)
                    .execution(execution_id)
                    .caused_by("executor");
                    if let Err(error) = core.append_and_apply(&mut inner, draft) {
                        core.fail_closed(&mut inner, &error);
                        break;
                    }
                    continue;
                }
                let payload = match progress {
                    TurnProgress::ToolCallStarted {
                        step,
                        tool,
                        summary,
                        args,
                    } => EventPayload::ToolCallStarted {
                        step,
                        tool,
                        summary,
                        args,
                    },
                    TurnProgress::ToolCallFinished {
                        step,
                        tool,
                        ok,
                        output,
                        duration_ms,
                    } => EventPayload::ToolCallFinished {
                        step,
                        tool,
                        ok,
                        output,
                        duration_ms,
                    },
                    // The plan is durable session state, so it is journalled
                    // like a tool call instead of broadcast as activity: a
                    // client that reconnects reads the same list.
                    // Handled above, before the generic mapping: it lands on the
                    // prompt row and is journaled while the turn runs.
                    TurnProgress::SteerTaken { .. }
                    | TurnProgress::SteerWithdrawn { .. }
                    | TurnProgress::ContextInjected { .. } => {
                        continue;
                    }
                    TurnProgress::PlanUpdated { items } => EventPayload::PlanUpdated {
                        plan: items
                            .into_iter()
                            .map(|item| PlanItemView {
                                text: item.text,
                                status: match item.status {
                                    agent::tools::plan::PlanStatus::Pending => {
                                        PlanItemStatus::Pending
                                    }
                                    agent::tools::plan::PlanStatus::InProgress => {
                                        PlanItemStatus::InProgress
                                    }
                                    agent::tools::plan::PlanStatus::Completed => {
                                        PlanItemStatus::Completed
                                    }
                                },
                            })
                            .collect(),
                    },
                    // A live answer is not a durable fact. It is broadcast
                    // to whoever is watching and never reaches the journal:
                    // the turn's commit carries the whole text.
                    TurnProgress::AssistantText { text } => {
                        let mut inner = core.lock();
                        if !inner
                            .executions
                            .get(&execution_id)
                            .is_some_and(|record| is_live(record.status))
                        {
                            break;
                        }
                        // Keep the words as they arrive. Activity is not
                        // durable, so without this copy a turn that is stopped
                        // before its commit leaves an empty answer row and the
                        // reply the reader already watched stream vanishes.
                        inner
                            .live_text
                            .entry(execution_id)
                            .or_default()
                            .push_str(&text);
                        drop(inner);
                        let _ = core.activity_tx.send(ActivityEvent {
                            session_id,
                            execution_id,
                            activity: ExecutionActivity::AssistantText { text },
                        });
                        continue;
                    }
                    // The same for the thinking that precedes the answer: a
                    // terminal draws it above the streamed text, and a turn
                    // stopped mid-thought keeps the trace it showed.
                    TurnProgress::AssistantReasoning { text } => {
                        let mut inner = core.lock();
                        if !inner
                            .executions
                            .get(&execution_id)
                            .is_some_and(|record| is_live(record.status))
                        {
                            break;
                        }
                        inner
                            .live_reasoning
                            .entry(execution_id)
                            .or_default()
                            .push_str(&text);
                        drop(inner);
                        let _ = core.activity_tx.send(ActivityEvent {
                            session_id,
                            execution_id,
                            activity: ExecutionActivity::AssistantReasoning { text },
                        });
                        continue;
                    }
                };
                let mut inner = core.lock();
                let Some(record) = inner.executions.get(&execution_id) else {
                    break;
                };
                if !is_live(record.status) {
                    break;
                }
                // The same tool fact lands on the stored answer row, so the
                // window's audit page and trajectory read the calls a terminal
                // turn made, and the flush puts them in the log while the turn
                // still runs: the row the log ends on is replaced in place, so
                // a long turn is durable without waiting for its end.
                if let Some(row) = inner.turn_rows.get(&execution_id).copied() {
                    let id = row.session_id.to_string();
                    let base = row.row.saturating_sub(1);
                    match &payload {
                        EventPayload::ToolCallStarted { tool, args, .. } => {
                            inner.repo.note_tool_call(
                                &id,
                                row.row,
                                tool,
                                args,
                                crate::runtime::clock::now_ms(),
                            );
                            inner.flush_running_turn(&execution_id, base);
                        }
                        EventPayload::ToolCallFinished {
                            tool,
                            output,
                            duration_ms,
                            ..
                        } => {
                            inner
                                .repo
                                .note_tool_result(&id, row.row, tool, output, *duration_ms);
                            inner.flush_running_turn(&execution_id, base);
                        }
                        EventPayload::PlanUpdated { plan } => {
                            inner.repo.set_plan(&id, plan);
                        }
                        _ => {}
                    }
                }
                let draft = EventDraft::new(payload)
                    .session(session_id)
                    .execution(execution_id)
                    .caused_by("executor");
                if let Err(error) = core.append_and_apply(&mut inner, draft) {
                    core.fail_closed(&mut inner, &error);
                    break;
                }
            }
        })
    }

    fn finish_turn(
        &self,
        execution_id: ExecutionId,
        session_id: SessionId,
        outcome: Result<TurnOutput, TurnError>,
    ) {
        host_trace(format!("settle {session_id} entered"));
        let mut inner = self.lock();
        let Some(record) = inner.executions.get(&execution_id) else {
            return;
        };
        if !is_live(record.status) {
            // Cancelled or interrupted already committed a terminal fact; the
            // late result must not append a second one.
            log::error!("session {session_id}: the turn settled after it was already terminal");
            return;
        }
        // What the stored answer row and the goal take, captured before the
        // outcome is moved into the event it journals.
        let goal_update = match &outcome {
            Ok(output) => output.goal.clone().zip(output.goal_fence.clone()),
            Err(_) => None,
        };
        let verify_command = match &outcome {
            Ok(output) => output.verify_command.clone(),
            Err(_) => None,
        };
        let verification_missing = match &outcome {
            Ok(output) => output.verification_missing.clone(),
            Err(_) => None,
        };
        let completed = match &outcome {
            Ok(output) => Some((
                output.text.clone(),
                output.usage,
                output.reasoning.clone(),
                output.parts.clone(),
                output.first_output,
                output.model.clone(),
            )),
            Err(_) => None,
        };
        let skills = match &outcome {
            Ok(output) => output.skills.clone(),
            Err(error) => error
                .partial
                .as_ref()
                .map(|partial| partial.skills.clone())
                .unwrap_or_default(),
        };
        let injections = match &outcome {
            Ok(output) => output.injections.clone(),
            Err(error) => error
                .partial
                .as_ref()
                .map(|partial| partial.injections.clone())
                .unwrap_or_default(),
        };
        let auto_compaction = match &outcome {
            Ok(output) => output.auto_compaction.clone(),
            Err(error) => error
                .partial
                .as_ref()
                .and_then(|partial| partial.auto_compaction.clone()),
        };
        let failed = match &outcome {
            Err(error) => Some(error.message.clone()),
            Ok(_) => None,
        };
        // Whether this round failed, read before the outcome is moved into the
        // fact it journals: a round that stopped is a round the loop must not
        // repeat.
        let round_failed = outcome.is_err();
        let partial = match &outcome {
            Err(error) => error.partial.clone(),
            Ok(_) => None,
        };
        let (status, draft) = match outcome {
            Ok(output) => (
                ExecutionStatus::Completed,
                EventDraft::new(EventPayload::TurnSucceeded {
                    message_id: MessageId::new(),
                    text: output.text,
                    usage: output.usage,
                    // The turn's thinking and the order it arrived in ride the
                    // commit for the same reason the injections do: the
                    // journal's projection is a terminal's first page, and a
                    // commit that carried only the text made one interface draw
                    // a turn that thought while the other drew a turn that did
                    // not.
                    reasoning: output.reasoning,
                    parts: output
                        .parts
                        .iter()
                        .map(crate::runtime::contract::MessagePart::from)
                        .collect(),
                    // What the request was given rides the commit: the
                    // journal's projection is what serves a terminal's
                    // first page, and the injected context is stored
                    // beside the answer it opened. The same preview cut a
                    // timeline page uses keeps a persona from bloating
                    // every turn's fact.
                    injections: injections
                        .iter()
                        .map(crate::runtime::session_repo::injection_view)
                        .collect(),
                }),
            ),
            Err(error) => (
                ExecutionStatus::Failed,
                EventDraft::new(EventPayload::TurnFailed {
                    error: error.message,
                }),
            ),
        };
        let draft = draft.session(session_id).execution(execution_id);
        match self.append_and_apply(&mut inner, draft) {
            Ok(_) => {
                host_trace(format!("settle {session_id} committed"));
                if let Some(record) = inner.executions.get_mut(&execution_id) {
                    record.status = status;
                    record.handle.take();
                }
                // Close the stored answer row: the transcript is what a later
                // turn replays and what the window shows, so a completed or
                // failed turn is written down whichever interface asked for it.
                let mut stored_ok = true;
                if let Some(row) = inner.turn_rows.remove(&execution_id) {
                    // The commit carries the whole answer, so the streamed copy
                    // has done its job.
                    inner.live_text.remove(&execution_id);
                    inner.live_reasoning.remove(&execution_id);
                    let id = row.session_id.to_string();
                    let written = match (completed, failed) {
                        (Some((text, usage, reasoning, parts, first_output, model)), _) => {
                            inner.repo.finish_turn(
                                &id,
                                row.row,
                                &text,
                                usage.as_ref(),
                                &reasoning,
                                &parts,
                                first_output,
                                &model,
                                &skills,
                                &injections,
                            )
                        }
                        (None, Some(error)) => {
                            if let Some(partial) = &partial {
                                let _ = inner.repo.finish_turn(
                                    &id,
                                    row.row,
                                    &partial.text,
                                    partial.usage.as_ref(),
                                    &partial.reasoning,
                                    &partial.parts,
                                    partial.first_output,
                                    &partial.model,
                                    &skills,
                                    &injections,
                                );
                            }
                            inner.repo.fail_turn(&id, row.row, &error)
                        }
                        (None, None) => Ok(()),
                    };
                    stored_ok = written.is_ok();
                    if let Err(error) = written {
                        log::warn!("session {session_id}: the turn was not stored: {error}");
                    }
                }
                // The goal tools wrote through a turn-local store. Apply the
                // transition they recorded onto the durable session, fenced by
                // the identity/revision the turn started under, then refresh
                // the projection a client reads.
                if let Some((mut goal, fence)) = goal_update {
                    // The window refuses a completion whose latest change has
                    // no later successful check. The Host applies the same
                    // gate over this round's stored tool facts, so a goal run
                    // in the terminal cannot settle on an unverified
                    // completion. Progress is keyed by the round's fence and
                    // mirrors the window's per-goal accumulator.
                    let id = session_id.to_string();
                    let tools = inner
                        .repo
                        .snapshot_of(&id)
                        .and_then(|session| {
                            session.messages.last().map(|message| message.tools.clone())
                        })
                        .unwrap_or_default();
                    let mut progress = inner
                        .repo
                        .goal_progress(&id)
                        .filter(|progress| {
                            progress.goal_id == fence.id && progress.revision == fence.revision
                        })
                        .unwrap_or_default();
                    if crate::runtime::goal_evidence::edits(&tools) {
                        progress.changed = true;
                        progress.verified = false;
                    }
                    if crate::runtime::goal_evidence::verified(&tools, verify_command.as_deref()) {
                        progress.verified = true;
                    }
                    progress.goal_id = fence.id.clone();
                    progress.revision = fence.revision;
                    inner.repo.save_goal_progress(&id, &progress);
                    let (changed, verified) = (progress.changed, progress.verified);
                    if goal.state == agent::goal::GoalState::Completed && !(changed && verified) {
                        goal.state = agent::goal::GoalState::Blocked;
                        goal.blocked_reason = verification_missing.as_deref().and_then(|message| {
                            agent::goal::BlockedReason::new("verification", message)
                        });
                    }
                    if inner.repo.settle_goal_from_turn(&id, &fence, &goal)
                        && let Some(session) = inner.repo.snapshot_of(&session_id.to_string())
                    {
                        let version = inner
                            .projections
                            .session(session_id)
                            .map_or(0, |projection| projection.version);
                        let permission = self.executor.default_config().permission;
                        let projection = inner.repo.project(&session, &permission, version);
                        inner.projections.install(projection);
                    }
                    inner.repo.clear_goal_progress(&id);
                }
                // A goal round that stopped says so durably: the loop belongs
                // to a client, so the goal's own phase is what ends it. A
                // failed round pauses the goal - resumable, and visible in the
                // phase a client draws - while a round that changed no file is
                // BLOCKED with the window's `no-progress` code, because
                // repeating a round that read the same files only pays for them
                // twice.
                if inner.goal_rounds.remove(&execution_id) {
                    let id = session_id.to_string();
                    let changed = stored_ok
                        && inner
                            .repo
                            .snapshot_of(&id)
                            .and_then(|session| {
                                session.messages.last().map(|message| message.tools.clone())
                            })
                            .is_some_and(|tools| crate::runtime::goal_evidence::edits(&tools));
                    let stopped = if round_failed {
                        inner.repo.pause_goal(&id)
                    } else if !changed {
                        inner
                            .repo
                            .block_goal(&id, "no-progress", "the goal round changed no file")
                    } else {
                        None
                    };
                    if let Some(goal) = stopped {
                        let draft = EventDraft::new(EventPayload::GoalChanged {
                            goal: Some(goal),
                            command_id: None,
                            payload_hash: None,
                        })
                        .session(session_id)
                        .execution(execution_id);
                        if let Err(error) = self.append_and_apply(&mut inner, draft) {
                            self.fail_closed(&mut inner, &error);
                        }
                    }
                }
                if let Some(auto) = auto_compaction {
                    let id = session_id.to_string();
                    inner.repo.record_automatic_compaction(
                        &id,
                        auto.folded,
                        auto.before_tokens,
                        &auto.summary,
                    );
                    let view = inner.repo.compaction_view(&id);
                    inner.projections.set_compaction(session_id, view);
                }
                // Audit is folded from the Store transcript, not journaled, so
                // copy the counters onto the journal-derived projection. A full
                // Store projection would drop the execution ids the journal
                // supplies.
                if let Some(session) = inner.repo.snapshot_of(&session_id.to_string()) {
                    inner.projections.set_audit(
                        session_id,
                        crate::runtime::contract::SessionAuditView {
                            turns: session.audit.turns,
                            calls: session.audit.calls,
                            ok: session.audit.ok,
                            failed: session.audit.failed,
                        },
                    );
                }
                // An executor error is a property of that turn, not of the
                // Host: the Host stays Ready and keeps serving sessions.
            }
            Err(error) => self.fail_closed(&mut inner, &error),
        }
        inner.turn_locks.remove(&session_id);
    }

    fn open_approval(
        self: &Arc<Self>,
        session_id: SessionId,
        execution_id: ExecutionId,
        request: ApprovalRequest,
    ) -> Result<OpenedApproval, Rejection> {
        let expires_at = Utc::now()
            + chrono::Duration::from_std(Duration::from_secs(request.expires_in_secs.max(1)))
                .unwrap_or(chrono::Duration::seconds(300));
        let approval_id = ApprovalId::new();
        let digest_input = ApprovalDigestInput {
            workspace_id: self.workspace_id,
            session_id,
            execution_id,
            approval_id,
            action: &request.action,
            scope: request.scope.as_deref(),
            capability: request.capability.as_deref(),
            requesting_agent: request.requesting_agent.as_deref(),
            risk: &request.risk,
            expires_at,
        };
        let action_digest = ActionDigest::of(&digest_input);
        let mut inner = self.lock();
        Self::check_phase(&inner)?;
        let Some(record) = inner.executions.get(&execution_id) else {
            return Err(Self::refuse(
                RejectionCode::ExecutionNotRunning,
                "execution is not running",
            ));
        };
        if !is_live(record.status) {
            return Err(Self::refuse(
                RejectionCode::ExecutionNotRunning,
                "execution is not running",
            ));
        }
        let draft = EventDraft::new(EventPayload::ApprovalRequested {
            approval_id,
            summary: request.summary.clone(),
            action: request.action.clone(),
            action_digest: action_digest.clone(),
            expires_at,
            scope: request.scope.clone(),
            capability: request.capability.clone(),
            requesting_agent: request.requesting_agent.clone(),
            risk: request.risk.clone(),
        })
        .session(session_id)
        .execution(execution_id)
        .caused_by(approval_id);
        self.append_and_apply(&mut inner, draft)
            .map_err(|error| self.journal_rejection(&mut inner, &error))?;
        if let Some(record) = inner.executions.get_mut(&execution_id) {
            record.status = ExecutionStatus::WaitingApproval;
        }
        let (waiter, wait) = oneshot::channel();
        inner.approvals.insert(
            approval_id,
            ApprovalRecord {
                session_id,
                execution_id,
                action_digest: action_digest.clone(),
                expires_at,
                decided: None,
                waiter: Some(waiter),
            },
        );
        // Expiry is a Host-owned deadline, not a polling loop in the client.
        let core = Arc::clone(self);
        let secs = (expires_at - Utc::now()).num_seconds().max(0) as u64;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            core.expire_approval(approval_id);
        });
        Ok(OpenedApproval {
            approval_id,
            action_digest,
            wait,
        })
    }

    fn expire_approval(&self, approval_id: ApprovalId) {
        let mut inner = self.lock();
        let Some(decided) = inner
            .approvals
            .get(&approval_id)
            .map(|record| (record.decided, record.expires_at))
        else {
            return;
        };
        if decided.0.is_some() || Utc::now() < decided.1 {
            return;
        }
        let _ = self.settle_approval(&mut inner, approval_id, ApprovalDecision::Expired, None);
    }

    fn begin_draining(&self, mode: ShutdownMode) {
        let mut inner = self.lock();
        if matches!(
            inner.phase,
            HostPhase::Draining | HostPhase::Stopped | HostPhase::Failed
        ) {
            return;
        }
        let draft = EventDraft::new(EventPayload::HostDraining { mode }).caused_by("host");
        if let Err(error) = self.append_and_apply(&mut inner, draft) {
            self.fail_closed(&mut inner, &error);
            return;
        }
        inner.phase = HostPhase::Draining;
        let _ = self.phase_tx.send_replace(HostPhase::Draining);
        // A draining Host serves nothing more, so its store timer stops here
        // rather than at the next interval it happens to reach.
        self.review_stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    async fn drain(&self) {
        if self.config.shutdown_grace.is_zero() {
            self.interrupt_in_flight("Host shutdown interrupted this execution");
        } else {
            let deadline = tokio::time::Instant::now() + self.config.shutdown_grace;
            loop {
                let active = {
                    let inner = self.lock();
                    inner
                        .executions
                        .values()
                        .filter(|record| is_live(record.status))
                        .count()
                };
                if active == 0 || tokio::time::Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            self.interrupt_in_flight(
                "Host drained after its in-flight grace; external side effects are unknown",
            );
        }
        self.journal.close_subscribers();
        let mut inner = self.lock();
        if inner.phase == HostPhase::Stopped {
            return;
        }
        let draft = EventDraft::new(EventPayload::HostStopped {
            phase: HostPhase::Stopped,
        })
        .caused_by("host");
        if let Err(error) = self.append_and_apply(&mut inner, draft) {
            self.fail_closed(&mut inner, &error);
            return;
        }
        inner.phase = HostPhase::Stopped;
        let _ = self.phase_tx.send_replace(HostPhase::Stopped);
        self.audit.try_record(&AuditRecord::new(
            "host",
            "host_stopped",
            self.workspace_id,
            "allowed",
            "durable state flushed",
        ));
    }

    fn interrupt_in_flight(&self, reason: &str) {
        let mut inner = self.lock();
        let live: Vec<(SessionId, ExecutionId)> = inner
            .executions
            .iter()
            .filter(|(_, record)| is_live(record.status))
            .map(|(execution_id, record)| (record.session_id, *execution_id))
            .collect();
        for (session_id, execution_id) in live {
            let draft = EventDraft::new(EventPayload::ExecutionInterrupted {
                reason: reason.to_string(),
            })
            .session(session_id)
            .execution(execution_id)
            .caused_by("host");
            if let Err(error) = self.append_and_apply(&mut inner, draft) {
                self.fail_closed(&mut inner, &error);
                return;
            }
            if let Some(record) = inner.executions.get_mut(&execution_id) {
                record.status = ExecutionStatus::Interrupted;
                if let Some(handle) = record.handle.take() {
                    handle.abort();
                }
            }
            if let Some(row) = inner.turn_rows.remove(&execution_id) {
                let streamed = inner.live_text.remove(&execution_id).unwrap_or_default();
                let thought = inner
                    .live_reasoning
                    .remove(&execution_id)
                    .unwrap_or_default();
                inner.repo.cancel_turn(
                    &row.session_id.to_string(),
                    row.row,
                    (!streamed.trim().is_empty()).then_some(streamed.as_str()),
                    (!thought.trim().is_empty()).then_some(thought.as_str()),
                );
            }
            inner.turn_locks.remove(&session_id);
        }
    }
}

struct PreparedTurn {
    execution_id: ExecutionId,
    session_id: SessionId,
    text: String,
    /// The attached pictures this turn sends, as stored data URLs.
    ///
    /// The row was written with the same URLs, so the live request and a
    /// resumed replay read one picture from one place.
    images: Vec<String>,
    history: Vec<HistoryMessage>,
    /// The stored rows the turn replays, with their tool traffic and images.
    transcript: Vec<crate::model::ChatMessage>,
    /// The configuration the session held when the turn was accepted.
    ///
    /// Resolved once at acceptance: a configuration change that lands while
    /// the turn runs applies to the NEXT turn, the way a desktop chat's model
    /// switch never rewrites a request already in flight.
    config: SessionConfig,
    /// The stored transcript row this turn's answer is filling in.
    ///
    /// The user row and an empty answer row are written before the model is
    /// asked anything, so a crash mid-turn leaves the question on disk. Tool
    /// facts land on this row while the turn runs.
    store_row: Option<usize>,
    /// The session's goal at acceptance, so the Host builds the same goal tools
    /// the window builds.
    goal: Option<crate::model::Goal>,
}

/// Work one accepted command queued for the executor.
///
/// Only these two commands do model work, and both must answer their client
/// before the model runs, so acceptance hands back what to spawn instead of
/// doing it under the lock.
enum PreparedWork {
    Turn(PreparedTurn),
    Compaction(PreparedCompaction),
}

struct PreparedCompaction {
    session_id: SessionId,
    /// The configuration the session held when compaction was accepted.
    config: SessionConfig,
    /// Transcript to fold, oldest first, as the projection held it.
    history: Vec<HistoryMessage>,
    command_id: CommandId,
    payload_hash: PayloadHash,
}

fn is_live(status: ExecutionStatus) -> bool {
    matches!(
        status,
        ExecutionStatus::Queued | ExecutionStatus::Running | ExecutionStatus::WaitingApproval
    )
}

/// What the approval digest commits to: the action, but also the approval id,
/// the execution, the scope and the deadline. Approving something else is then
/// a digest mismatch rather than a judgement call.
#[derive(Serialize)]
struct ApprovalDigestInput<'a> {
    workspace_id: WorkspaceId,
    session_id: SessionId,
    execution_id: ExecutionId,
    approval_id: ApprovalId,
    action: &'a ApprovalTarget,
    scope: Option<&'a str>,
    capability: Option<&'a str>,
    requesting_agent: Option<&'a str>,
    risk: &'a str,
    expires_at: DateTime<Utc>,
}

struct OpenedApproval {
    approval_id: ApprovalId,
    action_digest: ActionDigest,
    wait: oneshot::Receiver<ApprovalDecision>,
}

/// The Host side of an approval gate, handed to exactly one executor turn.
#[derive(Clone)]
pub(crate) struct ApprovalGate {
    core: Arc<Core>,
    session_id: SessionId,
    execution_id: ExecutionId,
}

/// The executor-facing approval seam.
///
/// It is the only Host capability an executor holds: it can ask the operator
/// for a decision on one concrete action and learn the verdict. It cannot
/// decide, mutate session state, or read another session.
pub struct ApprovalHandle {
    gate: Option<ApprovalGate>,
}

/// The outcome of one approval request.
pub struct ApprovalOutcome {
    /// Approval that was decided.
    pub approval_id: ApprovalId,
    /// Digest the decision is bound to.
    pub action_digest: ActionDigest,
    /// Terminal decision.
    pub decision: ApprovalDecision,
}

impl ApprovalOutcome {
    /// Whether the operator allowed the action.
    #[must_use]
    pub fn is_approved(&self) -> bool {
        self.decision == ApprovalDecision::Approved
    }
}

/// Why an approval request could not produce a decision.
#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    /// The executor has no Host gate (for example in a unit test).
    #[error("approval gate is not attached to a Runtime Host")]
    Detached,
    /// The Host refused to open the request.
    #[error("approval request refused: {}", .0.message)]
    Rejected(Rejection),
    /// The decision channel closed without a verdict.
    #[error("approval channel closed without a decision")]
    Closed,
}

impl ApprovalHandle {
    /// A handle with no Host, for executors built in isolation.
    #[must_use]
    pub fn detached() -> Self {
        Self { gate: None }
    }

    /// Bind one handle to one Host execution. Never exposed to a transport.
    pub(crate) fn attached(gate: ApprovalGate) -> Self {
        Self { gate: Some(gate) }
    }

    /// Ask the operator to decide one action and wait for the verdict.
    pub async fn request(
        &self,
        request: ApprovalRequest,
    ) -> Result<ApprovalOutcome, ApprovalError> {
        let Some(gate) = self.gate.as_ref() else {
            return Err(ApprovalError::Detached);
        };
        let opened = gate
            .core
            .open_approval(gate.session_id, gate.execution_id, request)
            .map_err(ApprovalError::Rejected)?;
        let decision = opened.wait.await.map_err(|_| ApprovalError::Closed)?;
        Ok(ApprovalOutcome {
            approval_id: opened.approval_id,
            action_digest: opened.action_digest,
            decision,
        })
    }
}

/// Fold the durable history into the command ledger so a retry after a Host
/// restart still returns the original outcome instead of replaying the effect.
fn rebuild_ledger(events: &[EventEnvelope]) -> HashMap<CommandId, LedgerEntry> {
    let mut ledger = HashMap::new();
    for event in events {
        let (command_id, payload_hash, operation) = match (&event.payload, event.session_id) {
            (
                EventPayload::SessionCreated {
                    command_id,
                    payload_hash,
                    ..
                },
                Some(session_id),
            ) => (
                *command_id,
                payload_hash.clone(),
                OperationId::new(session_id),
            ),
            (
                EventPayload::SessionRenamed {
                    command_id,
                    payload_hash,
                    ..
                },
                Some(session_id),
            ) => (
                *command_id,
                payload_hash.clone(),
                OperationId::new(session_id),
            ),
            (
                EventPayload::TurnRequested {
                    command_id,
                    payload_hash,
                    ..
                },
                _,
            ) => match event.execution_id {
                Some(execution_id) => (
                    *command_id,
                    payload_hash.clone(),
                    OperationId::new(execution_id),
                ),
                None => continue,
            },
            (
                EventPayload::SessionConfigured {
                    command_id,
                    payload_hash,
                    ..
                },
                Some(session_id),
            ) => (
                *command_id,
                payload_hash.clone(),
                OperationId::new(session_id),
            ),
            (
                EventPayload::GoalChanged {
                    command_id: Some(command_id),
                    payload_hash: Some(payload_hash),
                    ..
                },
                Some(session_id),
            ) => (
                *command_id,
                payload_hash.clone(),
                OperationId::new(session_id),
            ),
            (
                EventPayload::FeedbackChanged {
                    command_id,
                    payload_hash,
                    ..
                },
                Some(session_id),
            ) => (
                *command_id,
                payload_hash.clone(),
                OperationId::new(session_id),
            ),
            (
                EventPayload::ExecutionCancelled {
                    command_id,
                    payload_hash,
                },
                _,
            ) => match event.execution_id {
                Some(execution_id) => (
                    *command_id,
                    payload_hash.clone(),
                    OperationId::new(execution_id),
                ),
                None => continue,
            },
            // Controls are not replayed into the ledger: their payload hash
            // cannot be recomputed from the committed fact, and a decided
            // approval is refused by its own state on retry anyway.
            _ => continue,
        };
        ledger.insert(
            command_id,
            LedgerEntry {
                payload_hash,
                outcome: CommandOutcome::Accepted {
                    command_id,
                    operation_id: operation,
                    accepted_at: event.occurred_at,
                },
            },
        );
    }
    ledger
}

/// Approvals pending anywhere in the workspace; used by the TUI and tests.
impl RuntimeHost {
    /// Pending approvals across every session, soonest deadline first.
    #[must_use]
    pub fn pending_approvals(&self) -> Vec<ApprovalView> {
        let inner = self.core.lock();
        inner
            .projections
            .approvals(None)
            .into_iter()
            .filter(|approval| approval.status == ApprovalStatus::Pending)
            .collect()
    }
}

#[cfg(test)]
mod tests;
