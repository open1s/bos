//! The Host's session repository: the desktop's own session store.
//!
//! A session is one document plus an append-only Parquet transcript, written by
//! [crate::store::Store] and [crate::history] - the same two modules the
//! desktop's shell uses. The Host does not keep a second session format: a chat
//! a terminal creates is a chat the window lists, and a chat the window wrote is
//! one a terminal opens.
//!
//! The runtime's own identity types and its read model are mapped here, at the
//! two boundaries where a stored session becomes a [SessionProjection] and
//! where a projection from a Host that predates this repository is imported
//! once:
//!
//! ```text
//! model::Session  <->  contract::SessionProjection
//!       ^                        ^
//!       |                        |
//!  Store + history          the Host's journal
//! ```
//!
//! The journal stays the durable record of what a *runtime* did - executions,
//! approvals, tool facts, goals as commands. The session document is the
//! durable record of what a *chat* is. Facts the journal folds are written
//! through here as well, so a client of either interface reads one
//! conversation.

use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeZone, Utc};

use crate::history::History;
use crate::model::{
    ChatMessage, CompactionRecord, Goal, MessageMeta, MessageTiming, MessageUsage, Role, Session,
    ToolEvent, TurnPart,
};
use crate::runtime::contract::{
    CompactionOutcomeView, ContextInjectionView, GoalState, ImageRef, ImageView, MessagePart,
    MessageRole, MessageView, PlanItemStatus, PlanItemView, SessionConfig, SessionGoalView,
    SessionProjection, SessionSummary, ToolCallStatus, ToolCallView, TurnUsage,
};
use crate::runtime::ids::{MessageId, SessionId};
use crate::store::Store;

/// Why a session could not be written.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionRepoError {
    /// The store refused the document or its transcript.
    #[error("session store: {0}")]
    Store(String),
    /// The session named does not exist in the store.
    #[error("session {0} is not in the workspace store")]
    Missing(String),
}

/// The desktop's session store, seen through the runtime's workspace.
///
/// One repository serves one workspace. The store roots itself at
/// <workspace>/.bsh/sessions, which is where the window keeps the same
/// workspace's chats, so both interfaces read one directory.
pub(crate) struct SessionRepo {
    store: Store,
    /// The workspace id a new session is tagged with. The desktop's registry
    /// minted it; the Host only carries it, because a session tagged with a
    /// derived id would be invisible to the window's workspace filter.
    workspace: String,
    /// The workspace's display name, recorded on a bin entry.
    workspace_name: String,
    /// The recycle bin the desktop parks deleted chats in.
    trash_dir: PathBuf,
}

impl SessionRepo {
    /// Open the store for one workspace.
    ///
    /// The quarantine is where a session with no known workspace lands; a Host
    /// serves exactly one workspace, so it is used only for a row whose tag is
    /// empty.
    pub(crate) fn open(
        workspace: impl Into<String>,
        workspace_name: impl Into<String>,
        root: &Path,
        quarantine: PathBuf,
        trash_dir: PathBuf,
        secrets: Vec<String>,
    ) -> Self {
        let workspace = workspace.into();
        let store = Store::open_over(
            &[(workspace.clone(), root.display().to_string())],
            quarantine,
        )
        .with_secrets(secrets);
        Self {
            store,
            workspace,
            workspace_name: workspace_name.into(),
            trash_dir,
        }
    }

    /// The workspace id every session this repository creates is tagged with.
    pub(crate) fn workspace(&self) -> &str {
        &self.workspace
    }

    /// The bin the desktop parks chats in.
    pub(crate) fn trash_dir(&self) -> &Path {
        &self.trash_dir
    }

    /// Whether a session's tag resolves to this workspace's directory.
    ///
    /// The tag a document carries may be an id this process did not mint (the
    /// window registered the folder under a different id, or the terminal
    /// resolved a nested root). The directory the document lives in is the
    /// authority for which workspace it belongs to, so this compares resolved
    /// directories, not tag strings: a chat in `<root>/.bsh/sessions` is this
    /// workspace's chat whatever its tag says.
    fn in_workspace_dir(&self, workspace: &str) -> bool {
        self.store.dir_for_workspace(workspace) == self.store.dir_for_workspace(&self.workspace)
    }

    /// New or changed session documents another writer created since the last
    /// check, filtered to this workspace.
    pub(crate) fn refresh_sessions(&mut self) -> (Vec<Session>, Vec<String>, Vec<String>) {
        let (added, changed, missing) = self.store.refresh_sessions();
        let added = added
            .into_iter()
            .filter(|session| self.in_workspace_dir(&session.workspace))
            .collect();
        let changed = changed
            .into_iter()
            .filter(|id| {
                self.store
                    .session(id)
                    .is_some_and(|session| self.in_workspace_dir(&session.workspace))
            })
            .collect();
        let missing = missing
            .into_iter()
            .filter(|id| {
                self.store
                    .session(id)
                    .is_some_and(|session| self.in_workspace_dir(&session.workspace))
            })
            .collect();
        (added, changed, missing)
    }

    /// Load one older page of the stored transcript into its window.
    ///
    /// This is the shared `Store` page the window reads; the Host calls the
    /// same one and answers with the widened projection.
    pub(crate) fn load_older(&mut self, id: &str, count: usize) -> usize {
        crate::session_access::SessionAccess::new(&mut self.store).older(id, count)
    }

    /// A list row from the document and the log's index.
    pub(crate) fn summary_of(&self, id: &str) -> Option<SessionSummary> {
        let session = self.store.session(id)?;
        let (message_count, preview) = self
            .store
            .history_summary(id)
            .unwrap_or((session.messages.len(), None));
        Some(SessionSummary {
            session_id: id.parse().ok()?,
            title: session.title.clone(),
            version: 0,
            updated_at: seconds(session.updated_at),
            message_count,
            preview,
            active_execution: None,
            pending_approvals: 0,
            pinned: session.pinned,
            archived: session.archived_at.is_some(),
        })
    }

    /// Bytes a session's stored log holds, from file metadata only.
    pub(crate) fn history_bytes(&self, id: &str) -> u64 {
        self.store.history_bytes(id)
    }

    /// One page of a session's stored trajectory log, and the page count.
    pub(crate) fn trajectory_page(
        &mut self,
        id: &str,
        page: usize,
    ) -> (Vec<crate::history::ToolRow>, usize) {
        crate::session_access::SessionAccess::new(&mut self.store).trajectory_page(id, page)
    }

    /// The durable change-then-verify evidence for one session.
    pub(crate) fn goal_progress(&self, id: &str) -> Option<crate::model::GoalProgress> {
        self.store.goal_progress(id)
    }

    /// Persist the change-then-verify evidence for one session.
    pub(crate) fn save_goal_progress(&self, id: &str, progress: &crate::model::GoalProgress) {
        let _ = self.store.save_goal_progress(id, progress);
    }

    /// Forget a settled round's evidence.
    pub(crate) fn clear_goal_progress(&self, id: &str) {
        self.store.clear_goal_progress(id);
    }

    /// Claim the cross-process turn lock for one session.
    pub(crate) fn try_turn_lock(&self, id: &str) -> Option<hostkit::coord::FileLock> {
        self.store.try_turn_lock(id)
    }

    /// Apply the goal transition a turn's goal tools recorded.
    ///
    /// The fence is the goal identity/revision the turn started under. A reader
    /// who edited, paused or cleared the goal while the turn ran has moved that
    /// fence, and the late settlement is discarded rather than overwriting the
    /// newer decision.
    pub(crate) fn settle_goal_from_turn(
        &mut self,
        id: &str,
        fence: &agent::goal::GoalFence,
        next: &crate::model::Goal,
    ) -> bool {
        // The document is the authority for a late settlement: the turn's own
        // save may have merged a goal the reader changed elsewhere, and the
        // in-memory row can still be the pre-merge copy.
        let Some(Some(disk_goal)) = self.store.goal_from_document(id) else {
            return false;
        };
        if !disk_goal.is_current(fence) {
            return false;
        }
        let Some(session) = self.store.session_mut(id) else {
            return false;
        };
        let Some(goal) = session.goal.as_mut() else {
            return false;
        };
        if !goal.is_current(fence) {
            return false;
        }
        *goal = next.clone();
        session.updated_at = crate::runtime::clock::now();
        let session = session.clone();
        self.store.save_document(&session).is_ok()
    }

    /// Re-read one session's document and transcript after another writer moved it.
    pub(crate) fn reload_session(&mut self, id: &str) {
        self.store.reload_session(id);
    }

    /// Forget a session the shared store no longer holds.
    pub(crate) fn forget_session(&mut self, id: &str) {
        self.store.remove(id);
    }

    /// Every session this workspace holds, newest first.
    ///
    /// Rows start metadata-only; [Self::hydrate] reads one's document and
    /// transcript window when the Host is about to open or mutate it.
    pub(crate) fn sessions(&self) -> Vec<&Session> {
        self.store
            .sessions
            .iter()
            .filter(|session| self.in_workspace_dir(&session.workspace))
            .collect()
    }

    /// One session, metadata-only unless it was hydrated.
    pub(crate) fn session(&self, id: &str) -> Option<&Session> {
        self.store.session(id)
    }

    /// One session with its document and transcript window loaded.
    pub(crate) fn hydrate(&mut self, id: &str) -> Option<&Session> {
        self.store.ensure_document(id);
        self.store.rehydrate(id);
        self.store.session(id)
    }

    /// Read a session's fields without keeping a borrow, for a command that
    /// has to append an event while it works.
    pub(crate) fn snapshot_of(&mut self, id: &str) -> Option<Session> {
        self.hydrate(id).cloned()
    }

    /// Adopt a session another writer produced (a journal imported once) and
    /// persist it.
    pub(crate) fn adopt(&mut self, session: Session) -> Result<(), SessionRepoError> {
        self.save(&session)?;
        self.store.insert(session);
        self.store.sort();
        Ok(())
    }

    /// Branch one session: a new chat opening with the source's whole log.
    ///
    /// The transcript pages are copied first, so a fork carries the rows ABOVE
    /// the loaded window too; the save then only has to write the document.
    pub(crate) fn fork(&mut self, id: &str) -> Option<Session> {
        let mut forked = self.snapshot_of(id)?;
        let source = forked.id.clone();
        forked.id = uuid::Uuid::new_v4().to_string();
        forked.created_at = crate::runtime::clock::now();
        forked.updated_at = forked.created_at;
        forked.pinned = false;
        forked.archived_at = None;
        self.store.copy_history(&source, &forked.id);
        let _ = self.store.save(&forked);
        self.store.insert(forked.clone());
        self.store.sort();
        Some(forked)
    }

    /// Put back a parked chat addressed by identity, as a client does.
    pub(crate) fn restore_by_id(&mut self, id: &str) -> Result<Session, SessionRepoError> {
        let path = self
            .trash()
            .into_iter()
            .find(|entry| {
                entry
                    .envelope
                    .payload
                    .get("id")
                    .and_then(|value| value.as_str())
                    == Some(id)
            })
            .map(|entry| entry.path)
            .ok_or_else(|| SessionRepoError::Missing(id.to_string()))?;
        self.restore(&path)
    }

    /// Delete a parked chat for good, addressed by identity.
    pub(crate) fn purge_by_id(&self, id: &str) -> bool {
        let path = self
            .trash()
            .into_iter()
            .find(|entry| {
                entry
                    .envelope
                    .payload
                    .get("id")
                    .and_then(|value| value.as_str())
                    == Some(id)
            })
            .map(|entry| entry.path);
        match path {
            Some(path) => self.purge(&path),
            None => false,
        }
    }

    /// Create a session document and persist it.
    ///
    /// The new chat is tagged with this repository's workspace, because that
    /// is the tag the window's list filters on.
    pub(crate) fn create(&mut self, title: &str, config: &SessionConfig) -> Session {
        let mut session = Session::new(&self.workspace, title);
        apply_config(&mut session, config);
        let _ = self.store.save(&session);
        self.store.insert(session.clone());
        self.store.sort();
        session
    }

    /// Persist one session as it now stands.
    pub(crate) fn save(&self, session: &Session) -> Result<(), SessionRepoError> {
        self.store
            .save(session)
            .map_err(|error| SessionRepoError::Store(error.to_string()))
    }

    /// Persist a session document without rewriting its transcript.
    pub(crate) fn save_document(&self, session: &Session) -> Result<(), SessionRepoError> {
        self.store
            .save_document(session)
            .map_err(|error| SessionRepoError::Store(error.to_string()))
    }

    /// Write the rows a running turn has not committed to the log yet.
    pub(crate) fn checkpoint(&self, session: &Session, base: usize) {
        if let Err(error) = self.store.checkpoint(session, base) {
            log::warn!(
                "session {}: the in-flight turn could not be checkpointed: {error}",
                session.id
            );
        }
    }

    /// Write a running turn's rows into the transcript itself, not a journal.
    ///
    /// A flush is the log's own tail, so the chat log and its trajectory are
    /// current while the turn runs and a crash loses at most the writes that
    /// did not land. Returns whether the log took them; a flush that could not
    /// land left a journal in their place.
    pub(crate) fn flush_turn(&self, session: &Session, base: usize) -> bool {
        self.store.flush_turn(session, base)
    }

    /// Every parked chat in the workspace's bin, newest first.
    pub(crate) fn trash(&self) -> Vec<crate::trash::Entry> {
        crate::trash::entries(&self.trash_dir)
            .into_iter()
            .filter(|entry| {
                entry.envelope.kind == "session" && self.in_workspace_dir(&entry.envelope.workspace)
            })
            .collect()
    }

    /// Park one session: move its document and transcript pages into the bin.
    ///
    /// This is the desktop's delete, not a visibility flag: a parked chat is
    /// out of the store, and its transcript travels with it so a restore
    /// returns the whole conversation.
    pub(crate) fn park(&mut self, id: &str) -> Result<(), SessionRepoError> {
        let Some(session) = self.snapshot_of(id) else {
            return Err(SessionRepoError::Missing(id.to_string()));
        };
        let dir = self.store.dir_for_id(id);
        let log_from = History::dir_for(&dir, id);
        crate::trash::park_session(&session, &self.workspace_name, &self.trash_dir, &log_from)
            .map_err(|error| SessionRepoError::Store(error.to_string()))?;
        self.store.remove(id);
        Ok(())
    }

    /// Put one parked chat back and return the restored session.
    pub(crate) fn restore(&mut self, path: &Path) -> Result<Session, SessionRepoError> {
        let Some(entry) = crate::trash::entries(&self.trash_dir)
            .into_iter()
            .find(|entry| entry.path == path)
        else {
            return Err(SessionRepoError::Missing(path.display().to_string()));
        };
        let mut session: Session = serde_json::from_value(entry.envelope.payload.clone())
            .map_err(|error| SessionRepoError::Store(error.to_string()))?;
        if session.workspace.trim().is_empty() {
            session.workspace = self.workspace.clone();
        }
        let restored = session.id.clone();
        if let Err(error) = self.store.save(&session) {
            return Err(SessionRepoError::Store(error.to_string()));
        }
        self.store.insert(session.clone());
        // The park moved the pages into the bin; a restore moves them back
        // before the transcript is read, so the chat comes out whole.
        if !entry.envelope.log.is_empty() {
            let parked = crate::trash::log_dir(&self.trash_dir, &entry.envelope);
            let into = History::dir_for(&self.store.dir_for_id(&restored), &restored);
            if let Some(parent) = into.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::remove_dir_all(&into);
            let _ = std::fs::rename(&parked, &into);
        }
        self.store.rehydrate(&restored);
        self.store.sort();
        crate::trash::purge(path);
        Ok(session)
    }

    /// Delete one parked chat for good.
    pub(crate) fn purge(&self, path: &Path) -> bool {
        let Some(entry) = crate::trash::entries(&self.trash_dir)
            .into_iter()
            .find(|entry| entry.path == path)
        else {
            return false;
        };
        let session_dir = serde_json::from_value::<Session>(entry.envelope.payload.clone())
            .ok()
            .map(|session| self.store.dir_for_workspace(&session.workspace));
        crate::trash::purge_entry(&entry, session_dir.as_deref());
        true
    }

    /// Append the reader's turn and an empty assistant row, then persist both.
    ///
    /// The pair is written before the model is asked anything, the way the
    /// desktop writes its prompt: a crash mid-turn leaves the question on disk,
    /// and the empty answer is the row the finished turn fills in. Returns the
    /// global index the turn's mutable tail starts at, for checkpoints.
    pub(crate) fn begin_turn(
        &mut self,
        id: &str,
        text: &str,
        images: &[String],
    ) -> Result<usize, SessionRepoError> {
        // The window must be in memory before a row is appended: a metadata-only
        // row that grew two messages would look like a truncation of the
        // transcript above it, and the save refuses to write it.
        self.store.rehydrate(id);
        let Some(session) = self.store.session_mut(id) else {
            return Err(SessionRepoError::Missing(id.to_string()));
        };
        let base = session.loaded_from + session.messages.len();
        // The window names an empty session from its first prompt; the Host
        // writes the same title so a terminal-created chat is not left as the
        // clock name the composer gave it.
        if session.messages.is_empty()
            && crate::model::Session::title_is_placeholder(&session.title)
        {
            session.title = crate::model::Session::title_from(text, crate::i18n::Lang::En);
        }
        // The row clock is MILLISECONDS - the unit every reader of
        // `MessageTiming::start` divides by a thousand - while the document's
        // `updated_at` stays in seconds.
        let opened = crate::runtime::clock::now_ms();
        let mut prompt = ChatMessage::user(text);
        // The pictures travel with the row, not beside it: a later turn reads
        // the prompt's images back out of the store (the same replayed blocks
        // the window sends), and a reopened transcript draws them from here.
        prompt.images = images.to_vec();
        session.messages.push(prompt);
        session.messages.push(ChatMessage::assistant());
        // The two rows are one turn, so they carry one clock: the moment the
        // turn opened. Without it a transcript heading fell back to the
        // session's created_at for the prompt row, while settlement stamped
        // `timing.start` on the answer row with the turn's END - so two turns
        // read as "made at 14:04:16, answered at 14:06:39, made at 14:04:16",
        // a later row above an earlier one. The window's own send path stamps
        // both rows the same way; this is the terminal's half of it.
        for row in session.messages.iter_mut().rev().take(2) {
            row.timing_mut().start.get_or_insert(opened);
        }
        // The document's clock is seconds, so the row's millisecond instant
        // cannot date it.
        session.updated_at = crate::runtime::clock::now();
        let session = session.clone();
        self.save(&session)?;
        Ok(base)
    }

    /// Open one GOAL round: count it and write the answer row it streams into.
    ///
    /// A round has no reader prompt, so the document grows the answer row
    /// alone - the row the turn's text and tool facts land on, and the same row
    /// the window's own goal driver opens. The round is counted before the
    /// model is asked anything, so a client that reconnects mid-round reads the
    /// round it is on rather than the one before it.
    ///
    /// The contract's goal view carries no separate activation latch, so an
    /// active goal with rounds left is armed here: a paused goal was resumed by
    /// the command that got this far, and that command is the reader's own
    /// statement to keep going.
    pub(crate) fn begin_goal_round(&mut self, id: &str) -> Result<(usize, Goal), SessionRepoError> {
        // The window must be in memory before a row is appended, for the reason
        // `begin_turn` rehydrates first: the save refuses a metadata-only row
        // that grew a message.
        self.store.rehydrate(id);
        let Some(session) = self.store.session_mut(id) else {
            return Err(SessionRepoError::Missing(id.to_string()));
        };
        let opened = crate::runtime::clock::now_ms();
        let base = session.loaded_from + session.messages.len();
        let Some(goal) = session.goal.as_mut() else {
            return Err(SessionRepoError::Missing(id.to_string()));
        };
        if !goal.can_advance() && goal.state.is_open() && !goal.exhausted() {
            goal.arm();
        }
        if !goal.advance() {
            let state = format!("{:?}", goal.state);
            return Err(SessionRepoError::Store(format!(
                "goal takes no round in state {state} at round {}",
                goal.rounds
            )));
        }
        let goal = goal.clone();
        let mut answer = ChatMessage::assistant();
        // The round's clock starts when the round does: the heading above the
        // answer reads as the moment the agent picked the work back up.
        answer.timing_mut().start = Some(opened);
        session.messages.push(answer);
        session.updated_at = crate::runtime::clock::now();
        let session = session.clone();
        self.save_document(&session)?;
        Ok((base, goal))
    }

    /// Insert one steered user row in front of the turn's answer row.
    ///
    /// The row is written where the running turn took the message, so the
    /// transcript reads the interjection at the step it happened. The caller
    /// owns the answer row index and shifts it after this insert.
    pub(crate) fn insert_steer(
        &mut self,
        id: &str,
        before: usize,
        text: &str,
    ) -> Result<(), SessionRepoError> {
        let Some(session) = self.store.session_mut(id) else {
            return Err(SessionRepoError::Missing(id.to_string()));
        };
        // `before` is the answer row's global index; the insert lands in the
        // window, in front of that row.
        let at = row_in_window(session, before).unwrap_or(session.messages.len());
        session
            .messages
            .insert(at, crate::model::ChatMessage::steer(text));
        session.updated_at = crate::runtime::clock::now();
        let session = session.clone();
        self.save(&session)
    }

    /// Record the context a running turn's request was assembled with.
    ///
    /// Written while the turn runs, not when it settles: a terminal reads its
    /// transcript off the store's timeline page, and this is what puts the
    /// injected blocks on the prompt row before the first token arrives.
    /// `index` is the turn's answer row - the prompt is found the way
    /// settlement finds it, because a steer may sit between the two.
    pub(crate) fn record_prompt_injections(
        &mut self,
        id: &str,
        index: usize,
        injections: &[crate::model::ContextInjection],
    ) -> Result<(), SessionRepoError> {
        if injections.is_empty() {
            return Ok(());
        }
        let Some(session) = self.store.session_mut(id) else {
            return Err(SessionRepoError::Missing(id.to_string()));
        };
        // `index` is the answer row's global index; the prompt search is over
        // the window.
        let Some(at) = row_in_window(session, index) else {
            return Err(SessionRepoError::Missing(format!("{id} row {index}")));
        };
        let opening = opening_row(session, at);
        // No activity stamp: the row itself landed at `begin_turn`, and the
        // injected text is a display fact about it, not a new message.
        crate::runtime::prompt_facts::record_injections(session, opening, injections);
        let session = session.clone();
        self.save(&session)
    }

    /// Record one tool call on the turn's answer row.
    pub(crate) fn note_tool_call(
        &mut self,
        id: &str,
        index: usize,
        name: &str,
        args: &str,
        at: u64,
    ) {
        let Some(session) = self.store.session_mut(id) else {
            return;
        };
        let Some(slot) = row_in_window(session, index) else {
            return;
        };
        let Some(row) = session.messages.get_mut(slot) else {
            return;
        };
        row.tools.push(ToolEvent {
            name: name.to_string(),
            args: args.to_string(),
            output: None,
            ms: None,
            at: Some(at),
        });
        row.note_tool();
    }

    /// Fill in one tool call's result on the turn's answer row.
    pub(crate) fn note_tool_result(
        &mut self,
        id: &str,
        index: usize,
        name: &str,
        output: &str,
        ms: u64,
    ) {
        let Some(session) = self.store.session_mut(id) else {
            return;
        };
        let Some(at) = row_in_window(session, index) else {
            return;
        };
        let Some(row) = session.messages.get_mut(at) else {
            return;
        };
        // The newest call with this name that has no result yet is the pair
        // the engine just answered; a parallel batch may interleave names, so
        // the pairing is by name and "open", never by position.
        if let Some(call) = row
            .tools
            .iter_mut()
            .rev()
            .find(|call| call.name == name && call.output.is_none())
        {
            call.output = Some(output.to_string());
            call.ms = Some(ms);
        }
    }

    /// Close the turn's answer row with its text and usage.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_turn(
        &mut self,
        id: &str,
        index: usize,
        text: &str,
        usage: Option<&TurnUsage>,
        reasoning: &str,
        parts: &[TurnPart],
        first_output: Option<u64>,
        model: &str,
        skills: &[crate::model::SkillInvocation],
        injections: &[crate::model::ContextInjection],
    ) -> Result<(), SessionRepoError> {
        let Some(session) = self.store.session_mut(id) else {
            return Err(SessionRepoError::Missing(id.to_string()));
        };
        // `index` is the log's global row index; `messages` is the window.
        let Some(at) = row_in_window(session, index) else {
            return Err(SessionRepoError::Missing(format!("{id} row {index}")));
        };
        let Some(row) = session.messages.get_mut(at) else {
            return Err(SessionRepoError::Missing(format!("{id} row {index}")));
        };
        row.text = text.to_string();
        row.reasoning = reasoning.to_string();
        row.parts = parts.to_vec();
        // An ask_user call presents its questions on the assistant row, the
        // same fact the window records when the tool result says it landed.
        if row.question.is_none() {
            let question = row
                .tools
                .iter()
                .rev()
                .find(|tool| {
                    tool.name == "ask_user"
                        && tool
                            .output
                            .as_deref()
                            .is_some_and(|output| output.contains("presented"))
                })
                .and_then(|tool| crate::model::QuestionBlock::from_tool_args(&tool.args));
            row.question = question;
        }
        if let Some(usage) = usage {
            row.meta.get_or_insert_with(MessageMeta::default).usage = Some(MessageUsage {
                prompt_tokens: usage.prompt_tokens,
                completion_tokens: usage.completion_tokens,
                cached_tokens: usage.cached_tokens,
                model: model.to_string(),
            });
        }
        // The row clock is milliseconds, the same unit as its `start`, so the
        // duration is the plain difference; `updated_at` stays in seconds.
        let finished = crate::runtime::clock::now_ms();
        let timing = row.timing_mut();
        timing.ms = timing.start.map(|start| finished.saturating_sub(start));
        timing.first_output = first_output;
        timing.start.get_or_insert(finished);
        session.updated_at = crate::runtime::clock::now();
        // Steered rows may sit between the turn's opening user row and its
        // answer row.
        let opening = opening_row(session, at);
        crate::runtime::prompt_facts::record_skills(session, opening, skills);
        crate::runtime::prompt_facts::record_injections(session, opening, injections);
        crate::runtime::audit_count::record_session_audit(session);
        let session = session.clone();
        self.save(&session)
    }

    /// Mark the turn's answer row as stopped before it produced an answer.
    ///
    /// The desktop records a stop so the transcript can say so; the row is not
    /// replayed into the next request, because an empty assistant row is not a
    /// thing the model said.
    /// Close a turn's answer row as stopped.
    ///
    /// `answer` is what the executor had streamed before the stop. A cancelled
    /// turn never reaches its own commit, so the row would otherwise be empty:
    /// the reply the reader watched arrive would disappear the moment they
    /// pressed the cancel chord.
    pub(crate) fn cancel_turn(
        &mut self,
        id: &str,
        index: usize,
        answer: Option<&str>,
        reasoning: Option<&str>,
    ) {
        let Some(session) = self.store.session_mut(id) else {
            return;
        };
        let Some(at) = row_in_window(session, index) else {
            return;
        };
        let Some(row) = session.messages.get_mut(at) else {
            return;
        };
        // Milliseconds, like every other row clock here; the document's
        // `updated_at` is written in seconds below.
        let finished = crate::runtime::clock::now_ms();
        if row.text.trim().is_empty()
            && let Some(answer) = answer.filter(|answer| !answer.trim().is_empty())
        {
            row.text = answer.to_string();
        }
        // The thinking the reader watched is the row's too: a stop taken while
        // the model was still reasoning otherwise leaves a turn that never
        // thought, and the trace is gone with the frame that broadcast it.
        if row.reasoning.trim().is_empty()
            && let Some(reasoning) = reasoning.filter(|text| !text.trim().is_empty())
        {
            row.reasoning = reasoning.to_string();
        }
        row.meta.get_or_insert_with(MessageMeta::default).cancelled = true;
        let timing = row.timing_mut();
        timing.ms = timing.start.map(|start| finished.saturating_sub(start));
        timing.start.get_or_insert(finished);
        session.updated_at = crate::runtime::clock::now();
        crate::runtime::audit_count::record_session_audit(session);
        let session = session.clone();
        let _ = self.save(&session);
    }

    /// Close the last unanswered assistant row of a session.
    ///
    /// Recovery has no turn row to address: the process that held it is gone.
    /// The row it left is the last assistant row with no text and no error, and
    /// marking it stopped is what keeps the transcript from claiming a turn is
    /// still running.
    pub(crate) fn cancel_last_turn(&mut self, id: &str) {
        let Some(session) = self.store.session_mut(id) else {
            return;
        };
        let Some(at) = session.messages.iter().rposition(|row| {
            row.role == Role::Assistant && row.text.is_empty() && row.error.is_none()
        }) else {
            return;
        };
        // The row search was over the window; the cancellation addresses the
        // log's global row.
        let index = session.loaded_from + at;
        self.cancel_turn(id, index, None, None);
    }

    /// Record why a turn failed on its answer row.
    pub(crate) fn fail_turn(
        &mut self,
        id: &str,
        index: usize,
        error: &str,
    ) -> Result<(), SessionRepoError> {
        let Some(session) = self.store.session_mut(id) else {
            return Err(SessionRepoError::Missing(id.to_string()));
        };
        let Some(at) = row_in_window(session, index) else {
            return Err(SessionRepoError::Missing(format!("{id} row {index}")));
        };
        let Some(row) = session.messages.get_mut(at) else {
            return Err(SessionRepoError::Missing(format!("{id} row {index}")));
        };
        row.error = Some(error.to_string());
        session.updated_at = crate::runtime::clock::now();
        crate::runtime::audit_count::record_session_audit(session);
        let session = session.clone();
        self.save(&session)
    }

    /// Rename one session without moving its transcript.
    pub(crate) fn rename(&mut self, id: &str, title: &str) {
        if let Some(session) = self.store.session_mut(id) {
            session.title = title.to_string();
            let session = session.clone();
            let _ = self.save_document(&session);
        }
    }

    /// Set the session's model, preset and plan mode.
    pub(crate) fn configure(&mut self, id: &str, config: &SessionConfig) {
        if let Some(session) = self.store.session_mut(id) {
            apply_config(session, config);
            let session = session.clone();
            let _ = self.save_document(&session);
        }
    }

    /// Pin or unpin one session.
    pub(crate) fn set_pinned(&mut self, id: &str, pinned: bool) {
        if let Some(session) = self.store.session_mut(id) {
            session.pinned = pinned;
            let session = session.clone();
            let _ = self.save_document(&session);
            self.store.sort();
        }
    }

    /// Archive or unarchive one session.
    pub(crate) fn set_archived(&mut self, id: &str, archived: bool) {
        if let Some(session) = self.store.session_mut(id) {
            session.archived_at = archived.then(crate::runtime::clock::now);
            let session = session.clone();
            let _ = self.save_document(&session);
        }
    }

    /// Record the reader's note, or clear it with an empty one.
    pub(crate) fn set_feedback(&mut self, id: &str, feedback: Option<&str>) {
        if let Some(session) = self.store.session_mut(id) {
            session.feedback = feedback.map(str::to_string);
            let session = session.clone();
            let _ = self.save_document(&session);
        }
    }

    /// Replace the session's goal record.
    ///
    /// A goal keeps its identity and revision across an edit the way the
    /// desktop's goal store does: a corrected objective must not start a new
    /// round count, and a round that started for the old text must still be
    /// recognizable.
    pub(crate) fn set_goal(&mut self, id: &str, goal: Option<&SessionGoalView>) {
        if let Some(session) = self.store.session_mut(id) {
            let next = match goal {
                Some(view) => match session.goal.as_mut() {
                    Some(existing) => {
                        existing.objective = view.objective.clone();
                        existing.state = goal_state(view.state);
                        existing.rounds = view.rounds;
                        existing.max_rounds = view.max_rounds;
                        existing.blocked_reason =
                            view.blocked_reason.as_deref().and_then(|message| {
                                agent::goal::BlockedReason::new("model-reported", message)
                            });
                        existing.revision = existing.revision.saturating_add(1);
                        existing.clone()
                    }
                    None => goal_from_view(view),
                },
                None => {
                    session.goal = None;
                    let session = session.clone();
                    let _ = self.save_document(&session);
                    return;
                }
            };
            session.goal = Some(next);
            let session = session.clone();
            let _ = self.save_document(&session);
        }
    }

    /// Stop pursuing the goal without settling it after a failed round.
    ///
    /// The window disarms continuation and leaves the phase active; this Host's
    /// goal view carries no activation latch, so the same stop reads as a
    /// pause: both are "stopped and resumable", and reaching the goal again
    /// starts the rounds again. Returns the goal as the journal fact carries it.
    pub(crate) fn pause_goal(&mut self, id: &str) -> Option<SessionGoalView> {
        self.change_goal(id, |goal| goal.pause())
    }

    /// Block the goal with the stable code a round that made no progress
    /// earns. Returns the goal as the journal fact carries it.
    pub(crate) fn block_goal(
        &mut self,
        id: &str,
        code: &str,
        message: &str,
    ) -> Option<SessionGoalView> {
        self.change_goal(id, |goal| goal.block(code, message.to_string()))
    }

    /// Move one stored goal through `change`, save the document, and answer the
    /// goal as a client reads it. `None` means the change did not take, so
    /// there is nothing for the journal to announce.
    fn change_goal(
        &mut self,
        id: &str,
        change: impl FnOnce(&mut Goal) -> bool,
    ) -> Option<SessionGoalView> {
        let session = self.store.session_mut(id)?;
        let goal = session.goal.as_mut()?;
        // A change that did not take leaves nothing for the journal to
        // announce, and nothing to save either.
        if !change(goal) {
            return None;
        }
        let applied = goal_view(goal);
        let session = session.clone();
        let _ = self.save_document(&session);
        Some(applied)
    }

    /// Record the model's working plan.
    pub(crate) fn set_plan(&mut self, id: &str, plan: &[PlanItemView]) {
        if let Some(session) = self.store.session_mut(id) {
            session.plan = plan
                .iter()
                .map(|item| agent::tools::plan::PlanItem {
                    text: item.text.clone(),
                    status: match item.status {
                        PlanItemStatus::Pending => agent::tools::plan::PlanStatus::Pending,
                        PlanItemStatus::InProgress => agent::tools::plan::PlanStatus::InProgress,
                        PlanItemStatus::Completed => agent::tools::plan::PlanStatus::Completed,
                    },
                })
                .collect();
            let session = session.clone();
            let _ = self.save_document(&session);
        }
    }

    /// Mark a manual `/compact` as running on the session document.
    pub(crate) fn begin_compact_command(&mut self, id: &str) {
        if let Some(session) = self.store.session_mut(id) {
            session.compact_command = Some(crate::model::CompactCommand {
                started_at: crate::runtime::clock::now(),
                outcome: None,
            });
            let session = session.clone();
            let _ = self.save_document(&session);
        }
    }

    /// Record why a manual `/compact` failed, leaving its command row visible.
    pub(crate) fn fail_compact_command(&mut self, id: &str, text: impl Into<String>) {
        if let Some(session) = self.store.session_mut(id) {
            let Some(command) = session.compact_command.as_mut() else {
                return;
            };
            command.outcome = Some(crate::model::CompactOutcome {
                text: text.into(),
                error: true,
            });
            let session = session.clone();
            let _ = self.save_document(&session);
        }
    }

    /// Drop the `/compact` row once a checkpoint marker replaces it.
    pub(crate) fn clear_compact_command(&mut self, id: &str) {
        if let Some(session) = self.store.session_mut(id)
            && session.compact_command.take().is_some()
        {
            let session = session.clone();
            let _ = self.save_document(&session);
        }
    }

    /// Record one automatic checkpoint that landed before a turn streamed.
    pub(crate) fn record_automatic_compaction(
        &mut self,
        id: &str,
        folded: u64,
        before_tokens: usize,
        summary: &str,
    ) {
        if let Some(session) = self.store.session_mut(id) {
            let at = crate::runtime::clock::now();
            let replayed = usize::from(session.compacted > 0 && !session.compactions.is_empty());
            let folded = folded as usize;
            let start = session.loaded_from.saturating_add(
                session
                    .messages
                    .len()
                    .saturating_sub(folded.saturating_sub(replayed)),
            );
            if start > session.compacted && start <= session.loaded_from + session.messages.len() {
                session.compacted = start;
                session.compact_command = None;
                let after =
                    session.loaded_from + crate::runtime::transcript::checkpoint_slot(session);
                session.compactions.push(CompactionRecord {
                    at,
                    items: folded.saturating_sub(replayed),
                    tokens: before_tokens,
                    summary: summary.to_string(),
                    manual: false,
                    after,
                });
                session.updated_at = at;
                let session = session.clone();
                let _ = self.save_document(&session);
            }
        }
    }

    /// The projection's compaction view, from the stored records.
    pub(crate) fn compaction_view(
        &self,
        id: &str,
    ) -> Option<crate::runtime::contract::CompactionOutcomeView> {
        let session = self.store.session(id)?;
        session
            .compactions
            .last()
            .map(|record| crate::runtime::contract::CompactionOutcomeView {
                ok: true,
                folded: record.items as u64,
                summary: Some(record.summary.clone()),
                error: None,
                at: seconds(record.at),
            })
    }

    /// Record one landed compaction in the session's own history.
    pub(crate) fn record_compaction(&mut self, id: &str, folded: usize, summary: &str) {
        if let Some(session) = self.store.session_mut(id) {
            let at = crate::runtime::clock::now();
            // `folded` is a count of rows, not a global index. The boundary is
            // that count back from the end of the loaded window, exactly the
            // span the summarizer was handed.
            let start = session
                .loaded_from
                .saturating_add(session.messages.len().saturating_sub(folded));
            let after = session.loaded_from + crate::runtime::transcript::checkpoint_slot(session);
            session.compactions.push(CompactionRecord {
                at,
                items: folded,
                tokens: 0,
                summary: summary.to_string(),
                manual: true,
                after,
            });
            session.compacted = session.compacted.max(start);
            session.updated_at = at;
            let session = session.clone();
            let _ = self.save_document(&session);
        }
    }

    /// Build the runtime read model for one session document.
    ///
    /// The permission is the Host's own session permission, which the desktop
    /// keeps on the workspace rather than on the chat; a document that does
    /// not carry one takes the Host's.
    /// The bounded timeline of the newest `count` messages.
    pub(crate) fn timeline_page(
        &self,
        session: &Session,
        permission: &str,
        version: u64,
        count: usize,
    ) -> SessionProjection {
        let split = session.messages.len().saturating_sub(count);
        // No copy of the skipped messages: only the tail is mapped.
        projection_from_session_slice(
            session,
            &session.messages[split..],
            split,
            session.loaded_from + split,
            permission,
            version,
            true,
        )
    }

    /// The rows a load one page back prepended, as a page.
    ///
    /// A client that keeps the rows it holds asks for rows it lacks, not for
    /// the widened window: a long chat is tens of thousands of rows, and the
    /// page it has not painted yet is the only part worth transferring. The
    /// slice is the first `added` rows of the widened document, so the page
    /// starts where the document now starts.
    pub(crate) fn timeline_front(
        &self,
        session: &Session,
        permission: &str,
        version: u64,
        added: usize,
    ) -> SessionProjection {
        let end = added.min(session.messages.len());
        projection_from_session_slice(
            session,
            &session.messages[..end],
            0,
            session.loaded_from,
            permission,
            version,
            true,
        )
    }

    /// The bounded timeline of a stored session, built without the full
    /// projection's tool text.
    pub(crate) fn timeline_of(
        &self,
        session: &Session,
        permission: &str,
        version: u64,
    ) -> SessionProjection {
        projection_from_session(session, permission, version, true)
    }

    pub(crate) fn project(
        &self,
        session: &Session,
        permission: &str,
        version: u64,
    ) -> SessionProjection {
        projection_from_session(session, permission, version, false)
    }
}

/// Apply one [SessionConfig] to a stored session.
fn apply_config(session: &mut Session, config: &SessionConfig) {
    session.provider = config.provider.clone();
    session.model = config.model.clone();
    session.agent_preset = config.preset.clone();
    session.plan_mode = config.plan_mode;
}

/// The contract's goal state for one stored state.
fn goal_state(state: GoalState) -> agent::goal::GoalState {
    match state {
        GoalState::Active => agent::goal::GoalState::Active,
        GoalState::Paused => agent::goal::GoalState::Paused,
        GoalState::Completed => agent::goal::GoalState::Completed,
        GoalState::Blocked => agent::goal::GoalState::Blocked,
    }
}

/// Map a stored goal onto the contract's view.
fn goal_view(goal: &Goal) -> SessionGoalView {
    SessionGoalView {
        objective: goal.objective.clone(),
        state: match goal.state {
            agent::goal::GoalState::Active => GoalState::Active,
            agent::goal::GoalState::Paused => GoalState::Paused,
            agent::goal::GoalState::Completed => GoalState::Completed,
            agent::goal::GoalState::Blocked => GoalState::Blocked,
        },
        rounds: goal.rounds,
        max_rounds: goal.max_rounds,
        blocked_reason: goal
            .blocked_reason
            .as_ref()
            .map(|reason| reason.message.clone()),
    }
}

/// Map the contract's goal onto a stored record.
fn goal_from_view(view: &SessionGoalView) -> Goal {
    let mut goal = Goal::new(view.objective.clone(), Some(view.max_rounds))
        .unwrap_or_else(|| Goal::new("untitled goal", Some(view.max_rounds)).expect("a goal"));
    goal.state = goal_state(view.state);
    goal.rounds = view.rounds;
    goal.blocked_reason = view
        .blocked_reason
        .as_deref()
        .and_then(|message| agent::goal::BlockedReason::new("model-reported", message));
    goal
}

/// A message id derived from the row it describes.
///
/// A stored transcript has no message ids, so a projection must mint them. The
/// mint is deterministic - (session, global row index) - so the same stored row
/// reads as the same message after a restart and a client's dedupe works.
fn message_id(session: &SessionId, row: usize) -> MessageId {
    MessageId::derived(&format!("{session}:{row}"))
}

/// How much of one call's arguments and output a timeline projection carries.
///
/// The transcript paints one compact row per call and at most three output
/// lines; the detail pane asks for the one call it shows. Two kilobytes is
/// comfortably more than either reader draws.
pub(crate) const TIMELINE_TOOL_PREVIEW: usize = 2048;

/// One stored call as the contract draws it.
/// One stored call with its text cut to the timeline's preview.
fn bounded_tool_call_view(
    call: &ToolEvent,
    step: usize,
    at: DateTime<Utc>,
    message_id: Option<MessageId>,
) -> ToolCallView {
    let keep_output = call
        .output
        .as_deref()
        .is_some_and(react::tool::ToolResult::text_is_error);
    let keep_args = call.name.contains("patch")
        || call.name.contains("ask_user")
        || call.name.contains("question");
    let started_at = call.at.map(millis).unwrap_or(at);
    let finished_at = call
        .ms
        .map(|ms| millis(started_at.timestamp_millis().max(0) as u64 + ms));
    ToolCallView {
        execution_id: None,
        message_id,
        step: (step + 1) as u64,
        tool: call.name.clone(),
        summary: summarize(&call.args),
        args: if keep_args {
            preview_text(&call.args, TIMELINE_TOOL_PREVIEW)
        } else {
            omitted(&call.args)
        },
        status: match &call.output {
            None => ToolCallStatus::Running,
            Some(output) if react::tool::ToolResult::text_is_error(output) => {
                ToolCallStatus::Failed
            }
            Some(_) => ToolCallStatus::Completed,
        },
        output: call.output.as_deref().map(|text| {
            if keep_output {
                preview_text(text, TIMELINE_TOOL_PREVIEW)
            } else {
                omitted(text)
            }
        }),
        duration_ms: call.ms,
        started_at,
        finished_at,
    }
}

fn tool_call_view(
    call: &ToolEvent,
    step: usize,
    at: DateTime<Utc>,
    message_id: Option<MessageId>,
) -> ToolCallView {
    let started_at = call.at.map(millis).unwrap_or(at);
    let finished_at = call
        .ms
        .map(|ms| millis(started_at.timestamp_millis().max(0) as u64 + ms));
    ToolCallView {
        execution_id: None,
        message_id,
        step: (step + 1) as u64,
        tool: call.name.clone(),
        summary: summarize(&call.args),
        args: call.args.clone(),
        status: match &call.output {
            None => ToolCallStatus::Running,
            Some(output) if react::tool::ToolResult::text_is_error(output) => {
                ToolCallStatus::Failed
            }
            Some(_) => ToolCallStatus::Completed,
        },
        output: call.output.clone(),
        duration_ms: call.ms,
        started_at,
        finished_at,
    }
}

/// The instant a stored message was committed, the same fallback the
/// projection uses for a record without timing.
fn message_at(message: &ChatMessage, created_at: DateTime<Utc>) -> DateTime<Utc> {
    message
        .timing()
        .and_then(|timing| timing.start)
        .map(turn_at)
        .unwrap_or(created_at)
}

/// One stored call, complete, by its position in the projection's order.
///
/// The order is the projection's own - messages in stored order, each
/// message's calls in step order - so a client that holds the timeline's index
/// names the call the reader opened without the whole transcript being sent
/// back.
pub(crate) fn call_at(session: &Session, index: usize) -> Option<ToolCallView> {
    let created_at = seconds(session.created_at);
    let session_id: SessionId = session.id.parse().unwrap_or_else(|_| SessionId::new());
    let mut seen = 0usize;
    for (offset, message) in session.messages.iter().enumerate() {
        if index < seen + message.tools.len() {
            let step = index - seen;
            let at = message_at(message, created_at);
            // The same parent the projection stamps on the preview: the
            // transcript anchors each card by its message, and a full record
            // that arrives without one is re-anchored by clock instead -
            // which, on rows that all carry the session's instant, drops the
            // opened card under the newest turn.
            let parent = message_id(&session_id, session.loaded_from + offset);
            return Some(tool_call_view(&message.tools[step], step, at, Some(parent)));
        }
        seen += message.tools.len();
    }
    None
}

/// One stored picture, complete, by the row it rode and its place on that row.
///
/// The timeline ships the name and the size of every picture a turn carried and
/// never the bytes: a page that only labels a picture would otherwise ship
/// megabytes it never draws. A reader who opens one row asks for that picture
/// alone, and the answer is the store's own data URL - the form a later turn
/// replays to a provider - so a client decodes exactly the bytes the turn sent.
///
/// `row` is the global row index a message id is built from, not the page's
/// local one: a long chat is held as its newest window, so a local index names
/// a different row on the next load.
pub(crate) fn image_at(session: &Session, row: usize, index: usize) -> ImageView {
    let empty = |state: &str, why: &str| ImageView {
        state: state.to_string(),
        error: why.to_string(),
        ..ImageView::default()
    };
    let Some(at) = row_in_window(session, row) else {
        return empty("unknown", "that row is not in the loaded window");
    };
    let Some(url) = session
        .messages
        .get(at)
        .and_then(|message| message.images.get(index))
    else {
        return empty("unknown", "that row carries no picture at that position");
    };
    match ImageRef::from_data_url(url) {
        Some(reference) => ImageView {
            state: "ready".to_string(),
            name: reference.name,
            mime: reference.mime,
            bytes: reference.bytes,
            url: url.clone(),
            error: String::new(),
        },
        None => empty("unreadable", "the row's picture is not a data URL bsh sent"),
    }
}

/// Cut every call's arguments and output to a preview, marking the cut.
///
/// A timeline paints one compact row per call; the full text is the detail
/// pane's business, and that pane asks for the one call it shows. Without the
/// cut a long run's projection carries tens of megabytes no timeline reads.
/// The timeline form: only what a call's row draws.
///
/// Completed text is omitted with the marker (opening the row fetches it); a
/// failed call keeps its output and a patch or question keeps its arguments.
pub(crate) fn timeline_view(source: &SessionProjection) -> SessionProjection {
    SessionProjection {
        session_id: source.session_id,
        version: source.version,
        title: source.title.clone(),
        created_at: source.created_at,
        updated_at: source.updated_at,
        messages: source.messages.clone(),
        loaded_from: source.loaded_from,
        tool_offset: source.tool_offset,
        audit: source.audit,
        tool_calls: source.tool_calls.iter().map(timeline_call).collect(),
        plan: source.plan.clone(),
        executions: source.executions.clone(),
        approvals: source.approvals.clone(),
        config: source.config.clone(),
        compaction: source.compaction.clone(),
        goal: source.goal.clone(),
        feedback: source.feedback.clone(),
        trashed: source.trashed,
        pinned: source.pinned,
        archived: source.archived,
    }
}

fn timeline_call(call: &ToolCallView) -> ToolCallView {
    let keep_output = call.status == ToolCallStatus::Failed;
    let keep_args = call.tool.contains("patch")
        || call.tool.contains("ask_user")
        || call.tool.contains("question");
    ToolCallView {
        execution_id: call.execution_id,
        message_id: call.message_id,
        step: call.step,
        tool: call.tool.clone(),
        summary: call.summary.clone(),
        args: if keep_args {
            preview_text(&call.args, TIMELINE_TOOL_PREVIEW)
        } else {
            omitted(&call.args)
        },
        status: call.status,
        output: call.output.as_deref().map(|text| {
            if keep_output {
                preview_text(text, TIMELINE_TOOL_PREVIEW)
            } else {
                omitted(text)
            }
        }),
        duration_ms: call.duration_ms,
        started_at: call.started_at,
        finished_at: call.finished_at,
    }
}

/// The omission marker, or empty for no text.
fn omitted(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        preview_text(text, 0)
    }
}

pub(crate) fn bound_tool_text(projection: &mut SessionProjection, preview: usize) {
    for call in &mut projection.tool_calls {
        call.args = preview_text(&call.args, preview);
        if let Some(output) = call.output.as_mut() {
            *output = preview_text(output, preview);
        }
    }
}

/// The first `preview` characters of `text`, with a marker when it was cut.
fn preview_text(text: &str, preview: usize) -> String {
    let total = text.chars().count();
    if total <= preview {
        return text.to_string();
    }
    let mut kept: String = text.chars().take(preview).collect();
    kept.push_str(&format!(
        "\n{} {preview} of {total} chars]",
        crate::runtime::contract::TOOL_PREVIEW_MARKER
    ));
    kept
}

/// The stored row that opened the turn whose answer is at `index`.
///
/// Steered rows may sit between the two, so the prompt is the last non-steering
/// user row above the answer rather than the row just above it. Prompt facts -
/// the skill blocks the line invoked, the context the request was given -
/// belong there, whether they are written while the turn runs or when it
/// settles.
fn opening_row(session: &Session, index: usize) -> usize {
    session.messages[..index.min(session.messages.len())]
        .iter()
        .rposition(|message| message.role == crate::model::Role::User && !message.steering)
        .unwrap_or_else(|| index.saturating_sub(1))
}

/// The position of one global row index inside the loaded window.
///
/// A long chat is held as its newest [`crate::store::WINDOW`] rows and
/// `loaded_from` says which global row the window starts at, while the log,
/// the in-flight checkpoint and a turn's own row address rows by their GLOBAL
/// index - the index the log grows by. Every mutation converts through here:
/// without it a turn into a chat longer than the window lands past the end of
/// `messages`, and the answer, its text and every tool call it made are
/// silently dropped.
fn row_in_window(session: &Session, index: usize) -> Option<usize> {
    index
        .checked_sub(session.loaded_from)
        .filter(|at| *at < session.messages.len())
}

/// One injected block as the wire carries it.
///
/// The journal and a timeline page carry the same cut, so the terminal's
/// first page and every refresh after it agree about what the request was
/// given. The stored session keeps the exact text, which is what the window
/// reads.
pub(crate) fn injection_view(injection: &crate::model::ContextInjection) -> ContextInjectionView {
    ContextInjectionView {
        kind: injection.kind.clone(),
        content: preview_text(&injection.content, TIMELINE_TOOL_PREVIEW),
        source: injection.source.clone(),
    }
}

/// The context blocks stored on one opening row, as the projection carries
/// them.
///
/// A timeline page travels to a terminal over the wire, so its injections are
/// cut to the same preview bound as tool text: a persona is thousands of
/// characters and repeating it on every turn would bloat every refresh. A
/// snapshot taken without a bound keeps the exact text.
fn injection_views(message: &ChatMessage, bound: bool) -> Vec<ContextInjectionView> {
    message
        .injections
        .iter()
        .map(|injection| {
            if bound {
                injection_view(injection)
            } else {
                ContextInjectionView {
                    kind: injection.kind.clone(),
                    content: injection.content.clone(),
                    source: injection.source.clone(),
                }
            }
        })
        .collect()
}

/// Map the stored transcript onto the contract's read model.
fn projection_from_session(
    session: &Session,
    permission: &str,
    version: u64,
    bound: bool,
) -> SessionProjection {
    projection_from_session_slice(
        session,
        &session.messages,
        0,
        session.loaded_from,
        permission,
        version,
        bound,
    )
}

/// The turn's own timeline, when it still describes the row it names.
///
/// The window draws a turn in the order its stream produced it; a terminal
/// reads the projection, so the segments travel with the message. Redaction can
/// change a body's length after the segments were recorded and a hand-edited
/// document can carry anything, so a timeline whose byte counts do not add up -
/// or that names a call the row does not have - is dropped whole. The client
/// then draws the older reasoning-then-text order, which cannot slice out of
/// bounds.
fn message_parts(message: &ChatMessage) -> Vec<MessagePart> {
    if message.parts.is_empty() {
        return Vec::new();
    }
    let mut reasoning = 0usize;
    let mut text = 0usize;
    for part in &message.parts {
        match *part {
            TurnPart::Thinking(bytes) => reasoning += bytes,
            TurnPart::Content(bytes) => text += bytes,
            TurnPart::Tool(step) => {
                if step >= message.tools.len() {
                    return Vec::new();
                }
            }
        }
    }
    if reasoning != message.reasoning.len() || text != message.text.len() {
        return Vec::new();
    }
    message.parts.iter().map(MessagePart::from).collect()
}

impl From<&TurnPart> for MessagePart {
    fn from(part: &TurnPart) -> Self {
        match *part {
            TurnPart::Thinking(bytes) => MessagePart::Thinking(bytes),
            TurnPart::Content(bytes) => MessagePart::Content(bytes),
            TurnPart::Tool(step) => MessagePart::Tool(step),
        }
    }
}

/// Map one slice of the stored transcript.
///
/// `stored_from` is the slice's first row counted inside the stored document
/// (not the global row number), which decides how many tool calls the page
/// leaves out; `loaded_from` is the global row number that row carries.
fn projection_from_session_slice(
    session: &Session,
    stored: &[ChatMessage],
    stored_from: usize,
    loaded_from: usize,
    permission: &str,
    version: u64,
    bound: bool,
) -> SessionProjection {
    let session_id: SessionId = session.id.parse().unwrap_or_else(|_| SessionId::new());
    let created_at = seconds(session.created_at);
    let updated_at = seconds(session.updated_at);
    let mut messages = Vec::with_capacity(stored.len());
    let mut tool_calls = Vec::new();
    // The clock the transcript reads, carried row to row. A stored row keeps
    // its own time when it has one; a row written before prompts were stamped
    // takes the last time shown rather than jumping back to the moment the
    // chat was created, so an old transcript still reads in order.
    let mut clock = created_at;
    for (offset, message) in stored.iter().enumerate() {
        let row = loaded_from + offset;
        let at = message
            .timing()
            .and_then(|timing| timing.start)
            .map(turn_at)
            .unwrap_or(clock);
        clock = clock.max(at);
        let parent = message_id(&session_id, row);
        messages.push(MessageView {
            message_id: parent,
            role: match message.role {
                Role::User => MessageRole::User,
                Role::Assistant => MessageRole::Assistant,
            },
            text: message.text.clone(),
            reasoning: message.reasoning.clone(),
            parts: message_parts(message),
            at,
            execution_id: None,
            compaction: false,
            usage: message
                .meta
                .as_ref()
                .and_then(|meta| meta.usage.as_ref())
                .map(|usage| TurnUsage {
                    prompt_tokens: usage.prompt_tokens,
                    completion_tokens: usage.completion_tokens,
                    cached_tokens: usage.cached_tokens,
                }),
            injections: injection_views(message, bound),
            // The pictures the prompt carried, named for the attachment row a
            // transcript draws. The bytes stay in the store's data URL; a
            // client never receives them over the journal.
            images: message
                .images
                .iter()
                .filter_map(|url| ImageRef::from_data_url(url))
                .collect(),
        });
        for (step, call) in message.tools.iter().enumerate() {
            tool_calls.push(if bound {
                bounded_tool_call_view(call, step, at, Some(parent))
            } else {
                tool_call_view(call, step, at, Some(parent))
            });
        }
    }
    let compaction = session
        .compactions
        .last()
        .map(|record| CompactionOutcomeView {
            ok: true,
            folded: record.items as u64,
            summary: Some(record.summary.clone()),
            error: None,
            at: seconds(record.at),
        });
    // A page starts inside the stored transcript, so its tool list starts
    // after every call the skipped messages hold. A call's full record is
    // addressed by its position in the stored transcript, not in the page.
    let tool_offset: u64 = session
        .messages
        .iter()
        .take(stored_from)
        .map(|message| message.tools.len() as u64)
        .sum();
    SessionProjection {
        loaded_from: loaded_from as u64,
        tool_offset,
        audit: crate::runtime::contract::SessionAuditView {
            turns: session.audit.turns,
            calls: session.audit.calls,
            ok: session.audit.ok,
            failed: session.audit.failed,
        },
        session_id,
        version,
        title: session.title.clone(),
        created_at,
        updated_at,
        messages,
        tool_calls,
        plan: session
            .plan
            .iter()
            .map(|item| PlanItemView {
                text: item.text.clone(),
                status: match item.status {
                    agent::tools::plan::PlanStatus::Pending => PlanItemStatus::Pending,
                    agent::tools::plan::PlanStatus::InProgress => PlanItemStatus::InProgress,
                    agent::tools::plan::PlanStatus::Completed => PlanItemStatus::Completed,
                },
            })
            .collect(),
        executions: Vec::new(),
        approvals: Vec::new(),
        config: SessionConfig {
            provider: session.provider.clone(),
            model: session.model.clone(),
            preset: session.agent_preset.clone(),
            permission: permission.to_string(),
            plan_mode: session.plan_mode,
        },
        compaction,
        goal: session.goal.as_ref().map(goal_view),
        feedback: session.feedback.clone(),
        trashed: false,
        pinned: session.pinned,
        archived: session.archived_at.is_some(),
    }
}

/// Import one journal-only projection as a stored session.
///
/// Sessions a Host created before this repository existed live only in the
/// journal. The first Host that opens the store writes them, so a reader does
/// not lose a conversation - or its tool trail - when the interfaces are
/// unified. Rows the journal knew, the store now owns.
pub(crate) fn session_from_projection(projection: &SessionProjection, workspace: &str) -> Session {
    let mut session = Session::new(workspace, projection.title.clone());
    session.id = projection.session_id.to_string();
    session.created_at = projection.created_at.timestamp().max(0) as u64;
    session.updated_at = projection.updated_at.timestamp().max(0) as u64;
    session.provider = projection.config.provider.clone();
    session.model = projection.config.model.clone();
    session.agent_preset = projection.config.preset.clone();
    session.plan_mode = projection.config.plan_mode;
    session.pinned = projection.pinned;
    session.archived_at = projection.archived.then(crate::runtime::clock::now);
    session.feedback = projection.feedback.clone();
    session.goal = projection.goal.as_ref().map(goal_from_view);
    session.plan = projection
        .plan
        .iter()
        .map(|item| agent::tools::plan::PlanItem {
            text: item.text.clone(),
            status: match item.status {
                PlanItemStatus::Pending => agent::tools::plan::PlanStatus::Pending,
                PlanItemStatus::InProgress => agent::tools::plan::PlanStatus::InProgress,
                PlanItemStatus::Completed => agent::tools::plan::PlanStatus::Completed,
            },
        })
        .collect();
    // A call the journal attributed to an execution belongs to the answer row
    // of that execution. Calls from before executions were recorded (a legacy
    // journal) have no owner; they ride the last answer row, which is where a
    // reader looks for them and where the desktop's audit walks.
    let last_assistant = projection
        .messages
        .iter()
        .rposition(|message| message.role == MessageRole::Assistant);
    session.messages = projection
        .messages
        .iter()
        .enumerate()
        .map(|(row_index, message)| {
            let mut row = match message.role {
                MessageRole::User => ChatMessage::user(message.text.clone()),
                MessageRole::Assistant => {
                    let mut row = ChatMessage::assistant();
                    row.text = message.text.clone();
                    row
                }
            };
            // The instant rides the row whether or not the turn reported usage:
            // tying it to `usage` dropped the time for every message a client
            // sent without token counts. The projection's `at` is MILLISECONDS,
            // like every other `MessageTiming::start`; reading it as seconds is
            // what dated those rows 1970 instead of today.
            let start = message.at.timestamp_millis();
            row.meta = Some(MessageMeta {
                usage: message.usage.as_ref().map(|usage| MessageUsage {
                    prompt_tokens: usage.prompt_tokens,
                    completion_tokens: usage.completion_tokens,
                    cached_tokens: usage.cached_tokens,
                    ..MessageUsage::default()
                }),
                timing: Some(MessageTiming {
                    start: (start > 0).then_some(start as u64),
                    ..MessageTiming::default()
                }),
                ..MessageMeta::default()
            });
            let owned: Vec<&ToolCallView> = projection
                .tool_calls
                .iter()
                .filter(|call| {
                    call.execution_id.is_some() && call.execution_id == message.execution_id
                })
                .collect();
            let unowned = call_without_owner(projection, last_assistant == Some(row_index));
            row.tools = owned
                .into_iter()
                .chain(unowned)
                .map(|call| ToolEvent {
                    name: call.tool.clone(),
                    args: call.args.clone(),
                    output: call.output.clone(),
                    ms: call.duration_ms,
                    at: Some(call.started_at.timestamp_millis().max(0) as u64),
                })
                .collect();
            for (index, _) in row.tools.iter().enumerate() {
                row.parts.push(TurnPart::Tool(index));
            }
            row
        })
        .collect();
    session
}

/// Calls the journal recorded without an execution, on the row that owns them.
fn call_without_owner(projection: &SessionProjection, last_assistant: bool) -> Vec<&ToolCallView> {
    if !last_assistant {
        return Vec::new();
    }
    projection
        .tool_calls
        .iter()
        .filter(|call| call.execution_id.is_none())
        .collect()
}

/// Put back the calls the journal kept for a row the store wrote without them.
///
/// A turn's calls are written onto its answer row as they finish. A row a
/// Host wrote before that was true - or one whose final calls a crash cut
/// off - keeps its text and its thinking but no trail, and both interfaces
/// then draw a turn that used tools as a turn that used none: the window's
/// trajectory has no call rows, and the chat's Thinking/text order no longer
/// names the calls it was drawn against. The journal still holds every call,
/// keyed by the execution that made it, so the trail is written back here -
/// the store is the list of chats, and the journal is what the runtime did.
///
/// Conservative by design. Only a row with no calls is touched; only a call
/// that finished is taken (a row that settled with a call still open is a
/// stopped turn, and a result-less call is not a trail either interface
/// draws); and a stored row is matched to the journal only when the transcript
/// length, the role and the text all agree from the end. The two copies
/// disagreeing anywhere leaves the row as it was rather than guessing.
///
/// The row's block order is rebuilt from what the row now holds - thinking,
/// the calls, the text. A row that lost its calls also lost any order that
/// named them, and an order the window cannot check against the stored calls
/// makes it fall back to the plain text, which would hide the calls this
/// call just restored.
///
/// Returns whether the session was changed, so a caller can write it back
/// once instead of saving every session on every launch.
pub(crate) fn backfill_tools(session: &mut Session, journal: &SessionProjection) -> bool {
    if session.messages.is_empty() || journal.messages.len() < session.messages.len() {
        return false;
    }
    // The store holds the loaded window; the journal holds the whole chat, so
    // the two are lined up from the end.
    let offset = journal.messages.len() - session.messages.len();
    let mut changed = false;
    for (slot, row) in session.messages.iter_mut().enumerate() {
        if row.role != Role::Assistant || !row.tools.is_empty() {
            continue;
        }
        let Some(known) = journal.messages.get(offset + slot) else {
            continue;
        };
        if known.role != MessageRole::Assistant || known.text != row.text {
            continue;
        }
        let Some(execution) = known.execution_id else {
            continue;
        };
        let calls: Vec<&ToolCallView> = journal
            .tool_calls
            .iter()
            .filter(|call| call.execution_id == Some(execution) && call.output.is_some())
            .collect();
        if calls.is_empty() {
            continue;
        }
        row.tools = calls
            .into_iter()
            .map(|call| ToolEvent {
                name: call.tool.clone(),
                args: call.args.clone(),
                output: call.output.clone(),
                ms: call.duration_ms,
                at: Some(call.started_at.timestamp_millis().max(0) as u64),
            })
            .collect();
        let mut parts = Vec::new();
        if !row.reasoning.is_empty() {
            parts.push(TurnPart::Thinking(row.reasoning.len()));
        }
        for index in 0..row.tools.len() {
            parts.push(TurnPart::Tool(index));
        }
        if !row.text.is_empty() {
            parts.push(TurnPart::Content(row.text.len()));
        }
        row.parts = parts;
        changed = true;
    }
    changed
}

/// A one-line description of a tool call's arguments, as the terminal shows it.
fn summarize(args: &str) -> String {
    const KEYS: [&str; 6] = ["command", "path", "pattern", "query", "url", "id"];
    let Ok(value) = serde_json::from_str::<serde_json::Value>(args) else {
        return String::new();
    };
    for key in KEYS {
        if let Some(text) = value.get(key).and_then(|value| value.as_str()) {
            return text.trim().chars().take(120).collect();
        }
    }
    String::new()
}

/// Unix seconds as a UTC instant.
fn seconds(at: u64) -> DateTime<Utc> {
    Utc.timestamp_opt(at as i64, 0)
        .single()
        .unwrap_or_else(Utc::now)
}

/// Unix milliseconds as a UTC instant.
fn millis(at: u64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(at as i64)
        .single()
        .unwrap_or_else(Utc::now)
}

/// A stored turn clock as a UTC instant.
///
/// Both writers stamp milliseconds now; rows an earlier runtime wrote carry
/// seconds in the same field, and the store keeps them. The magnitude picks
/// the unit - a millisecond epoch is past a trillion for any date this app can
/// record.
fn turn_at(at: u64) -> DateTime<Utc> {
    if at >= 1_000_000_000_000 {
        millis(at)
    } else {
        seconds(at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Session;

    /// A transcript written before prompts were stamped still reads in order.
    ///
    /// The clock a heading shows used to fall back to the session's created_at
    /// for every unstamped row, so a chat whose rows were written at different
    /// times painted them all at the minute it was created - and a later answer
    /// stamped with its turn's end could sit above an earlier prompt.
    #[test]
    fn an_unstamped_row_takes_the_time_above_it() {
        let mut session = Session::new("ws", "legacy");
        // The turn opened 30 seconds after the chat was made; its answer row
        // was never stamped; a later turn's row carries its own clock.
        session.messages.push(ChatMessage::user("first"));
        session.messages[0].timing_mut().start = Some(session.created_at + 30);
        session.messages.push(ChatMessage::assistant());
        session.messages.push(ChatMessage::assistant());
        session.messages[2].timing_mut().start = Some(session.created_at + 60);

        let projection =
            projection_from_session_slice(&session, &session.messages, 0, 0, "default", 0, false);
        let at: Vec<i64> = projection
            .messages
            .iter()
            .map(|message| message.at.timestamp())
            .collect();
        assert_eq!(
            at[0],
            session.created_at as i64 + 30,
            "the prompt keeps its own turn's clock: {at:?}"
        );
        assert_eq!(
            at[1], at[0],
            "an unstamped row takes the time above it, not the chat's creation: {at:?}"
        );
        assert!(at[2] > at[1], "a stamped row keeps its own time: {at:?}");
        assert!(
            at.windows(2).all(|pair| pair[0] <= pair[1]),
            "no row reads earlier than the one above it: {at:?}"
        );
    }

    /// A desktop-stamped turn clock is milliseconds, and the projection has
    /// to read it as the instant it names, not as a seconds value a thousand
    /// times later: the terminal's trajectory sorts messages against tool
    /// clocks, which are milliseconds, and a mixed unit puts every user and
    /// assistant row after every call.
    #[test]
    fn a_millisecond_turn_clock_projects_its_own_instant() {
        let mut session = Session::new("ws", "desktop clock");
        let at_ms = 1_795_428_717_121u64;
        session.created_at = at_ms / 1_000 - 5;
        session.messages.push(ChatMessage::user("hello"));
        session.messages[0].timing_mut().start = Some(at_ms);
        let mut assistant = ChatMessage::assistant();
        assistant.timing_mut().start = Some(at_ms);
        assistant.tools.push(ToolEvent {
            name: "bash".to_string(),
            args: "{}".to_string(),
            output: Some("ok".to_string()),
            ms: Some(3),
            at: None,
        });
        session.messages.push(assistant);

        let projection =
            projection_from_session_slice(&session, &session.messages, 0, 0, "default", 0, false);
        assert_eq!(
            projection.messages[0].at.timestamp_millis() as u64,
            at_ms,
            "the prompt keeps the millisecond instant its writer stamped"
        );
        assert_eq!(
            projection.messages[1].at, projection.messages[0].at,
            "the answer row keeps the same turn clock"
        );
        let call = call_at(&session, 0).expect("the call");
        assert_eq!(
            call.started_at.timestamp_millis() as u64,
            at_ms,
            "a call with no clock of its own reads on the message's instant"
        );
    }

    /// The import is the other half of the projection: the Host's own rows
    /// come back through it, and a row that reported no usage still carries
    /// its instant - in the milliseconds every row's timing uses.
    #[test]
    fn an_imported_row_keeps_its_instant_without_usage() {
        let mut session = Session::new("ws", "imported clock");
        let at_ms = 1_795_428_717_121u64;
        session.messages.push(ChatMessage::user("hello"));
        session.messages[0].timing_mut().start = Some(at_ms);
        let mut assistant = ChatMessage::assistant();
        assistant.text = "hi".to_string();
        assistant.timing_mut().start = Some(at_ms);
        session.messages.push(assistant);

        let projection =
            projection_from_session_slice(&session, &session.messages, 0, 0, "default", 0, false);
        let imported = session_from_projection(&projection, "ws");
        let starts: Vec<Option<u64>> = imported
            .messages
            .iter()
            .map(|message| message.timing().and_then(|timing| timing.start))
            .collect();
        assert_eq!(
            starts,
            vec![Some(at_ms), Some(at_ms)],
            "the instant survives the import, in milliseconds"
        );
        assert!(
            imported.messages[0]
                .meta
                .as_ref()
                .and_then(|m| m.usage.as_ref())
                .is_none(),
            "a row with no usage still carries its instant"
        );
    }

    /// The runtime stamps a turn's clock in milliseconds, the unit every
    /// reader divides by a thousand; its duration is then a plain difference.
    ///
    /// Stamped in seconds, a turn made today read as 1970 in the transcript and
    /// the audit page - which is what a chat driven over ACP showed, because
    /// this path owns its rows while the window's own send path stamped ms.
    #[test]
    fn a_turn_opens_on_a_millisecond_clock() {
        let base = std::env::temp_dir().join(format!("bsh-repo-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mut store = Store::open_at(base.clone());
        let session = Session::new("ws", "clock");
        let id = session.id.clone();
        store.save(&session).expect("the session");
        store.insert(session);
        drop(store);

        let before = crate::runtime::clock::now_ms();
        let mut repo = SessionRepo {
            store: Store::open_at(base.clone()),
            workspace: "ws".to_string(),
            workspace_name: "ws".to_string(),
            trash_dir: base.join("trash"),
        };
        let opening = repo
            .begin_turn(&id, "what time is it", &[])
            .expect("the prompt row");
        let stored = repo.snapshot_of(&id).expect("the chat");
        let prompt = stored
            .messages
            .iter()
            .find(|message| message.text == "what time is it")
            .expect("the prompt row");
        let start = prompt
            .timing()
            .and_then(|timing| timing.start)
            .expect("the row clock");
        assert!(
            start >= before,
            "the clock is the wall clock in milliseconds, was {start}"
        );
        repo.finish_turn(
            &id,
            opening + 1,
            "it is now",
            None,
            "",
            &[crate::model::TurnPart::Content(9)],
            None,
            "model",
            &[],
            &[],
        )
        .expect("the answer row");
        let stored = repo.snapshot_of(&id).expect("the chat");
        let answer = stored
            .messages
            .iter()
            .find(|message| message.text == "it is now")
            .expect("the answer row");
        let ms = answer
            .timing()
            .and_then(|timing| timing.ms)
            .expect("the turn's duration");
        assert!(
            ms < 60_000,
            "the duration is a plain millisecond difference, was {ms}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A call is named by the position the timeline gives it: messages in
    /// stored order, each message's calls in step order.
    #[test]
    fn a_call_is_found_by_its_position_in_the_timeline() {
        let mut session = Session::new("ws", "calls");
        session.messages.push(ChatMessage::user("first"));
        let mut assistant = ChatMessage::assistant();
        for (index, name) in ["read_file", "grep", "bash"].iter().enumerate() {
            assistant.tools.push(ToolEvent {
                name: name.to_string(),
                args: format!("{{\"step\":{index}}}"),
                output: Some("ok".to_string()),
                ms: Some(3),
                at: None,
            });
        }
        session.messages.push(assistant);
        let call = call_at(&session, 1).expect("the second call");
        assert_eq!(call.tool, "grep", "the index counts calls in stored order");
        assert_eq!(call.step, 2, "step is the call's place in its message");
        assert_eq!(call.output.as_deref(), Some("ok"));
        assert!(call_at(&session, 3).is_none(), "past the last call");
    }

    /// A call's full record names the row the timeline drew it under.
    ///
    /// The timeline ships a preview of every call and fetches the opened one
    /// complete. The card is anchored by the preview's parent message; a
    /// record that came back without one was anchored by clock instead, and
    /// on a chat whose rows all carry the session's instant that put the
    /// opened card under the newest turn - the card appeared to jump to the
    /// end of the transcript. The row is the page's global row, not the
    /// window offset, so a paged chat keeps the same id.
    #[test]
    fn a_calls_full_record_keeps_the_parent_the_timeline_drew() {
        let mut session = Session::new("ws", "opened card");
        session.messages.push(ChatMessage::user("first"));
        let mut first = ChatMessage::assistant();
        first.text = "answered".to_string();
        first.tools.push(ToolEvent {
            name: "read_file".to_string(),
            args: "{\"path\":\"a\"}".to_string(),
            output: Some("x".repeat(4)),
            ms: Some(3),
            at: None,
        });
        session.messages.push(first);
        // A window that starts three rows into the chat: the parent must be
        // the global row, or the id names a row the page never drew.
        session.loaded_from = 3;
        let projection = projection_from_session_slice(
            &session,
            &session.messages,
            0,
            session.loaded_from,
            "default",
            0,
            false,
        );
        let preview = &projection.tool_calls[0];
        let full = call_at(&session, 0).expect("the call");
        assert_eq!(
            full.message_id, preview.message_id,
            "the opened record keeps the preview's parent: {:?} against {:?}",
            full.message_id, preview.message_id
        );
        assert_eq!(
            full.step, preview.step,
            "both name the same step inside the row"
        );
    }

    /// A stored turn's injected context projects with the row that opened it,
    /// the producer included, so a terminal can draw what the model was given
    /// without a path into the stored session.
    ///
    /// A timeline page bounds the text the way tool output is bounded: a
    /// persona is a whole document and sits on every turn, and a refresh that
    /// carried it verbatim would be megabytes nobody scrolled to.
    #[test]
    fn a_rows_injections_project_with_their_producer() {
        let mut session = Session::new("ws", "injections");
        let mut opening = ChatMessage::user("go");
        opening.injections.push(crate::model::ContextInjection {
            kind: "context".to_string(),
            source: "runtime-context".to_string(),
            content: "workspace: bos\nbranch: main".to_string(),
        });
        session.messages.push(opening);

        let projection =
            projection_from_session_slice(&session, &session.messages, 0, 0, "default", 0, false);
        let row = &projection.messages[0];
        assert_eq!(
            row.injections.len(),
            1,
            "the turn's one block is on the row"
        );
        assert_eq!(row.injections[0].kind, "context");
        assert_eq!(
            row.injections[0].source, "runtime-context",
            "the producer is the label the transcript leads with"
        );
        assert_eq!(row.injections[0].content, "workspace: bos\nbranch: main");

        let long = "p".repeat(TIMELINE_TOOL_PREVIEW + 40);
        let mut session = Session::new("ws", "long persona");
        let mut opening = ChatMessage::user("go");
        opening.injections.push(crate::model::ContextInjection {
            kind: "persona".to_string(),
            source: "AGENTS.md".to_string(),
            content: long.clone(),
        });
        session.messages.push(opening);
        let page =
            projection_from_session_slice(&session, &session.messages, 0, 0, "default", 0, true);
        let cut = &page.messages[0].injections[0].content;
        assert!(
            cut.chars().count() < long.chars().count(),
            "a timeline page bounds the persona: {} of {} chars",
            cut.chars().count(),
            long.chars().count()
        );
        assert!(
            cut.contains(crate::runtime::contract::TOOL_PREVIEW_MARKER),
            "the cut is marked for the terminal to name: {cut:?}"
        );
    }

    /// The wire form is a fraction of the projection.
    #[test]
    fn the_timeline_payload_is_a_fraction_of_the_projection() {
        let mut session = Session::new("ws", "payload");
        session.messages.push(crate::model::ChatMessage::user("go"));
        let mut assistant = crate::model::ChatMessage::assistant();
        let long = "x".repeat(2_000);
        for _ in 0..2_000 {
            assistant.tools.push(crate::model::ToolEvent {
                name: "grep".to_string(),
                args: long.clone(),
                output: Some(long.clone()),
                ms: Some(3),
                at: None,
            });
        }
        session.messages.push(assistant);
        let projection = projection_from_session(&session, "workspace-write", 0, false);
        let raw = serde_json::to_vec(&projection)
            .expect("the projection encodes")
            .len();
        let view = timeline_view(&projection);
        let wire = serde_json::to_vec(&view)
            .expect("the timeline encodes")
            .len();
        assert!(
            wire * 10 < raw,
            "the timeline is {wire} bytes against {raw} for the projection"
        );
    }

    #[test]
    fn a_timeline_row_carries_only_what_the_row_draws() {
        let mut session = Session::new("ws", "timeline");
        session.messages.push(crate::model::ChatMessage::user("go"));
        let mut assistant = crate::model::ChatMessage::assistant();
        assistant.tools.push(crate::model::ToolEvent {
            name: "grep".to_string(),
            args: "{\"pattern\":\"x\"}".to_string(),
            output: Some("y".repeat(5_000)),
            ms: Some(3),
            at: None,
        });
        assistant.tools.push(crate::model::ToolEvent {
            name: "patch".to_string(),
            args: "x".repeat(5_000),
            output: Some("done".to_string()),
            ms: None,
            at: None,
        });
        session.messages.push(assistant);
        let mut projection = projection_from_session(&session, "workspace-write", 0, false);
        projection.tool_calls[0].status = ToolCallStatus::Failed;
        let view = timeline_view(&projection);
        let failed = &view.tool_calls[0];
        assert!(
            failed.output.as_deref().unwrap_or_default().len() > 100,
            "a failed row keeps its output"
        );
        assert!(
            failed
                .args
                .contains(crate::runtime::contract::TOOL_PREVIEW_MARKER),
            "an omitted argument says it was omitted: {}",
            failed.args
        );
        let patch = &view.tool_calls[1];
        assert!(
            patch.args.len() > 100,
            "a patch row keeps the change it draws"
        );
        assert!(
            patch
                .output
                .as_deref()
                .unwrap_or_default()
                .contains(crate::runtime::contract::TOOL_PREVIEW_MARKER),
            "a completed output is omitted and says so"
        );
    }

    #[test]
    fn a_timeline_preview_cuts_text_and_says_so() {
        let long = "é".repeat(30);
        let cut = preview_text(&long, 10);
        assert_eq!(
            cut.chars().filter(|character| *character == 'é').count(),
            10
        );
        assert!(
            cut.contains(crate::runtime::contract::TOOL_PREVIEW_MARKER),
            "{cut}"
        );
        assert!(cut.ends_with("10 of 30 chars]"), "{cut}");
        assert_eq!(
            preview_text("short", 10),
            "short",
            "a fitting text is whole"
        );
    }

    /// A terminal turn writes the skills it loaded onto the prompt row, so the
    /// window that opens the session later shows what the model received.
    #[test]
    fn finish_turn_records_the_prompt_skills() {
        let base = std::env::temp_dir().join(format!("bsh-repo-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mut store = Store::open_at(base.clone());
        let mut session = Session::new("ws", "skills chat");
        session
            .messages
            .push(crate::model::ChatMessage::user("/ship it"));
        let mut assistant = crate::model::ChatMessage::assistant();
        assistant.tools.push(crate::model::ToolEvent {
            name: "ask_user".to_string(),
            args: r#"{"questions":[{"question":"Ship?","options":["yes","no"]}]}"#.to_string(),
            output: Some("questions presented".to_string()),
            ms: None,
            at: None,
        });
        session.messages.push(assistant);
        store.save(&session).expect("the session");
        store.insert(session.clone());
        let mut repo = SessionRepo {
            store,
            workspace: "ws".to_string(),
            workspace_name: "ws".to_string(),
            trash_dir: base.join("trash"),
        };
        let skills = [crate::model::SkillInvocation {
            name: "ship".to_string(),
            content: "ship it carefully".to_string(),
        }];
        let injections = [crate::model::ContextInjection {
            kind: "context".to_string(),
            content: "AGENTS".to_string(),
            source: "AGENTS.md".to_string(),
        }];
        repo.finish_turn(
            &session.id,
            1,
            "done",
            None,
            "",
            &[],
            None,
            "model",
            &skills,
            &injections,
        )
        .expect("the turn save");
        let saved = repo.snapshot_of(&session.id).expect("the saved session");
        assert_eq!(saved.messages[0].skills, skills);
        assert_eq!(saved.messages[0].injections, injections);
        let question = saved.messages[1]
            .question
            .as_ref()
            .expect("the question row");
        assert_eq!(question.questions[0].question, "Ship?");
    }

    /// The Host's compaction boundary is a global index, not the folded count.
    #[test]
    fn record_compaction_sets_the_global_boundary() {
        let base = std::env::temp_dir().join(format!("bsh-repo-compact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mut store = Store::open_at(base.clone());
        let mut session = Session::new("ws", "compact chat");
        for index in 0..4 {
            session
                .messages
                .push(crate::model::ChatMessage::user(format!("row {index}")));
        }
        store.save(&session).expect("the session");
        store.insert(session.clone());
        let mut repo = SessionRepo {
            store,
            workspace: "ws".to_string(),
            workspace_name: "ws".to_string(),
            trash_dir: base.join("trash"),
        };
        repo.record_compaction(&session.id, 2, "summary");
        let saved = repo.snapshot_of(&session.id).expect("the saved session");
        assert_eq!(saved.compacted, 2);
        assert_eq!(saved.compactions.last().expect("a record").after, 4);
    }

    /// An automatic checkpoint lands with manual=false and its own token count.
    #[test]
    fn record_automatic_compaction_marks_the_checkpoint_automatic() {
        let base = std::env::temp_dir().join(format!("bsh-repo-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mut store = Store::open_at(base.clone());
        let mut session = Session::new("ws", "auto compact");
        for index in 0..4 {
            session
                .messages
                .push(crate::model::ChatMessage::user(format!("row {index}")));
        }
        store.save(&session).expect("the session");
        store.insert(session.clone());
        let mut repo = SessionRepo {
            store,
            workspace: "ws".to_string(),
            workspace_name: "ws".to_string(),
            trash_dir: base.join("trash"),
        };
        repo.record_automatic_compaction(&session.id, 2, 900, "auto summary");
        let saved = repo.snapshot_of(&session.id).expect("the saved session");
        assert_eq!(saved.compacted, 2);
        let record = saved.compactions.last().expect("a record");
        assert!(!record.manual);
        assert_eq!(record.tokens, 900);
        assert_eq!(record.items, 2);
    }

    /// A manual compaction's command row follows the window's lifecycle.
    #[test]
    fn the_compact_command_row_is_started_failed_and_cleared() {
        let base = std::env::temp_dir().join(format!("bsh-repo-cmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mut store = Store::open_at(base.clone());
        let session = Session::new("ws", "compact command");
        store.save(&session).expect("the session");
        store.insert(session.clone());
        let mut repo = SessionRepo {
            store,
            workspace: "ws".to_string(),
            workspace_name: "ws".to_string(),
            trash_dir: base.join("trash"),
        };
        repo.begin_compact_command(&session.id);
        let saved = repo.snapshot_of(&session.id).expect("the session");
        let command = saved.compact_command.as_ref().expect("the command row");
        assert!(command.outcome.is_none());
        repo.fail_compact_command(&session.id, "no history");
        let saved = repo.snapshot_of(&session.id).expect("the session");
        let outcome = saved
            .compact_command
            .as_ref()
            .and_then(|command| command.outcome.as_ref())
            .expect("the failure row");
        assert!(outcome.error);
        repo.clear_compact_command(&session.id);
        let saved = repo.snapshot_of(&session.id).expect("the session");
        assert!(saved.compact_command.is_none());
    }

    /// A goal settlement from a turn is applied only at the fence it started
    /// under, and is then the durable copy the next build reads.
    #[test]
    fn a_turn_settles_its_goal_at_the_fence_it_started_under() {
        let base = std::env::temp_dir().join(format!("bsh-repo-goal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("workspace");
        std::fs::create_dir_all(&root).expect("the workspace");
        let mut store = Store::open_over(
            &[("ws".to_string(), root.display().to_string())],
            base.join("quarantine"),
        );
        let mut session = Session::new("ws", "goal chat");
        let goal = crate::model::Goal::new("finish it", Some(3)).expect("a goal");
        let fence = agent::tools::GoalStore::new(goal.clone())
            .fence()
            .expect("a fence");
        session.goal = Some(goal.clone());
        let id = session.id.clone();
        store.save(&session).expect("the session");
        store.insert(session);

        let mut repo = SessionRepo::open(
            "ws",
            "workspace",
            &root,
            base.join("quarantine"),
            base.join("trash"),
            Vec::new(),
        );
        let mut completed = goal;
        assert!(completed.complete());
        assert!(repo.settle_goal_from_turn(&id, &fence, &completed));
        assert_eq!(
            repo.snapshot_of(&id).expect("the chat").goal.unwrap().state,
            agent::goal::GoalState::Completed
        );
        // A second, stale settlement cannot rewrite the completed goal.
        assert!(!repo.settle_goal_from_turn(&id, &fence, &completed));
    }

    /// A turn into a chat longer than the loaded window lands on its own row.
    ///
    /// `Session.messages` is a WINDOW for a long chat, and `loaded_from` says
    /// where it starts. A Host writing the turn's rows by their global index
    /// (`loaded_from + len`) read past the window, so the answer and every
    /// tool call it made were dropped on the floor while the log still
    /// carried the empty placeholder row.
    #[test]
    fn a_turn_into_a_windowed_chat_writes_its_answer_and_tool_calls() {
        let base = std::env::temp_dir().join(format!("bsh-repo-window-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mut store = Store::open_at(base.clone());
        let mut session = Session::new("ws", "long chat");
        for index in 0..(crate::store::WINDOW + 64) {
            if index % 2 == 0 {
                session
                    .messages
                    .push(crate::model::ChatMessage::user(format!("row {index}")));
            } else {
                let mut answer = crate::model::ChatMessage::assistant();
                answer.text = format!("answer {index}");
                session.messages.push(answer);
            }
        }
        let id = session.id.clone();
        store.save(&session).expect("the session");
        store.insert(session);
        drop(store);

        // The Host's store is opened afresh and reads the tail window, exactly
        // as the next launch does.
        let mut repo = SessionRepo {
            store: Store::open_at(base.clone()),
            workspace: "ws".to_string(),
            workspace_name: "ws".to_string(),
            trash_dir: base.join("trash"),
        };
        let opening = repo
            .begin_turn(&id, "another question", &[])
            .expect("the prompt and its answer row");
        let answer = opening + 1;
        assert!(
            repo.snapshot_of(&id).expect("the chat").loaded_from > 0,
            "the chat is longer than the window"
        );
        repo.note_tool_call(&id, answer, "shell", "{\"command\":\"ls\"}", 0);
        repo.note_tool_result(&id, answer, "shell", "total 0", 5);
        repo.finish_turn(
            &id,
            answer,
            "all done",
            None,
            "",
            &[
                crate::model::TurnPart::Content(8),
                crate::model::TurnPart::Tool(0),
            ],
            None,
            "model",
            &[],
            &[],
        )
        .expect("the answer row is written");

        // Read back the way the window opens it.
        let mut read = Store::open_at(base.clone());
        assert!(read.rehydrate(&id), "the tail window loads");
        let stored = read.session(&id).expect("the chat");
        let answer_row = stored.messages.last().expect("the answer row");
        assert_eq!(answer_row.role, crate::model::Role::Assistant);
        assert_eq!(answer_row.text, "all done");
        assert_eq!(answer_row.tools.len(), 1, "{:?}", answer_row.tools);
        assert_eq!(answer_row.tools[0].output.as_deref(), Some("total 0"));
        assert_eq!(
            answer_row.parts,
            vec![
                crate::model::TurnPart::Content(8),
                crate::model::TurnPart::Tool(0)
            ]
        );
        // The paged trail ("load older") reads the log's tool side file, so a
        // fresh Store - what the window opens with - must see the turn's call
        // there too, or that page draws the turns before it only.
        let pages = read.trajectory_page(&id, 0);
        assert!(
            !pages.0.is_empty(),
            "the fresh store sees the turn's call in the trajectory side file: {pages:?}"
        );
    }

    /// The same turn into a short chat, read back by the window's own Store:
    /// the call is in the tool side file the paged trail pages from.
    #[test]
    fn a_terminal_turn_lands_in_the_trajectory_side_file() {
        let base = std::env::temp_dir().join(format!("bsh-repo-diag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mut store = Store::open_at(base.clone());
        let session = Session::new("ws", "short chat");
        let id = session.id.clone();
        store.save(&session).expect("the session");
        store.insert(session);
        let mut repo = SessionRepo {
            store,
            workspace: "ws".to_string(),
            workspace_name: "ws".to_string(),
            trash_dir: base.join("trash"),
        };
        let opening = repo
            .begin_turn(&id, "list the files", &[])
            .expect("the rows");
        let answer = opening + 1;
        repo.note_tool_call(&id, answer, "shell", "{\"command\":\"ls\"}", 0);
        repo.note_tool_result(&id, answer, "shell", "total 0", 5);
        repo.finish_turn(
            &id,
            answer,
            "all done",
            None,
            "",
            &[
                crate::model::TurnPart::Content(8),
                crate::model::TurnPart::Tool(0),
            ],
            None,
            "model",
            &[],
            &[],
        )
        .expect("the answer row");
        let mut read = Store::open_at(base.clone());
        assert!(read.rehydrate(&id), "the chat loads");
        let (rows, pages) = read.trajectory_page(&id, 0);
        assert!(
            !rows.is_empty() && pages >= 1,
            "the fresh store sees the call: rows={rows:?} pages={pages}"
        );
    }

    /// A row the store wrote without its calls gets the journal's calls back -
    /// and only the ones the journal settled.
    ///
    /// This is the repair a Host runs when it opens: the journal holds every
    /// call of every turn it ever ran, so a row a store wrote without the
    /// trail is not lost data yet.
    #[test]
    fn a_row_written_without_its_calls_is_filled_from_the_journal() {
        let mut session = Session::new("ws", "tool-less row");
        session.messages.push(ChatMessage::user("explain"));
        let mut answer = ChatMessage::assistant();
        answer.text = "the answer".to_string();
        session.messages.push(answer);
        // The journal fold: the answer belongs to an execution that made two
        // calls, one that returned and one that never did.
        let mut journal = projection_from_session(&session, "default", 0, false);
        let execution = crate::runtime::ids::ExecutionId::new();
        journal.messages[1].execution_id = Some(execution);
        let started = Utc::now();
        journal.tool_calls.push(ToolCallView {
            execution_id: Some(execution),
            message_id: None,
            step: 1,
            tool: "shell".to_string(),
            summary: "ls".to_string(),
            args: "{\"command\":\"ls\"}".to_string(),
            status: ToolCallStatus::Completed,
            output: Some("total 0".to_string()),
            duration_ms: Some(5),
            started_at: started,
            finished_at: Some(started),
        });
        journal.tool_calls.push(ToolCallView {
            execution_id: Some(execution),
            message_id: None,
            step: 2,
            tool: "apply_patch".to_string(),
            summary: "patch".to_string(),
            args: "{}".to_string(),
            status: ToolCallStatus::Running,
            output: None,
            duration_ms: None,
            started_at: started,
            finished_at: None,
        });

        assert!(
            backfill_tools(&mut session, &journal),
            "the row had no calls, so the repair wrote"
        );
        let row = &session.messages[1];
        assert_eq!(
            row.tools.len(),
            1,
            "only the call that returned is a trail: {:?}",
            row.tools
        );
        assert_eq!(row.tools[0].name, "shell");
        assert_eq!(row.tools[0].output.as_deref(), Some("total 0"));
        assert!(
            matches!(
                row.parts.as_slice(),
                [TurnPart::Tool(0), TurnPart::Content(_)]
            ),
            "the order names the call the row now stores: {:?}",
            row.parts
        );
        assert_eq!(
            row.parts
                .iter()
                .map(|part| match part {
                    TurnPart::Content(bytes) => *bytes,
                    _ => 0,
                })
                .sum::<usize>(),
            row.text.len(),
            "the content parts still cover the text"
        );
        assert!(
            !backfill_tools(&mut session, &journal),
            "a second pass writes nothing"
        );
        // A transcript the journal disagrees with is left alone rather than
        // paired with the wrong answer.
        journal.messages[1].text = "another answer".to_string();
        session.messages[1].tools.clear();
        session.messages[1].parts.clear();
        assert!(
            !backfill_tools(&mut session, &journal),
            "an unmatched row is not repaired"
        );
    }
}
