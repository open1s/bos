//! In-memory long-running job state, event subscription and cancellation.
//!
//! Jobs are owned by an invocation and retained only in memory. Restart
//! durability is intentionally not claimed: a manager stops existing when the
//! process exits.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::context::{CancelToken, InvocationContext, InvocationId, Principal};
use crate::error::CapabilityError;
use crate::events::{EventLimits, EventRecord, EventSink, error_code, safe_message};
use crate::id::{CapabilityId, WorkspaceId};
use crate::provider::CapabilityOutput;
use crate::workspace::WorkspaceRuntime;

/// Default number of retained jobs.
pub const DEFAULT_MAX_JOBS: usize = 256;
/// Default retention after a job reaches a terminal state.
pub const DEFAULT_JOB_RETENTION_MS: u64 = 10 * 60 * 1_000;

/// Opaque public job handle. It is the invocation identity in this in-memory
/// implementation and remains stable for the life of the process.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(String);

impl JobId {
    /// Build a job id.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The job id for an invocation.
    pub fn from_invocation(invocation: &InvocationId) -> Self {
        Self(invocation.to_string())
    }

    /// The id as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The observable lifecycle state of one job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    /// Accepted and still executing.
    Running,
    /// Finished with an authoritative output.
    Completed,
    /// Finished with an error.
    Failed,
    /// Finished after cancellation.
    Cancelled,
    /// Finished after its deadline expired.
    TimedOut,
}

impl JobState {
    /// Whether this is a terminal state.
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// A safe terminal job failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobFailure {
    /// Stable error code.
    pub code: String,
    /// Safe message bounded for display and logs.
    pub message: String,
    /// Whether a retry may succeed.
    pub retryable: bool,
}

/// One job's current public state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobStatus {
    /// The job handle.
    pub id: JobId,
    /// The underlying invocation identity.
    pub invocation: InvocationId,
    /// The capability being executed.
    pub capability: CapabilityId,
    /// The operation, when one was selected.
    pub operation: Option<String>,
    /// The workspace that owns the job.
    pub workspace: WorkspaceId,
    /// Current lifecycle state.
    pub state: JobState,
    /// Whether cancellation was requested.
    pub cancel_requested: bool,
    /// The most recent event sequence assigned.
    pub last_sequence: u64,
    /// The earliest event sequence still retained.
    pub earliest_sequence: u64,
    /// Creation time in epoch milliseconds.
    pub created_at_ms: u64,
    /// Last state/event update time in epoch milliseconds.
    pub updated_at_ms: u64,
    /// Expiry time once terminal.
    pub expires_at_ms: Option<u64>,
}

impl JobStatus {
    /// Whether the job reached a terminal state.
    pub fn is_terminal(&self) -> bool {
        self.state.is_terminal()
    }
}

/// One job's terminal outcome snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobResult {
    /// The current status.
    pub status: JobStatus,
    /// The authoritative output, when completed.
    pub output: Option<CapabilityOutput>,
    /// The terminal failure, when failed/cancelled/timed out.
    pub failure: Option<JobFailure>,
}

/// Job manager limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLimits {
    /// Most retained jobs.
    pub max_jobs: usize,
    /// Retention after reaching a terminal state.
    pub retention_ms: u64,
    /// Event log bounds for every job.
    pub events: EventLimits,
}

impl Default for JobLimits {
    fn default() -> Self {
        Self {
            max_jobs: DEFAULT_MAX_JOBS,
            retention_ms: DEFAULT_JOB_RETENTION_MS,
            events: EventLimits::default(),
        }
    }
}

struct EntryState {
    state: JobState,
    cancel_requested: bool,
    output: Option<CapabilityOutput>,
    failure: Option<JobFailure>,
    created_at_ms: u64,
    updated_at_ms: u64,
    expires_at_ms: Option<u64>,
}

struct Entry {
    id: JobId,
    invocation: InvocationId,
    capability: CapabilityId,
    operation: Option<String>,
    workspace: WorkspaceId,
    principal: Principal,
    cancel: CancelToken,
    sink: EventSink,
    state: Mutex<EntryState>,
    done: Notify,
}

impl Entry {
    fn lock(&self) -> MutexGuard<'_, EntryState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn status(&self) -> JobStatus {
        let state = self.lock();
        JobStatus {
            id: self.id.clone(),
            invocation: self.invocation.clone(),
            capability: self.capability.clone(),
            operation: self.operation.clone(),
            workspace: self.workspace.clone(),
            state: state.state,
            cancel_requested: state.cancel_requested,
            last_sequence: self.sink.last_sequence(),
            earliest_sequence: self.sink.earliest_sequence(),
            created_at_ms: state.created_at_ms,
            updated_at_ms: state.updated_at_ms,
            expires_at_ms: state.expires_at_ms,
        }
    }

    fn authorize(&self, context: &InvocationContext) -> Result<(), CapabilityError> {
        if self.workspace != context.workspace {
            return Err(CapabilityError::Denied {
                reason: "the job belongs to another workspace".to_string(),
                policy: None,
            });
        }
        match (&self.principal, &context.principal) {
            (Principal::Local { .. }, Principal::Local { .. }) => Ok(()),
            (Principal::Remote { node: owner }, Principal::Remote { node: caller })
                if owner == caller =>
            {
                Ok(())
            }
            _ => Err(CapabilityError::Denied {
                reason: "the job belongs to another principal".to_string(),
                policy: None,
            }),
        }
    }
}

/// In-memory job manager bound to one or more workspace runtimes.
pub struct JobManager {
    limits: Arc<JobLimits>,
    jobs: Mutex<BTreeMap<JobId, Arc<Entry>>>,
}

impl fmt::Debug for JobManager {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        formatter
            .debug_struct("JobManager")
            .field("jobs", &jobs.len())
            .finish()
    }
}

impl JobManager {
    /// Build a manager with default limits.
    pub fn new() -> Self {
        Self::with_limits(JobLimits::default())
    }

    /// Build a manager with explicit limits.
    pub fn with_limits(limits: JobLimits) -> Self {
        Self {
            limits: Arc::new(limits),
            jobs: Mutex::new(BTreeMap::new()),
        }
    }

    /// The effective limits.
    pub fn limits(&self) -> &JobLimits {
        &self.limits
    }

    /// Accept one long-running invocation and return its job handle.
    pub fn submit(
        self: &Arc<Self>,
        runtime: Arc<WorkspaceRuntime>,
        capability: CapabilityId,
        operation: Option<String>,
        input: serde_json::Value,
        context: InvocationContext,
    ) -> Result<JobId, CapabilityError> {
        self.submit_with_retention(runtime, capability, operation, input, context, None)
    }

    /// Accept one job with an explicit terminal retention override.
    pub fn submit_with_retention(
        self: &Arc<Self>,
        runtime: Arc<WorkspaceRuntime>,
        capability: CapabilityId,
        operation: Option<String>,
        input: serde_json::Value,
        context: InvocationContext,
        retention_ms: Option<u64>,
    ) -> Result<JobId, CapabilityError> {
        if context.cancelled() {
            return Err(CapabilityError::Cancelled);
        }
        if context.workspace != *runtime.workspace() {
            return Err(CapabilityError::Denied {
                reason: format!(
                    "the invocation belongs to workspace {}, not {}",
                    context.workspace,
                    runtime.workspace()
                ),
                policy: None,
            });
        }
        if !runtime.contains(&capability) {
            return Err(CapabilityError::NotFound {
                capability: capability.clone(),
            });
        }
        let now = crate::transport::unix_ms();
        let id = JobId::from_invocation(&context.invocation);
        let retention = retention_ms.unwrap_or(self.limits.retention_ms);
        {
            let mut jobs = self
                .jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sweep_map(&mut jobs, now);
            if jobs.contains_key(&id) {
                return Err(CapabilityError::Duplicate {
                    message: format!("job {id} already exists"),
                });
            }
            if jobs.len() >= self.limits.max_jobs {
                return Err(CapabilityError::ResourceLimit {
                    message: format!("job limit {} reached", self.limits.max_jobs),
                });
            }
            let sink = EventSink::with_limits(
                context.invocation.clone(),
                self.limits.events,
                context.trace.clone(),
            );
            let entry = Arc::new(Entry {
                id: id.clone(),
                invocation: context.invocation.clone(),
                capability,
                operation: operation.clone(),
                workspace: context.workspace.clone(),
                principal: context.principal.clone(),
                cancel: context.cancel.clone(),
                sink,
                state: Mutex::new(EntryState {
                    state: JobState::Running,
                    cancel_requested: false,
                    output: None,
                    failure: None,
                    created_at_ms: now,
                    updated_at_ms: now,
                    expires_at_ms: None,
                }),
                done: Notify::new(),
            });
            jobs.insert(id.clone(), Arc::clone(&entry));
            tokio::spawn(run_job(
                runtime, entry, operation, input, context, retention,
            ));
        }
        Ok(id)
    }

    /// Current status of one job.
    pub fn status(
        &self,
        id: &JobId,
        context: &InvocationContext,
    ) -> Result<JobStatus, CapabilityError> {
        let entry = self.lookup(id)?;
        entry.authorize(context)?;
        Ok(entry.status())
    }

    /// Retained events strictly after the given sequence cursor.
    pub fn events_since(
        &self,
        id: &JobId,
        after_sequence: u64,
        context: &InvocationContext,
    ) -> Result<Vec<EventRecord>, CapabilityError> {
        let entry = self.lookup(id)?;
        entry.authorize(context)?;
        Ok(entry.sink.events_since(after_sequence))
    }

    /// Terminal result snapshot. A running job reports `state = Running` and
    /// no output or failure.
    pub fn result(
        &self,
        id: &JobId,
        context: &InvocationContext,
    ) -> Result<JobResult, CapabilityError> {
        let entry = self.lookup(id)?;
        entry.authorize(context)?;
        let base = entry.status();
        let state = entry.lock();
        Ok(JobResult {
            status: base,
            output: state.output.clone(),
            failure: state.failure.clone(),
        })
    }

    /// The authoritative output of a completed job.
    pub fn output(
        &self,
        id: &JobId,
        context: &InvocationContext,
    ) -> Result<CapabilityOutput, CapabilityError> {
        let entry = self.lookup(id)?;
        entry.authorize(context)?;
        let state = entry.lock();
        match state.state {
            JobState::Completed => {
                state
                    .output
                    .clone()
                    .ok_or_else(|| CapabilityError::ProviderFailed {
                        message: "the job completed without an output".to_string(),
                    })
            }
            JobState::Failed => Err(CapabilityError::ProviderFailed {
                message: state
                    .failure
                    .as_ref()
                    .map(|failure| format!("{}: {}", failure.code, failure.message))
                    .unwrap_or_else(|| "the job failed".to_string()),
            }),
            JobState::Cancelled => Err(CapabilityError::Cancelled),
            JobState::TimedOut => Err(CapabilityError::Timeout {
                elapsed_ms: 0,
                partial: None,
            }),
            JobState::Running => Err(CapabilityError::JobNotReady {
                job: id.to_string(),
                state: "running".to_string(),
            }),
        }
    }

    /// Request cancellation of one running job. Idempotent.
    pub fn cancel(
        &self,
        id: &JobId,
        context: &InvocationContext,
    ) -> Result<JobStatus, CapabilityError> {
        let entry = self.lookup(id)?;
        entry.authorize(context)?;
        {
            let mut state = entry.lock();
            if !state.state.is_terminal() {
                state.cancel_requested = true;
                state.updated_at_ms = crate::transport::unix_ms();
                entry.cancel.cancel();
            }
        }
        Ok(entry.status())
    }

    /// Remove expired terminal jobs, returning how many were removed.
    pub fn sweep(&self, now_ms: u64) -> usize {
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sweep_map(&mut jobs, now_ms)
    }

    /// Number of currently retained jobs.
    pub fn len(&self) -> usize {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Whether no jobs are retained.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Wait until a job reaches a terminal state or the timeout elapses.
    pub async fn wait(&self, id: &JobId, timeout: Duration) -> bool {
        let Ok(entry) = self.lookup(id) else {
            return false;
        };
        let wait = async {
            loop {
                let notified = entry.done.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if entry.lock().state.is_terminal() {
                    return;
                }
                notified.await;
            }
        };
        tokio::time::timeout(timeout, wait).await.is_ok()
    }

    fn lookup(&self, id: &JobId) -> Result<Arc<Entry>, CapabilityError> {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
            .ok_or_else(|| CapabilityError::Invalid {
                message: format!("job {id} does not exist"),
            })
    }
}

impl Default for JobManager {
    fn default() -> Self {
        Self::new()
    }
}

async fn run_job(
    runtime: Arc<WorkspaceRuntime>,
    entry: Arc<Entry>,
    operation: Option<String>,
    input: serde_json::Value,
    context: InvocationContext,
    retention_ms: u64,
) {
    let result = runtime
        .invoke_with_events(
            &entry.capability,
            operation.as_deref(),
            input,
            &context,
            &entry.sink,
        )
        .await;
    if !entry.sink.has_terminal() {
        match &result {
            Ok(output) => {
                let _ = entry.sink.completed(output.clone());
            }
            Err(error) => {
                let _ = entry.sink.fail_with(error);
            }
        }
    }
    let now = crate::transport::unix_ms();
    let (state, output, failure) = match result {
        Ok(output) => (JobState::Completed, Some(output), None),
        Err(error) => {
            let state = match error {
                CapabilityError::Cancelled => JobState::Cancelled,
                CapabilityError::Timeout { .. } => JobState::TimedOut,
                _ => JobState::Failed,
            };
            let retryable = matches!(
                error,
                CapabilityError::Unavailable { .. }
                    | CapabilityError::RateLimited { .. }
                    | CapabilityError::Transport { .. }
                    | CapabilityError::UnknownOutcome { .. }
            );
            let failure = JobFailure {
                code: error_code(&error).to_string(),
                message: safe_message(&error.to_string()),
                retryable,
            };
            (state, None, Some(failure))
        }
    };
    {
        let mut entry_state = entry.lock();
        entry_state.state = state;
        entry_state.output = output;
        entry_state.failure = failure;
        entry_state.updated_at_ms = now;
        entry_state.expires_at_ms = Some(now.saturating_add(retention_ms));
    }
    entry.sink.close();
    entry.done.notify_waiters();
}

fn sweep_map(jobs: &mut BTreeMap<JobId, Arc<Entry>>, now_ms: u64) -> usize {
    let before = jobs.len();
    jobs.retain(|_, entry| {
        let state = entry.lock();
        !state.expires_at_ms.is_some_and(|expires| expires <= now_ms)
    });
    before - jobs.len()
}
