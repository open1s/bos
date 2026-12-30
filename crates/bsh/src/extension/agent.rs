//! Agent integration: tools, commands, panels, prompts and contexts.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::Stream;
use react::tool::registry::AsyncTool as _;
use serde_json::Value;

use crate::plugins::PluginInfo;

use agent::agent::{
    AgentContributionRevision, AgentContributionSnapshot, AgentContributionSnapshotError,
    AgentToolContribution, ConditionalPrompt,
};
use ferris_sdk::capability::{CallScope, Capability, PolicyEngine};
use ferris_sdk::composable::Fiber;
use ferris_sdk::events::{EventBus, ExtensionEvent, topics};
use ferris_sdk::host_runtime::{CallContext, Runtime, ToolDescriptor};
use ferris_sdk::types::{ExtensionError, ExtensionId, TrustLevel};

use super::errors::ToToolError;

const CANDIDATE_PREPARED: u8 = 0;
const CANDIDATE_RESERVED: u8 = 1;
const CANDIDATE_PUBLISHED: u8 = 2;
const CANDIDATE_FINALIZED: u8 = 3;

/// The largest prompt or context section one call may append.
const MAX_PROMPT_SECTION: usize = 8 * 1024;

/// The largest total prompt material all extensions may append to one build.
const MAX_TOTAL_PROMPT: usize = 64 * 1024;

/// One extension's registered contributions.
#[derive(Clone)]
pub(crate) struct Contributed {
    /// Extension id.
    pub(crate) extension: ExtensionId,
    /// Display name.
    pub(crate) name: String,
    /// Active package version, recorded in the prompt manifest (issue #436).
    pub(crate) version: String,
    /// Runtime that executes the tools.
    pub(crate) runtime: Arc<dyn Runtime>,
    /// Trust level used for policy.
    pub(crate) trust: TrustLevel,
    /// Tool descriptors.
    pub(crate) tools: Vec<ToolDescriptor>,
    /// Commands.
    pub(crate) commands: Vec<ferris_sdk::host_runtime::declarative::CommandContribution>,
    /// Panels.
    pub(crate) panels: Vec<ferris_sdk::host_runtime::declarative::PanelContribution>,
    /// Prompts.
    pub(crate) prompts: Vec<ferris_sdk::host_runtime::declarative::TextContribution>,
    /// Contexts.
    pub(crate) contexts: Vec<ferris_sdk::host_runtime::declarative::TextContribution>,
    /// Workspace open for this build, used to scope contexts and panel actions.
    pub(crate) workspace: Option<std::path::PathBuf>,
    /// Package root used to resolve panel assets and icons.
    pub(crate) root: PathBuf,
    /// Panels declared in the manifest, including those without an initial view.
    pub(crate) declared_panels: Vec<ferris_sdk::types::ContributionId>,
    /// Package skills directory, when the manifest declares skills.
    pub(crate) skills_dir: Option<std::path::PathBuf>,
    /// Workflows, recorded only.
    pub(crate) workflows: Vec<ferris_sdk::host_runtime::declarative::RawContribution>,
    /// Themes, recorded only.
    pub(crate) themes: Vec<ferris_sdk::host_runtime::declarative::RawContribution>,
    /// One-call wall-clock ceiling.
    pub(crate) timeout_ms: u64,
    /// The manifest's per-extension concurrent-call ceiling, already resolved
    /// against the host default and hard maximum.
    pub(crate) max_concurrent_calls: usize,
    /// One-result output ceiling, measured as serialized JSON bytes.
    pub(crate) max_output_bytes: u64,
    /// Validated executable capability provider contributions.
    pub(crate) capability_providers: Vec<super::capability_provider::ContributedCapabilityProvider>,
}

/// A revocation handle for the contributions installed into one Agent build.
#[derive(Clone)]
pub(crate) struct ContributionLease {
    owner: String,
    tools: Vec<String>,
    tool_handles: Vec<Arc<dyn react::tool::registry::AsyncTool>>,
    /// The task-scoped prompt records this activation installed. A revoke or
    /// suspend removes them from the agent; a resume puts the same records
    /// back (issue #436).
    prompts: Vec<ConditionalPrompt>,
    skill_paths: Vec<PathBuf>,
    /// The skill content this activation installed, kept for a resume.
    skills: Vec<agent::skills::SkillContent>,
    active: Arc<AtomicBool>,
    calls: Arc<CallTracker>,
}

impl ContributionLease {
    /// Signal every in-flight call owned by this lease. The calls observe the
    /// token on their next poll and return a cancellation error.
    pub(crate) fn cancel_in_flight(&self) {
        self.calls.cancel_all();
    }

    /// Revoke this extension's tools, prompts, skills, commands and panels.
    /// Returns the number of contributions removed and whether every in-flight
    /// call drained within the grace period.
    pub(crate) fn revoke(
        &self,
        agent: &mut agent::Agent,
        registry: &mut agent::plugins::PluginRegistry,
    ) -> (usize, bool) {
        self.active.store(false, Ordering::SeqCst);
        self.calls.close();
        // The call future observes its token within one poll interval; wait
        // briefly so a revoked tool cannot keep writing after this returns.
        let calls = Arc::clone(&self.calls);
        let drained = crate::extension::block_on_tokio(async move {
            calls.wait_empty(Duration::from_secs(2)).await
        });
        let tools = agent.remove_live_async_tools(&self.tools);
        let ids: Vec<String> = self
            .prompts
            .iter()
            .map(|prompt| prompt.id.clone())
            .collect();
        let prompts = agent.remove_conditional_prompts(&self.owner, &ids);
        let skills = agent.remove_live_skills_by_paths(&self.skill_paths);
        let items = registry.remove_owner(&self.owner);
        (tools + prompts + skills + items, drained)
    }

    /// Remove only the live overlay pieces, keeping commands/panels in place.
    pub(crate) fn suspend_live(&self, agent: &agent::Agent) -> usize {
        // Close admission first: a retained tool handle must not enter the
        // runtime after the overlay is removed.
        self.calls.set_suspended(true);
        self.cancel_in_flight();
        let calls = Arc::clone(&self.calls);
        let _ = crate::extension::block_on_tokio(async move {
            calls.wait_empty(Duration::from_secs(2)).await
        });
        let tools = agent.remove_live_async_tools(&self.tools);
        let ids: Vec<String> = self
            .prompts
            .iter()
            .map(|prompt| prompt.id.clone())
            .collect();
        let prompts = agent.remove_conditional_prompts(&self.owner, &ids);
        let skills = agent.remove_live_skills_by_paths(&self.skill_paths);
        tools + prompts + skills
    }

    /// Re-install the live overlay pieces after a suspend.
    pub(crate) fn resume_live(&self, agent: &agent::Agent) -> usize {
        self.calls.set_suspended(false);
        let mut restored = 0;
        for tool in &self.tool_handles {
            if agent.add_live_async_tool(Arc::clone(tool)).is_ok() {
                restored += 1;
            }
        }
        for prompt in &self.prompts {
            agent.add_conditional_prompt(prompt.clone());
            restored += 1;
        }
        for skill in &self.skills {
            agent.add_live_skill(skill.clone());
            restored += 1;
        }
        restored
    }

    /// Bind the lease's liveness to the owning Fiber.
    pub(crate) fn attach_to_fiber(&self, fiber: &mut Fiber) {
        let active = Arc::clone(&self.active);
        let calls = Arc::clone(&self.calls);
        fiber.own(move || {
            active.store(false, Ordering::SeqCst);
            calls.close();
        });
    }

    /// Names of the async tools owned by this lease.
    pub(crate) fn tool_names(&self) -> &[String] {
        &self.tools
    }

    /// Extension owner identifier.
    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }
}

#[async_trait::async_trait]
impl ferris_sdk::ContributionLease for ContributionLease {
    async fn revoke(
        &self,
        host: &mut dyn ferris_sdk::LeaseHost,
    ) -> Result<(), ferris_sdk::ExtError> {
        self.active.store(false, Ordering::SeqCst);
        self.calls.close();
        host.remove_tools(&self.owner, &self.tools);
        host.remove_prompts(&self.owner, &[]);
        host.remove_skills(&self.owner, &self.skill_paths);
        host.remove_registry_owner(&self.owner);
        // Cancellation is a signal; wait, bounded, for the calls to actually
        // leave before reporting the lease revoked.
        if !self.calls.wait_empty(Duration::from_secs(2)).await {
            return Err(ferris_sdk::ExtError {
                code: ferris_sdk::ErrorCode::Lifecycle,
                message: "lease removal completed but in-flight calls did not drain".to_string(),
                details: serde_json::Value::Null,
            });
        }
        Ok(())
    }
}

/// One extension tool exposed to the agent.
#[derive(Clone)]
pub(crate) struct ExtensionTool {
    owner: ExtensionId,
    runtime: Arc<dyn Runtime>,
    descriptor: ToolDescriptor,
    trust: TrustLevel,
    policy: Arc<PolicyEngine>,
    events: Arc<EventBus>,
    workspace: Option<PathBuf>,
    timeout_ms: u64,
    max_output_bytes: u64,
    dispatch: Arc<ferris_sdk::composable::dispatch::EventDispatcher>,
    qualified: String,
    calls: Arc<CallTracker>,
    active: Arc<AtomicBool>,
    metadata: agent::tools::ToolMetadata,
    generation_id: Option<ferris_sdk::GenerationId>,
}

/// What an extension tool declares about itself.
pub(crate) fn extension_tool_metadata() -> agent::tools::ToolMetadata {
    agent::tools::ToolMetadata::new()
        .with_risk("medium")
        .with_side_effects(["extension"])
        .with_permissions(["extension.call"])
}

/// The in-flight calls of one installed extension tool, keyed by call id.
pub(crate) struct CallTracker {
    state: std::sync::Mutex<CallState>,
    changed: tokio::sync::Notify,
    limit: usize,
}

struct CallState {
    calls: std::collections::HashMap<String, Arc<AtomicBool>>,
    /// Admission is closed for good; a revoked lease can never register again.
    closed: bool,
    /// A runtime-wide cancel is in progress. New admission waits for it to
    /// finish, so a call started after the last-call decision cannot be hit by
    /// a cancel aimed at an earlier call.
    runtime_cancel: bool,
    /// Suspension closes admission temporarily; resume reopens it, unlike
    /// closed which is permanent.
    suspended: bool,
}

impl CallTracker {
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::Mutex::new(CallState {
                calls: std::collections::HashMap::new(),
                closed: false,
                runtime_cancel: false,
                suspended: false,
            }),
            changed: tokio::sync::Notify::new(),
            limit: limit.clamp(1, 64),
        })
    }

    /// Admit one call, or return None when the lease has been revoked.
    pub(crate) async fn admit(&self, call_id: &str) -> Option<Arc<AtomicBool>> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.closed || state.suspended {
                    return None;
                }
                if !state.runtime_cancel && state.calls.len() < self.limit {
                    let token = Arc::new(AtomicBool::new(false));
                    state.calls.insert(call_id.to_string(), Arc::clone(&token));
                    return Some(token);
                }
            }
            notified.await;
        }
    }

    /// Remove a finished call and wake an admission or drain waiter.
    pub(crate) fn finish(&self, call_id: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.calls.remove(call_id);
        }
        self.changed.notify_waiters();
    }

    /// Signal one call. Returns false when the call already finished.
    pub(crate) fn cancel(&self, call_id: &str) -> bool {
        let token = self
            .state
            .lock()
            .ok()
            .and_then(|state| state.calls.get(call_id).cloned());
        match token {
            Some(token) => {
                token.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    /// Close admission and signal every in-flight call. Revocation only.
    fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            for token in state.calls.values() {
                token.store(true, Ordering::SeqCst);
            }
        }
        self.changed.notify_waiters();
    }

    /// Close admission temporarily while a contribution is suspended.
    fn set_suspended(&self, suspended: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.suspended = suspended;
        }
        self.changed.notify_waiters();
    }

    /// Signal every in-flight call without closing admission (suspend).
    fn cancel_all(&self) {
        if let Ok(state) = self.state.lock() {
            for token in state.calls.values() {
                token.store(true, Ordering::SeqCst);
            }
        }
        self.changed.notify_waiters();
    }

    /// Take the runtime-wide-cancel gate when this is the last live call.
    fn begin_runtime_cancel(&self, call_id: &str) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.calls.keys().any(|id| id != call_id) {
            return false;
        }
        if state.runtime_cancel {
            return false;
        }
        state.runtime_cancel = true;
        true
    }

    /// Release the runtime-wide-cancel gate and admit waiters again.
    fn end_runtime_cancel(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.runtime_cancel = false;
        }
        self.changed.notify_waiters();
    }

    fn in_flight(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.calls.len())
            .unwrap_or(0)
    }

    /// Wait, bounded, for every call to leave the tracker.
    async fn wait_empty(&self, grace: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.in_flight() == 0 {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return false;
            }
        }
    }
}

/// Removes a call from its tracker even when the invocation returns early.
struct CallGuard {
    calls: Arc<CallTracker>,
    id: String,
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        self.calls.finish(&self.id);
    }
}

/// Signals a streaming call when its consumer drops the stream.
struct CancelOnDrop {
    tool: ExtensionTool,
    id: String,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.tool.cancel(&self.id);
    }
}

/// The progress events one tool may emit in a one-second window.
const PROGRESS_PER_WINDOW: u32 = 200;
const PROGRESS_WINDOW: Duration = Duration::from_secs(1);

/// Streaming items buffered for a reader that has not polled yet.
const STREAM_QUEUE: usize = 64;

/// Progress values the runtime may enqueue before the forwarder drains them.
/// A full queue drops the newest progress value; progress is advisory, while
/// the final result has its own bounded queue.
const PROGRESS_QUEUE: usize = 32;

/// The largest single progress chunk forwarded to a stream.
const MAX_PROGRESS_BYTES: usize = 16 * 1024;

/// A fixed-window limiter for progress chunks, so a chatty guest cannot turn a
/// tool call into an unbounded stream of model-visible messages.
struct ProgressWindow {
    started: Instant,
    count: u32,
}

impl ProgressWindow {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            count: 0,
        }
    }

    fn allow(&mut self) -> bool {
        self.allow_at(Instant::now())
    }

    fn allow_at(&mut self, now: Instant) -> bool {
        if now.duration_since(self.started) >= PROGRESS_WINDOW {
            self.started = now;
            self.count = 0;
        }
        if self.count < PROGRESS_PER_WINDOW {
            self.count += 1;
            true
        } else {
            false
        }
    }
}

impl ExtensionTool {
    /// Build one tool. The name is qualified with the extension namespace.
    pub(crate) fn new(
        contributed: &Contributed,
        descriptor: ToolDescriptor,
        policy: Arc<PolicyEngine>,
        events: Arc<EventBus>,
        workspace: Option<PathBuf>,
    ) -> Self {
        Self::new_with_liveness(
            contributed,
            descriptor,
            policy,
            events,
            workspace,
            Arc::new(AtomicBool::new(true)),
        )
    }

    fn new_with_liveness(
        contributed: &Contributed,
        descriptor: ToolDescriptor,
        policy: Arc<PolicyEngine>,
        events: Arc<EventBus>,
        workspace: Option<PathBuf>,
        active: Arc<AtomicBool>,
    ) -> Self {
        Self::with_dispatcher(
            contributed,
            descriptor,
            policy,
            events,
            workspace,
            active,
            CallTracker::new(contributed.max_concurrent_calls),
            crate::extension::dispatcher(),
        )
    }

    /// Build a tool against an explicit hook dispatcher and call tracker.
    #[allow(clippy::too_many_arguments)]
    fn with_dispatcher(
        contributed: &Contributed,
        descriptor: ToolDescriptor,
        policy: Arc<PolicyEngine>,
        events: Arc<EventBus>,
        workspace: Option<PathBuf>,
        active: Arc<AtomicBool>,
        calls: Arc<CallTracker>,
        dispatch: Arc<ferris_sdk::composable::dispatch::EventDispatcher>,
    ) -> Self {
        let qualified = contributed.extension.qualify(&descriptor.id);
        Self {
            owner: contributed.extension.clone(),
            runtime: Arc::clone(&contributed.runtime),
            descriptor,
            trust: contributed.trust,
            policy,
            events,
            workspace,
            timeout_ms: contributed.timeout_ms,
            max_output_bytes: contributed.max_output_bytes,
            dispatch,
            qualified,
            calls,
            active,
            metadata: extension_tool_metadata(),
            generation_id: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn with_generation(
        contributed: &Contributed,
        descriptor: ToolDescriptor,
        policy: Arc<PolicyEngine>,
        events: Arc<EventBus>,
        workspace: Option<PathBuf>,
        active: Arc<AtomicBool>,
        calls: Arc<CallTracker>,
        dispatch: Arc<ferris_sdk::composable::dispatch::EventDispatcher>,
        generation_id: ferris_sdk::GenerationId,
    ) -> Self {
        let mut tool = Self::with_dispatcher(
            contributed,
            descriptor,
            policy,
            events,
            workspace,
            active,
            calls,
            dispatch,
        );
        tool.generation_id = Some(generation_id);
        tool
    }

    fn scope(&self, arguments: &Value) -> CallScope {
        ferris_sdk::capability::call_scope(arguments, self.workspace.as_deref())
    }

    fn emit(&self, topic: &str, payload: Value, correlation: &str) {
        if let Ok(event) = ExtensionEvent::new(self.owner.as_str(), topic, payload) {
            let _ = self.events.publish(&event.correlated(correlation));
        }
    }
}

#[async_trait]
impl react::tool::registry::AsyncTool for ExtensionTool {
    fn name(&self) -> &str {
        &self.qualified
    }

    fn description(&self) -> String {
        self.descriptor.description.clone()
    }

    fn category(&self) -> String {
        "extension".to_string()
    }

    fn json_schema(&self) -> Value {
        self.descriptor.input_schema.clone()
    }

    fn metadata(&self) -> Option<&agent::tools::ToolMetadata> {
        Some(&self.metadata)
    }

    fn supports_streaming(&self) -> bool {
        true
    }

    fn is_cancelable(&self) -> bool {
        true
    }

    /// A package contributes a FAMILY of tools at install time, and every one
    /// of them used to ride in the request's tool array on every step - three
    /// installed packages are eighteen schemas, most of them unrelated to the
    /// turn.
    fn deferred(&self) -> bool {
        true
    }

    fn cancel(&self, call_id: &str) {
        if !self.calls.cancel(call_id) {
            // The call already finished; there is nothing to signal.
            return;
        }
        if !self.calls.begin_runtime_cancel(call_id) {
            return;
        }
        let runtime = Arc::clone(&self.runtime);
        let calls = Arc::clone(&self.calls);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(2), runtime.cancel()).await;
                calls.end_runtime_cancel();
            });
        } else {
            self.calls.end_runtime_cancel();
        }
    }

    async fn run(&self, arguments: &Value) -> Result<Value, agent::tools::ToolError> {
        self.invoke(arguments, None, None).await
    }

    async fn run_with_call_id(
        &self,
        arguments: &Value,
        call_id: &str,
    ) -> Result<Value, agent::tools::ToolError> {
        self.invoke(arguments, None, Some(call_id)).await
    }

    async fn run_streaming(
        &self,
        input: &Value,
    ) -> Result<
        std::pin::Pin<Box<dyn Stream<Item = Result<String, agent::tools::ToolError>> + Send>>,
        agent::tools::ToolError,
    > {
        let call_id = uuid::Uuid::new_v4().to_string();
        self.run_streaming_with_call_id(input, &call_id).await
    }

    async fn run_streaming_with_call_id(
        &self,
        input: &Value,
        call_id: &str,
    ) -> Result<
        std::pin::Pin<Box<dyn Stream<Item = Result<String, agent::tools::ToolError>> + Send>>,
        agent::tools::ToolError,
    > {
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel::<Value>(PROGRESS_QUEUE);
        // The consumer-facing queue is bounded: a stalled reader must not let
        // progress messages accumulate without limit.
        let (stream_tx, stream_rx) =
            tokio::sync::mpsc::channel::<Result<String, agent::tools::ToolError>>(STREAM_QUEUE);
        let tool = self.clone();
        let input = input.clone();
        let id = call_id.to_string();
        tokio::spawn(async move {
            let progress_stream = stream_tx.clone();
            let max_progress = tool.max_output_bytes;
            let forward = tokio::spawn(async move {
                let mut window = ProgressWindow::new();
                let mut forwarded = 0u64;
                while let Some(value) = progress_rx.recv().await {
                    if !window.allow() {
                        continue;
                    }
                    let text = value.to_string();
                    // One oversized chunk is dropped rather than copied, and
                    // the whole stream is held to the call output budget.
                    if text.len() > MAX_PROGRESS_BYTES {
                        continue;
                    }
                    let bytes = text.len() as u64;
                    if forwarded.saturating_add(bytes) > max_progress {
                        continue;
                    }
                    forwarded = forwarded.saturating_add(bytes);
                    if progress_stream.try_send(Ok(text)).is_err() {
                        break;
                    }
                }
            });
            let result = tool.invoke(&input, Some(progress_tx), Some(&id)).await;
            let _ = forward.await;
            match result {
                Ok(value) => {
                    let text = match value {
                        Value::String(text) => text,
                        other => serde_json::to_string(&other).unwrap_or_default(),
                    };
                    let _ = stream_tx.send(Ok(text)).await;
                }
                Err(error) => {
                    let _ = stream_tx.send(Err(error)).await;
                }
            }
        });
        // Dropping the returned stream cancels the invocation, and it only
        // stops the runtime when the call was still running.
        let guard = CancelOnDrop {
            tool: self.clone(),
            id: call_id.to_string(),
        };
        Ok(Box::pin(futures::stream::unfold(
            (stream_rx, guard),
            |(mut receiver, guard)| async move {
                receiver.recv().await.map(|item| (item, (receiver, guard)))
            },
        )))
    }
}

impl ExtensionTool {
    async fn invoke(
        &self,
        arguments: &Value,
        progress: Option<tokio::sync::mpsc::Sender<Value>>,
        call_id: Option<&str>,
    ) -> Result<Value, agent::tools::ToolError> {
        if !self.active.load(Ordering::SeqCst) {
            let generation = self
                .generation_id
                .map(|id| format!(" (generation {id})"))
                .unwrap_or_default();
            return Err(agent::tools::ToolError::Failed(format!(
                "extension contribution has been revoked or is not published{generation}"
            )));
        }
        let call_id = call_id
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let Some(token) = self.calls.admit(&call_id).await else {
            return Err(agent::tools::ToolError::Failed(
                "extension contribution is not accepting calls".to_string(),
            ));
        };
        let _guard = CallGuard {
            calls: Arc::clone(&self.calls),
            id: call_id,
        };
        let started = std::time::Instant::now();
        let correlation = uuid::Uuid::new_v4().to_string();
        let arguments = self
            .dispatch
            .waterfall("tool.before", arguments.clone())
            .unwrap_or_else(|| arguments.clone());
        let scope = self.scope(&arguments);
        if let Err(error) = ferris_sdk::capability::authorize_each(
            &self.policy,
            self.owner.as_str(),
            self.trust,
            &self.descriptor.capabilities,
            &scope,
        ) {
            self.emit(
                topics::TOOL_FAILED,
                serde_json::json!({
                    "tool": self.descriptor.id.as_str(),
                    "fiber": self.owner.as_str(),
                    "error": error.to_string(),
                }),
                &correlation,
            );
            return Err(error.to_tool_error());
        }
        self.emit(
            topics::TOOL_INVOKED,
            serde_json::json!({
                "tool": self.descriptor.id.as_str(),
                "fiber": self.owner.as_str(),
            }),
            &correlation,
        );
        let context = CallContext::new(
            self.owner.clone(),
            correlation.clone(),
            self.workspace.clone(),
            self.timeout_ms,
        );
        let call = match progress {
            Some(progress) => self.runtime.call_tool_progress(
                self.descriptor.id.as_str(),
                arguments.clone(),
                &context,
                Some(progress),
            ),
            None => self.runtime.call_tool_result(
                self.descriptor.id.as_str(),
                arguments.clone(),
                &context,
            ),
        };
        let cancel = Arc::clone(&token);
        let cancelled = async move {
            while !cancel.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let outcome = tokio::select! {
            _ = cancelled => Err(ExtensionError::Runtime {
                extension: self.owner.to_string(),
                message: "cancelled".to_string(),
            }),
            result = tokio::time::timeout(
                Duration::from_millis(self.timeout_ms.max(1)),
                call,
            ) => match result {
                Ok(result) => result,
                Err(_) => Err(ExtensionError::Timeout {
                    extension: self.owner.to_string(),
                    operation: self.qualified.clone(),
                    millis: self.timeout_ms,
                }),
            },
        };
        // The result and the cancellation can become ready together; a
        // cancelled call must not report a value the caller already abandoned.
        let outcome = match outcome {
            Ok(_) if token.load(Ordering::SeqCst) => Err(ExtensionError::Runtime {
                extension: self.owner.to_string(),
                message: "cancelled".to_string(),
            }),
            other => other,
        };
        match outcome {
            Ok(result) => {
                let value = result.to_value();
                let value = self
                    .dispatch
                    .waterfall("tool.after", value.clone())
                    .unwrap_or(value);
                let bytes = serde_json::to_vec(&value)
                    .map(|bytes| bytes.len())
                    .unwrap_or(0);
                if bytes as u64 > self.max_output_bytes {
                    super::host::record_tool_call(
                        started.elapsed().as_millis() as u64,
                        bytes as u64,
                        false,
                    );
                    let error = ExtensionError::Limit {
                        extension: self.owner.to_string(),
                        message: format!(
                            "tool result is {bytes} bytes; the ceiling is {}",
                            self.max_output_bytes
                        ),
                    };
                    self.emit(
                        topics::TOOL_FAILED,
                        serde_json::json!({
                            "tool": self.descriptor.id.as_str(),
                            "fiber": self.owner.as_str(),
                            "error": truncate(&error.to_string(), 512),
                        }),
                        &correlation,
                    );
                    return Err(error.to_tool_error());
                }
                super::host::record_tool_call(
                    started.elapsed().as_millis() as u64,
                    bytes as u64,
                    true,
                );
                self.emit(
                    topics::TOOL_COMPLETED,
                    serde_json::json!({
                        "tool": self.descriptor.id.as_str(),
                        "fiber": self.owner.as_str(),
                        "bytes": bytes,
                    }),
                    &correlation,
                );
                Ok(value)
            }
            Err(error) => {
                super::host::record_tool_call(started.elapsed().as_millis() as u64, 0, false);
                self.emit(
                    topics::TOOL_FAILED,
                    serde_json::json!({
                        "tool": self.descriptor.id.as_str(),
                        "fiber": self.owner.as_str(),
                        "error": truncate(&error.to_string(), 512),
                    }),
                    &correlation,
                );
                Err(error.to_tool_error())
            }
        }
    }
}

fn truncate(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// Register every contribution a package offered.
fn context_matches(
    context: &ferris_sdk::host_runtime::declarative::TextContribution,
    workspace: Option<&std::path::Path>,
) -> bool {
    if context.scope.is_empty() {
        return true;
    }
    let Some(workspace) = workspace else {
        return false;
    };
    context
        .scope
        .iter()
        .any(|pattern| scope_matches(workspace, pattern))
}

/// Entries one scope walk may inspect before it gives up.
const SCOPE_WALK_BUDGET: usize = 20_000;

/// Whether one scope glob matches the open workspace.
fn scope_matches(workspace: &std::path::Path, pattern: &str) -> bool {
    scope_matches_within(workspace, pattern, SCOPE_WALK_BUDGET)
}

/// [scope_matches] with the entry budget named, so a test can prove the bound.
fn scope_matches_within(workspace: &std::path::Path, pattern: &str, budget: usize) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    let relative = match std::path::Path::new(pattern).strip_prefix(workspace) {
        Ok(relative) => scope_text(relative).into_owned(),
        Err(_) if std::path::Path::new(pattern).is_absolute() => return false,
        Err(_) => pattern.to_string(),
    };
    let mut prefix = PathBuf::new();
    let mut rest: Vec<&str> = Vec::new();
    let mut wildcard = false;
    for component in relative.split('/') {
        let literal = !component.is_empty()
            && !component
                .chars()
                .any(|character| matches!(character, '*' | '?' | '['));
        if !wildcard && literal {
            prefix.push(component);
        } else {
            wildcard = true;
            rest.push(component);
        }
    }
    if !wildcard {
        return workspace.join(&prefix).exists();
    }
    let base = workspace.join(&prefix);
    if !base.is_dir() {
        return false;
    }
    let Ok(matcher) = glob::Pattern::new(&rest.join("/")) else {
        return false;
    };
    // The glob crate forces a literal separator (a star stops at a slash);
    // matching a path by hand has to ask for the same rule.
    let options = glob::MatchOptions {
        require_literal_separator: true,
        ..glob::MatchOptions::new()
    };
    let mut seen = 0usize;
    for entry in crate::glob::build_walker(&base, false, None)
        .build()
        .flatten()
    {
        if entry.depth() == 0 {
            continue;
        }
        if seen >= budget {
            log::debug!(
                "extension scope {pattern:?} under {} stopped after {budget} entries",
                workspace.display()
            );
            return false;
        }
        seen += 1;
        let Ok(path) = entry.path().strip_prefix(&base) else {
            continue;
        };
        if matcher.matches_with(&scope_text(path), options) {
            return true;
        }
    }
    false
}

/// One path as the scope matcher reads it: forward slashes on every platform.
fn scope_text(path: &std::path::Path) -> std::borrow::Cow<'_, str> {
    let text = path.to_string_lossy();
    if std::path::MAIN_SEPARATOR == '/' {
        text
    } else {
        std::borrow::Cow::Owned(text.replace(std::path::MAIN_SEPARATOR, "/"))
    }
}

/// The complete, unpublished BSH projection for one Ferris generation.
///
/// It deliberately has no reference to an Agent or live PluginRegistry. Its
/// adapters start closed; only a future publication transaction may expose
/// them. Dropping or aborting this value cannot remove another generation's
/// contributions or stop a shared runtime process.
pub(crate) struct PreparedBshContributions {
    pub(crate) generation: ferris_sdk::Generation,
    pub(crate) agent: Arc<AgentContributionSnapshot>,
    pub(crate) commands: Arc<[super::host::CommandSurface]>,
    pub(crate) panels: Arc<[super::host::PanelSurface]>,
    pub(crate) metadata: PluginInfo,
    pub(crate) runtime_handle: Arc<dyn Runtime>,
    pub(crate) capability_providers:
        Arc<[Arc<super::capability_provider::FerrisCapabilityProvider>]>,
    active: Arc<AtomicBool>,
    calls: Arc<CallTracker>,
    lifecycle: AtomicU8,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PreparedBshContributionsError {
    #[error("generation {generation} belongs to {actual}, not {expected}")]
    GenerationMismatch {
        expected: String,
        actual: String,
        generation: ferris_sdk::GenerationId,
    },
    #[error(
        "duplicate public contribution name '{name}': {first_kind} conflicts with {second_kind}"
    )]
    DuplicatePublicName {
        name: String,
        first_kind: &'static str,
        second_kind: &'static str,
    },
    #[error("strict skill staging failed: {0}")]
    Skills(#[from] agent::skills::StrictSkillLoadError),
    #[error("Agent snapshot construction failed: {0}")]
    AgentSnapshot(#[from] AgentContributionSnapshotError),
}

impl PreparedBshContributions {
    /// Build a complete private candidate without mutating Agent or PluginRegistry.
    pub(crate) fn prepare(
        generation: ferris_sdk::Generation,
        contributed: &Contributed,
        policy: Arc<PolicyEngine>,
        events: Arc<EventBus>,
        workspace: Option<PathBuf>,
    ) -> Result<Self, PreparedBshContributionsError> {
        if generation.extension() != &contributed.extension {
            return Err(PreparedBshContributionsError::GenerationMismatch {
                expected: contributed.extension.as_str().to_string(),
                actual: generation.extension().as_str().to_string(),
                generation: generation.id(),
            });
        }

        validate_public_names(contributed)?;

        let active = Arc::new(AtomicBool::new(false));
        let calls = CallTracker::new(contributed.max_concurrent_calls);
        let dispatch = crate::extension::dispatcher();
        let capability_providers = super::capability_provider::build_providers(
            generation.clone(),
            &contributed.capability_providers,
            Arc::clone(&contributed.runtime),
            &contributed.extension,
            contributed.workspace.as_deref(),
            contributed.trust,
        );
        let mut tool_contributions = Vec::with_capacity(contributed.tools.len());
        let mut tool_names = Vec::with_capacity(contributed.tools.len() * 2);
        for descriptor in &contributed.tools {
            let tool = ExtensionTool::with_generation(
                contributed,
                descriptor.clone(),
                Arc::clone(&policy),
                Arc::clone(&events),
                workspace.clone(),
                Arc::clone(&active),
                Arc::clone(&calls),
                Arc::clone(&dispatch),
                generation.id(),
            );
            tool_names.push(tool.name().to_string());
            tool_names.push(descriptor.id.as_str().to_string());
            let handle: Arc<dyn react::tool::registry::AsyncTool> = Arc::new(tool);
            tool_contributions.push(AgentToolContribution::new(handle));
        }
        for provider in &capability_providers {
            for descriptor in provider.descriptors() {
                let tool = super::capability_provider::CapabilityProviderTool::new(
                    Arc::clone(provider),
                    descriptor.clone(),
                    contributed.extension.clone(),
                    contributed.trust,
                    Arc::clone(&policy),
                    contributed.workspace.clone(),
                    contributed.timeout_ms,
                    contributed.max_output_bytes,
                    Arc::clone(&active),
                    Arc::clone(&calls),
                    generation.id(),
                );
                tool_names.push(descriptor.surface.as_str().to_string());
                let handle: Arc<dyn react::tool::registry::AsyncTool> = Arc::new(tool);
                tool_contributions.push(AgentToolContribution::new(handle));
            }
        }

        let commands = contributed
            .commands
            .iter()
            .map(|command| super::host::CommandSurface {
                name: contributed.extension.qualify(&command.id),
                description: command.description.clone(),
                template: command.template.clone(),
            })
            .collect::<Vec<_>>();
        let panel_tools = Arc::new(contributed.tools.clone());
        let default_theme = super::host::load_theme_from(&contributed.themes, None);
        let mut declared_panels = std::collections::BTreeSet::new();
        let mut panels = Vec::new();
        for panel in &contributed.panels {
            declared_panels.insert(panel.id.as_str().to_owned());
            panels.push(super::host::PanelSurface {
                panel_id: contributed.extension.qualify(&panel.id),
                contribution_id: panel.id.as_str().to_string(),
                title: panel.title.clone(),
                icon: panel.icon.clone(),
                location: panel.location,
                visibility: panel.visibility,
                runtime: Arc::clone(&contributed.runtime),
                owner: contributed.extension.clone(),
                theme: super::host::load_theme_from(&contributed.themes, panel.theme.as_deref()),
                initial: Some(panel.view.clone()),
                surface: panel.surface.clone(),
                theme_dark: panel
                    .theme_dark
                    .as_deref()
                    .and_then(|id| super::host::load_theme_from(&contributed.themes, Some(id))),
                refresh_ms: panel.refresh_ms,
                policy: Arc::clone(&policy),
                trust: contributed.trust,
                tools: Arc::clone(&panel_tools),
                workspace: contributed.workspace.clone(),
                root: contributed.root.clone(),
                generation: Some(generation.clone()),
                webview: None,
            });
        }
        for id in &contributed.declared_panels {
            if declared_panels.contains(id.as_str()) {
                continue;
            }
            panels.push(super::host::PanelSurface {
                panel_id: contributed.extension.qualify(id),
                contribution_id: id.as_str().to_string(),
                title: id.local_name().to_string(),
                icon: None,
                location: ferris_sdk::ui::PanelLocation::Right,
                visibility: ferris_sdk::ui::PanelVisibility::Visible,
                runtime: Arc::clone(&contributed.runtime),
                owner: contributed.extension.clone(),
                theme: default_theme.clone(),
                theme_dark: None,
                initial: None,
                surface: None,
                refresh_ms: None,
                policy: Arc::clone(&policy),
                trust: contributed.trust,
                tools: Arc::clone(&panel_tools),
                workspace: contributed.workspace.clone(),
                root: contributed.root.clone(),
                generation: Some(generation.clone()),
                webview: None,
            });
        }
        for panel in super::host::webview_view_panels(
            &contributed.runtime,
            &contributed.extension,
            &contributed.root,
            contributed.workspace.clone(),
            &policy,
            contributed.trust,
            &panel_tools,
            default_theme.clone(),
            Some(generation.clone()),
        ) {
            if declared_panels.insert(panel.contribution_id.clone()) {
                panels.push(panel);
            }
        }

        let mut prompt_budget = 0usize;
        let commands_for_prompts = commands
            .iter()
            .map(|item| item.name.clone())
            .collect::<Vec<_>>();
        let mut prompt_records = Vec::new();
        for prompt in &contributed.prompts {
            if let Some(record) = append_prompt(
                &contributed.extension,
                &contributed.name,
                &contributed.version,
                contributed.trust,
                &policy,
                "Extension prompt",
                prompt,
                &commands_for_prompts,
                &tool_names,
                &mut prompt_budget,
            ) {
                prompt_records.push(record);
            }
        }
        for context in &contributed.contexts {
            if !context_matches(context, contributed.workspace.as_deref()) {
                continue;
            }
            if let Some(record) = append_prompt(
                &contributed.extension,
                &contributed.name,
                &contributed.version,
                contributed.trust,
                &policy,
                "Extension context",
                context,
                &commands_for_prompts,
                &tool_names,
                &mut prompt_budget,
            ) {
                prompt_records.push(record);
            }
        }

        let skills = match &contributed.skills_dir {
            Some(directory) => agent::skills::SkillLoader::load_directory_strict(directory)?,
            None => Vec::new(),
        };

        // Revision zero is reserved for an unpublished candidate. The shared
        // publication root assigns the committed revision in the next phase.
        let snapshot = AgentContributionSnapshot::try_new(
            AgentContributionRevision::new(0),
            tool_contributions,
            Vec::new(),
            prompt_records,
            skills,
        )?;

        let metadata = PluginInfo {
            name: contributed.extension.as_str().to_string(),
            tools: snapshot
                .tools()
                .iter()
                .map(|tool| tool.name().to_string())
                .collect(),
            enabled: true,
            error: None,
        };

        Ok(Self {
            generation,
            agent: Arc::new(snapshot),
            commands: commands.into(),
            panels: panels.into(),
            metadata,
            runtime_handle: Arc::clone(&contributed.runtime),
            capability_providers: capability_providers.into(),
            active,
            calls,
            lifecycle: AtomicU8::new(CANDIDATE_PREPARED),
        })
    }

    /// Unique identity shared by every resource in this candidate.
    pub(crate) fn generation_id(&self) -> ferris_sdk::GenerationId {
        self.generation.id()
    }
    /// Build the Fiber-owned liveness handle for this staged candidate.
    /// It does not install or remove any live Agent/PluginRegistry overlay.
    pub(crate) fn fiber_lease(&self) -> ContributionLease {
        let tools = self
            .agent
            .tools()
            .iter()
            .map(|tool| tool.name().to_owned())
            .collect();
        let tool_handles = self
            .agent
            .tools()
            .iter()
            .map(|tool| Arc::clone(tool.dispatch()))
            .collect();
        let prompts = self.agent.conditional_prompts().to_vec();
        let skills = self.agent.skills().to_vec();
        let skill_paths = skills.iter().map(|skill| skill.skill_dir.clone()).collect();
        ContributionLease {
            owner: self.generation.extension().as_str().to_owned(),
            tools,
            tool_handles,
            prompts,
            skill_paths,
            skills,
            active: Arc::clone(&self.active),
            calls: Arc::clone(&self.calls),
        }
    }

    /// Close candidate call admission and cancel current calls before hiding
    /// the generation's Agent projection.
    pub(crate) fn suspend_calls(&self) -> bool {
        self.calls.set_suspended(true);
        self.calls.cancel_all();
        let calls = Arc::clone(&self.calls);
        crate::extension::block_on_tokio(
            async move { calls.wait_empty(Duration::from_secs(2)).await },
        )
    }

    /// Reopen calls only after the generation's Agent projection is visible.
    pub(crate) fn resume_calls(&self) {
        self.calls.set_suspended(false);
    }

    /// Whether this candidate crossed the publication boundary.
    pub(crate) fn is_published(&self) -> bool {
        self.lifecycle.load(Ordering::Acquire) == CANDIDATE_PUBLISHED
    }
    /// Whether every tool invocation owned by this candidate has left its
    /// call tracker. Retirement waits for both this and Generation request pins.
    pub(crate) fn calls_drained(&self) -> bool {
        self.calls.in_flight() == 0
    }

    pub(crate) fn is_prepared(&self) -> bool {
        self.lifecycle.load(Ordering::Acquire) == CANDIDATE_PREPARED
    }

    pub(crate) fn reserve_publication(&self) -> bool {
        self.lifecycle
            .compare_exchange(
                CANDIDATE_PREPARED,
                CANDIDATE_RESERVED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(crate) fn cancel_publication_reservation(&self) {
        let _ = self.lifecycle.compare_exchange(
            CANDIDATE_RESERVED,
            CANDIDATE_PREPARED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }

    pub(crate) fn activate_for_publication(&self) {
        self.lifecycle.store(CANDIDATE_PUBLISHED, Ordering::Release);
        self.active.store(true, Ordering::Release);
    }

    /// Abort only a candidate that has not reserved or crossed publication.
    pub(crate) fn abort(&self) {
        if self
            .lifecycle
            .compare_exchange(
                CANDIDATE_PREPARED,
                CANDIDATE_FINALIZED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            self.active.store(false, Ordering::Release);
            self.calls.close();
            self.generation.revoke();
        }
    }

    pub(crate) fn finalize_retired(&self) -> bool {
        if self
            .lifecycle
            .compare_exchange(
                CANDIDATE_PUBLISHED,
                CANDIDATE_FINALIZED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            self.active.store(false, Ordering::Release);
            self.calls.close();
            self.generation.revoke();
            true
        } else {
            false
        }
    }
}

fn validate_public_names(contributed: &Contributed) -> Result<(), PreparedBshContributionsError> {
    let mut names = Vec::<(String, &'static str)>::new();
    names.extend(
        contributed
            .tools
            .iter()
            .map(|item| (contributed.extension.qualify(&item.id), "tool")),
    );
    names.extend(
        contributed
            .commands
            .iter()
            .map(|item| (contributed.extension.qualify(&item.id), "command")),
    );
    names.extend(
        contributed
            .panels
            .iter()
            .map(|item| (contributed.extension.qualify(&item.id), "panel")),
    );
    names.extend(
        contributed
            .capability_providers
            .iter()
            .flat_map(|provider| {
                provider
                    .descriptors
                    .iter()
                    .map(|descriptor| (descriptor.surface.as_str().to_owned(), "capability"))
            }),
    );
    validate_public_name_claims(names)
}

fn validate_public_name_claims(
    mut names: Vec<(String, &'static str)>,
) -> Result<(), PreparedBshContributionsError> {
    names.sort_by(|left, right| left.0.cmp(&right.0));
    for pair in names.windows(2) {
        if pair[0].0 == pair[1].0 {
            return Err(PreparedBshContributionsError::DuplicatePublicName {
                name: pair[0].0.clone(),
                first_kind: pair[0].1,
                second_kind: pair[1].1,
            });
        }
    }
    Ok(())
}

pub(crate) fn install(
    agent: &mut agent::Agent,
    registry: &mut agent::plugins::PluginRegistry,
    contributed: &Contributed,
    policy: Arc<PolicyEngine>,
    events: Arc<EventBus>,
    workspace: Option<PathBuf>,
) -> PluginInfo {
    install_with_lease(agent, registry, contributed, policy, events, workspace).0
}

/// Install contributions and return the exact revocation handle for this build.
pub(crate) fn install_with_lease(
    agent: &mut agent::Agent,
    registry: &mut agent::plugins::PluginRegistry,
    contributed: &Contributed,
    policy: Arc<PolicyEngine>,
    events: Arc<EventBus>,
    workspace: Option<PathBuf>,
) -> (PluginInfo, ContributionLease) {
    let mut installed_tools = Vec::new();
    let mut installed_handles = Vec::new();
    let active = Arc::new(AtomicBool::new(true));
    let calls = CallTracker::new(contributed.max_concurrent_calls);
    for descriptor in &contributed.tools {
        let tool = ExtensionTool::with_dispatcher(
            contributed,
            descriptor.clone(),
            Arc::clone(&policy),
            Arc::clone(&events),
            workspace.clone(),
            Arc::clone(&active),
            Arc::clone(&calls),
            crate::extension::dispatcher(),
        );
        let name = tool.name().to_string();
        let handle: Arc<dyn react::tool::registry::AsyncTool> = Arc::new(tool);
        match agent.add_live_async_tool(Arc::clone(&handle)) {
            Ok(()) => {
                installed_tools.push(name);
                installed_handles.push(handle);
            }
            Err(error) => log::warn!(
                "extension {}: tool {} was not registered: {error}",
                contributed.extension,
                name
            ),
        }
    }
    for command in &contributed.commands {
        let name = contributed.extension.qualify(&command.id);
        let command = agent::plugins::PluginCommand::new(
            name,
            format!("[{}] {}", contributed.name, command.description),
        );
        if let Err(error) = registry.register_command(contributed.extension.as_str(), command) {
            log::warn!(
                "extension {}: command was not registered: {error}",
                contributed.extension
            );
        }
    }
    for panel in &contributed.panels {
        let name = contributed.extension.qualify(&panel.id);
        let panel = agent::plugins::UiPanel::new(name, panel.title.clone());
        if let Err(error) = registry.register_panel(contributed.extension.as_str(), panel) {
            log::warn!(
                "extension {}: panel was not registered: {error}",
                contributed.extension
            );
        }
    }
    let mut prompt_budget = 0usize;
    let mut prompt_records = Vec::new();
    let commands: Vec<String> = contributed
        .commands
        .iter()
        .map(|command| contributed.extension.qualify(&command.id))
        .collect();
    let mut tool_names: Vec<String> = Vec::new();
    for descriptor in &contributed.tools {
        tool_names.push(contributed.extension.qualify(&descriptor.id));
        tool_names.push(descriptor.id.as_str().to_string());
    }
    for prompt in &contributed.prompts {
        if let Some(record) = append_prompt(
            &contributed.extension,
            &contributed.name,
            &contributed.version,
            contributed.trust,
            &policy,
            "Extension prompt",
            prompt,
            &commands,
            &tool_names,
            &mut prompt_budget,
        ) {
            agent.add_conditional_prompt(record.clone());
            prompt_records.push(record);
        }
    }
    for context in &contributed.contexts {
        if !context_matches(context, contributed.workspace.as_deref()) {
            continue;
        }
        if let Some(record) = append_prompt(
            &contributed.extension,
            &contributed.name,
            &contributed.version,
            contributed.trust,
            &policy,
            "Extension context",
            context,
            &commands,
            &tool_names,
            &mut prompt_budget,
        ) {
            agent.add_conditional_prompt(record.clone());
            prompt_records.push(record);
        }
    }
    let mut skill_paths = Vec::new();
    let mut skills = Vec::new();
    if let Some(dir) = &contributed.skills_dir
        && dir.is_dir()
    {
        let before: std::collections::HashSet<PathBuf> =
            agent.live_skill_paths().into_iter().collect();
        if let Err(error) = agent.add_live_skills_from_dir(dir.clone()) {
            log::warn!(
                target: "bsh::extension",
                "{}: skills were declared but could not be read: {error}",
                contributed.extension
            );
        } else {
            for skill in agent.live_skills() {
                if before.contains(&skill.skill_dir) {
                    continue;
                }
                skill_paths.push(skill.skill_dir.clone());
                skills.push(skill);
            }
        }
    }
    let lease = ContributionLease {
        owner: contributed.extension.as_str().to_string(),
        tools: installed_tools.clone(),
        tool_handles: installed_handles,
        prompts: prompt_records,
        skill_paths,
        skills,
        active,
        calls,
    };
    (
        PluginInfo {
            name: contributed.extension.as_str().to_string(),
            tools: installed_tools,
            enabled: true,
            error: None,
        },
        lease,
    )
}

/// Build one task-scoped prompt contribution without appending it to the
/// standing system prompt (issue #436).
#[allow(clippy::too_many_arguments)]
fn append_prompt(
    extension: &ExtensionId,
    name: &str,
    version: &str,
    trust: TrustLevel,
    policy: &PolicyEngine,
    heading: &str,
    contribution: &ferris_sdk::host_runtime::declarative::TextContribution,
    commands: &[String],
    tools: &[String],
    budget: &mut usize,
) -> Option<ConditionalPrompt> {
    let capability = if heading == "Extension prompt" {
        Capability::AgentPromptsProvide
    } else {
        Capability::AgentContextProvide
    };
    let kind = if heading == "Extension prompt" {
        "prompt"
    } else {
        "context"
    };
    let mut diagnostic = None;
    let text = if policy
        .authorize_call(extension.as_str(), trust, capability, &CallScope::default())
        .is_err()
    {
        diagnostic = Some(format!(
            "capability {} denied by policy",
            if kind == "prompt" {
                "agent.prompts.provide"
            } else {
                "agent.context.provide"
            }
        ));
        String::new()
    } else {
        let trimmed = contribution.text.trim();
        if trimmed.is_empty() {
            diagnostic = Some("empty contribution".to_string());
            String::new()
        } else {
            let truncated = truncate(trimmed, MAX_PROMPT_SECTION);
            if truncated.len() < trimmed.len() {
                diagnostic = Some(format!(
                    "truncated from {} to {} bytes",
                    trimmed.len(),
                    truncated.len()
                ));
            }
            if *budget + truncated.len() > MAX_TOTAL_PROMPT {
                diagnostic = Some(format!(
                    "over the aggregate extension prompt budget ({MAX_TOTAL_PROMPT} bytes)"
                ));
                String::new()
            } else {
                *budget += truncated.len();
                truncated.to_string()
            }
        }
    };
    Some(ConditionalPrompt {
        owner: extension.as_str().to_string(),
        owner_name: name.to_string(),
        version: version.to_string(),
        trust: trust.as_str().to_string(),
        id: contribution.id.as_str().to_string(),
        kind: kind.to_string(),
        description: contribution.description.clone(),
        text,
        scope: contribution.scope.clone(),
        triggers: contribution_triggers(
            extension.as_str(),
            &contribution.description,
            contribution.id.as_str(),
        ),
        commands: commands.to_vec(),
        tools: tools.to_vec(),
        tool_namespace: extension.namespace().to_string(),
        diagnostic,
    })
}

/// Lowercase task terms that make an extension contribution relevant.
pub(crate) fn contribution_triggers(owner: &str, description: &str, id: &str) -> Vec<String> {
    let mut terms = std::collections::BTreeSet::new();
    for source in [owner, description, id] {
        for token in source.split(|character: char| !character.is_ascii_alphanumeric()) {
            let token = token.to_ascii_lowercase();
            if token.chars().count() >= 3 {
                terms.insert(token);
            }
        }
    }
    terms.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent::capability::CapabilityProvider as _;
    use ferris_sdk::capability::PolicyMode;
    use ferris_sdk::host_runtime::empty_schema;
    use ferris_sdk::types::RuntimeKind;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn progress_is_bounded_to_a_fixed_window() {
        let mut window = ProgressWindow::new();
        let start = Instant::now();
        for _ in 0..PROGRESS_PER_WINDOW {
            assert!(window.allow_at(start));
        }
        assert!(!window.allow_at(start));
        assert!(window.allow_at(start + PROGRESS_WINDOW + Duration::from_millis(1)));
    }

    #[test]
    fn a_context_scope_matches_workspace_globs() {
        let scratch = Scratch::new("context-scope");
        std::fs::create_dir_all(scratch.0.join("src")).expect("src");
        std::fs::write(scratch.0.join("src/lib.rs"), "fn main() {}").expect("file");
        let mut context = ferris_sdk::host_runtime::declarative::TextContribution {
            id: ferris_sdk::types::ContributionId::parse("scoped").expect("id"),
            description: "Scoped".to_string(),
            text: "Text".to_string(),
            scope: vec!["src/**/*.rs".to_string()],
        };
        assert!(context_matches(&context, Some(&scratch.0)));
        assert!(!context_matches(&context, None));
        context.scope = vec!["tests/**/*.rs".to_string()];
        assert!(!context_matches(&context, Some(&scratch.0)));
        context.scope.clear();
        assert!(context_matches(&context, None));
    }

    /// Build output, hidden directories and ignored trees are not evidence
    /// that a workspace is the kind of project a context describes.
    #[test]
    fn a_context_scope_walks_only_project_files() {
        let scratch = Scratch::new("context-scope-policy");
        for tree in ["target/docs", ".hidden/docs", "generated/docs"] {
            std::fs::create_dir_all(scratch.0.join(tree)).expect("tree");
            std::fs::write(scratch.0.join(tree).join("design.md"), "").expect("file");
        }
        std::fs::write(scratch.0.join(".gitignore"), "generated/\n").expect("gitignore");
        let context = ferris_sdk::host_runtime::declarative::TextContribution {
            id: ferris_sdk::types::ContributionId::parse("scoped").expect("id"),
            description: "Scoped".to_string(),
            text: "Text".to_string(),
            scope: vec!["**/docs/design.md".to_string()],
        };
        assert!(
            !context_matches(&context, Some(&scratch.0)),
            "a build tree, a hidden directory and a gitignored tree are not a match"
        );
        std::fs::create_dir_all(scratch.0.join("docs")).expect("docs");
        std::fs::write(scratch.0.join("docs/design.md"), "").expect("design");
        assert!(context_matches(&context, Some(&scratch.0)));
    }

    /// A walk that runs out of budget reports no match instead of freezing the
    /// build that asked, which is what keeps a `**` scope over a large (or
    /// root) workspace from hiding the window.
    #[test]
    fn a_scope_walk_is_bounded() {
        let scratch = Scratch::new("context-scope-budget");
        std::fs::create_dir_all(scratch.0.join("docs")).expect("docs");
        std::fs::write(scratch.0.join("docs/design.md"), "").expect("design");
        assert!(scope_matches_within(
            &scratch.0,
            "**/docs/design.md",
            SCOPE_WALK_BUDGET
        ));
        assert!(
            !scope_matches_within(&scratch.0, "**/docs/design.md", 0),
            "an exhausted walk stops rather than blocking its caller"
        );
    }

    /// The literal directories in front of the first wildcard seed the walk, so
    /// an absent base is one failed directory check, not a scan of the workspace.
    #[test]
    fn a_scope_seeds_its_walk_with_its_literal_directories() {
        let scratch = Scratch::new("context-scope-prefix");
        std::fs::create_dir_all(scratch.0.join("docs")).expect("docs");
        std::fs::write(scratch.0.join("docs/design.md"), "").expect("design");
        assert!(scope_matches(&scratch.0, "docs/design.md"));
        assert!(!scope_matches(&scratch.0, "docs/other.md"));
        std::fs::create_dir_all(scratch.0.join("packages/p")).expect("package");
        std::fs::write(scratch.0.join("packages/p/extension.toml"), "").expect("manifest");
        assert!(scope_matches(&scratch.0, "packages/**/extension.toml"));
        assert!(
            !scope_matches(&scratch.0, "missing/**/extension.toml"),
            "a base that is not a directory cannot match"
        );
        let absolute = scratch.0.join("docs/design.md");
        assert!(scope_matches(&scratch.0, &absolute.to_string_lossy()));
        assert!(
            !scope_matches(&scratch.0, "/definitely/not/here/**/*.md"),
            "a scope outside the workspace cannot match it"
        );
    }
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let index = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "bsh-ext-agent-{label}-{}-{index}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("scratch");
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct EchoRuntime;

    #[async_trait]
    impl Runtime for EchoRuntime {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Builtin
        }

        async fn tools(&self) -> Result<Vec<ToolDescriptor>, ExtensionError> {
            Ok(Vec::new())
        }

        async fn call_tool(
            &self,
            _name: &str,
            arguments: Value,
            _context: &CallContext,
        ) -> Result<Value, ExtensionError> {
            Ok(arguments)
        }
    }

    struct ProgressRuntime;

    #[async_trait]
    impl Runtime for ProgressRuntime {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Builtin
        }

        async fn tools(&self) -> Result<Vec<ToolDescriptor>, ExtensionError> {
            Ok(Vec::new())
        }

        async fn call_tool(
            &self,
            _name: &str,
            _arguments: Value,
            _context: &CallContext,
        ) -> Result<Value, ExtensionError> {
            Ok(Value::String("done".to_string()))
        }

        async fn call_tool_progress(
            &self,
            _name: &str,
            _arguments: Value,
            _context: &CallContext,
            progress: Option<tokio::sync::mpsc::Sender<Value>>,
        ) -> Result<ferris_sdk::host_runtime::ToolResult, ExtensionError> {
            if let Some(sender) = progress {
                let _ = sender.try_send(serde_json::json!({"message": "half"}));
            }
            Ok(ferris_sdk::host_runtime::ToolResult::text("done"))
        }
    }
    struct FixedRuntime(Value);

    #[async_trait]
    impl Runtime for FixedRuntime {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Builtin
        }

        async fn tools(&self) -> Result<Vec<ToolDescriptor>, ExtensionError> {
            Ok(Vec::new())
        }

        async fn call_tool(
            &self,
            _name: &str,
            _arguments: Value,
            _context: &CallContext,
        ) -> Result<Value, ExtensionError> {
            Ok(self.0.clone())
        }
    }

    fn fixed_tool(
        scratch: &Scratch,
        value: Value,
        max_output_bytes: u64,
    ) -> (
        ExtensionTool,
        Arc<ferris_sdk::composable::dispatch::EventDispatcher>,
    ) {
        let mut contributed = contributed(vec![], TrustLevel::Builtin);
        contributed.runtime = Arc::new(FixedRuntime(value));
        contributed.max_output_bytes = max_output_bytes;
        let dispatch = Arc::new(ferris_sdk::composable::dispatch::EventDispatcher::new());
        let tool = ExtensionTool::with_dispatcher(
            &contributed,
            contributed.tools[0].clone(),
            policy(scratch),
            EventBus::new(),
            None,
            Arc::new(AtomicBool::new(true)),
            CallTracker::new(4),
            Arc::clone(&dispatch),
        );
        (tool, dispatch)
    }

    fn policy(scratch: &Scratch) -> Arc<PolicyEngine> {
        Arc::new(
            PolicyEngine::open(
                scratch.0.join("grants.toml"),
                scratch.0.join("audit.jsonl"),
                PolicyMode::Enforce,
            )
            .expect("policy"),
        )
    }

    fn contributed(capabilities: Vec<Capability>, trust: TrustLevel) -> Contributed {
        let extension = ExtensionId::parse("com.example.tool").expect("id");
        Contributed {
            extension,
            name: "Tool".to_string(),
            version: "0.0.0".to_string(),
            runtime: Arc::new(EchoRuntime),
            trust,
            tools: vec![ToolDescriptor {
                id: ferris_sdk::types::ContributionId::parse("echo").expect("tool id"),
                description: "Echo".to_string(),
                input_schema: empty_schema(),
                capabilities,
            }],
            commands: Vec::new(),
            panels: Vec::new(),
            prompts: Vec::new(),
            contexts: Vec::new(),
            workspace: None,
            root: PathBuf::new(),
            declared_panels: Vec::new(),
            skills_dir: None,
            workflows: Vec::new(),
            themes: Vec::new(),
            timeout_ms: 1000,
            max_output_bytes: 1024 * 1024,
            max_concurrent_calls: 4,
            capability_providers: Vec::new(),
        }
    }

    fn prepared_candidate(
        scratch: &Scratch,
        contributed: &Contributed,
    ) -> Arc<PreparedBshContributions> {
        Arc::new(
            PreparedBshContributions::prepare(
                ferris_sdk::Generation::new(contributed.extension.clone()),
                contributed,
                policy(scratch),
                EventBus::new(),
                None,
            )
            .expect("prepared candidate"),
        )
    }

    #[test]
    fn publication_exposes_agent_commands_and_panels_from_one_revision() {
        use ferris_sdk::host_runtime::declarative::{CommandContribution, PanelContribution};

        let scratch = Scratch::new("publication-coherent-view");
        let mut contributed = contributed(Vec::new(), TrustLevel::Builtin);
        contributed.commands = vec![CommandContribution {
            id: ferris_sdk::types::ContributionId::parse("run").expect("command id"),
            description: "Run command".to_string(),
            template: "run".to_string(),
        }];
        contributed.panels = vec![PanelContribution {
            id: ferris_sdk::types::ContributionId::parse("details").expect("panel id"),
            title: "Details".to_string(),
            icon: None,
            location: ferris_sdk::ui::PanelLocation::default(),
            visibility: ferris_sdk::ui::PanelVisibility::default(),
            theme: None,
            theme_dark: None,
            refresh_ms: None,
            view: ferris_sdk::ui::UiDocument {
                schema_version: ferris_sdk::ui::UI_SCHEMA_VERSION.to_string(),
                root: ferris_sdk::ui::UiNode::Column {
                    children: Vec::new(),
                },
            },
            surface: None,
        }];
        let candidate = prepared_candidate(&scratch, &contributed);
        let root = Arc::new(crate::extension::publication::PublishedContributionRoot::new());

        let commit = root.publish(0, candidate).expect("publish");
        assert_eq!(commit.snapshot.revision(), 1);
        assert_eq!(commit.snapshot.agent().revision().get(), 1);
        assert_eq!(commit.snapshot.agent().tools().len(), 1);
        assert_eq!(commit.snapshot.commands().len(), 1);
        assert_eq!(commit.snapshot.commands()[0].name, "tool__run");
        assert_eq!(commit.snapshot.panels().len(), 1);
        assert_eq!(commit.snapshot.panels()[0].panel_id, "tool__details");

        let mut agent = agent::Agent::from_config(agent::AgentConfig::default());
        agent.set_contribution_projection(
            crate::extension::publication::PublishedContributionRoot::projection(&root),
        );
        let projected = agent
            .contribution_projection()
            .expect("host projection")
            .current_snapshot();
        assert_eq!(projected.revision().get(), 1);
        assert_eq!(projected.tools().len(), 1);
    }

    #[test]
    fn generation_visibility_changes_agent_projection_but_preserves_host_surfaces() {
        use ferris_sdk::host_runtime::declarative::{CommandContribution, PanelContribution};

        let scratch = Scratch::new("publication-generation-visibility");
        let mut contributed = contributed(Vec::new(), TrustLevel::Builtin);
        contributed.commands = vec![CommandContribution {
            id: ferris_sdk::types::ContributionId::parse("run").expect("command id"),
            description: "Run command".to_string(),
            template: "run".to_string(),
        }];
        contributed.prompts = vec![ferris_sdk::host_runtime::declarative::TextContribution {
            id: ferris_sdk::types::ContributionId::parse("instructions").expect("prompt id"),
            description: "Agent instructions".to_string(),
            text: "Use the extension when appropriate.".to_string(),
            scope: Vec::new(),
        }];
        contributed.panels = vec![PanelContribution {
            id: ferris_sdk::types::ContributionId::parse("details").expect("panel id"),
            title: "Details".to_string(),
            icon: None,
            location: ferris_sdk::ui::PanelLocation::default(),
            visibility: ferris_sdk::ui::PanelVisibility::default(),
            theme: None,
            theme_dark: None,
            refresh_ms: None,
            view: ferris_sdk::ui::UiDocument {
                schema_version: ferris_sdk::ui::UI_SCHEMA_VERSION.to_string(),
                root: ferris_sdk::ui::UiNode::Column {
                    children: Vec::new(),
                },
            },
            surface: None,
        }];
        let candidate = prepared_candidate(&scratch, &contributed);
        let generation_id = candidate.generation_id();
        let root = crate::extension::publication::PublishedContributionRoot::new();
        let initial = root.publish(0, candidate).expect("publish");
        assert_eq!(initial.snapshot.commands()[0].template, "run");
        assert_eq!(initial.snapshot.panels()[0].contribution_id, "details");
        assert!(initial.snapshot.panels()[0].generation.is_some());
        assert_eq!(initial.snapshot.agent().tools().len(), 1);
        assert_eq!(initial.snapshot.agent().conditional_prompts().len(), 1);
        let old_request = root.acquire_request().expect("pin published revision");

        let suspended = root
            .set_generation_agent_visible(1, generation_id, false)
            .expect("suspend generation Agent projection");
        assert_eq!(suspended.snapshot.revision(), 2);
        assert!(suspended.snapshot.agent().tools().is_empty());
        assert!(suspended.snapshot.agent().conditional_prompts().is_empty());
        assert_eq!(suspended.snapshot.commands().len(), 1);
        assert_eq!(suspended.snapshot.panels().len(), 1);
        assert_eq!(suspended.snapshot.generation_ids().count(), 1);
        let suspended_request = root.acquire_request().expect("pin suspended revision");
        assert_eq!(suspended_request.revision(), 2);
        assert!(suspended_request.agent().tools().is_empty());
        assert!(suspended_request.agent().conditional_prompts().is_empty());
        assert_eq!(suspended_request.commands().len(), 1);
        assert_eq!(suspended_request.panels().len(), 1);
        assert_eq!(
            suspended_request.pinned_generations().collect::<Vec<_>>(),
            vec![generation_id]
        );
        drop(suspended_request);
        assert_eq!(old_request.revision(), 1);
        assert_eq!(old_request.agent().tools().len(), 1);

        let unchanged = root
            .set_generation_agent_visible(2, generation_id, false)
            .expect("idempotent suspend");
        assert_eq!(unchanged.snapshot.revision(), 2);

        let resumed = root
            .set_generation_agent_visible(2, generation_id, true)
            .expect("resume generation Agent projection");
        assert_eq!(resumed.snapshot.revision(), 3);
        assert_eq!(resumed.snapshot.agent().tools().len(), 1);
        assert_eq!(resumed.snapshot.agent().conditional_prompts().len(), 1);
        assert_eq!(resumed.snapshot.commands().len(), 1);
        assert_eq!(resumed.snapshot.panels().len(), 1);
        assert_eq!(initial.snapshot.revision(), 1);
    }

    #[test]
    fn retired_generation_is_retained_until_request_pins_are_released() {
        let scratch = Scratch::new("publication-retired-generation-drain");
        let candidate = prepared_candidate(&scratch, &contributed(Vec::new(), TrustLevel::Builtin));
        let generation = candidate.generation.clone();
        let generation_id = candidate.generation_id();
        let root = crate::extension::publication::PublishedContributionRoot::new();
        root.publish(0, Arc::clone(&candidate)).expect("publish");
        let request = root.acquire_request().expect("pin generation");

        let retired = root
            .retire(1, generation_id)
            .expect("retire exact generation");
        root.retain_retired(retired.retired);
        assert_eq!(
            generation.admission(),
            ferris_sdk::GenerationAdmission::Closed
        );
        assert_eq!(
            root.reap_retired(),
            0,
            "the request pin retains the candidate"
        );

        drop(request);
        assert_eq!(
            generation.admission(),
            ferris_sdk::GenerationAdmission::Revoked
        );
        assert_eq!(
            root.reap_retired(),
            0,
            "the final request drop already reaped it"
        );
    }

    #[test]
    fn final_request_view_drop_reaps_a_retired_generation() {
        let scratch = Scratch::new("publication-request-view-drop-reaps");
        let candidate = prepared_candidate(&scratch, &contributed(Vec::new(), TrustLevel::Builtin));
        let generation = candidate.generation.clone();
        let generation_id = candidate.generation_id();
        let root = Arc::new(crate::extension::publication::PublishedContributionRoot::new());
        root.publish(0, Arc::clone(&candidate)).expect("publish");
        let projection =
            crate::extension::publication::PublishedContributionRoot::projection(&root);
        let request = projection
            .begin_request_view()
            .expect("pin Agent request view");

        let retired = root
            .retire(1, generation_id)
            .expect("retire exact generation");
        root.retain_retired(retired.retired);
        assert_eq!(
            generation.admission(),
            ferris_sdk::GenerationAdmission::Closed
        );

        drop(request);
        assert_eq!(
            generation.admission(),
            ferris_sdk::GenerationAdmission::Revoked
        );
    }

    #[test]
    fn generation_visibility_rejects_stale_revision_without_mutating_root() {
        let scratch = Scratch::new("publication-generation-visibility-cas");
        let candidate = prepared_candidate(&scratch, &contributed(Vec::new(), TrustLevel::Builtin));
        let generation_id = candidate.generation_id();
        let root = crate::extension::publication::PublishedContributionRoot::new();
        root.publish(0, candidate).expect("publish");

        assert!(matches!(
            root.set_generation_agent_visible(0, generation_id, false),
            Err(
                crate::extension::publication::PublicationError::RevisionConflict {
                    expected: 0,
                    actual: 1
                }
            )
        ));
        assert_eq!(root.snapshot().revision(), 1);
        assert_eq!(root.snapshot().agent().tools().len(), 1);
    }

    #[test]
    fn retired_panel_surfaces_reject_new_runtime_operations() {
        use ferris_sdk::host_runtime::declarative::PanelContribution;

        let scratch = Scratch::new("publication-panel-generation-gate");
        let mut contributed = contributed(Vec::new(), TrustLevel::Builtin);
        contributed.panels = vec![PanelContribution {
            id: ferris_sdk::types::ContributionId::parse("details").expect("panel id"),
            title: "Details".to_string(),
            icon: None,
            location: ferris_sdk::ui::PanelLocation::default(),
            visibility: ferris_sdk::ui::PanelVisibility::default(),
            theme: None,
            theme_dark: None,
            refresh_ms: None,
            view: ferris_sdk::ui::UiDocument {
                schema_version: ferris_sdk::ui::UI_SCHEMA_VERSION.to_string(),
                root: ferris_sdk::ui::UiNode::Column {
                    children: Vec::new(),
                },
            },
            surface: None,
        }];
        let candidate = prepared_candidate(&scratch, &contributed);
        let generation = candidate.generation.clone();
        let generation_id = candidate.generation_id();
        let root = crate::extension::publication::PublishedContributionRoot::new();
        let commit = root.publish(0, candidate).expect("publish panel surface");
        let panel = commit.snapshot.panels()[0].clone();
        let in_flight = panel
            .acquire_request_lease()
            .expect("open generation admits panel operation")
            .expect("manager-backed panel has generation gate");

        let retired = root.retire(1, generation_id).expect("retire generation");
        root.retain_retired(retired.retired);
        assert!(
            panel.acquire_request_lease().is_err(),
            "a stale UI surface must not start a new call after retirement"
        );
        assert_eq!(
            generation.admission(),
            ferris_sdk::GenerationAdmission::Closed
        );

        drop(in_flight);
        assert_eq!(root.reap_retired(), 1);
        assert_eq!(
            generation.admission(),
            ferris_sdk::GenerationAdmission::Revoked
        );
    }

    #[test]
    fn replace_all_batch_retires_generations_omitted_from_the_activation_set() {
        let scratch = Scratch::new("publication-replace-all-empty");
        let candidate = prepared_candidate(&scratch, &contributed(Vec::new(), TrustLevel::Builtin));
        let generation = candidate.generation.clone();
        let root = crate::extension::publication::PublishedContributionRoot::new();
        root.publish(0, candidate).expect("initial publish");
        let request = root.acquire_request().expect("pin previous activation set");

        let commit = root
            .replace_all_batch(1, Vec::new())
            .expect("publish empty activation set");
        assert_eq!(commit.snapshot.revision(), 2);
        assert_eq!(commit.snapshot.generation_ids().count(), 0);
        assert_eq!(commit.retired.len(), 1);
        let retired = commit
            .retired
            .into_iter()
            .next()
            .expect("retired generation");
        assert_eq!(
            generation.admission(),
            ferris_sdk::GenerationAdmission::Closed
        );

        drop(request);
        assert!(retired.is_drained());
        assert!(retired.finalize_if_drained());
        assert_eq!(
            generation.admission(),
            ferris_sdk::GenerationAdmission::Revoked
        );
    }

    #[test]
    fn replacement_is_one_revision_and_old_request_pins_old_generation() {
        let scratch = Scratch::new("publication-replacement");
        let contributed = contributed(Vec::new(), TrustLevel::Builtin);
        let root = crate::extension::publication::PublishedContributionRoot::new();
        let first = prepared_candidate(&scratch, &contributed);
        let first_id = first.generation_id();
        let first_commit = root.publish(0, first).expect("first publish");
        let request = root.acquire_request().expect("pin first root");
        assert_eq!(request.revision(), 1);
        assert_eq!(request.agent().revision().get(), 1);
        assert_eq!(
            request.pinned_generations().collect::<Vec<_>>(),
            vec![first_id]
        );

        let replacement = prepared_candidate(&scratch, &contributed);
        let replacement_id = replacement.generation_id();
        let second_commit = root.publish(1, replacement).expect("replace generation");
        assert_eq!(second_commit.snapshot.revision(), 2);
        assert_eq!(
            second_commit.snapshot.generation_ids().collect::<Vec<_>>(),
            vec![replacement_id]
        );
        assert_eq!(request.revision(), 1);
        assert_eq!(request.agent().revision().get(), 1);

        let retired = second_commit
            .retired
            .into_iter()
            .next()
            .expect("old generation retired");
        assert_eq!(retired.generation_id(), first_id);
        assert!(!retired.is_drained());
        assert!(!retired.finalize_if_drained());
        assert_eq!(
            first_commit.snapshot.generation_ids().collect::<Vec<_>>(),
            vec![first_id]
        );

        drop(request);
        assert!(retired.is_drained());
        assert!(retired.finalize_if_drained());
        assert!(matches!(
            root.retire(2, first_id),
            Err(crate::extension::publication::PublicationError::GenerationNotFound(id))
                if id == first_id
        ));
    }

    #[test]
    fn aborted_candidate_cannot_be_published_later() {
        let scratch = Scratch::new("publication-aborted-candidate");
        let contributed = contributed(Vec::new(), TrustLevel::Builtin);
        let root = crate::extension::publication::PublishedContributionRoot::new();
        let candidate = prepared_candidate(&scratch, &contributed);
        let generation_id = candidate.generation_id();

        candidate.abort();

        assert!(matches!(
            root.publish(0, candidate),
            Err(crate::extension::publication::PublicationError::CandidateNotPrepared(id))
                if id == generation_id
        ));
        assert_eq!(root.snapshot().revision(), 0);
    }

    #[tokio::test]
    async fn stale_revision_cannot_publish_or_activate_candidate() {
        let scratch = Scratch::new("publication-cas");
        let contributed = contributed(Vec::new(), TrustLevel::Builtin);
        let root = crate::extension::publication::PublishedContributionRoot::new();
        let first = prepared_candidate(&scratch, &contributed);
        root.publish(0, first).expect("first publish");

        let stale = prepared_candidate(&scratch, &contributed);
        let stale_tool = Arc::clone(stale.agent.tools()[0].dispatch());
        let stale_id = stale.generation_id();
        let error = match root.publish(0, stale) {
            Err(error) => error,
            Ok(_) => panic!("stale writer must not publish"),
        };
        assert!(matches!(
            error,
            crate::extension::publication::PublicationError::RevisionConflict {
                expected: 0,
                actual: 1
            }
        ));
        let invocation =
            react::tool::registry::AsyncTool::run(stale_tool.as_ref(), &Value::Null).await;
        assert!(
            invocation.is_err(),
            "failed CAS must leave candidate closed"
        );
        assert_eq!(root.snapshot().revision(), 1);
        assert!(!root.snapshot().generation_ids().any(|id| id == stale_id));
    }

    #[test]
    fn request_view_pins_all_generations_from_one_atomic_batch_revision() {
        let scratch = Scratch::new("publication-multiple-generations");
        let root = crate::extension::publication::PublishedContributionRoot::new();
        let first = prepared_candidate(&scratch, &contributed(Vec::new(), TrustLevel::Builtin));

        let mut second_contributed = contributed(Vec::new(), TrustLevel::Builtin);
        second_contributed.extension =
            ExtensionId::parse("com.example.other").expect("second extension id");
        let second = prepared_candidate(&scratch, &second_contributed);
        let second_id = second.generation_id();
        let commit = root
            .publish_batch(0, vec![first, second])
            .expect("atomic activation batch");

        assert_eq!(commit.snapshot.revision(), 1);
        assert_eq!(commit.snapshot.agent().revision().get(), 1);
        assert_eq!(commit.snapshot.agent().tools().len(), 2);
        assert_eq!(commit.snapshot.generation_ids().count(), 2);

        let request = root.acquire_request().expect("request view");
        assert_eq!(request.revision(), 1);
        assert_eq!(request.pinned_generations().count(), 2);
        assert_eq!(request.agent().revision().get(), 1);
        assert_eq!(request.commands().len(), 0);
        assert_eq!(request.panels().len(), 0);
        assert!(request.pinned_generations().any(|id| id == second_id));
    }

    #[test]
    fn failed_batch_validation_leaves_other_candidates_prepared() {
        let scratch = Scratch::new("publication-batch-failure");
        let root = crate::extension::publication::PublishedContributionRoot::new();
        let first = prepared_candidate(&scratch, &contributed(Vec::new(), TrustLevel::Builtin));
        let first_id = first.generation_id();

        let mut second_contributed = contributed(Vec::new(), TrustLevel::Builtin);
        second_contributed.extension =
            ExtensionId::parse("com.example.other").expect("second extension id");
        let second = prepared_candidate(&scratch, &second_contributed);
        second.abort();

        assert!(matches!(
            root.publish_batch(0, vec![Arc::clone(&first), second]),
            Err(crate::extension::publication::PublicationError::CandidateNotPrepared(_))
        ));
        assert_eq!(root.snapshot().revision(), 0);
        assert!(first.is_prepared());

        let commit = root
            .publish(0, first)
            .expect("first candidate remains usable");
        assert_eq!(commit.snapshot.revision(), 1);
        assert_eq!(
            commit.snapshot.generation_ids().collect::<Vec<_>>(),
            vec![first_id]
        );
    }

    #[test]
    fn candidate_name_validation_rejects_same_kind_and_cross_kind_collisions() {
        for claims in [
            vec![
                ("tool__duplicate".to_string(), "tool"),
                ("tool__duplicate".to_string(), "tool"),
            ],
            vec![
                ("tool__duplicate".to_string(), "command"),
                ("tool__duplicate".to_string(), "command"),
            ],
            vec![
                ("tool__duplicate".to_string(), "panel"),
                ("tool__duplicate".to_string(), "panel"),
            ],
            vec![
                ("tool__duplicate".to_string(), "command"),
                ("tool__duplicate".to_string(), "panel"),
            ],
        ] {
            assert!(matches!(
                validate_public_name_claims(claims),
                Err(PreparedBshContributionsError::DuplicatePublicName { .. })
            ));
        }
        assert!(
            validate_public_name_claims(vec![
                ("tool__one".to_string(), "tool"),
                ("tool__two".to_string(), "command"),
                ("tool__three".to_string(), "panel"),
            ])
            .is_ok()
        );
    }

    #[test]
    fn candidate_rejects_a_tool_command_public_name_collision() {
        use ferris_sdk::host_runtime::declarative::CommandContribution;

        let scratch = Scratch::new("prepared-cross-kind");
        let mut contributed = contributed(Vec::new(), TrustLevel::Builtin);
        contributed.commands = vec![CommandContribution {
            id: ferris_sdk::types::ContributionId::parse("echo").expect("command id"),
            description: "Conflicting command".to_string(),
            template: "run".to_string(),
        }];
        let result = PreparedBshContributions::prepare(
            ferris_sdk::Generation::new(contributed.extension.clone()),
            &contributed,
            policy(&scratch),
            EventBus::new(),
            None,
        );
        assert!(matches!(
            result,
            Err(PreparedBshContributionsError::DuplicatePublicName {
                first_kind: "tool",
                second_kind: "command",
                ..
            })
        ));
    }

    #[tokio::test]
    async fn prepared_candidate_does_not_mutate_live_host_surfaces_and_starts_closed() {
        let scratch = Scratch::new("prepared-private");
        let contributed = contributed(Vec::new(), TrustLevel::Builtin);
        let generation = ferris_sdk::Generation::new(contributed.extension.clone());
        let agent = agent::Agent::new(
            agent::AgentConfig::default(),
            Arc::new(agent::agent::agentic::LlmProvider::new()),
        );
        let registry = agent::plugins::PluginRegistry::new();
        let candidate = PreparedBshContributions::prepare(
            generation,
            &contributed,
            policy(&scratch),
            EventBus::new(),
            None,
        )
        .expect("candidate");
        assert!(registry.is_empty());
        assert!(agent.conditional_prompts().is_empty());
        assert!(agent.live_skill_paths().is_empty());

        let error = react::tool::registry::AsyncTool::run(
            candidate.agent.tools()[0].dispatch().as_ref(),
            &Value::Null,
        )
        .await
        .expect_err("an unpublished candidate tool must fail closed");
        assert!(error.to_string().contains("not published"), "{error}");
        assert!(registry.is_empty());
        assert!(agent.conditional_prompts().is_empty());
        assert!(agent.live_skill_paths().is_empty());

        candidate.abort();
        assert!(candidate.calls.admit("after-abort").await.is_none());
    }

    #[tokio::test]
    async fn candidate_abort_is_scoped_to_one_generation_not_extension_id() {
        let scratch = Scratch::new("prepared-generation-isolation");
        let contributed = contributed(Vec::new(), TrustLevel::Builtin);
        let first = PreparedBshContributions::prepare(
            ferris_sdk::Generation::new(contributed.extension.clone()),
            &contributed,
            policy(&scratch),
            EventBus::new(),
            None,
        )
        .expect("first candidate");
        let second = PreparedBshContributions::prepare(
            ferris_sdk::Generation::new(contributed.extension.clone()),
            &contributed,
            policy(&scratch),
            EventBus::new(),
            None,
        )
        .expect("replacement candidate");

        assert_ne!(first.generation_id(), second.generation_id());
        first.abort();
        assert!(first.calls.admit("first").await.is_none());
        second.active.store(true, Ordering::SeqCst);
        let first_error = react::tool::registry::AsyncTool::run(
            second.agent.tools()[0].dispatch().as_ref(),
            &Value::Null,
        )
        .await
        .expect("the replacement generation remains independently activatable");
        assert_eq!(first_error, Value::Null);
        let old_error = react::tool::registry::AsyncTool::run(
            first.agent.tools()[0].dispatch().as_ref(),
            &Value::Null,
        )
        .await
        .expect_err("aborting the old generation must keep its adapters closed");
        assert!(old_error.to_string().contains("revoked"));
    }

    #[tokio::test]
    async fn candidate_staging_fails_closed_when_a_declared_skill_directory_is_invalid() {
        let scratch = Scratch::new("prepared-invalid-skills");
        let mut contributed = contributed(Vec::new(), TrustLevel::Builtin);
        contributed.skills_dir = Some(scratch.0.join("missing-skills"));
        let result = PreparedBshContributions::prepare(
            ferris_sdk::Generation::new(contributed.extension.clone()),
            &contributed,
            policy(&scratch),
            EventBus::new(),
            None,
        );
        assert!(matches!(
            result,
            Err(PreparedBshContributionsError::Skills(_))
        ));
    }

    #[tokio::test]
    async fn candidate_prompt_and_context_normalization_preserves_policy_and_workspace_scope() {
        use ferris_sdk::capability::GrantScope;
        use ferris_sdk::host_runtime::declarative::TextContribution;

        let scratch = Scratch::new("prepared-prompt-context");
        let workspace = scratch.0.clone();
        std::fs::create_dir_all(workspace.join("docs")).expect("docs");
        std::fs::write(workspace.join("docs/index.md"), "design").expect("index");
        let mut contributed = contributed(Vec::new(), TrustLevel::Builtin);
        contributed.workspace = Some(workspace.clone());
        contributed.prompts = vec![TextContribution {
            id: ferris_sdk::types::ContributionId::parse("guide").expect("prompt id"),
            description: "Guide".to_string(),
            text: "Prompt body".to_string(),
            scope: Vec::new(),
        }];
        contributed.contexts = vec![TextContribution {
            id: ferris_sdk::types::ContributionId::parse("docs-context").expect("context id"),
            description: "Docs context".to_string(),
            text: "Context body".to_string(),
            scope: vec!["docs/**/*.md".to_string()],
        }];
        let policy = policy(&scratch);
        policy
            .grant(
                contributed.extension.as_str(),
                Capability::AgentPromptsProvide,
                GrantScope::Any,
                None,
            )
            .expect("prompt grant");
        policy
            .grant(
                contributed.extension.as_str(),
                Capability::AgentContextProvide,
                GrantScope::Any,
                None,
            )
            .expect("context grant");

        let candidate = PreparedBshContributions::prepare(
            ferris_sdk::Generation::new(contributed.extension.clone()),
            &contributed,
            policy,
            EventBus::new(),
            Some(workspace),
        )
        .expect("candidate");
        let records = candidate.agent.conditional_prompts();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].kind, "prompt");
        assert_eq!(records[0].text, "Prompt body");
        assert_eq!(records[1].kind, "context");
        assert_eq!(records[1].text, "Context body");
        assert_eq!(records[1].scope, vec!["docs/**/*.md".to_string()]);
    }

    /// A prompt contribution is stored as task-scoped metadata, not appended
    /// to the standing system prompt; the lease removes it on revoke and the
    /// version travels with the record (issue #436).
    #[tokio::test]
    async fn prompts_are_task_scoped_and_revocable() {
        use ferris_sdk::capability::GrantScope;
        use ferris_sdk::host_runtime::declarative::{CommandContribution, TextContribution};

        let scratch = Scratch::new("prompt-scope");
        let mut contributed = contributed(vec![], TrustLevel::Builtin);
        contributed.prompts = vec![TextContribution {
            id: ferris_sdk::types::ContributionId::parse("guide").expect("id"),
            description: "Extension DevKit".to_string(),
            text: "Devkit workflow: design, build, validate, publish.".to_string(),
            scope: Vec::new(),
        }];
        contributed.commands = vec![CommandContribution {
            id: ferris_sdk::types::ContributionId::parse("scaffold").expect("id"),
            description: "Scaffold a package".to_string(),
            template: "Scaffold the package.".to_string(),
        }];
        let policy = policy(&scratch);
        policy
            .grant(
                "com.example.tool",
                Capability::AgentPromptsProvide,
                GrantScope::Any,
                None,
            )
            .expect("grant");
        let mut agent = agent::Agent::new(
            agent::AgentConfig::default(),
            Arc::new(agent::agent::agentic::LlmProvider::new()),
        );
        let mut registry = agent::plugins::PluginRegistry::new();
        let (_, lease) = install_with_lease(
            &mut agent,
            &mut registry,
            &contributed,
            Arc::clone(&policy),
            EventBus::new(),
            None,
        );

        assert!(
            !agent
                .config()
                .system_prompt
                .contains("Devkit workflow: design"),
            "the body is not part of the standing prompt"
        );
        let records = agent.conditional_prompts();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].version, "0.0.0");
        assert_eq!(records[0].kind, "prompt");
        assert!(records[0].triggers.iter().any(|term| term == "devkit"));
        assert!(
            records[0]
                .commands
                .iter()
                .any(|command| command == "tool__scaffold")
        );

        // An upgraded install replaces the old record instead of stacking it.
        let mut upgraded = contributed.clone();
        upgraded.version = "2.0.0".to_string();
        upgraded.prompts[0].text = "Devkit 2 workflow.".to_string();
        let (_, lease2) = install_with_lease(
            &mut agent,
            &mut registry,
            &upgraded,
            Arc::clone(&policy),
            EventBus::new(),
            None,
        );
        let records = agent.conditional_prompts();
        assert_eq!(records.len(), 1, "same owner/id/kind replaces");
        assert_eq!(records[0].version, "2.0.0");

        lease.revoke(&mut agent, &mut registry);
        lease2.revoke(&mut agent, &mut registry);
        assert!(
            agent.conditional_prompts().is_empty(),
            "revoke removes the stored contribution"
        );
    }

    #[tokio::test]
    async fn a_builtin_tool_is_qualified_and_runs() {
        let scratch = Scratch::new("run");
        let contributed = contributed(vec![Capability::WorkspaceWrite], TrustLevel::Builtin);
        let tool = ExtensionTool::new(
            &contributed,
            contributed.tools[0].clone(),
            policy(&scratch),
            EventBus::new(),
            Some(PathBuf::from("/tmp/workspace")),
        );
        assert_eq!(tool.name(), "tool__echo");
        let result = react::tool::registry::AsyncTool::run(&tool, &serde_json::json!({"x": 1}))
            .await
            .expect("run");
        assert_eq!(result["x"], 1);
    }

    /// A capability that was admitted (and even discovered) is still denied
    /// when its grant is revoked: advertising and discovery never authorize a
    /// call (issues #285/#435).
    #[tokio::test]
    async fn a_revoked_grant_denies_a_previously_admitted_tool() {
        use ferris_sdk::capability::GrantScope;

        let scratch = Scratch::new("revoked-grant");
        let contributed = contributed(vec![Capability::WorkspaceWrite], TrustLevel::Community);
        let policy = policy(&scratch);
        policy
            .grant(
                "com.example.tool",
                Capability::WorkspaceWrite,
                GrantScope::Any,
                None,
            )
            .expect("grant");
        let tool = ExtensionTool::new(
            &contributed,
            contributed.tools[0].clone(),
            Arc::clone(&policy),
            EventBus::new(),
            None,
        );
        react::tool::registry::AsyncTool::run(&tool, &serde_json::json!({"x": 1}))
            .await
            .expect("the granted call runs");

        policy
            .revoke("com.example.tool", Capability::WorkspaceWrite)
            .expect("revoke");
        let error = react::tool::registry::AsyncTool::run(&tool, &serde_json::json!({"x": 1}))
            .await
            .expect_err("a revoked grant denies the call");
        let text = error.to_string();
        assert!(
            text.contains("workspace.write") || text.contains("denied"),
            "the refusal names the capability: {text}"
        );
    }

    #[tokio::test]
    async fn run_streaming_forwards_progress_and_the_final_value() {
        use futures::StreamExt as _;
        let scratch = Scratch::new("stream");
        let mut contributed = contributed(vec![], TrustLevel::Builtin);
        contributed.runtime = Arc::new(ProgressRuntime);
        let tool = ExtensionTool::new(
            &contributed,
            contributed.tools[0].clone(),
            policy(&scratch),
            EventBus::new(),
            None,
        );
        let mut stream =
            react::tool::registry::AsyncTool::run_streaming(&tool, &serde_json::json!({}))
                .await
                .expect("stream");
        let mut items = Vec::new();
        while let Some(item) = stream.next().await {
            items.push(item.expect("item"));
        }
        assert!(items.iter().any(|item| item.contains("half")), "{items:?}");
        assert_eq!(items.last().map(String::as_str), Some("done"));
    }

    #[tokio::test]
    async fn a_revoked_extension_tool_cannot_start_a_new_call() {
        let scratch = Scratch::new("revoked");
        let contributed = contributed(vec![], TrustLevel::Builtin);
        let tool = ExtensionTool::new_with_liveness(
            &contributed,
            contributed.tools[0].clone(),
            policy(&scratch),
            EventBus::new(),
            None,
            Arc::new(AtomicBool::new(false)),
        );
        let error = react::tool::registry::AsyncTool::run(&tool, &serde_json::json!({}))
            .await
            .expect_err("revoked tool must not run");
        assert!(error.to_string().contains("revoked"), "{error}");
    }

    #[tokio::test]
    async fn a_sensitive_capability_is_denied_without_a_grant() {
        let scratch = Scratch::new("deny");
        let contributed = contributed(vec![Capability::WorkspaceWrite], TrustLevel::Local);
        let tool = ExtensionTool::new(
            &contributed,
            contributed.tools[0].clone(),
            policy(&scratch),
            EventBus::new(),
            Some(PathBuf::from("/tmp/workspace")),
        );
        let error = react::tool::registry::AsyncTool::run(
            &tool,
            &serde_json::json!({"path": "/tmp/workspace/a.txt"}),
        )
        .await
        .expect_err("denied");
        assert!(error.to_string().contains("permission denied"), "{error}");
    }

    #[tokio::test]
    async fn an_explicit_grant_allows_the_call() {
        let scratch = Scratch::new("grant");
        let contributed = contributed(vec![Capability::WorkspaceWrite], TrustLevel::Local);
        let policy = policy(&scratch);
        policy
            .grant(
                "com.example.tool",
                Capability::WorkspaceWrite,
                ferris_sdk::capability::GrantScope::Workspace,
                None,
            )
            .expect("grant");
        let tool = ExtensionTool::new(
            &contributed,
            contributed.tools[0].clone(),
            policy,
            EventBus::new(),
            Some(PathBuf::from("/tmp/workspace")),
        );
        let result = react::tool::registry::AsyncTool::run(
            &tool,
            &serde_json::json!({"path": "/tmp/workspace/a.txt"}),
        )
        .await
        .expect("run");
        assert_eq!(result["path"], "/tmp/workspace/a.txt");
    }

    #[tokio::test]
    async fn a_result_exactly_at_the_output_ceiling_is_returned() {
        let scratch = Scratch::new("budget-at");
        let value = Value::String("a".repeat(100));
        let bytes = serde_json::to_vec(&value).expect("json").len() as u64;
        let (tool, _dispatch) = fixed_tool(&scratch, value.clone(), bytes);
        let result = react::tool::registry::AsyncTool::run(&tool, &serde_json::json!({}))
            .await
            .expect("a result at the ceiling is allowed");
        assert_eq!(result, value);
    }

    #[tokio::test]
    async fn a_result_one_byte_over_the_output_ceiling_is_refused() {
        let scratch = Scratch::new("budget-over");
        let value = Value::String("a".repeat(100));
        let bytes = serde_json::to_vec(&value).expect("json").len() as u64;
        let (tool, _dispatch) = fixed_tool(&scratch, value, bytes - 1);
        let error = react::tool::registry::AsyncTool::run(&tool, &serde_json::json!({}))
            .await
            .expect_err("a result over the ceiling must be refused");
        let message = error.to_string();
        assert!(message.contains("ceiling is 101"), "{message}");
        assert!(message.contains("tool result is 102 bytes"), "{message}");
    }

    #[tokio::test]
    async fn a_tool_after_hook_cannot_expand_a_result_past_the_ceiling() {
        use ferris_sdk::composable::dispatch::DispatchMode;

        let scratch = Scratch::new("budget-hook");
        let value = Value::String("ok".to_string());
        let budget = serde_json::to_vec(&value).expect("json").len() as u64;
        let (tool, dispatch) = fixed_tool(&scratch, value, budget);
        let expanded = Arc::new(AtomicBool::new(false));
        let marker = Arc::clone(&expanded);
        let _hook = dispatch.on(
            "tool.after",
            DispatchMode::Waterfall,
            0,
            move |_value, chain| {
                marker.store(true, Ordering::SeqCst);
                chain.next(Value::String("x".repeat(4096)))
            },
        );
        let error = react::tool::registry::AsyncTool::run(&tool, &serde_json::json!({}))
            .await
            .expect_err("the post-hook value is over the ceiling");
        assert!(expanded.load(Ordering::SeqCst), "the hook did not run");
        let message = error.to_string();
        assert!(message.contains("tool result is 4098 bytes"), "{message}");
        assert!(message.contains("ceiling is 4"), "{message}");
    }

    #[tokio::test]
    async fn run_streaming_reports_the_output_ceiling_instead_of_the_final_value() {
        use futures::StreamExt as _;

        let scratch = Scratch::new("budget-stream");
        let value = Value::String("z".repeat(256));
        let (tool, _dispatch) = fixed_tool(&scratch, value, 32);
        let mut stream =
            react::tool::registry::AsyncTool::run_streaming(&tool, &serde_json::json!({}))
                .await
                .expect("stream");
        let mut items = Vec::new();
        while let Some(item) = stream.next().await {
            items.push(item);
        }
        assert_eq!(items.len(), 1, "{items:?}");
        let message = items[0]
            .as_ref()
            .expect_err("an over-budget result is an error item")
            .to_string();
        assert!(message.contains("ceiling is 32"), "{message}");
    }

    struct BlockingRuntime {
        started: Arc<tokio::sync::Semaphore>,
        release: Arc<tokio::sync::Notify>,
        cancels: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Runtime for BlockingRuntime {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Builtin
        }

        async fn tools(&self) -> Result<Vec<ToolDescriptor>, ExtensionError> {
            Ok(Vec::new())
        }

        async fn call_tool(
            &self,
            _name: &str,
            arguments: Value,
            _context: &CallContext,
        ) -> Result<Value, ExtensionError> {
            self.started.add_permits(1);
            self.release.notified().await;
            Ok(arguments)
        }

        async fn cancel(&self) -> Result<(), ExtensionError> {
            self.cancels.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn tool_with(
        scratch: &Scratch,
        runtime: Arc<dyn Runtime>,
        calls: Arc<CallTracker>,
        max_output_bytes: u64,
    ) -> Arc<ExtensionTool> {
        let mut contributed = contributed(vec![], TrustLevel::Builtin);
        contributed.runtime = runtime;
        contributed.max_output_bytes = max_output_bytes;
        Arc::new(ExtensionTool::with_dispatcher(
            &contributed,
            contributed.tools[0].clone(),
            policy(scratch),
            EventBus::new(),
            None,
            Arc::new(AtomicBool::new(true)),
            calls,
            Arc::new(ferris_sdk::composable::dispatch::EventDispatcher::new()),
        ))
    }

    fn blocking_tool(
        scratch: &Scratch,
        calls: Arc<CallTracker>,
    ) -> (
        Arc<ExtensionTool>,
        Arc<tokio::sync::Semaphore>,
        Arc<tokio::sync::Notify>,
        Arc<AtomicUsize>,
    ) {
        let started = Arc::new(tokio::sync::Semaphore::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let cancels = Arc::new(AtomicUsize::new(0));
        let runtime = Arc::new(BlockingRuntime {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            cancels: Arc::clone(&cancels),
        });
        (
            tool_with(scratch, runtime, calls, 1024 * 1024),
            started,
            release,
            cancels,
        )
    }

    #[tokio::test]
    async fn wait_empty_reports_whether_calls_drained() {
        let calls = CallTracker::new(2);
        let _call = calls.admit("a").await.expect("admitted");
        assert!(
            !calls.wait_empty(Duration::from_millis(20)).await,
            "a still-running call must report an incomplete drain"
        );
        calls.finish("a");
        assert!(calls.wait_empty(Duration::from_millis(20)).await);
    }
    #[tokio::test]
    async fn suspension_closes_admission_for_a_retained_tool_handle() {
        let scratch = Scratch::new("suspend-admission");
        let contributor = contributed(Vec::new(), TrustLevel::Local);
        let descriptor = contributor.tools[0].clone();
        let tool = ExtensionTool::new(
            &contributor,
            descriptor,
            policy(&scratch),
            EventBus::new(),
            None,
        );
        tool.run(&serde_json::json!({})).await.expect("admitted");
        tool.calls.set_suspended(true);
        let error = tool
            .run(&serde_json::json!({}))
            .await
            .expect_err("suspended tools must refuse new calls");
        assert!(error.to_string().contains("not accepting calls"), "{error}");
        tool.calls.set_suspended(false);
        tool.run(&serde_json::json!({})).await.expect("resumed");
    }
    #[tokio::test]
    async fn revoking_closes_admission_and_signals_in_flight_calls() {
        let calls = CallTracker::new(2);
        let token = calls.admit("a").await.expect("admitted");
        calls.close();
        assert!(
            calls.admit("b").await.is_none(),
            "a closed tracker must not admit a call after the liveness check"
        );
        assert!(
            token.load(Ordering::SeqCst),
            "closing the tracker signals the in-flight call"
        );
    }

    #[tokio::test]
    async fn the_concurrency_limit_is_enforced_at_admission() {
        let calls = CallTracker::new(1);
        let _first = calls.admit("a").await.expect("first call");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), calls.admit("b"))
                .await
                .is_err(),
            "a second call must wait while the limit is one"
        );
        calls.finish("a");
        let second = tokio::time::timeout(Duration::from_millis(500), calls.admit("b"))
            .await
            .expect("the waiter wakes")
            .expect("admitted");
        drop(second);
    }

    #[tokio::test]
    async fn a_runtime_cancel_gate_stops_new_admission() {
        let calls = CallTracker::new(4);
        let _call = calls.admit("a").await.expect("admitted");
        assert!(calls.cancel("a"));
        assert!(calls.begin_runtime_cancel("a"));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), calls.admit("b"))
                .await
                .is_err(),
            "admission waits while the runtime-wide cancel runs"
        );
        calls.end_runtime_cancel();
        let next = tokio::time::timeout(Duration::from_millis(500), calls.admit("b"))
            .await
            .expect("the waiter wakes")
            .expect("admitted");
        drop(next);
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_one_call_leaves_a_sibling_running() {
        let scratch = Scratch::new("per-call-cancel");
        let (tool, started, release, cancels) = blocking_tool(&scratch, CallTracker::new(4));
        let a = {
            let tool = Arc::clone(&tool);
            tokio::spawn(async move {
                react::tool::registry::AsyncTool::run_with_call_id(
                    &*tool,
                    &serde_json::json!({"n": 1}),
                    "a",
                )
                .await
            })
        };
        started.acquire().await.expect("a started").forget();
        let b = {
            let tool = Arc::clone(&tool);
            tokio::spawn(async move {
                react::tool::registry::AsyncTool::run_with_call_id(
                    &*tool,
                    &serde_json::json!({"n": 2}),
                    "b",
                )
                .await
            })
        };
        started.acquire().await.expect("b started").forget();
        tool.cancel("a");
        let error = tokio::time::timeout(Duration::from_secs(1), a)
            .await
            .expect("a returns")
            .expect("a join")
            .expect_err("a is cancelled");
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert!(!b.is_finished(), "cancelling a must not cancel b");
        assert_eq!(
            cancels.load(Ordering::SeqCst),
            0,
            "a shared runtime must keep serving b"
        );
        release.notify_waiters();
        let result = tokio::time::timeout(Duration::from_secs(1), b)
            .await
            .expect("b returns")
            .expect("b join")
            .expect("b completes");
        assert_eq!(result["n"], 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lease_revocation_cancels_an_in_flight_call() {
        let scratch = Scratch::new("lease-cancel");
        let calls = CallTracker::new(4);
        let (tool, started, _release, _cancels) = blocking_tool(&scratch, Arc::clone(&calls));
        let lease = ContributionLease {
            owner: "com.example.tool".to_string(),
            tools: vec![tool.name().to_string()],
            tool_handles: vec![tool.clone() as Arc<dyn react::tool::registry::AsyncTool>],
            prompts: Vec::new(),
            skill_paths: Vec::new(),
            skills: Vec::new(),
            active: Arc::clone(&tool.active),
            calls: Arc::clone(&calls),
        };
        let call = {
            let tool = Arc::clone(&tool);
            tokio::spawn(async move {
                react::tool::registry::AsyncTool::run_with_call_id(
                    &*tool,
                    &serde_json::json!({}),
                    "lease",
                )
                .await
            })
        };
        started.acquire().await.expect("call started").forget();
        lease.cancel_in_flight();
        let error = tokio::time::timeout(Duration::from_secs(1), call)
            .await
            .expect("call returns")
            .expect("call join")
            .expect_err("the revoked call is cancelled");
        assert!(error.to_string().contains("cancelled"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_a_stream_cancels_its_call() {
        let scratch = Scratch::new("stream-drop");
        let (tool, started, _release, cancels) = blocking_tool(&scratch, CallTracker::new(4));
        let stream = react::tool::registry::AsyncTool::run_streaming_with_call_id(
            &*tool,
            &serde_json::json!({}),
            "stream-drop",
        )
        .await
        .expect("stream");
        started.acquire().await.expect("call started").forget();
        drop(stream);
        for _ in 0..20 {
            if cancels.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            cancels.load(Ordering::SeqCst),
            1,
            "dropping the stream must cancel the only in-flight call"
        );
    }

    struct FloodRuntime;

    #[async_trait]
    impl Runtime for FloodRuntime {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Builtin
        }

        async fn tools(&self) -> Result<Vec<ToolDescriptor>, ExtensionError> {
            Ok(Vec::new())
        }

        async fn call_tool(
            &self,
            _name: &str,
            _arguments: Value,
            _context: &CallContext,
        ) -> Result<Value, ExtensionError> {
            Ok(Value::Null)
        }

        async fn call_tool_progress(
            &self,
            _name: &str,
            _arguments: Value,
            _context: &CallContext,
            progress: Option<tokio::sync::mpsc::Sender<Value>>,
        ) -> Result<ferris_sdk::host_runtime::ToolResult, ExtensionError> {
            if let Some(sender) = progress {
                for _ in 0..500 {
                    let _ = sender.try_send(serde_json::json!({"text": "x".repeat(100)}));
                }
            }
            Ok(ferris_sdk::host_runtime::ToolResult::text("done"))
        }
    }

    #[tokio::test]
    async fn streaming_progress_is_held_to_the_output_budget() {
        use futures::StreamExt as _;

        let scratch = Scratch::new("stream-budget");
        let tool = tool_with(&scratch, Arc::new(FloodRuntime), CallTracker::new(4), 1_000);
        let mut stream =
            react::tool::registry::AsyncTool::run_streaming(&*tool, &serde_json::json!({}))
                .await
                .expect("stream");
        // Let the producer run while nobody reads: the queue stays bounded.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut items = Vec::new();
        while let Some(item) = stream.next().await {
            items.push(item.expect("item"));
        }
        let progress: Vec<&String> = items
            .iter()
            .filter(|item| item.as_str() != "done")
            .collect();
        let bytes: usize = progress.iter().map(|item| item.len()).sum();
        assert!(bytes <= 1_000, "progress used {bytes} bytes");
        assert!(
            progress.iter().all(|item| item.len() <= MAX_PROGRESS_BYTES),
            "a single progress chunk exceeded the cap"
        );
        assert_eq!(items.last().map(String::as_str), Some("done"));
    }

    struct CapabilityProviderRuntime {
        shutdowns: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Runtime for CapabilityProviderRuntime {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Builtin
        }

        async fn tools(&self) -> Result<Vec<ToolDescriptor>, ExtensionError> {
            Ok(Vec::new())
        }

        async fn call_tool(
            &self,
            _name: &str,
            _arguments: Value,
            _context: &CallContext,
        ) -> Result<Value, ExtensionError> {
            Err(ExtensionError::UnsupportedRuntime {
                kind: "tool".to_string(),
            })
        }

        async fn invoke_capability(
            &self,
            call: ferris_sdk::host_runtime::CapabilityRuntimeCall,
            _observer: Option<Arc<dyn ferris_sdk::host_runtime::CapabilityEventObserver>>,
        ) -> Result<Value, ExtensionError> {
            Ok(
                serde_json::to_value(agent::capability::CapabilityOutput::text(call.capability))
                    .expect("output serializes"),
            )
        }

        async fn shutdown(&self) -> Result<(), ExtensionError> {
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn provider_descriptor() -> agent::capability::CapabilityDescriptor {
        let id: agent::capability::CapabilityId = "image/ai.image.generate".parse().expect("id");
        agent::capability::CapabilityDescriptor::new(
            id,
            agent::capability::CapabilityKind::Tool,
            ferris_sdk::Version::new(1, 0, 0),
            agent::capability::VersionSource::Declared,
        )
        .with_display_name("Generate image")
        .with_description("Generate an image")
        .with_input_schema(serde_json::json!({"type": "object", "properties": {}}))
        .with_output(agent::capability::OutputContract {
            content_types: vec!["text/plain".to_string()],
            schema: None,
        })
        .with_supports(agent::capability::FeatureSet {
            streaming: false,
            cancellation: true,
            progress: false,
            jobs: false,
        })
        .with_surface(agent::capability::SurfaceName::new("generate_image"))
    }

    fn capability_contributed(runtime: Arc<CapabilityProviderRuntime>) -> Contributed {
        let mut contributed = contributed(Vec::new(), TrustLevel::Builtin);
        contributed.extension = ExtensionId::parse("com.example.images").expect("id");
        contributed.name = "Images".to_string();
        contributed.runtime = runtime;
        contributed.capability_providers = vec![
            crate::extension::capability_provider::ContributedCapabilityProvider {
                contribution_id: "image".to_string(),
                handler: "image".to_string(),
                display_name: "Image".to_string(),
                description: "Images".to_string(),
                descriptors: vec![provider_descriptor()],
            },
        ];
        contributed
    }

    #[tokio::test]
    async fn capability_providers_share_publication_generation_and_stale_cleanup() {
        let scratch = Scratch::new("provider-publication");
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let runtime = Arc::new(CapabilityProviderRuntime {
            shutdowns: Arc::clone(&shutdowns),
        });
        let contributed = capability_contributed(runtime);
        let root = crate::extension::publication::PublishedContributionRoot::new();

        let generation_one = ferris_sdk::Generation::new(contributed.extension.clone());
        let candidate_one = Arc::new(
            PreparedBshContributions::prepare(
                generation_one.clone(),
                &contributed,
                policy(&scratch),
                EventBus::new(),
                None,
            )
            .expect("candidate one"),
        );
        let generation_one_id = candidate_one.generation_id();
        root.publish_batch(0, vec![Arc::clone(&candidate_one)])
            .expect("publish one");

        let view_one = root.acquire_request().expect("view one");
        let raw_one = view_one.capability_providers()[0].clone();
        assert_eq!(raw_one.owner().generation, generation_one_id);
        let provider_id = raw_one.id().clone();
        assert_eq!(provider_id.as_str(), "ferris:com.example.images:image");
        let capability_id = raw_one.descriptors()[0].id.clone();
        let catalogue = view_one.capability_catalogue().expect("catalogue");
        assert!(catalogue.get(&capability_id).is_some());
        let pinned_one = view_one
            .pinned_capability_provider(&provider_id)
            .expect("pinned provider");
        let workspace_id = agent::capability::WorkspaceId::new("ws:test").expect("workspace");
        let context = agent::capability::InvocationContext::local(
            agent::capability::InvocationId::new("inv:one"),
            agent::capability::Principal::Local {
                session: "s".to_string(),
                preset: "p".to_string(),
            },
            workspace_id.clone(),
        );
        let output = pinned_one
            .invoke(agent::capability::CapabilityCall {
                capability: &capability_id,
                operation: None,
                input: serde_json::json!({}),
                context: &context,
            })
            .await
            .expect("generation one invocation");
        assert_eq!(
            output,
            agent::capability::CapabilityOutput::text("ai.image.generate")
        );

        let generation_two = ferris_sdk::Generation::new(contributed.extension.clone());
        let candidate_two = Arc::new(
            PreparedBshContributions::prepare(
                generation_two,
                &contributed,
                policy(&scratch),
                EventBus::new(),
                None,
            )
            .expect("candidate two"),
        );
        let generation_two_id = candidate_two.generation_id();
        assert_ne!(generation_one_id, generation_two_id);
        let revision = root.snapshot().revision();
        let commit = root
            .publish_batch(revision, vec![Arc::clone(&candidate_two)])
            .expect("publish two");
        root.retain_retired(commit.retired);

        // A request admitted before replacement finishes against generation N.
        let second_context = agent::capability::InvocationContext::local(
            agent::capability::InvocationId::new("inv:one-finished"),
            agent::capability::Principal::Local {
                session: "s".to_string(),
                preset: "p".to_string(),
            },
            workspace_id.clone(),
        );
        pinned_one
            .invoke(agent::capability::CapabilityCall {
                capability: &capability_id,
                operation: None,
                input: serde_json::json!({}),
                context: &second_context,
            })
            .await
            .expect("pinned request finishes against N");
        // New direct admission cannot enter N once it is closed.
        let direct = raw_one
            .invoke(agent::capability::CapabilityCall {
                capability: &capability_id,
                operation: None,
                input: serde_json::json!({}),
                context: &second_context,
            })
            .await;
        assert!(matches!(
            direct,
            Err(agent::capability::CapabilityError::Unavailable { .. })
        ));

        let view_two = root.acquire_request().expect("view two");
        let raw_two = view_two.capability_providers()[0].clone();
        assert_eq!(raw_two.owner().generation, generation_two_id);
        assert_eq!(raw_two.id(), &provider_id);
        let stale = root.retire(root.snapshot().revision(), generation_one_id);
        assert!(matches!(
            stale,
            Err(crate::extension::publication::PublicationError::GenerationNotFound(_))
        ));
        assert_eq!(
            root.snapshot()
                .capability_provider(&provider_id)
                .expect("replacement remains")
                .generation_id(),
            generation_two_id
        );

        // A failed candidate leaves the committed generation serving.
        let failed_generation = ferris_sdk::Generation::new(contributed.extension.clone());
        let failed = Arc::new(
            PreparedBshContributions::prepare(
                failed_generation.clone(),
                &contributed,
                policy(&scratch),
                EventBus::new(),
                None,
            )
            .expect("failed candidate prepares"),
        );
        failed_generation.revoke();
        let error = root.publish_batch(root.snapshot().revision(), vec![failed]);
        assert!(matches!(
            error,
            Err(crate::extension::publication::PublicationError::CandidateAdmissionClosed(_))
        ));
        assert_eq!(
            root.snapshot()
                .capability_provider(&provider_id)
                .expect("old generation still serves")
                .generation_id(),
            generation_two_id
        );

        drop(pinned_one);
        drop(view_one);
        drop(view_two);
        root.reap_retired();
        assert_eq!(shutdowns.load(Ordering::SeqCst), 0);
        drop(candidate_one);
        drop(candidate_two);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::extension_tool_metadata;

    #[test]
    fn an_extension_tool_declares_medium_risk_and_no_version() {
        let metadata = extension_tool_metadata();

        assert!(metadata.version.is_none(), "a package versions as a whole");
        assert_eq!(metadata.risk.as_deref(), Some("medium"));
        assert!(
            metadata
                .side_effects
                .iter()
                .any(|effect| effect == "extension")
        );
        assert!(
            metadata
                .permissions
                .iter()
                .any(|scope| scope == "extension.call")
        );
    }
}
