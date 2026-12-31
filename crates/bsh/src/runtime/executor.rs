//! Execution seam: the Host owns the execution lifecycle, an executor owns
//! the model/tool work for exactly one accepted turn.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::contract::{
    BrowserView, CatalogueView, ExtensionsReport, FederationReport, JobOutputView, JobReport,
    MemoryReport, MessageRole, ReviewReport, SessionConfig, SessionConfigChange, SettingEdit,
    SettingsReport, SubagentReport, TaskBoardReport, TaskDetailReport, TurnUsage,
    WorkspaceDiffView, WorkspaceReport,
};
use super::host::ApprovalHandle;
use super::ids::{ExecutionId, SessionId, WorkspaceId};

/// One prior message supplied to an executor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryMessage {
    /// Who said it.
    pub role: MessageRole,
    /// What was said.
    pub text: String,
}

/// One fact a running turn reports about its work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnProgress {
    /// The model asked for one tool call.
    ToolCallStarted {
        /// Position of the call within its turn, counting from one.
        step: u64,
        /// Tool name.
        tool: String,
        /// One-line description of the arguments.
        summary: String,
        /// The arguments as JSON.
        args: String,
    },
    /// The call returned.
    ToolCallFinished {
        /// Position of the call within its turn, counting from one.
        step: u64,
        /// Tool name.
        tool: String,
        /// Whether the result reports a failure.
        ok: bool,
        /// Output text the model received.
        output: String,
        /// Wall-clock duration in milliseconds.
        duration_ms: u64,
    },
    /// More assistant text arrived. Never journaled: the committed message
    /// carries the whole answer, so activity only makes a running turn
    /// readable.
    AssistantText {
        /// The next piece of the answer.
        text: String,
    },
    /// More reasoning arrived. Never journaled for the same reason: the
    /// committed message carries the whole trace, so this only makes a
    /// running turn readable.
    AssistantReasoning {
        /// The next piece of the trace.
        text: String,
    },
    /// The model replaced its working plan through `update_plan`.
    PlanUpdated {
        /// The whole plan, in the model's order.
        items: Vec<agent::tools::plan::PlanItem>,
    },
    /// The running turn took a steered message at its next step.
    SteerTaken {
        /// The ticket the Host queued the message under.
        ticket: u64,
    },
    /// The turn's request was assembled with auto-injected context.
    ContextInjected {
        /// One block per injected source, in the request's order.
        injections: Vec<crate::model::ContextInjection>,
    },
    /// The turn ended before taking a steered message, so the Host hands it
    /// back to the client's queue.
    SteerWithdrawn {
        /// The ticket the Host queued the message under.
        ticket: u64,
    },
}

/// The executor-facing seam for reporting tool work.
#[derive(Clone, Default)]
pub struct ProgressHandle {
    sender: Option<mpsc::UnboundedSender<TurnProgress>>,
}

impl ProgressHandle {
    /// A handle that reports nowhere.
    #[must_use]
    pub fn detached() -> Self {
        Self::default()
    }

    /// Bind a handle to the Host's progress channel.
    pub(crate) fn attached(sender: mpsc::UnboundedSender<TurnProgress>) -> Self {
        Self {
            sender: Some(sender),
        }
    }

    /// Report one fact. A closed channel means the turn was cancelled and the
    /// Host stopped listening; the tool still ran, so this is not an error.
    pub fn emit(&self, progress: TurnProgress) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(progress);
        }
    }

    /// Whether this handle reaches a Host.
    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.sender.is_some()
    }
}

/// Why a steer was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerRefusal {
    /// The turn has not attached its agent's mailbox yet, or it already ended.
    NotRunning,
    /// The running turn's mailbox is full.
    Full,
}

/// The Host's handle to a running turn's steer mailbox.
#[derive(Clone, Default)]
pub struct SteerHandle {
    mailbox: Arc<Mutex<Option<Arc<agent::SteerMailbox>>>>,
}

impl SteerHandle {
    /// Publish the mailbox of the agent this turn built.
    pub fn attach(&self, mailbox: Arc<agent::SteerMailbox>) {
        *self
            .mailbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(mailbox);
    }

    /// Drop the mailbox the turn published, once the turn can no longer be
    /// steered.
    pub fn detach(&self) {
        *self
            .mailbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    /// Queue one message for the running turn's next step.
    pub fn steer(&self, text: String, ticket: u64) -> Result<(), SteerRefusal> {
        let mailbox = self
            .mailbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or(SteerRefusal::NotRunning)?;
        let message = agent::SteerMessage {
            content: react::llm::Content::Text(text),
            ticket,
        };
        if mailbox.push(message) {
            Ok(())
        } else {
            Err(SteerRefusal::Full)
        }
    }
}

/// Everything an executor needs for one turn. It contains no Host handles other
/// than the approval gate, the progress channel and the steer slot, so an
/// executor cannot mutate session state directly.
pub struct TurnContext {
    /// Workspace.
    pub workspace_id: WorkspaceId,
    /// Session.
    pub session_id: SessionId,
    /// Execution identity.
    pub execution_id: ExecutionId,
    /// The new user text.
    pub text: String,
    /// Pictures the reader attached, as stored data URLs.
    pub images: Vec<String>,
    /// Transcript before this turn, oldest first.
    pub history: Vec<HistoryMessage>,
    /// The stored rows the turn replays, with their tool traffic and images.
    pub transcript: Vec<crate::model::ChatMessage>,
    /// Configuration this session's turn runs with.
    pub config: SessionConfig,
    /// The session's goal, when it has one, so the goal tools and their store
    /// are attached exactly as the window attaches them.
    pub goal: Option<crate::model::Goal>,
    /// Gate for operator approval of a concrete action.
    pub approvals: ApprovalHandle,
    /// Channel for the tool work this turn does.
    pub progress: ProgressHandle,
    /// The running turn's next-step inbox, attached by the executor once its
    /// agent is built.
    pub steer: SteerHandle,
}

/// Everything an executor needs to fold one session's older history.
pub struct CompactContext {
    /// Workspace.
    pub workspace_id: WorkspaceId,
    /// Session whose history is folded.
    pub session_id: SessionId,
    /// Configuration the session runs with.
    pub config: SessionConfig,
    /// Transcript to fold, oldest first.
    pub history: Vec<HistoryMessage>,
}

/// One checkpoint an executor produced.
#[derive(Debug, Clone)]
pub struct CompactionOutput {
    /// Checkpoint text the summarizer wrote.
    pub summary: String,
    /// Transcript messages the checkpoint replaces.
    pub folded: u64,
}

/// One automatic checkpoint installed before a turn streamed.
#[derive(Debug, Clone)]
pub struct AutoCompaction {
    /// Checkpoint text the summarizer wrote.
    pub summary: String,
    /// Messages the checkpoint replaced.
    pub folded: u64,
    /// Estimated tokens in the replaced span.
    pub before_tokens: usize,
}

/// A successful turn.
#[derive(Debug, Clone, Default)]
pub struct TurnOutput {
    /// Final assistant text.
    pub text: String,
    /// Provider-reported usage for the turn, when the model reported one.
    pub usage: Option<TurnUsage>,
    /// The turn's reasoning, when the model produced one.
    pub reasoning: String,
    /// The order this turn's thinking, text and tool calls arrived in.
    pub parts: Vec<crate::model::TurnPart>,
    /// When the turn's first visible output arrived, in unix seconds.
    pub first_output: Option<u64>,
    /// The model this turn ran against, as the window records it per turn.
    pub model: String,
    /// The skills a `/name` gesture loaded into this turn's prompt.
    pub skills: Vec<crate::model::SkillInvocation>,
    /// The context/persona blocks injected into this turn's prompt.
    pub injections: Vec<crate::model::ContextInjection>,
    /// A checkpoint the context-pressure trigger installed before the turn.
    pub auto_compaction: Option<AutoCompaction>,
    /// The session's goal after the turn's goal tools ran, when it has one.
    pub goal: Option<crate::model::Goal>,
    /// The goal identity/revision this turn started under, so a late settlement
    /// cannot overwrite a goal the reader edited or cleared meanwhile.
    pub goal_fence: Option<agent::goal::GoalFence>,
    /// The project's own check command, when the turn's effective settings name
    /// one; the goal gate uses it to recognise a successful verification.
    pub verify_command: Option<String>,
    /// The localized sentence to attach when a completion lacks verification.
    pub verification_missing: Option<String>,
}

/// A failed turn.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct TurnError {
    /// Detail safe to publish to clients.
    pub message: String,
    /// What the turn produced before it failed.
    pub partial: Option<Box<TurnOutput>>,
}

impl TurnError {
    /// Build a failure from any displayable error.
    pub fn new(message: impl ToString) -> Self {
        Self {
            message: message.to_string(),
            partial: None,
        }
    }

    /// Attach the output the turn produced before it failed.
    #[must_use]
    pub fn with_partial(mut self, partial: TurnOutput) -> Self {
        self.partial = Some(Box::new(partial));
        self
    }
}

/// One turn executor implementation.
#[async_trait]
pub trait TurnExecutor: Send + Sync {
    /// The policy snapshot the last build compiled, when it keeps one.
    fn policy_audit(&self) -> Option<crate::state::PolicyAuditView> {
        None
    }

    /// The MCP servers this executor connected.
    fn mcp_namespaces(&self) -> Vec<String> {
        Vec::new()
    }

    /// Policy entries this executor recorded, when it keeps them.
    fn policy_log(
        &self,
    ) -> Option<std::sync::Arc<std::sync::Mutex<Vec<agent::policy::PolicyAuditEntry>>>> {
        None
    }
    /// Run one accepted turn. Cancellation is implemented by dropping this
    /// future, so an implementation must not rely on running destructors for
    /// durable side effects.
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError>;

    /// Fold this session's older history into one checkpoint.
    async fn compact(&self, _context: CompactContext) -> Result<CompactionOutput, TurnError> {
        Err(TurnError::new(
            "this executor cannot compact a session: it carries no model",
        ))
    }

    /// Whether the model this session's next turn resolves to takes pictures.
    fn accepts_images(&self, _config: &SessionConfig) -> Option<bool> {
        None
    }

    /// What a session created on this Host starts with.
    fn default_config(&self) -> SessionConfig {
        SessionConfig::default()
    }

    /// Models and presets a session may be configured with.
    fn catalogue(&self) -> CatalogueView {
        CatalogueView::default()
    }

    /// The workspace's durable memories, listed or recalled.
    fn memories(&self, _query: Option<&str>) -> MemoryReport {
        MemoryReport {
            memories: Vec::new(),
            state: "unsupported".to_string(),
            error: None,
        }
    }

    /// One directory of the workspace this executor serves, or one file in it.
    fn files(&self, _path: &str) -> WorkspaceReport {
        WorkspaceReport {
            state: "unsupported".to_string(),
            ..WorkspaceReport::default()
        }
    }

    /// The workspace's changed files, or one path's comparison.
    fn diff(&self, _path: &str) -> WorkspaceDiffView {
        WorkspaceDiffView {
            state: "unsupported".to_string(),
            ..WorkspaceDiffView::default()
        }
    }

    /// The workspace's durable task board.
    fn tasks(&self) -> TaskBoardReport {
        TaskBoardReport {
            state: "unsupported".to_string(),
            ..TaskBoardReport::default()
        }
    }

    /// One task's full record.
    fn task_detail(&self, _id: &str) -> TaskDetailReport {
        TaskDetailReport {
            state: "unsupported".to_string(),
            ..TaskDetailReport::default()
        }
    }

    /// The extensions this build has installed, and whether each is in force.
    fn extensions(&self) -> ExtensionsReport {
        ExtensionsReport {
            state: "unsupported".to_string(),
            ..ExtensionsReport::default()
        }
    }

    /// The federation node this executor's build runs and the peers it trusts.
    fn federation(&self) -> FederationReport {
        FederationReport {
            state: "unsupported".to_string(),
            ..FederationReport::default()
        }
    }

    /// One session's latest review: the files its turn changed, and the diff of
    /// the change this request names.
    fn review(&self, _session: &str, _change: Option<&str>) -> ReviewReport {
        ReviewReport {
            state: "unsupported".to_string(),
            ..ReviewReport::default()
        }
    }

    /// The delegated child runs a conversation started, or every run this
    /// executor holds.
    fn subagents(&self, _session: Option<&str>) -> SubagentReport {
        SubagentReport {
            state: "unsupported".to_string(),
            ..SubagentReport::default()
        }
    }

    /// The browser's page: what the agent's browser tools last read.
    fn browser(&self) -> BrowserView {
        BrowserView {
            status: "unsupported".to_string(),
            error: Some(String::from(
                "this executor carries no browser: its build cannot read a page",
            )),
            ..BrowserView::default()
        }
    }

    /// The live background jobs this executor's turns started.
    fn jobs(&self, _session: Option<&str>) -> JobReport {
        JobReport {
            state: "unsupported".to_string(),
            ..JobReport::default()
        }
    }

    /// One background job's captured output.
    fn job_output(&self, _id: &str, _max_bytes: Option<usize>) -> JobOutputView {
        JobOutputView {
            state: "unsupported".to_string(),
            ..JobOutputView::default()
        }
    }

    /// Stop one background job.
    fn kill_job(&self, _id: &str) -> Result<(), String> {
        Err(String::from(
            "this executor carries no job registry: its build cannot start a background process",
        ))
    }

    /// Stop every running child turn of one conversation, or of all of them.
    fn interrupt_agents(&self, _session: Option<&str>) -> Result<usize, String> {
        Err(String::from(
            "this executor carries no subagent registry: its build cannot stop a child turn",
        ))
    }

    /// What this executor's settings resolve to, as a settings pane reads them.
    fn settings(&self, _section: Option<&str>) -> SettingsReport {
        SettingsReport {
            state: "unsupported".to_string(),
            error: Some(String::from(
                "this executor carries no settings: it was not built from a shell configuration",
            )),
            ..SettingsReport::default()
        }
    }

    /// Write settings fields and answer with what the next turn resolves.
    fn update_settings(&self, _edits: &[SettingEdit]) -> Result<SettingsReport, String> {
        Err(String::from(
            "this executor carries no settings: it was not built from a shell configuration",
        ))
    }

    /// Apply one configuration patch and say whether the session may run it.
    fn configure(
        &self,
        current: &SessionConfig,
        change: &SessionConfigChange,
    ) -> Result<SessionConfig, String> {
        apply_config_change(current, change)
    }

    /// Record a permission change where this executor keeps it.
    fn set_permission(&self, _mode: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Apply one configuration patch, refusing a permission mode the contract does
/// not name.
pub fn apply_config_change(
    current: &SessionConfig,
    change: &SessionConfigChange,
) -> Result<SessionConfig, String> {
    let mut next = current.clone();
    if let Some(provider) = &change.provider {
        next.provider = Some(provider.clone());
    }
    if let Some(model) = &change.model {
        next.model = Some(model.clone());
    }
    if let Some(preset) = &change.preset {
        next.preset = Some(preset.clone());
    }
    if let Some(permission) = &change.permission {
        if !crate::runtime::contract::PERMISSION_MODES.contains(&permission.as_str()) {
            return Err(format!(
                "unknown permission mode '{permission}'; expected one of {}",
                crate::runtime::contract::PERMISSION_MODES.join(", ")
            ));
        }
        next.permission = permission.clone();
    }
    if let Some(plan_mode) = change.plan_mode {
        next.plan_mode = plan_mode;
    }
    Ok(next)
}

/// Model settings for the built-in ReAct executor.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReactSettings {
    /// Model identifier.
    pub model: String,
    /// Provider base URL.
    pub base_url: String,
    /// Provider API key. Never logged.
    pub api_key: String,
    /// System prompt prefix.
    pub system_prompt: String,
    /// ReAct step cap.
    pub max_steps: usize,
}

impl ReactSettings {
    /// Whether enough configuration exists to call a provider.
    #[must_use]
    pub fn is_configured(&self) -> bool {
        !self.model.trim().is_empty() && !self.base_url.trim().is_empty()
    }
}

/// One `agent` ReAct turn through a provider written into `host.toml`.
pub struct ReactExecutor {
    settings: ReactSettings,
}

impl ReactExecutor {
    /// Build an executor from provider settings.
    #[must_use]
    pub fn new(settings: ReactSettings) -> Self {
        Self { settings }
    }

    /// The settings this executor uses, with the key redacted.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "model={} base_url={} max_steps={}",
            self.settings.model, self.settings.base_url, self.settings.max_steps
        )
    }
}

#[async_trait]
impl TurnExecutor for ReactExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        if !self.settings.is_configured() {
            return Err(TurnError::new(
                "no model provider configured for this Host (set [agent] in host.toml)",
            ));
        }
        let mut config =
            agent::AgentConfig::default().name(format!("bsh-runtime-{}", context.session_id));
        config.model = self.settings.model.clone();
        config.base_url = self.settings.base_url.clone();
        config.api_key = self.settings.api_key.clone();
        if self.settings.max_steps > 0 {
            config.max_steps = self.settings.max_steps;
        }
        if self.settings.system_prompt.trim().is_empty() {
            config.system_prompt = DEFAULT_SYSTEM_PROMPT.to_string();
        } else {
            config.system_prompt = self.settings.system_prompt.clone();
        }
        let global = crate::settings::global::GlobalSettings::load(
            &crate::settings::global::GlobalSettings::path(),
        )
        .unwrap_or_default();
        let decision = crate::settings::decision::runtime_from_section(&global.decision, None)
            .map_err(TurnError::new)?;
        let agent = agent::Agent::from_config(config).with_decision_runtime(&decision);
        let task = render_task(&context);
        let text = agent
            .react(task)
            .await
            .map_err(|error| TurnError::new(error.to_string()))?;
        Ok(TurnOutput {
            text,
            ..TurnOutput::default()
        })
    }
}

/// The system prompt for a `host.toml`-pinned, tool-less executor.
pub const DEFAULT_SYSTEM_PROMPT: &str = "You are the BSH runtime assistant. Answer the user's turn directly and plainly. \
     This Host was configured from host.toml alone and runs without tools; do not claim to \
     have executed commands or changed files. A Host that reads the shell's settings runs \
     the desktop's full agent instead.";

fn render_task(context: &TurnContext) -> String {
    if context.history.is_empty() {
        return context.text.clone();
    }
    let mut task = String::from("Conversation so far:\n");
    for message in &context.history {
        let role = match message.role {
            MessageRole::User => "User",
            MessageRole::Assistant => "Assistant",
        };
        task.push_str(role);
        task.push_str(": ");
        task.push_str(&message.text);
        task.push('\n');
    }
    task.push_str("\nUser: ");
    task.push_str(&context.text);
    task
}

/// A deterministic executor that echoes the turn. It exists for smoke tests and
/// `bsh host --echo`; it is never selected by default.
pub struct EchoExecutor;

#[async_trait]
impl TurnExecutor for EchoExecutor {
    async fn execute(&self, context: TurnContext) -> Result<TurnOutput, TurnError> {
        Ok(TurnOutput {
            text: format!("[host echo {}] {}", context.execution_id, context.text),
            ..TurnOutput::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::host::ApprovalHandle;

    #[test]
    fn task_includes_history_in_order() {
        let context = TurnContext {
            workspace_id: WorkspaceId::new(),
            session_id: SessionId::new(),
            execution_id: ExecutionId::new(),
            text: "third".to_string(),
            images: Vec::new(),
            history: vec![
                HistoryMessage {
                    role: MessageRole::User,
                    text: "first".into(),
                },
                HistoryMessage {
                    role: MessageRole::Assistant,
                    text: "second".into(),
                },
            ],
            transcript: Vec::new(),
            config: crate::runtime::contract::SessionConfig::default(),
            goal: None,
            approvals: ApprovalHandle::detached(),
            progress: ProgressHandle::detached(),
            steer: SteerHandle::default(),
        };
        let task = render_task(&context);
        assert!(task.starts_with("Conversation so far:\nUser: first\nAssistant: second"));
        assert!(task.ends_with("User: third"));
    }
}
