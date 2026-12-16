//! Subagent runs: the child tasks a turn delegates and the header lists.

use std::collections::{HashMap, HashSet};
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
pub(crate) trait SubagentBackend {
    /// Whether BSH hosts this child's turn in this process.
    fn hosted_locally(&self) -> bool;
}

impl SubagentBackend for SubagentBackendKind {
    fn hosted_locally(&self) -> bool {
        matches!(self, Self::Builtin)
    }
}

/// Who runs one delegated child, and the identifiers it is reachable by.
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
    pub(crate) fn hosted_locally(&self) -> bool {
        self.backend.kind.hosted_locally()
    }

    /// Total tokens the child reported.
    #[cfg(test)]
    pub(crate) fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}

/// One run as the selector, the task graph and the persistence check need it.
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
            // The task text is not a step the child took.
            steps: self
                .transcript
                .iter()
                .filter(|row| row.role != "user")
                .count(),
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
    handles: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    /// Fires whenever one run reaches a terminal state.
    settled: tokio::sync::Notify,
    /// Runs whose answer reached the parent's inbox. A run that ends without
    /// one - a stopped turn, or a delivery the bus refused - is read from its
    /// own row instead, exactly once.
    answered: Mutex<HashSet<String>>,
    /// The addresses these runs answer as, and the mail waiting for each.
    mailbox: crate::mailbox::Mailbox,
    next: AtomicU64,
}

/// One settled run's answer, ready for the parent to read.
#[derive(Debug)]
pub(crate) struct RunAnswer {
    /// The address the answer comes from.
    pub(crate) id: String,
    /// What the run was called.
    pub(crate) title: String,
    /// The final message, or why the run ended without one.
    pub(crate) text: String,
}

/// What one settled run hands its parent: the final message it ended on, or
/// the reason it ended without a usable one. A blank final message is a turn
/// that wrote nothing, which the parent must not read as silence.
pub(crate) fn run_answer(result: Option<&str>, error: Option<&str>) -> Option<String> {
    match (result, error) {
        (Some(text), _) if !text.trim().is_empty() => Some(text.to_string()),
        (_, Some(error)) => Some(format!("the run failed: {error}")),
        (Some(_), None) => {
            Some("the run finished with no final message; read its transcript".to_string())
        }
        (None, None) => None,
    }
}

impl SubagentRegistry {
    /// The address table and inboxes this registry's agents share.
    pub(crate) fn mailbox(&self) -> &crate::mailbox::Mailbox {
        &self.mailbox
    }

    /// The signal that fires when any run settles.
    pub(crate) fn settled(&self) -> &tokio::sync::Notify {
        &self.settled
    }
}

/// How many child runs may occupy the machine at once.
pub(crate) const SUBAGENT_SLOTS: usize = 3;

impl SubagentRegistry {
    /// Start one run and return its id.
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
            transcript: opening_rows(prompt),
            pending: Vec::new(),
        };
        if let Ok(mut runs) = self.runs.lock() {
            runs.push(run);
        }
        self.open_party(&id, session, parent, title);
        id
    }

    /// Start one run only when a concurrency slot is free.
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
            transcript: opening_rows(prompt),
            pending: Vec::new(),
        };
        let mut runs = self.runs.lock().ok()?;
        if runs.iter().filter(|run| run.status.is_running()).count() >= limit {
            return None;
        }
        runs.push(run);
        drop(runs);
        self.open_party(&id, session, parent, title);
        Some(id)
    }

    /// Make one run addressable and readable, so a sibling can write to it.
    fn open_party(&self, id: &str, session: &str, parent: &str, title: &str) {
        self.mailbox.open(crate::mailbox::Party {
            address: id.to_string(),
            session: session.to_string(),
            kind: crate::mailbox::PartyKind::Run,
            title: title.to_string(),
            parent: parent.to_string(),
        });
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
        self.settled.notify_waiters();
        self.wake_parent(id);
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
        self.settled.notify_waiters();
        self.wake_parent(id);
    }

    /// Send a settled run's answer to the inbox of the agent that started it,
    /// so the parent reads it with `recv_mail` even when the child wrote no
    /// mail itself.
    pub(crate) async fn announce(&self, id: &str) {
        let Some(run) = self.run(id) else {
            return;
        };
        let parent = self
            .mailbox
            .party(id)
            .map(|party| party.parent)
            .unwrap_or_default();
        if parent.is_empty() {
            return;
        }
        let Some(text) = run_answer(run.result.as_deref(), run.error.as_deref()) else {
            return;
        };
        match self
            .mailbox
            .deliver(&run.session, id, &parent, Some(&run.title), &text, None)
            .await
        {
            // The answer is in the inbox before anyone is told the run
            // settled, so a parent woken by the settle signal reads it
            // instead of finding an empty inbox and giving up.
            Ok(_) => {
                self.mark_answered(id);
                self.settled.notify_waiters();
            }
            Err(error) => {
                log::warn!(
                    "subagent {id} could not answer {parent}: {}",
                    error.message(&parent)
                );
                self.wake_parent(id);
            }
        }
    }

    /// Wake the parent's inbox reader: a run that settles without mailing is
    /// an answer it has to read off this row, not one it can wait for.
    fn wake_parent(&self, id: &str) {
        if let Some(party) = self.mailbox.party(id)
            && !party.parent.is_empty()
        {
            self.mailbox.wake(&party.parent);
        }
    }

    /// Record that one run's answer is in the inbox its parent reads.
    fn mark_answered(&self, id: &str) {
        if let Ok(mut answered) = self.answered.lock() {
            answered.insert(id.to_string());
        }
    }

    /// The answers of `parent`'s settled runs that never reached its inbox,
    /// each returned once. A turn stopped by `interrupt_agent` or the session
    /// stop settles without a delivery, and a refused delivery leaves no mail
    /// either; the row is still the answer, so the parent reads it instead of
    /// waiting on mail that will not come.
    pub(crate) fn take_undelivered_answers(&self, parent: &str) -> Vec<RunAnswer> {
        let Ok(runs) = self.runs.lock() else {
            return Vec::new();
        };
        let Ok(mut answered) = self.answered.lock() else {
            return Vec::new();
        };
        let mut answers = Vec::new();
        for run in runs
            .iter()
            .filter(|run| run.parent == parent && !run.status.is_running())
        {
            if answered.contains(&run.id) {
                continue;
            }
            let Some(text) = run_answer(run.result.as_deref(), run.error.as_deref()) else {
                continue;
            };
            answered.insert(run.id.clone());
            answers.push(RunAnswer {
                id: run.id.clone(),
                title: run.title.clone(),
                text,
            });
        }
        answers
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
    pub(crate) fn interrupt(&self, id: &str) -> bool {
        self.interrupt_because(id, "interrupted by the parent turn")
    }

    /// Stop one running child turn, naming why in the run's error.
    pub(crate) fn interrupt_because(&self, id: &str, reason: &str) -> bool {
        if let Some(binding) = self.binding(id)
            && !binding.kind.hosted_locally()
        {
            return false;
        }
        if let Some(handle) = self
            .handles
            .lock()
            .ok()
            .and_then(|mut handles| handles.remove(id))
        {
            handle.abort();
        }
        // A run can be reading Running with no handle behind it yet, or after
        // the task dropped it: the stop still settles the row, which is what
        // the reader asked for and what the roster must show.
        let stopped = self.runs.lock().ok().is_some_and(|mut runs| {
            match runs.iter_mut().find(|run| run.id == id) {
                Some(run) if run.status.is_running() => {
                    run.status = SubagentStatus::Failed;
                    run.finished_at = Some(now_ms());
                    run.error = Some(reason.to_string());
                    run.pending.clear();
                    run.revision += 1;
                    true
                }
                _ => false,
            }
        });
        if stopped {
            self.settled.notify_waiters();
            self.wake_parent(id);
        }
        stopped
    }

    /// Stop every running child turn of one conversation, at any depth, and
    /// answer how many were stopped. A conversation is the root id every run
    /// carries, so this reaches grandchildren a follow-up started too.
    pub(crate) fn interrupt_session(&self, session: &str) -> usize {
        let ids = self.running_ids(|run| run.session == session);
        self.interrupt_ids(&ids, "interrupted by the session stop")
    }

    /// Stop every running child turn this registry holds, whichever
    /// conversation started it.
    pub(crate) fn interrupt_all(&self) -> usize {
        let ids = self.running_ids(|_| true);
        self.interrupt_ids(&ids, "interrupted by the session stop")
    }

    /// The ids of the running runs a filter keeps, read under one lock so a
    /// start cannot slip in between the read and the stop.
    fn running_ids(&self, keep: impl Fn(&SubagentRun) -> bool) -> Vec<String> {
        self.runs
            .lock()
            .map(|runs| {
                runs.iter()
                    .filter(|run| run.status.is_running() && keep(run))
                    .map(|run| run.id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Stop the named runs; an external run the registry cannot abort is not
    /// counted as stopped.
    fn interrupt_ids(&self, ids: &[String], reason: &str) -> usize {
        ids.iter()
            .filter(|id| self.interrupt_because(id, reason))
            .count()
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
        // A restored run keeps its address: the transcript is what a follow-up
        // rebuilds from, and mail reaches it as long as the party exists.
        self.open_party(&run.id, &run.session, &run.parent, &run.title);
        // A saved run settled in an earlier process, so its answer is history
        // rather than mail waiting for the parent turn that resumed it.
        if !run.status.is_running() {
            self.mark_answered(&run.id);
        }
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

/// The task text a child starts with, as the first row of its live transcript,
/// so the menu shows what it was asked before its first token lands. A settled
/// run replaces this with the rows flattened from the child's own session,
/// which open on the same prompt.
fn opening_rows(prompt: &str) -> Vec<SubagentMessage> {
    vec![SubagentMessage {
        role: "user".to_string(),
        content: prompt.to_string(),
        tool: None,
    }]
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
            2,
            "the transcript is the run's own task plus what it answered, never the queued prompts"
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
        assert_eq!(run.transcript[1].content, "hello");
        assert_eq!(run.total_tokens(), 7);
        assert_eq!(run.transcript[2].tool.as_deref(), Some("read_file"));
        assert_eq!(run.transcript[3].content, "contents");
        assert!(run.revision >= 5);
    }

    /// A child's task text is on screen from the moment it is spawned, not only
    /// once its first token or its final transcript arrives.
    #[test]
    fn a_spawned_child_shows_its_prompt_before_its_first_token() {
        let registry = SubagentRegistry::default();
        let id = registry.begin("session", "session", 1, 0, "Task", "count the tests");
        let run = registry.run(&id).expect("the run");
        assert_eq!(run.chat_messages().len(), 1);
        assert_eq!(run.chat_messages()[0].text, "count the tests");
        assert_eq!(run.prompt, "count the tests");
        registry.append_text(&id, "there are");
        let run = registry.run(&id).expect("the run");
        assert_eq!(
            run.chat_messages()
                .iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>(),
            vec!["count the tests", "there are"]
        );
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

    /// Stopping a conversation stops the children it started and nobody
    /// else's, at every depth, and a settled run keeps its answer.
    #[test]
    fn stopping_a_session_stops_its_children_only() {
        let registry = SubagentRegistry::default();
        let top = registry.begin("mine", "mine", 1, 0, "Top", "task");
        let grandchild = registry.begin("mine", &top, 2, 0, "Deeper", "task");
        let theirs = registry.begin("theirs", "theirs", 1, 0, "Other", "task");
        let settled = registry.begin("mine", "mine", 1, 0, "Done", "task");
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let (top_task, grandchild_task, theirs_task) = runtime.block_on(async {
            let wait = || {
                tokio::spawn(async {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                })
            };
            let top_task = wait();
            let grandchild_task = wait();
            let theirs_task = wait();
            registry.set_handle(&top, top_task.abort_handle());
            registry.set_handle(&grandchild, grandchild_task.abort_handle());
            registry.set_handle(&theirs, theirs_task.abort_handle());
            (top_task, grandchild_task, theirs_task)
        });
        registry.finish(&settled, "kept".to_string(), (1, 1), Vec::new());

        assert_eq!(registry.interrupt_session("mine"), 2, "both depths stopped");
        assert_eq!(
            registry.run(&top).expect("the run").status,
            SubagentStatus::Failed
        );
        assert_eq!(
            registry.run(&grandchild).expect("the run").status,
            SubagentStatus::Failed
        );
        assert_eq!(
            registry.run(&theirs).expect("the run").status,
            SubagentStatus::Running,
            "another conversation's child is untouched"
        );
        let settled = registry.run(&settled).expect("the run");
        assert_eq!(settled.status, SubagentStatus::Done);
        assert_eq!(settled.result.as_deref(), Some("kept"));
        assert_eq!(registry.interrupt_session("mine"), 0, "nothing runs twice");
        assert_eq!(registry.interrupt_all(), 1, "the other child is stopped");
        assert_eq!(registry.running_count(), 0);
        let _ = (top_task, grandchild_task, theirs_task);
    }

    /// A run that ends silently is still an answer: a turn that wrote nothing,
    /// or one the parent stopped, hands over the reason instead of a blank
    /// envelope, and the parent reads each answer once.
    #[test]
    fn a_silent_run_answers_its_parent_once() {
        let registry = SubagentRegistry::default();
        let quiet = registry.begin("s", "s", 1, 0, "Quiet", "look");
        let stopped = registry.begin("s", "s", 1, 0, "Stopped", "look");
        let elsewhere = registry.begin("other", "other", 1, 0, "Other", "look");
        registry.finish(&quiet, String::new(), (1, 1), Vec::new());
        assert!(registry.interrupt(&stopped));
        let answers = registry.take_undelivered_answers("s");
        assert_eq!(
            answers.len(),
            2,
            "both settled children answer: {answers:?}"
        );
        let quiet_answer = answers
            .iter()
            .find(|answer| answer.id == quiet)
            .expect("quiet");
        assert!(
            quiet_answer.text.contains("no final message"),
            "a turn that wrote nothing says so: {}",
            quiet_answer.text
        );
        let stopped_answer = answers
            .iter()
            .find(|answer| answer.id == stopped)
            .expect("stopped");
        assert_eq!(
            stopped_answer.text, "the run failed: interrupted by the parent turn",
            "a stopped turn answers with why it ended"
        );
        assert_eq!(stopped_answer.title, "Stopped");
        assert!(
            registry.take_undelivered_answers("s").is_empty(),
            "each answer is read once"
        );
        assert!(
            registry.take_undelivered_answers("other").is_empty(),
            "a running child and another conversation's runs answer nothing here"
        );
        assert_eq!(
            registry.run(&elsewhere).expect("the run").status,
            SubagentStatus::Running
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
