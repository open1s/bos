//! Subagent runs: the child tasks a turn delegates and the header lists.
//!
//! The registry is shared between the tool that runs a child agent and the
//! state the conversation reads, so a run is visible while it is still
//! streaming. It holds only the small public facts the header needs - title,
//! prompt, status, timing and token usage - never the child's context.
//!
//! A run is bound to a [`SubagentBackend`]. The built-in one - a local BSH
//! child agent - is the default and the only one that runs today; the seam is
//! what lets an external backend own a child later without the registry
//! learning a second life cycle (RFC ACP-12, `docs/rfc/acp-shared-runtime.md`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The lifecycle state of one subagent run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SubagentStatus {
    /// The child agent is running.
    Running,
    /// The child returned a final answer.
    Done,
    /// The child's turn ended in an error.
    Failed,
}

impl SubagentStatus {
    /// Whether this run still occupies a concurrency slot.
    pub(crate) fn is_running(self) -> bool {
        matches!(self, SubagentStatus::Running)
    }
}

/// One child transcript row, flattened from the child's session.
#[derive(Clone, Debug)]
pub(crate) struct SubagentMessage {
    /// user, assistant or tool.
    pub(crate) role: String,
    /// The message text or tool output.
    pub(crate) content: String,
    /// The tool name, when this row is a tool call or result.
    pub(crate) tool: Option<String>,
}

/// One subagent run as the header lists it.
#[derive(Clone, Debug)]
pub(crate) struct SubagentRun {
    /// Stable run id, also used by the menu row.
    pub(crate) id: String,
    /// The root conversation the run belongs to.
    pub(crate) session: String,
    /// The run id of the direct parent, or the session id at the root.
    pub(crate) parent: String,
    /// How deep below the session root this run sits.
    pub(crate) depth: usize,
    /// Who runs this child: the built-in backend, or an external one with the
    /// binding it is reachable by. Saved with the run's metadata.
    pub(crate) backend: SubagentBinding,
    /// The short description the model supplied.
    pub(crate) title: String,
    /// The task text handed to the child.
    pub(crate) prompt: String,
    /// Lifecycle state.
    pub(crate) status: SubagentStatus,
    /// Epoch milliseconds when the child started.
    pub(crate) started_at: u64,
    /// Epoch milliseconds when the child finished, when it has.
    pub(crate) finished_at: Option<u64>,
    /// A rough token estimate shown while the child has not reported usage.
    pub(crate) estimated_tokens: u64,
    /// Prompt tokens the child reported.
    pub(crate) prompt_tokens: u64,
    /// Completion tokens the child reported.
    pub(crate) completion_tokens: u64,
    /// The child's final answer, when it finished.
    pub(crate) result: Option<String>,
    /// The failure text, when it failed.
    pub(crate) error: Option<String>,
    /// Monotonic counter for live transcript/token updates.
    pub(crate) revision: u64,
    /// The child's flattened transcript.
    pub(crate) transcript: Vec<SubagentMessage>,
    /// Prompts the reader sent while the child was still working, oldest
    /// first. They are drawn after the transcript and start a child turn of
    /// their own once the current one settles, exactly like a normal session's
    /// queue. They are deliberately not part of the transcript: a saved child
    /// must never carry a prompt no turn ever answered.
    pub(crate) pending: Vec<String>,
}

impl SubagentStatus {
    /// The persisted spelling.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }

    /// Read the persisted spelling; an unknown value is a finished run.
    pub(crate) fn from_name(name: &str) -> Self {
        match name {
            "running" => Self::Running,
            "failed" => Self::Failed,
            _ => Self::Done,
        }
    }
}

/// Which backend runs one delegated child.
///
/// The built-in backend is a local BSH Agent that inherits the parent's model,
/// policy and tools, and it is the default everywhere. Any other backend runs
/// the child outside this process and reports only facts the delegation domain
/// already models - status, transcript rows, tokens and a final result. The ACP
/// Client is the first such backend (RFC ACP-12/ACP-13); this type is the
/// spelling it is recorded under, not a plugin framework.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum SubagentBackendKind {
    /// A local BSH child agent: the default, and the only backend that runs
    /// today.
    #[default]
    Builtin,
    /// An external ACP Agent, reached over a connection BSH owns.
    Acp,
}

impl SubagentBackendKind {
    /// The persisted spelling.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Acp => "acp",
        }
    }

    /// Read the persisted spelling.
    ///
    /// An unknown value is the built-in backend: a file written by a build that
    /// knew a backend this one cannot drive still opens as a local child it can
    /// run, rather than inventing a backend BSH has no client for.
    pub(crate) fn from_name(name: &str) -> Self {
        match name {
            "acp" => Self::Acp,
            _ => Self::Builtin,
        }
    }
}

impl Serialize for SubagentBackendKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SubagentBackendKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Ok(Self::from_name(&name))
    }
}

/// What the delegation domain needs of whoever runs a child.
///
/// Deliberately this small: the registry owns the run row, the slot, the
/// transcript and the status, and asks a backend only the questions whose
/// answers differ between a local child and an external one. Every run today is
/// hosted by [`SubagentBackendKind::Builtin`]; the ACP Client is the second
/// implementation the seam exists for (RFC ACP-12), and it adds the verbs it
/// needs - start, send, cancel, observe - rather than this type guessing their
/// shape now.
pub(crate) trait SubagentBackend {
    /// Whether BSH hosts this child's turn in this process.
    ///
    /// True for a built-in child: the registry holds its Agent, aborts the task
    /// to stop it, and can rebuild it from the rows it produced so a follow-up
    /// continues the same conversation. False for an external child, whose turn
    /// belongs to another process: a stop is a request over its connection
    /// whose outcome is not assumed, and a follow-up must travel the same way
    /// instead of being answered locally over rows BSH only mirrors.
    fn hosted_locally(&self) -> bool;
}

impl SubagentBackend for SubagentBackendKind {
    fn hosted_locally(&self) -> bool {
        matches!(self, Self::Builtin)
    }
}

/// Who runs one delegated child, and the identifiers it is reachable by.
///
/// Persisted with the run's metadata instead of in an index of its own, so a
/// restored run knows its backend with no extra store, and an external run
/// keeps what BSH needs to reach it again. The remote values are opaque: BSH
/// identifiers stay canonical (ADR-ACP-005).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SubagentBinding {
    /// The backend that runs the child.
    #[serde(default)]
    pub(crate) kind: SubagentBackendKind,
    /// The connection an external child runs on. Absent for a local child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) connection: Option<String>,
    /// The external Agent's own session identifier, opaque to BSH.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_session: Option<String>,
}

impl SubagentBinding {
    /// The built-in binding: a local child, with no remote facts.
    pub(crate) fn builtin() -> Self {
        Self::default()
    }
}

impl SubagentRun {
    /// The run as the task seam observes it.
    pub(crate) fn snapshot(&self) -> crate::extension::runs::RunSnapshot {
        use crate::extension::runs::{RunSnapshot, RunState};
        let state = match self.status {
            SubagentStatus::Running => RunState::Running,
            SubagentStatus::Done => RunState::Succeeded,
            SubagentStatus::Failed => RunState::Failed,
        };
        RunSnapshot {
            id: self.id.clone(),
            state,
            result: self.result.clone(),
            tokens: self.prompt_tokens + self.completion_tokens,
            steps: 0,
            error: self.error.clone(),
        }
    }

    /// The child transcript as the main chat rows expect it.
    ///
    /// Tool calls become ToolEvent entries on the preceding assistant row and a
    /// following result fills that event's output, so the child can be rendered
    /// by the same transcript component as a normal session.
    pub(crate) fn chat_messages(&self) -> Vec<crate::model::ChatMessage> {
        use crate::model::{ChatMessage, Role, ToolEvent};
        let mut out: Vec<ChatMessage> = Vec::new();
        for row in &self.transcript {
            match row.role.as_str() {
                "user" => out.push(ChatMessage::user(row.content.clone())),
                "assistant" => {
                    let mut message = ChatMessage::assistant();
                    message.text = row.content.clone();
                    out.push(message);
                }
                _ => {
                    if let Some(name) = &row.tool {
                        let args = row
                            .content
                            .strip_prefix(name)
                            .map(str::trim)
                            .unwrap_or(row.content.as_str())
                            .to_string();
                        let event = ToolEvent {
                            name: name.clone(),
                            args,
                            output: None,
                            ms: None,
                            at: None,
                        };
                        if let Some(last) = out.last_mut()
                            && last.role == Role::Assistant
                        {
                            last.tools.push(event);
                            continue;
                        }
                        let mut message = ChatMessage::assistant();
                        message.tools.push(event);
                        out.push(message);
                    } else if let Some(last) = out.iter_mut().rev().find(|message| {
                        message.role == Role::Assistant
                            && message
                                .tools
                                .last()
                                .is_some_and(|tool| tool.output.is_none())
                    }) {
                        if let Some(tool) = last.tools.last_mut() {
                            tool.output = Some(row.content.clone());
                        }
                    } else {
                        let mut message = ChatMessage::assistant();
                        message.text = row.content.clone();
                        out.push(message);
                    }
                }
            }
        }
        // The engine must record one assistant row per answer, but keep the
        // view model honest if an older transcript already carries a duplicate.
        out.dedup_by(|a, b| {
            a.role == Role::Assistant
                && b.role == Role::Assistant
                && a.text == b.text
                && a.tools.is_empty()
                && b.tools.is_empty()
        });
        out
    }

    /// The transcript the main chat draws for this run: the settled rows plus
    /// the prompts still waiting behind the current turn.
    ///
    /// The pending rows are view-only. A child that is saved keeps
    /// [`Self::chat_messages`] as its transcript, so a prompt the child never
    /// answered cannot reappear as history after a restart.
    pub(crate) fn preview_messages(&self) -> Vec<crate::model::ChatMessage> {
        let mut out = self.chat_messages();
        for prompt in &self.pending {
            out.push(crate::model::ChatMessage::user(prompt.clone()));
        }
        out
    }

    /// The metadata document saved beside the child's transcript.
    pub(crate) fn meta(&self) -> crate::model::SubagentMeta {
        crate::model::SubagentMeta {
            root_id: self.session.clone(),
            parent_id: self.parent.clone(),
            depth: self.depth,
            status: self.status.as_str().to_string(),
            prompt: self.prompt.clone(),
            estimated_tokens: self.estimated_tokens,
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            started_at: self.started_at,
            finished_at: self.finished_at,
            result: self.result.clone(),
            error: self.error.clone(),
            backend: self.backend.clone(),
        }
    }

    /// Whether BSH hosts this child's turn in this process.
    ///
    /// A local child is stopped, resumed and read from this side; an external
    /// one is none of those, so every path that used to assume a local child
    /// asks this first.
    pub(crate) fn hosted_locally(&self) -> bool {
        self.backend.kind.hosted_locally()
    }

    /// Total tokens the child reported.
    ///
    /// Test-only now: every reader takes it from the header, which never
    /// clones the transcript this row carries.
    #[cfg(test)]
    pub(crate) fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    /// Milliseconds the run has taken, saturating at zero.
    pub(crate) fn elapsed_ms(&self) -> u64 {
        let end = self.finished_at.unwrap_or_else(now_ms);
        end.saturating_sub(self.started_at)
    }
}

/// One run as the selector, the task graph and the persistence check need it.
///
/// Deliberately EXCLUDES the transcript. These rows are read on every frame
/// (the header chip and its menu) and again on each clock tick (the child
/// clock, the one-second jobs clock), and a transcript can hold every tool
/// output a child produced. Cloning that per frame and per tick was the cost
/// this type removes: a header is a fixed handful of small fields, so a reader
/// pays for what it displays, not for history it never looks at.
#[derive(Clone, Debug)]
pub(crate) struct SubagentHeader {
    /// Stable run id.
    pub(crate) id: String,
    /// The root conversation the run belongs to.
    pub(crate) session: String,
    /// The run id of the direct parent, or the session id at the root.
    pub(crate) parent: String,
    /// How deep below the session root this run sits.
    pub(crate) depth: usize,
    /// The short description the model supplied.
    pub(crate) title: String,
    /// The task text handed to the child, clipped to a menu hint.
    ///
    /// The full prompt is on the run, and on the child's first row in its
    /// view; a header is cloned several times per frame, so it carries only
    /// what the selector shows.
    pub(crate) prompt: String,
    /// Lifecycle state.
    pub(crate) status: SubagentStatus,
    /// Epoch milliseconds when the child started.
    pub(crate) started_at: u64,
    /// Epoch milliseconds when the child finished, when it has.
    pub(crate) finished_at: Option<u64>,
    /// A rough token estimate shown while the child has not reported usage.
    pub(crate) estimated_tokens: u64,
    /// Prompt tokens the child reported.
    pub(crate) prompt_tokens: u64,
    /// Completion tokens the child reported.
    pub(crate) completion_tokens: u64,
    /// Monotonic counter for live updates; a view rebuilds only when it moves.
    pub(crate) revision: u64,
    /// How many prompts wait behind the current turn.
    pub(crate) pending: usize,
    /// Transcript rows the run has recorded, for the task graph's step count.
    pub(crate) steps: usize,
    /// The final answer clipped to the menu's hint length, when one exists.
    pub(crate) result_hint: Option<String>,
    /// The failure text, when it failed.
    pub(crate) error: Option<String>,
}

impl SubagentHeader {
    /// Total tokens the child reported.
    pub(crate) fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    /// Milliseconds the run has taken, saturating at zero.
    pub(crate) fn elapsed_ms(&self) -> u64 {
        let end = self.finished_at.unwrap_or_else(now_ms);
        end.saturating_sub(self.started_at)
    }
}

impl SubagentRun {
    /// The cheap view of this run.
    pub(crate) fn header(&self) -> SubagentHeader {
        // The menu hints with at most this many characters; clipping here is
        // what keeps a long final answer or prompt out of every frame's clone.
        const HINT_CHARS: usize = 200;
        const PROMPT_HINT_CHARS: usize = 400;
        SubagentHeader {
            id: self.id.clone(),
            session: self.session.clone(),
            parent: self.parent.clone(),
            depth: self.depth,
            title: self.title.clone(),
            prompt: self.prompt.chars().take(PROMPT_HINT_CHARS).collect(),
            status: self.status,
            started_at: self.started_at,
            finished_at: self.finished_at,
            estimated_tokens: self.estimated_tokens,
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self.completion_tokens,
            revision: self.revision,
            pending: self.pending.len(),
            steps: self.transcript.len(),
            result_hint: self
                .result
                .as_deref()
                .map(|text| text.chars().take(HINT_CHARS).collect()),
            error: self.error.clone(),
        }
    }
}

/// The shared run registry.
#[derive(Default)]
pub(crate) struct SubagentRegistry {
    runs: Mutex<Vec<SubagentRun>>,
    /// The live child agent behind each settled run, so the reader can send a
    /// follow-up into the same conversation.
    agents: Mutex<HashMap<String, Arc<tokio::sync::Mutex<agent::Agent>>>>,
    /// The abort handle of each running turn, so it can be stopped.
    ///
    /// A detached child is a Tokio task; without its handle the only way to
    /// stop one is to stop the whole runner. The handle is registered when the
    /// turn is spawned and dropped when it settles or is interrupted.
    handles: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    next: AtomicU64,
}

/// How many child runs may occupy the machine at once.
pub(crate) const SUBAGENT_SLOTS: usize = 3;

impl SubagentRegistry {
    /// Start one run and return its id.
    ///
    /// Test-only now that the tool reserves a slot atomically through
    /// [`Self::try_begin`]; the tests still want the unconditional form.
    #[cfg(test)]
    pub(crate) fn begin(
        &self,
        session: &str,
        parent: &str,
        depth: usize,
        estimated_tokens: u64,
        title: &str,
        prompt: &str,
    ) -> String {
        let _ = self.next.fetch_add(1, Ordering::Relaxed);
        let id = format!("sub-{}", Uuid::new_v4());
        let run = SubagentRun {
            id: id.clone(),
            session: session.to_string(),
            parent: parent.to_string(),
            depth,
            // A child started through the registry's own entry point is the
            // built-in one: an external backend attaches its binding when it
            // owns the child (RFC ACP-12).
            backend: SubagentBinding::builtin(),
            title: title.to_string(),
            prompt: prompt.to_string(),
            status: SubagentStatus::Running,
            started_at: now_ms(),
            finished_at: None,
            estimated_tokens,
            prompt_tokens: 0,
            completion_tokens: 0,
            result: None,
            error: None,
            revision: 0,
            transcript: Vec::new(),
            pending: Vec::new(),
        };
        if let Ok(mut runs) = self.runs.lock() {
            runs.push(run);
        }
        id
    }

    /// Start one run only when a concurrency slot is free.
    ///
    /// The check and the insert share one lock: a batch of parallel subagent
    /// calls cannot all observe the same free slot and overrun the cap.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_begin(
        &self,
        session: &str,
        parent: &str,
        depth: usize,
        estimated_tokens: u64,
        title: &str,
        prompt: &str,
        limit: usize,
    ) -> Option<String> {
        let _ = self.next.fetch_add(1, Ordering::Relaxed);
        let id = format!("sub-{}", Uuid::new_v4());
        let run = SubagentRun {
            id: id.clone(),
            session: session.to_string(),
            parent: parent.to_string(),
            depth,
            // A child started through the registry's own entry point is the
            // built-in one: an external backend attaches its binding when it
            // owns the child (RFC ACP-12).
            backend: SubagentBinding::builtin(),
            title: title.to_string(),
            prompt: prompt.to_string(),
            status: SubagentStatus::Running,
            started_at: now_ms(),
            finished_at: None,
            estimated_tokens,
            prompt_tokens: 0,
            completion_tokens: 0,
            result: None,
            error: None,
            revision: 0,
            transcript: Vec::new(),
            pending: Vec::new(),
        };
        let mut runs = self.runs.lock().ok()?;
        if runs.iter().filter(|run| run.status.is_running()).count() >= limit {
            return None;
        }
        runs.push(run);
        Some(id)
    }

    /// One run's lifecycle state, cheap enough to poll while it runs.
    pub(crate) fn status(&self, id: &str) -> Option<SubagentStatus> {
        self.runs
            .lock()
            .ok()?
            .iter()
            .find(|run| run.id == id)
            .map(|run| run.status)
    }

    /// One run's current snapshot, when it exists.
    pub(crate) fn run(&self, id: &str) -> Option<SubagentRun> {
        self.runs
            .lock()
            .ok()?
            .iter()
            .find(|run| run.id == id)
            .cloned()
    }

    /// Every run as the cheap view, oldest first.
    pub(crate) fn headers(&self) -> Vec<SubagentHeader> {
        self.runs
            .lock()
            .map(|runs| runs.iter().map(SubagentRun::header).collect())
            .unwrap_or_default()
    }

    /// The cheap view of every run belonging to one conversation.
    ///
    /// The filter runs under the lock, before any clone, so a session switch
    /// pays for its own lineage and not for every child the app ever ran.
    pub(crate) fn headers_for(&self, session: &str) -> Vec<SubagentHeader> {
        self.runs
            .lock()
            .map(|runs| {
                runs.iter()
                    .filter(|run| run.session == session)
                    .map(SubagentRun::header)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The cheap view of one run.
    pub(crate) fn header(&self, id: &str) -> Option<SubagentHeader> {
        self.runs
            .lock()
            .ok()?
            .iter()
            .find(|run| run.id == id)
            .map(SubagentRun::header)
    }

    /// Who runs one child, without cloning the transcript a header avoids.
    pub(crate) fn binding(&self, id: &str) -> Option<SubagentBinding> {
        self.runs
            .lock()
            .ok()?
            .iter()
            .find(|run| run.id == id)
            .map(|run| run.backend.clone())
    }

    /// Mark one run done with its final answer and token usage.
    pub(crate) fn finish(
        &self,
        id: &str,
        result: String,
        usage: (u64, u64),
        transcript: Vec<SubagentMessage>,
    ) {
        self.forget_handle(id);
        if let Ok(mut runs) = self.runs.lock()
            && let Some(run) = runs.iter_mut().find(|run| run.id == id)
        {
            run.status = SubagentStatus::Done;
            run.finished_at = Some(now_ms());
            run.revision += 1;
            run.prompt_tokens = usage.0;
            run.completion_tokens = usage.1;
            run.result = Some(result);
            run.transcript = transcript;
        }
    }

    /// Mark one run failed with the error text.
    pub(crate) fn fail(
        &self,
        id: &str,
        error: String,
        usage: Option<(u64, u64)>,
        transcript: Vec<SubagentMessage>,
    ) {
        self.forget_handle(id);
        if let Ok(mut runs) = self.runs.lock()
            && let Some(run) = runs.iter_mut().find(|run| run.id == id)
        {
            run.status = SubagentStatus::Failed;
            run.finished_at = Some(now_ms());
            run.revision += 1;
            if let Some((prompt, completion)) = usage {
                run.prompt_tokens = prompt;
                run.completion_tokens = completion;
            }
            run.error = Some(error);
            run.transcript = transcript;
        }
    }

    /// Drop a run's abort handle once its task has settled.
    fn forget_handle(&self, id: &str) {
        if let Ok(mut handles) = self.handles.lock() {
            handles.remove(id);
        }
    }

    /// Remember the task running one child turn so it can be stopped.
    pub(crate) fn set_handle(&self, id: &str, handle: tokio::task::AbortHandle) {
        if let Ok(mut handles) = self.handles.lock() {
            handles.insert(id.to_string(), handle);
        }
    }

    /// Stop one running child turn.
    ///
    /// The run is marked failed with the reason rather than left running: the
    /// abort drops the turn's future, so nothing else will ever settle it, and
    /// a run that still reads "running" would hold its slot forever. Prompts
    /// queued behind the turn are dropped for the same reason.
    ///
    /// False when no task is registered: a run restored after a restart has a
    /// status but no process, and a settled run has nothing to stop. False too
    /// for a child BSH does not host: an external child is stopped with a
    /// request over its own connection, and whether that request took effect is
    /// only known when the peer answers (RFC ACP-15), so this reports the same
    /// "not stopped here" rather than claiming a stop it did not make.
    pub(crate) fn interrupt(&self, id: &str) -> bool {
        if let Some(binding) = self.binding(id)
            && !binding.kind.hosted_locally()
        {
            return false;
        }
        let handle = self
            .handles
            .lock()
            .ok()
            .and_then(|mut handles| handles.remove(id));
        let Some(handle) = handle else {
            return false;
        };
        handle.abort();
        if let Ok(mut runs) = self.runs.lock()
            && let Some(run) = runs.iter_mut().find(|run| run.id == id)
        {
            run.status = SubagentStatus::Failed;
            run.finished_at = Some(now_ms());
            run.error = Some("interrupted by the parent turn".to_string());
            run.pending.clear();
            run.revision += 1;
        }
        true
    }

    /// Keep the live child agent behind a run for follow-up input.
    pub(crate) fn set_agent(&self, id: &str, agent: Arc<tokio::sync::Mutex<agent::Agent>>) {
        if let Ok(mut agents) = self.agents.lock() {
            agents.insert(id.to_string(), agent);
        }
    }

    /// The live child agent behind a run.
    pub(crate) fn agent(&self, id: &str) -> Option<Arc<tokio::sync::Mutex<agent::Agent>>> {
        self.agents
            .lock()
            .ok()
            .and_then(|agents| agents.get(id).cloned())
    }

    /// Append a user follow-up and put the run back into Running.
    pub(crate) fn begin_followup(&self, id: &str, prompt: &str) -> bool {
        let Ok(mut runs) = self.runs.lock() else {
            return false;
        };
        let Some(run) = runs.iter_mut().find(|run| run.id == id) else {
            return false;
        };
        if run.status.is_running() || !run.hosted_locally() {
            return false;
        }
        reopen(run, prompt);
        true
    }

    /// Accept a prompt behind a child's CURRENT turn.
    ///
    /// A running child is not a dead end: a normal session queues a submission
    /// made while its turn streams, and a child that behaves like one queues it
    /// too. The prompt is shown after the transcript and starts a child turn of
    /// its own when the current one settles.
    ///
    /// An external child queues nothing: its turn belongs to another process,
    /// so a prompt held here could not be delivered when that turn settles and
    /// would be drawn as if it had been.
    pub(crate) fn queue_followup(&self, id: &str, prompt: &str) -> bool {
        let Ok(mut runs) = self.runs.lock() else {
            return false;
        };
        let Some(run) = runs.iter_mut().find(|run| run.id == id) else {
            return false;
        };
        if !run.status.is_running() || !run.hosted_locally() {
            return false;
        }
        run.pending.push(prompt.to_string());
        run.revision += 1;
        true
    }

    /// Whether any settled run still has a prompt waiting.
    pub(crate) fn any_pending(&self) -> bool {
        self.runs
            .lock()
            .map(|runs| runs.iter().any(|run| !run.pending.is_empty()))
            .unwrap_or(false)
    }

    /// Take the oldest queued prompt and reopen the run for its turn.
    ///
    /// The run must be settled: a prompt that is taken while the child still
    /// works would open a second stream over the same transcript. The caller
    /// starts the turn that answers it.
    pub(crate) fn take_pending(&self, id: &str) -> Option<String> {
        let mut runs = self.runs.lock().ok()?;
        let run = runs.iter_mut().find(|run| run.id == id)?;
        if run.status.is_running() || run.pending.is_empty() {
            return None;
        }
        let prompt = run.pending.remove(0);
        reopen(run, &prompt);
        Some(prompt)
    }

    /// Drop the prompts waiting behind one run.
    ///
    /// Used when the shell can never start them - the spawn policy or the
    /// credential refuses - so a refusal is reported once instead of being
    /// retried on every clock tick.
    pub(crate) fn drop_pending(&self, id: &str) {
        if let Ok(mut runs) = self.runs.lock()
            && let Some(run) = runs.iter_mut().find(|run| run.id == id)
            && !run.pending.is_empty()
        {
            run.pending.clear();
            run.revision += 1;
        }
    }

    /// Append streamed assistant text to the live transcript.
    pub(crate) fn append_text(&self, id: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Ok(mut runs) = self.runs.lock()
            && let Some(run) = runs.iter_mut().find(|run| run.id == id)
        {
            if let Some(last) = run.transcript.last_mut()
                && last.role == "assistant"
                && last.tool.is_none()
            {
                last.content.push_str(text);
                run.revision += 1;
                return;
            }
            run.transcript.push(SubagentMessage {
                role: "assistant".to_string(),
                content: text.to_string(),
                tool: None,
            });
            run.revision += 1;
        }
    }

    /// Record a live tool call.
    pub(crate) fn append_tool_call(&self, id: &str, name: &str, args: &str) {
        if let Ok(mut runs) = self.runs.lock()
            && let Some(run) = runs.iter_mut().find(|run| run.id == id)
        {
            run.transcript.push(SubagentMessage {
                role: "tool".to_string(),
                content: format!("{name} {args}"),
                tool: Some(name.to_string()),
            });
            run.revision += 1;
        }
    }

    /// Record a live tool result.
    pub(crate) fn append_tool_result(&self, id: &str, output: &str) {
        if let Ok(mut runs) = self.runs.lock()
            && let Some(run) = runs.iter_mut().find(|run| run.id == id)
        {
            run.transcript.push(SubagentMessage {
                role: "tool".to_string(),
                content: output.to_string(),
                tool: None,
            });
            run.revision += 1;
        }
    }

    /// Update usage while the child is still running.
    pub(crate) fn set_usage(&self, id: &str, prompt: u64, completion: u64) {
        if let Ok(mut runs) = self.runs.lock()
            && let Some(run) = runs.iter_mut().find(|run| run.id == id)
        {
            run.prompt_tokens = prompt;
            run.completion_tokens = completion;
            run.revision += 1;
        }
    }

    /// Put a persisted run back into the menu.
    pub(crate) fn restore(&self, run: SubagentRun) {
        if let Ok(mut runs) = self.runs.lock() {
            if runs.iter().any(|existing| existing.id == run.id) {
                return;
            }
            runs.push(run);
            runs.sort_by_key(|run| run.started_at);
        }
    }

    /// Turn a saved Session transcript back into the flattened rows the
    /// registry keeps for the menu and preview.
    pub(crate) fn messages_from_chat(
        messages: &[crate::model::ChatMessage],
    ) -> Vec<SubagentMessage> {
        use crate::model::Role;
        let mut rows = Vec::new();
        for message in messages {
            match message.role {
                Role::User => rows.push(SubagentMessage {
                    role: "user".to_string(),
                    content: message.text.clone(),
                    tool: None,
                }),
                Role::Assistant => {
                    if !message.text.is_empty() {
                        rows.push(SubagentMessage {
                            role: "assistant".to_string(),
                            content: message.text.clone(),
                            tool: None,
                        });
                    }
                    for tool in &message.tools {
                        rows.push(SubagentMessage {
                            role: "tool".to_string(),
                            content: format!("{} {}", tool.name, tool.args),
                            tool: Some(tool.name.clone()),
                        });
                        if let Some(output) = &tool.output {
                            rows.push(SubagentMessage {
                                role: "tool".to_string(),
                                content: output.clone(),
                                tool: None,
                            });
                        }
                    }
                }
            }
        }
        rows
    }

    /// A snapshot in start order.
    ///
    /// Test-only: the app reads `headers()` (cheap) or one run by id, never
    /// every transcript at once.
    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Vec<SubagentRun> {
        self.runs
            .lock()
            .map(|runs| runs.clone())
            .unwrap_or_default()
    }

    /// How many children are currently running.
    pub(crate) fn running_count(&self) -> usize {
        self.runs
            .lock()
            .map(|runs| runs.iter().filter(|run| run.status.is_running()).count())
            .unwrap_or(0)
    }
}

/// Put one settled run back into Running with the reader's prompt appended.
///
/// Both the idle send and the drained queue come through here, so a reopened
/// run always clears the old outcome and carries the prompt as its next user
/// row.
fn reopen(run: &mut SubagentRun, prompt: &str) {
    run.status = SubagentStatus::Running;
    run.revision += 1;
    run.finished_at = None;
    run.result = None;
    run.error = None;
    run.transcript.push(SubagentMessage {
        role: "user".to_string(),
        content: prompt.to_string(),
        tool: None,
    });
}

/// Epoch milliseconds.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A background start reserves its slot under one lock, so parallel
    /// subagent calls cannot all pass the same `running_count` check.
    #[test]
    fn try_begin_reserves_a_slot_and_run_reads_it() {
        let registry = SubagentRegistry::default();
        let first = registry
            .try_begin("s", "s", 1, 0, "A", "a", 1)
            .expect("the first slot");
        assert!(
            registry.try_begin("s", "s", 1, 0, "B", "b", 1).is_none(),
            "the only slot is taken"
        );
        assert_eq!(
            registry.run(&first).expect("the reserved run").status,
            SubagentStatus::Running
        );
        registry.finish(&first, "ok".to_string(), (1, 2), Vec::new());
        assert!(
            registry.try_begin("s", "s", 1, 0, "C", "c", 1).is_some(),
            "a finished run frees its slot"
        );
    }

    /// The render path reads a header, never the transcript: the header keeps
    /// what the menu draws and clips the final answer to its hint length.
    #[test]
    fn a_header_carries_the_menu_fields_without_the_transcript() {
        let registry = SubagentRegistry::default();
        let prompt = "look at the files ".repeat(200);
        let id = registry.begin("s", "s", 1, 7, "Inspect", &prompt);
        registry.append_text(&id, &"x".repeat(500));
        registry.append_tool_call(&id, "read_file", "{\"path\":\"a\"}");
        registry.append_tool_result(&id, &"y".repeat(4_000));
        registry.finish(
            &id,
            "z".repeat(1_000),
            (10, 20),
            vec![SubagentMessage {
                role: "assistant".to_string(),
                content: "done".to_string(),
                tool: None,
            }],
        );
        let header = registry.header(&id).expect("the header");
        assert_eq!(header.title, "Inspect");
        assert_eq!(header.status, SubagentStatus::Done);
        assert_eq!(header.total_tokens(), 30);
        assert_eq!(
            header
                .result_hint
                .as_deref()
                .map(|text| text.chars().count()),
            Some(200),
            "the hint is clipped, not the full answer"
        );
        assert_eq!(header.steps, 1, "the graph's step count survives");
        assert!(
            header.prompt.chars().count() <= 400,
            "the header carries a prompt hint, not the whole prompt"
        );
        assert_eq!(
            registry.run(&id).expect("the run").prompt,
            prompt,
            "the full prompt stays on the run itself"
        );
    }

    /// The session filter runs before any clone: only this lineage's rows come
    /// back, so a session switch never pays for every child the app has run.
    #[test]
    fn headers_for_filters_to_one_conversation() {
        let registry = SubagentRegistry::default();
        let a = registry.begin("a", "a", 1, 0, "A", "a");
        let _b = registry.begin("b", "b", 1, 0, "B", "b");
        let rows = registry.headers_for("a");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, a);
        assert!(registry.header("missing").is_none());
    }

    /// A queued prompt is a count on the header, never its text: the drain
    /// reads the cheap rows first and pays for a full row only when it starts
    /// one.
    #[test]
    fn a_header_counts_the_pending_prompts() {
        let registry = SubagentRegistry::default();
        let id = registry.begin("s", "s", 1, 0, "Inspect", "look");
        assert!(registry.queue_followup(&id, "one more thing"));
        assert!(registry.queue_followup(&id, "and this"));
        assert_eq!(registry.header(&id).expect("the header").pending, 2);
    }

    #[test]
    fn a_run_moves_from_running_to_done() {
        let registry = SubagentRegistry::default();
        let id = registry.begin("parent", "parent", 0, 0, "Inspect", "Look at the files");
        assert_eq!(registry.running_count(), 1);
        let run = &registry.snapshot()[0];
        assert_eq!(run.status, SubagentStatus::Running);
        assert_eq!(run.parent, "parent");
        registry.finish(
            &id,
            "done".to_string(),
            (10, 20),
            vec![SubagentMessage {
                role: "assistant".to_string(),
                content: "done".to_string(),
                tool: None,
            }],
        );
        let run = &registry.snapshot()[0];
        assert_eq!(run.status, SubagentStatus::Done);
        assert_eq!(run.total_tokens(), 30);
        assert_eq!(run.result.as_deref(), Some("done"));
        assert_eq!(run.transcript.len(), 1);
        assert_eq!(run.transcript[0].content, "done");
        assert_eq!(registry.running_count(), 0);
    }

    #[test]
    fn a_run_keeps_its_lineage() {
        let registry = SubagentRegistry::default();
        let top = registry.begin("session", "session", 1, 0, "Top", "task");
        let child = registry.begin("session", &top, 2, 0, "Child", "task");
        let runs = registry.snapshot();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].session, "session");
        assert_eq!(runs[0].depth, 1);
        assert_eq!(runs[1].parent, top);
        assert_eq!(runs[1].session, "session");
        assert_eq!(runs[1].depth, 2);
        assert_ne!(runs[0].id, child);
    }

    #[test]
    fn settled_runs_are_not_evicted() {
        let registry = SubagentRegistry::default();
        for turn in 0..40 {
            let id = registry.begin("session", "session", 1, 0, "Task", &format!("job {turn}"));
            registry.finish(&id, "done".to_string(), (1, 1), Vec::new());
        }
        assert_eq!(registry.snapshot().len(), 40);
        assert_eq!(registry.running_count(), 0);
    }

    #[test]
    fn a_followup_reopens_the_child_transcript() {
        let registry = SubagentRegistry::default();
        let id = registry.begin("session", "session", 1, 0, "Task", "first");
        registry.finish(
            &id,
            "done".to_string(),
            (1, 2),
            vec![SubagentMessage {
                role: "assistant".to_string(),
                content: "done".to_string(),
                tool: None,
            }],
        );
        assert!(registry.begin_followup(&id, "one more"));
        let run = &registry.snapshot()[0];
        assert_eq!(run.status, SubagentStatus::Running);
        assert_eq!(
            run.transcript.last().map(|row| row.content.as_str()),
            Some("one more")
        );
        assert!(
            !registry.begin_followup(&id, "while busy"),
            "a running child refuses a second follow-up"
        );
    }

    /// A prompt sent while the child still works waits behind the turn and is
    /// shown in the view, but never enters the transcript a save reads.
    #[test]
    fn a_prompt_sent_while_the_child_runs_queues_behind_it() {
        let registry = SubagentRegistry::default();
        let id = registry.begin("session", "session", 1, 0, "Task", "first");
        registry.append_text(&id, "working");
        assert!(registry.queue_followup(&id, "second"));
        assert!(registry.queue_followup(&id, "third"));
        assert!(registry.any_pending());
        let run = registry.run(&id).expect("the run");
        assert_eq!(run.pending, vec!["second", "third"]);
        assert_eq!(run.status, SubagentStatus::Running);
        let preview = run.preview_messages();
        assert_eq!(preview.last().map(|row| row.text.as_str()), Some("third"));
        assert_eq!(
            run.chat_messages().len(),
            1,
            "an unanswered prompt is not transcript history"
        );
    }

    /// The queue is drained one prompt per settled turn: the next prompt waits
    /// for the turn it did not start.
    #[test]
    fn a_queued_prompt_reopens_the_run_once() {
        let registry = SubagentRegistry::default();
        let id = registry.begin("session", "session", 1, 0, "Task", "first");
        registry.queue_followup(&id, "second");
        registry.queue_followup(&id, "third");
        registry.finish(&id, "done".to_string(), (1, 2), Vec::new());
        assert_eq!(registry.take_pending(&id).as_deref(), Some("second"));
        let run = registry.run(&id).expect("the run");
        assert_eq!(run.status, SubagentStatus::Running);
        assert_eq!(run.pending, vec!["third"]);
        assert_eq!(
            run.transcript.last().map(|row| row.content.as_str()),
            Some("second")
        );
        assert!(
            registry.take_pending(&id).is_none(),
            "the next prompt waits for this turn"
        );
        // A settled run takes a direct follow-up instead of a queued one.
        registry.finish(&id, "again".to_string(), (1, 2), Vec::new());
        assert!(!registry.queue_followup(&id, "late"));
        registry.drop_pending(&id);
        assert!(!registry.any_pending());
    }

    #[test]
    fn live_stream_rows_move_the_transcript_and_tokens() {
        let registry = SubagentRegistry::default();
        let id = registry.begin("session", "session", 1, 0, "Task", "go");
        registry.append_text(&id, "hel");
        registry.append_text(&id, "lo");
        registry.set_usage(&id, 3, 4);
        registry.append_tool_call(&id, "read_file", "{\"path\":\"a\"}");
        registry.append_tool_result(&id, "contents");
        let run = &registry.snapshot()[0];
        assert_eq!(run.transcript[0].content, "hello");
        assert_eq!(run.total_tokens(), 7);
        assert_eq!(run.transcript[1].tool.as_deref(), Some("read_file"));
        assert_eq!(run.transcript[2].content, "contents");
        assert!(run.revision >= 5);
    }

    #[test]
    fn a_duplicate_assistant_row_is_shown_once() {
        let registry = SubagentRegistry::default();
        let id = registry.begin("session", "session", 1, 0, "Task", "say hi");
        registry.finish(
            &id,
            "hi".to_string(),
            (1, 1),
            vec![
                SubagentMessage {
                    role: "assistant".to_string(),
                    content: "hi".to_string(),
                    tool: None,
                },
                SubagentMessage {
                    role: "assistant".to_string(),
                    content: "hi".to_string(),
                    tool: None,
                },
            ],
        );
        let messages = registry.snapshot()[0].chat_messages();
        assert_eq!(messages.len(), 1, "one answer, not two");
    }

    #[test]
    fn a_run_can_fail_and_carry_usage() {
        let registry = SubagentRegistry::default();
        let id = registry.begin("parent", "parent", 0, 0, "Fail", "task");
        registry.fail(&id, "boom".to_string(), Some((3, 4)), Vec::new());
        let run = &registry.snapshot()[0];
        assert_eq!(run.status, SubagentStatus::Failed);
        assert_eq!(run.error.as_deref(), Some("boom"));
        assert_eq!(run.total_tokens(), 7);
    }

    /// The built-in child is the default backend, and it is the only one BSH
    /// hosts in this process.
    #[test]
    fn a_new_run_is_bound_to_the_builtin_backend() {
        assert_eq!(SubagentBackendKind::default(), SubagentBackendKind::Builtin);
        let binding = SubagentBinding::builtin();
        assert_eq!(binding.kind, SubagentBackendKind::Builtin);
        assert!(
            binding.connection.is_none(),
            "a local child has no remote facts"
        );
        assert!(SubagentBackendKind::Builtin.hosted_locally());
        assert!(!SubagentBackendKind::Acp.hosted_locally());

        let registry = SubagentRegistry::default();
        let id = registry.begin("session", "session", 1, 0, "Task", "go");
        let binding = registry.binding(&id).expect("the binding");
        assert_eq!(binding.kind, SubagentBackendKind::Builtin);
        assert!(registry.run(&id).expect("the run").hosted_locally());
        assert!(registry.binding("missing").is_none());
    }

    /// The backend spelling survives a save and a reload, and an unknown name
    /// reads as the built-in backend rather than inventing a client BSH has not
    /// got.
    #[test]
    fn a_backend_round_trips_through_its_persisted_spelling() {
        let saved = serde_json::json!({
            "kind": "acp",
            "connection": "acp-1",
            "remote_session": "remote-7"
        });
        let binding: SubagentBinding = serde_json::from_value(saved).expect("an external binding");
        assert_eq!(binding.kind, SubagentBackendKind::Acp);
        assert_eq!(binding.connection.as_deref(), Some("acp-1"));
        assert_eq!(binding.remote_session.as_deref(), Some("remote-7"));
        let text = serde_json::to_string(&binding).expect("serialize");
        assert!(
            text.contains("\"acp\""),
            "the spelling is the protocol's: {text}"
        );
        let back: SubagentBinding = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(back, binding);

        // A file written before the field existed, and one naming a backend
        // this build cannot drive, both read as the built-in child.
        let missing: SubagentBinding =
            serde_json::from_value(serde_json::json!({})).expect("an old binding");
        assert_eq!(missing.kind, SubagentBackendKind::Builtin);
        let unknown: SubagentBinding =
            serde_json::from_value(serde_json::json!({ "kind": "future-transport" }))
                .expect("an unknown backend still loads");
        assert_eq!(unknown.kind, SubagentBackendKind::Builtin);
        assert_eq!(
            SubagentBackendKind::from_name(SubagentBackendKind::Acp.as_str()),
            SubagentBackendKind::Acp,
            "the saved spelling is the one that is read back"
        );
    }

    /// An external child is not a local one: the registry will not queue a
    /// prompt it cannot deliver, will not reopen it, and will not claim to have
    /// stopped a turn another process owns.
    #[test]
    fn an_external_run_refuses_the_local_life_cycle() {
        let registry = SubagentRegistry::default();
        let binding: SubagentBinding = serde_json::from_value(serde_json::json!({
            "kind": "acp",
            "connection": "acp-1",
            "remote_session": "remote-7"
        }))
        .expect("an external binding");
        registry.restore(SubagentRun {
            id: "sub-external".to_string(),
            session: "session".to_string(),
            parent: "session".to_string(),
            depth: 1,
            backend: binding,
            title: "External".to_string(),
            prompt: "look".to_string(),
            status: SubagentStatus::Running,
            started_at: 1,
            finished_at: None,
            estimated_tokens: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            result: None,
            error: None,
            revision: 0,
            transcript: Vec::new(),
            pending: Vec::new(),
        });
        let run = registry.run("sub-external").expect("the run");
        assert!(!run.hosted_locally());
        assert!(
            !registry.queue_followup("sub-external", "more"),
            "a prompt BSH cannot deliver is not queued"
        );
        assert!(!registry.interrupt("sub-external"));
        assert_eq!(
            run.snapshot().state,
            crate::extension::runs::RunState::Running,
            "a refused stop leaves the remote turn untouched"
        );
        registry.finish(
            "sub-external",
            "remote answer".to_string(),
            (1, 2),
            Vec::new(),
        );
        assert!(
            !registry.begin_followup("sub-external", "more"),
            "a settled external run is not reopened locally"
        );
        let run = registry.run("sub-external").expect("the run");
        assert_eq!(run.status, SubagentStatus::Done);
        assert_eq!(
            run.transcript.len(),
            0,
            "the refused follow-up wrote no row"
        );
    }

    /// The binding is saved beside the run, so a restored run still knows who
    /// ran it.
    #[test]
    fn saved_metadata_carries_the_backend_binding() {
        let registry = SubagentRegistry::default();
        let id = registry.begin("session", "session", 1, 0, "Task", "go");
        let run = registry.run(&id).expect("the run");
        assert_eq!(run.meta().backend, SubagentBinding::builtin());
    }
}
