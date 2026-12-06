//! Projecting Host facts onto ACP `session/update` notifications.
//!
//! One turn in the Host produces two kinds of observable fact: committed events
//! (tool calls, the plan, the terminal state) and non-durable activity (assistant
//! text and reasoning as it streams). ACP has no equivalent distinction, so both
//! are projected here, once, in one place - the server loop only decides *when*
//! to send what this module returns.
//!
//! The mapping is pure: a [`EventEnvelope`] in, a [`SessionUpdate`] out. That
//! keeps the shape of what an IDE sees testable without a Host, a turn or a
//! socket, which is the same split `runtime::projection` uses for the
//! terminal.
//!
//! One projection goes beyond the standard members: an `ask_user` call is
//! marked under the protocol's `_meta` with the questions it asked and the fact
//! that their answer is the next `session/prompt` (`asked`). The call itself
//! is projected exactly as any other - same kind, same status, same result - so
//! the mark is additive and a client that does not read it loses nothing.

use crate::runtime::contract::{
    CatalogueView, EventEnvelope, EventPayload, MessagePart, MessageRole, ModelReference,
    PlanItemStatus, PlanItemView, ProviderModels, SessionConfig, SessionProjection, SkillView,
    ToolCallStatus, ToolCallView,
};

use super::protocol::v1::{
    AvailableCommand, AvailableCommandInput, ContentChunk, PlanEntry, SessionConfigOption,
    SessionConfigSelectOption, SessionMode, SessionModeState, SessionUpdate, ToolCallContent,
    ToolCallLocation, ask_user, config_option, mode, plan_priority, plan_status, tool_status,
};

/// The longest tool text one update carries.
///
/// A call's arguments and output are capped in the Host's own journal for
/// transport, but they are still lines of a file or a command's whole width; an
/// IDE draws them inline, so the notification carries a preview and the client
/// can ask the Host for the full record. The cap counts characters, not bytes,
/// so it never splits a multi-byte character in half.
pub(crate) const TOOL_PREVIEW_CHARS: usize = 2000;

/// The id one tool call carries for the whole turn.
///
/// `turn` is the turn's own prefix - its execution id - and `step` is the
/// position the Host counted. Both are the Host's, so a `tool_call` and the
/// `tool_call_update` that follows it name the same call without the adapter
/// keeping a table of its own.
pub(crate) fn tool_call_id(turn: &str, step: u64) -> String {
    format!("{turn}:{step}")
}

/// The ACP `kind` of one Host tool.
///
/// ACP has a closed set of kinds, so an unknown tool is `other` rather than a
/// name the client cannot render. The match is on the tool's name because that
/// is what the Host journals; the adapter never sees a tool's implementation.
pub(crate) fn tool_kind(tool: &str) -> &'static str {
    let name = tool.to_ascii_lowercase();
    let has = |needle: &str| name.contains(needle);
    if has("delete") || has("remove") {
        "delete"
    } else if has("move") || has("rename") {
        "move"
    } else if has("edit") || has("write") || has("patch") || has("sed") || has("append") {
        "edit"
    } else if has("read") || has("list_dir") || has("view") || has("open_file") {
        "read"
    } else if has("bash") || has("shell") || has("terminal") || has("exec") || has("run") {
        "execute"
    } else if has("web") || has("fetch") || has("browser") || has("http") {
        "fetch"
    } else if has("grep") || has("glob") || has("search") || has("find") {
        "search"
    } else if has("think") || has("plan") || has("reason") {
        "think"
    } else {
        "other"
    }
}

/// What one `ask_user` call tells a client that speaks only ACP.
struct Asked {
    /// The title the call reads as: its first question, on one line.
    title: String,
    /// The `_meta` value: the questions, their options, and how the answer
    /// comes back.
    meta: serde_json::Value,
}

/// The question one call carries, or `None` for every other call.
///
/// The tool's own result is `{"status":"presented"}` - the reader's answer is
/// their next message, which over ACP is the next `session/prompt` - so a
/// client that is not told what the call is cannot offer the choices and draws
/// one more generic row. The marker says both halves: the questions with their
/// options, read through the same [`crate::model::QuestionBlock`] parser the
/// window and the terminal draw, and the fact that the answer arrives as a new
/// prompt rather than as this call's output.
///
/// Nothing else about the projection changes. The call keeps its `other` kind
/// and its `completed` update, so a client that ignores `_meta` reads exactly
/// the row it read before.
fn asked(tool: &str, args: &str) -> Option<Asked> {
    if tool != "ask_user" {
        return None;
    }
    let block = crate::model::QuestionBlock::from_tool_args(args)?;
    let questions: Vec<serde_json::Value> = block
        .questions
        .iter()
        .map(|item| {
            serde_json::json!({
                "question": item.question,
                "options": item.options,
                "multiSelect": item.multi_select,
            })
        })
        .collect();
    let first = block.questions.first()?;
    let title = format!(
        "Ask: {}",
        preview(
            first
                .question
                .lines()
                .next()
                .unwrap_or(&first.question)
                .trim()
        )
    );
    let mut meta = serde_json::Map::new();
    meta.insert(
        ask_user::META_KEY.to_string(),
        serde_json::json!({
            "questions": questions,
            "answers": ask_user::ANSWERS_NEXT_PROMPT,
        }),
    );
    Some(Asked {
        title,
        meta: serde_json::Value::Object(meta),
    })
}

/// The title one call reads as: its question for an `ask_user` call, and the
/// summary - or the bare tool name - for every other.
fn call_title(tool: &str, summary: &str, question: Option<&Asked>) -> String {
    if let Some(question) = question {
        return question.title.clone();
    }
    if summary.trim().is_empty() {
        format!("{tool} call")
    } else {
        preview(summary)
    }
}

/// The value id one provider-and-model pair carries in the model selector.
///
/// The id is what a client sends back, so it has to carry both halves: a model
/// nickname is unique only inside its provider, and an id that named a bare
/// model would set the wrong pair when two providers ship the same nickname.
pub(crate) fn model_value(reference: &ModelReference) -> String {
    format!("{}/{}", reference.provider, reference.model)
}

/// The pair a selector value id names, or `None` when it names no whole pair.
pub(crate) fn model_pin(value: &str) -> Option<ModelReference> {
    let (provider, model) = value.split_once('/')?;
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    Some(ModelReference {
        provider: provider.to_string(),
        model: model.to_string(),
    })
}

/// The model selector, projected from the Host's own catalogue and one
/// session's configuration.
///
/// The current value is the truth in this order: what the session names, then
/// the model the Host resolves for a session that names none, then the first
/// row of the catalogue - which is the active provider by the catalogue's own
/// contract, and is the row a picker opens on when a Host cannot resolve a
/// default. `None` means the catalogue offers nothing to choose, which is a
/// Host with no configured models rather than a session that may not change one.
pub(crate) fn model_option(
    catalogue: &CatalogueView,
    config: &SessionConfig,
) -> Option<SessionConfigOption> {
    let rows: Vec<ModelReference> = catalogue.providers.iter().flat_map(provider_rows).collect();
    let chosen = config
        .model_ref()
        .map(|(provider, model)| ModelReference { provider, model })
        .or_else(|| catalogue.default_model.clone())
        .or_else(|| rows.first().cloned())?;
    // A session pinned to a pair the catalogue no longer offers keeps its row:
    // a select whose current value is missing from its options is a control
    // that cannot say what it is set to.
    let mut options: Vec<SessionConfigSelectOption> = Vec::with_capacity(rows.len() + 1);
    if !rows.contains(&chosen) {
        options.push(SessionConfigSelectOption {
            value: model_value(&chosen),
            name: chosen.model.clone(),
            description: Some(chosen.provider.clone()),
        });
    }
    options.extend(rows.iter().map(|row| SessionConfigSelectOption {
        value: model_value(row),
        name: row.model.clone(),
        description: Some(row.provider.clone()),
    }));
    Some(SessionConfigOption {
        id: config_option::MODEL.to_string(),
        name: config_option::MODEL_NAME.to_string(),
        description: Some("the model this session's turns run".to_string()),
        category: Some(config_option::MODEL_CATEGORY.to_string()),
        kind: config_option::SELECT_KIND.to_string(),
        current_value: model_value(&chosen),
        options,
    })
}

/// Every pair one provider's models name.
fn provider_rows(provider: &ProviderModels) -> Vec<ModelReference> {
    provider
        .models
        .iter()
        .map(|model| ModelReference {
            provider: provider.provider.clone(),
            model: model.clone(),
        })
        .collect()
}

/// The modes a session may switch between, and the one in force.
///
/// The list is the Host's permission modes rather than a vocabulary of this
/// adapter's: every mode an editor draws is a value a `ConfigureSession` command
/// can carry and the Host validates. A stored mode the Host no longer offers
/// still names its row, because a picker whose current value is missing from its
/// options cannot say what the session is set to.
pub(crate) fn mode_state(config: &SessionConfig) -> SessionModeState {
    let mut available: Vec<SessionMode> = mode::all()
        .iter()
        .map(|id| SessionMode {
            id: id.to_string(),
            name: mode::name(id).to_string(),
            description: Some(mode::description(id).to_string()),
        })
        .collect();
    let current = config.permission.trim();
    let current = if current.is_empty() {
        crate::runtime::contract::DEFAULT_PERMISSION.to_string()
    } else {
        current.to_string()
    };
    if !available.iter().any(|entry| entry.id == current) {
        available.insert(
            0,
            SessionMode {
                id: current.clone(),
                name: current.clone(),
                description: None,
            },
        );
    }
    SessionModeState {
        current_mode_id: current,
        available_modes: available,
    }
}

/// Replay one stored session as the `session/update` stream a client attaches to.
///
/// `session/load` is the one ACP method that answers with history: the client
/// holds no transcript for a session it just adopted, so the agent sends the
/// conversation as the same notifications a live turn would have sent, before it
/// answers the request. The order is the Host's own: a message's `parts` name the
/// thunks, text and tool calls in the sequence they arrived, which is what the
/// desktop transcript paints.
///
/// The projection is the loaded window, so a session longer than one window
/// replays from the oldest row the Host hands over and leaves the rest to a
/// `LoadOlder` query the ACP surface does not expose; a client that wants the
/// whole archive opens it in BSH. Compaction checkpoints are agent-side context
/// and have no ACP counterpart, so they are skipped rather than shown as a
/// message nobody said.
pub(crate) fn replay(projection: &SessionProjection) -> Vec<SessionUpdate> {
    let mut updates = Vec::new();
    let mut replayed: Vec<(usize, usize)> = Vec::new();
    for (index, message) in projection.messages.iter().enumerate() {
        if message.compaction {
            continue;
        }
        match message.role {
            MessageRole::User => {
                if !message.text.trim().is_empty() {
                    updates.push(SessionUpdate::UserMessageChunk {
                        content: ContentChunk::text(message.text.clone()),
                    });
                }
            }
            MessageRole::Assistant => {
                if message.parts.is_empty() {
                    // A row written before the timeline existed: the older
                    // reasoning-then-text order is the one the desktop draws.
                    push_thought(&mut updates, &message.reasoning);
                    push_text(&mut updates, &message.text);
                    for (position, call) in self::calls_of(projection, index).into_iter() {
                        push_call(&mut updates, call);
                        replayed.push((index, position));
                    }
                } else {
                    let mut thought_at = 0;
                    let mut text_at = 0;
                    for part in &message.parts {
                        match *part {
                            MessagePart::Thinking(bytes) => {
                                let (segment, next) =
                                    segment(&message.reasoning, thought_at, bytes);
                                thought_at = next;
                                push_thought(&mut updates, segment);
                            }
                            MessagePart::Content(bytes) => {
                                let (segment, next) = segment(&message.text, text_at, bytes);
                                text_at = next;
                                push_text(&mut updates, segment);
                            }
                            MessagePart::Tool(step) => {
                                // A part names its call by position in the
                                // message, counting from zero; a projected call
                                // carries its step counting from one. Matching
                                // them raw places every call one row early and
                                // drops the first to the tail of the stream.
                                let step = (step as u64).saturating_add(1);
                                if let Some((position, call)) = calls_of(projection, index)
                                    .into_iter()
                                    .find(|(position, call)| {
                                        call.step == step && !replayed.contains(&(index, *position))
                                    })
                                {
                                    push_call(&mut updates, call);
                                    replayed.push((index, position));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    // A call the projection cannot place inside a message - one whose owning row
    // is outside the loaded window - still happened, so it is replayed after the
    // transcript rather than dropped.
    for (position, call) in projection.tool_calls.iter().enumerate() {
        if !replayed.iter().any(|(_, seen)| *seen == position) {
            push_call(&mut updates, call);
        }
    }
    if !projection.plan.is_empty() {
        updates.push(SessionUpdate::Plan {
            entries: plan_entries(&projection.plan),
        });
    }
    updates
}

/// The tool calls one message owns, with their position in the projection.
fn calls_of(projection: &SessionProjection, message: usize) -> Vec<(usize, &ToolCallView)> {
    let id = &projection.messages[message].message_id;
    projection
        .tool_calls
        .iter()
        .enumerate()
        .filter(|(_, call)| call.message_id.as_ref() == Some(id))
        .collect()
}

/// One segment of `text`, cut at `bytes` from `from` and never mid-character.
fn segment(text: &str, from: usize, bytes: usize) -> (&str, usize) {
    if from >= text.len() {
        return ("", from);
    }
    let mut end = (from + bytes).min(text.len());
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    (&text[from..end], end)
}

fn push_thought(updates: &mut Vec<SessionUpdate>, text: &str) {
    if !text.trim().is_empty() {
        updates.push(SessionUpdate::AgentThoughtChunk {
            content: ContentChunk::text(text.to_string()),
        });
    }
}

fn push_text(updates: &mut Vec<SessionUpdate>, text: &str) {
    if !text.trim().is_empty() {
        updates.push(SessionUpdate::AgentMessageChunk {
            content: ContentChunk::text(text.to_string()),
        });
    }
}

/// One stored call as the pair of updates a live turn would have sent: the call
/// itself, then the outcome it settled with.
fn push_call(updates: &mut Vec<SessionUpdate>, call: &ToolCallView) {
    let id = format!("{}:{}", call_started_turn(call), call.step);
    let arguments = serde_json::from_str::<serde_json::Value>(&call.args).ok();
    let question = asked(&call.tool, &call.args);
    updates.push(SessionUpdate::ToolCall {
        tool_call_id: id.clone(),
        title: call_title(&call.tool, &call.summary, question.as_ref()),
        kind: tool_kind(&call.tool).to_string(),
        status: tool_status::IN_PROGRESS.to_string(),
        content: None,
        locations: locations(arguments.as_ref()),
        raw_input: arguments,
        meta: question.map(|question| question.meta),
    });
    let status = match call.status {
        ToolCallStatus::Running => tool_status::IN_PROGRESS,
        ToolCallStatus::Completed => tool_status::COMPLETED,
        ToolCallStatus::Failed => tool_status::FAILED,
    };
    updates.push(SessionUpdate::ToolCallUpdate {
        tool_call_id: id,
        status: Some(status.to_string()),
        content: call
            .output
            .as_deref()
            .filter(|output| !output.trim().is_empty())
            .map(|output| vec![ToolCallContent::text(preview(output))]),
    });
}

/// The argument members a Host tool uses to name the file it works on.
///
/// The names are the tool schemas' own; a call that carries none of them - a
/// `bash` command, a `grep` over a pattern - has no location to publish, and
/// the adapter does not guess one from a command line.
const PATH_ARGUMENTS: [&str; 3] = ["path", "file_path", "filePath"];

/// The files one call's arguments name, in the order they appear.
///
/// The paths travel as the arguments wrote them. Every ACP session this adapter
/// serves works in the Host's workspace root, which is also the `cwd` the client
/// created the session with, so a relative path resolves on the client's side to
/// the same file the Host read.
pub(crate) fn locations(arguments: Option<&serde_json::Value>) -> Vec<ToolCallLocation> {
    let Some(arguments) = arguments.and_then(|arguments| arguments.as_object()) else {
        return Vec::new();
    };
    let mut locations: Vec<ToolCallLocation> = Vec::new();
    for key in PATH_ARGUMENTS {
        let Some(path) = arguments.get(key).and_then(|value| value.as_str()) else {
            continue;
        };
        if path.trim().is_empty()
            || locations
                .iter()
                .any(|seen| seen.path.as_deref() == Some(path))
        {
            continue;
        }
        locations.push(ToolCallLocation {
            path: Some(path.to_string()),
        });
    }
    // One call cannot name more files than a patch's hunks would, and a
    // notification that carried a directory listing's worth of paths would cost
    // more than the follow-along feature is worth.
    locations.truncate(MAX_LOCATIONS);
    locations
}

/// The most file locations one `tool_call` carries.
const MAX_LOCATIONS: usize = 16;

/// The commands a session accepts, from the skills the Host registered.
///
/// This is the Host's catalogue, not a list the adapter keeps: the same rows the
/// desktop's slash palette draws, in the order the Host names them. A workspace
/// with no skills publishes an empty set rather than a set of built-ins this
/// adapter would have to implement itself - the model, mode and permission
/// controls an editor needs are already ACP's own `configOptions` and `modes`.
pub(crate) fn commands(skills: &[SkillView]) -> Vec<AvailableCommand> {
    skills
        .iter()
        .map(|skill| AvailableCommand {
            name: skill.name.clone(),
            description: skill.description.clone(),
            // The gesture is `/name` followed by the reader's own words, which
            // is what the Host's executor reads; v1's single `unstructured`
            // variant is that shape, and the words are the reader's, so no
            // hint is announced.
            input: Some(AvailableCommandInput::Unstructured { hint: None }),
        })
        .collect()
}

/// The turn a stored call belongs to, as its id prefix.
///
/// A live call is named `<execution>:<step>`, and a replayed one has to be named
/// the same way or a client that already saw the call would draw it twice. The
/// execution id is the one the Host recorded; a call stored without one - an
/// old journal - is named by nothing and gets a prefix of its own.
fn call_started_turn(call: &ToolCallView) -> String {
    call.execution_id
        .map(|execution| execution.to_string())
        .unwrap_or_else(|| "stored".to_string())
}

/// The projection of one plan item list.
///
/// A step the model is working on is `high` priority: ACP's priority ranks what
/// the client should draw first, and the step a turn is on is the one worth
/// drawing first.
pub(crate) fn plan_entries(plan: &[PlanItemView]) -> Vec<PlanEntry> {
    plan.iter()
        .map(|item| {
            let status = match item.status {
                PlanItemStatus::Pending => plan_status::PENDING,
                PlanItemStatus::InProgress => plan_status::IN_PROGRESS,
                PlanItemStatus::Completed => plan_status::COMPLETED,
            };
            let priority = if matches!(item.status, PlanItemStatus::InProgress) {
                plan_priority::HIGH
            } else {
                plan_priority::MEDIUM
            };
            PlanEntry {
                content: item.text.clone(),
                priority: priority.to_string(),
                status: status.to_string(),
            }
        })
        .collect()
}

/// Cut `text` to the preview bound on a character boundary.
pub(crate) fn preview(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(TOOL_PREVIEW_CHARS));
    for (taken, character) in text.chars().enumerate() {
        if taken == TOOL_PREVIEW_CHARS {
            out.push('…');
            break;
        }
        out.push(character);
    }
    out
}

/// The update one committed event projects to, when it projects to one.
///
/// `None` is the common answer: most facts - a rename, a pin, a goal change -
/// have no ACP counterpart, and inventing one would show an IDE rows the Host
/// never produced.
pub(crate) fn from_event(envelope: &EventEnvelope, turn: &str) -> Option<SessionUpdate> {
    match &envelope.payload {
        EventPayload::ToolCallStarted {
            step,
            tool,
            summary,
            args,
        } => {
            let question = asked(tool, args);
            Some(SessionUpdate::ToolCall {
                tool_call_id: tool_call_id(turn, *step),
                title: call_title(tool, summary, question.as_ref()),
                kind: tool_kind(tool).to_string(),
                status: tool_status::IN_PROGRESS.to_string(),
                content: None,
                locations: locations(
                    serde_json::from_str::<serde_json::Value>(args)
                        .ok()
                        .as_ref(),
                ),
                raw_input: serde_json::from_str::<serde_json::Value>(args).ok(),
                meta: question.map(|question| question.meta),
            })
        }
        EventPayload::ToolCallFinished {
            step,
            tool: _,
            ok,
            output,
            ..
        } => Some(SessionUpdate::ToolCallUpdate {
            tool_call_id: tool_call_id(turn, *step),
            status: Some(
                if *ok {
                    tool_status::COMPLETED
                } else {
                    tool_status::FAILED
                }
                .to_string(),
            ),
            content: if output.trim().is_empty() {
                None
            } else {
                Some(vec![ToolCallContent::text(preview(output))])
            },
        }),
        EventPayload::PlanUpdated { plan } => Some(SessionUpdate::Plan {
            entries: plan_entries(plan),
        }),
        _ => None,
    }
}

/// The update one piece of live activity projects to.
pub(crate) fn from_activity(
    activity: &crate::runtime::contract::ExecutionActivity,
) -> SessionUpdate {
    match activity {
        crate::runtime::contract::ExecutionActivity::AssistantText { text } => {
            SessionUpdate::AgentMessageChunk {
                content: ContentChunk::text(text.clone()),
            }
        }
        crate::runtime::contract::ExecutionActivity::AssistantReasoning { text } => {
            SessionUpdate::AgentThoughtChunk {
                content: ContentChunk::text(text.clone()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::contract::{ExecutionActivity, MessageView};
    use crate::runtime::ids::{EventId, MessageId, SessionId, WorkspaceId};

    /// One answered turn whose timeline puts a call on either side of its text:
    /// the only shape that shows WHICH call a `Tool` part resolved to, because a
    /// misplaced pair that keeps its order still reads as a plausible stream.
    fn two_calls_around_text() -> SessionProjection {
        let at = chrono::Utc::now();
        let message_id = MessageId::new();
        let call = |step: u64, tool: &str| ToolCallView {
            execution_id: None,
            message_id: Some(message_id),
            step,
            tool: tool.to_string(),
            summary: String::new(),
            args: String::new(),
            status: ToolCallStatus::Completed,
            output: None,
            duration_ms: None,
            started_at: at,
            finished_at: Some(at),
        };
        SessionProjection {
            session_id: SessionId::new(),
            version: 1,
            title: "replay".to_string(),
            created_at: at,
            updated_at: at,
            messages: vec![MessageView {
                message_id,
                role: MessageRole::Assistant,
                text: "the answer".to_string(),
                reasoning: String::new(),
                parts: vec![
                    MessagePart::Tool(0),
                    MessagePart::Content("the answer".len()),
                    MessagePart::Tool(1),
                ],
                at,
                execution_id: None,
                compaction: false,
                usage: None,
                injections: Vec::new(),
                images: Vec::new(),
            }],
            loaded_from: 0,
            tool_offset: 0,
            audit: Default::default(),
            tool_calls: vec![call(1, "read_file"), call(2, "bash")],
            plan: Vec::new(),
            executions: Vec::new(),
            approvals: Vec::new(),
            config: SessionConfig::default(),
            compaction: None,
            goal: None,
            feedback: None,
            trashed: false,
            pinned: false,
            archived: false,
        }
    }

    #[test]
    fn a_timeline_part_replays_the_call_its_position_names() {
        let updates = replay(&two_calls_around_text());
        let stream: Vec<String> = updates
            .iter()
            .filter_map(|update| match update {
                SessionUpdate::ToolCall { tool_call_id, .. } => Some(tool_call_id.clone()),
                SessionUpdate::AgentMessageChunk { .. } => Some("text".to_string()),
                _ => None,
            })
            .collect();
        // A stored call's step counts from one, while a part's position counts
        // from zero: read raw, the first call finds no part and the second one
        // takes the first call's place, so this order is the whole assertion.
        assert_eq!(
            stream,
            vec![
                "stored:1".to_string(),
                "text".to_string(),
                "stored:2".to_string()
            ]
        );
    }

    /// One committed fact with the envelope the Host would give it.
    fn envelope(payload: EventPayload) -> EventEnvelope {
        EventEnvelope {
            event_id: EventId::new(),
            workspace_id: WorkspaceId::new(),
            stream_id: "session".to_string(),
            sequence: 1,
            session_id: None,
            execution_id: None,
            task_id: None,
            causation_id: None,
            correlation_id: None,
            occurred_at: chrono::Utc::now(),
            schema_version: 1,
            payload,
        }
    }

    #[test]
    fn a_started_call_becomes_a_tool_call_update() {
        let event = envelope(EventPayload::ToolCallStarted {
            step: 2,
            tool: "read_file".to_string(),
            summary: "read src/main.rs".to_string(),
            args: r#"{"path":"src/main.rs"}"#.to_string(),
        });
        let update = from_event(&event, "turn-1").expect("a call projects");
        assert_eq!(
            update,
            SessionUpdate::ToolCall {
                tool_call_id: "turn-1:2".to_string(),
                title: "read src/main.rs".to_string(),
                kind: "read".to_string(),
                status: "in_progress".to_string(),
                content: None,
                locations: vec![ToolCallLocation {
                    path: Some("src/main.rs".to_string()),
                }],
                raw_input: Some(serde_json::json!({"path": "src/main.rs"})),
                meta: None,
            }
        );
    }

    #[test]
    fn an_ask_user_call_carries_its_questions_in_meta() {
        let asked = serde_json::json!({
            "questions": [
                {"question": "Which parser?\nThe one in crates or a new one?", "options": ["Hand-written", "Generated"]},
                {"question": "May it drop fields?", "options": ["Yes", "No"], "multi_select": true}
            ]
        })
        .to_string();
        let event = envelope(EventPayload::ToolCallStarted {
            step: 3,
            tool: "ask_user".to_string(),
            summary: String::new(),
            args: asked,
        });
        let update = from_event(&event, "turn-2").expect("a call projects");
        let SessionUpdate::ToolCall {
            tool_call_id,
            title,
            kind,
            status,
            raw_input,
            meta,
            ..
        } = update
        else {
            panic!("a call projects to a tool_call");
        };
        assert_eq!(tool_call_id, "turn-2:3");
        // The row reads as the question, on one line: the tool's own summary is
        // empty because its arguments carry no plain string member.
        assert_eq!(title, "Ask: Which parser?");
        assert_eq!(kind, "other");
        assert_eq!(status, "in_progress");
        assert!(raw_input.is_some());
        assert_eq!(
            meta,
            Some(serde_json::json!({
                "bsh.askUser": {
                    "questions": [
                        {"question": "Which parser?\nThe one in crates or a new one?", "options": ["Hand-written", "Generated"], "multiSelect": false},
                        {"question": "May it drop fields?", "options": ["Yes", "No"], "multiSelect": true}
                    ],
                    "answers": "next_prompt"
                }
            }))
        );
    }

    #[test]
    fn a_replayed_question_carries_the_same_marker() {
        // A session reloaded by another client projects through `push_call`, so
        // the marker has to come from the stored call as well, not only from a
        // live turn's event.
        let at = chrono::Utc::now();
        let call = ToolCallView {
            execution_id: None,
            message_id: None,
            step: 1,
            tool: "ask_user".to_string(),
            summary: String::new(),
            args: serde_json::json!({
                "questions": [{"question": "Ship it?", "options": ["Ship", "Hold"]}]
            })
            .to_string(),
            status: ToolCallStatus::Completed,
            output: Some("{\"status\":\"presented\"}".to_string()),
            duration_ms: None,
            started_at: at,
            finished_at: Some(at),
        };
        let mut updates = Vec::new();
        push_call(&mut updates, &call);
        let SessionUpdate::ToolCall { title, meta, .. } = &updates[0] else {
            panic!("a stored call projects to a tool_call");
        };
        assert_eq!(title, "Ask: Ship it?");
        assert_eq!(
            meta,
            &Some(serde_json::json!({
                "bsh.askUser": {
                    "questions": [{"question": "Ship it?", "options": ["Ship", "Hold"], "multiSelect": false}],
                    "answers": "next_prompt"
                }
            }))
        );
    }

    #[test]
    fn an_ask_user_call_with_unreadable_arguments_stays_an_ordinary_call() {
        let event = envelope(EventPayload::ToolCallStarted {
            step: 1,
            tool: "ask_user".to_string(),
            summary: String::new(),
            args: "{}".to_string(),
        });
        let update = from_event(&event, "t").expect("a call projects");
        let SessionUpdate::ToolCall { title, meta, .. } = update else {
            panic!("a call projects to a tool_call");
        };
        assert_eq!(title, "ask_user call");
        assert_eq!(meta, None);
    }

    #[test]
    fn a_finished_call_names_the_same_id_and_its_outcome() {
        let started = from_event(
            &envelope(EventPayload::ToolCallStarted {
                step: 5,
                tool: "bash".to_string(),
                summary: "run the tests".to_string(),
                args: String::new(),
            }),
            "t",
        )
        .expect("a call projects");
        let finished = from_event(
            &envelope(EventPayload::ToolCallFinished {
                step: 5,
                tool: "bash".to_string(),
                ok: false,
                output: "2 tests failed".to_string(),
                duration_ms: 1200,
            }),
            "t",
        )
        .expect("a result projects");
        let (
            SessionUpdate::ToolCall {
                tool_call_id: first,
                ..
            },
            SessionUpdate::ToolCallUpdate {
                tool_call_id: second,
                status,
                content,
            },
        ) = (&started, &finished)
        else {
            panic!("expected a call and its result");
        };
        assert_eq!(first, second);
        assert_eq!(status.as_deref(), Some("failed"));
        assert_eq!(
            content,
            &Some(vec![ToolCallContent::text("2 tests failed")])
        );
    }

    #[test]
    fn a_plan_event_becomes_a_plan_update() {
        let update = from_event(
            &envelope(EventPayload::PlanUpdated {
                plan: vec![PlanItemView {
                    text: "write the adapter".to_string(),
                    status: PlanItemStatus::InProgress,
                }],
            }),
            "t",
        )
        .expect("a plan projects");
        assert_eq!(
            update,
            SessionUpdate::Plan {
                entries: vec![PlanEntry {
                    content: "write the adapter".to_string(),
                    priority: "high".to_string(),
                    status: "in_progress".to_string(),
                }],
            }
        );
    }

    #[test]
    fn a_fact_with_no_acp_counterpart_projects_to_nothing() {
        let event = envelope(EventPayload::SessionPinChanged {
            pinned: true,
            command_id: crate::runtime::ids::CommandId::new(),
            payload_hash: crate::runtime::ids::PayloadHash::of(&"test"),
        });
        assert!(from_event(&event, "t").is_none());
    }

    #[test]
    fn activity_becomes_text_and_thought_chunks() {
        assert_eq!(
            from_activity(&ExecutionActivity::AssistantText {
                text: "hi".to_string()
            }),
            SessionUpdate::AgentMessageChunk {
                content: ContentChunk::text("hi")
            }
        );
        assert_eq!(
            from_activity(&ExecutionActivity::AssistantReasoning {
                text: "why".to_string()
            }),
            SessionUpdate::AgentThoughtChunk {
                content: ContentChunk::text("why")
            }
        );
    }

    #[test]
    fn a_call_is_named_by_its_turn_and_step() {
        assert_eq!(tool_call_id("e1", 3), "e1:3");
    }

    #[test]
    fn kinds_follow_the_tool_name() {
        assert_eq!(tool_kind("read_file"), "read");
        assert_eq!(tool_kind("list_dir"), "read");
        assert_eq!(tool_kind("edit_file"), "edit");
        assert_eq!(tool_kind("write_file"), "edit");
        assert_eq!(tool_kind("patch"), "edit");
        assert_eq!(tool_kind("bash"), "execute");
        assert_eq!(tool_kind("grep"), "search");
        assert_eq!(tool_kind("web_search"), "fetch");
        assert_eq!(tool_kind("update_plan"), "think");
        assert_eq!(tool_kind("something_unheard_of"), "other");
    }

    #[test]
    fn a_plan_carries_the_status_the_host_projected() {
        let entries = plan_entries(&[
            PlanItemView {
                text: "read".to_string(),
                status: PlanItemStatus::Completed,
            },
            PlanItemView {
                text: "write".to_string(),
                status: PlanItemStatus::InProgress,
            },
            PlanItemView {
                text: "verify".to_string(),
                status: PlanItemStatus::Pending,
            },
        ]);
        assert_eq!(entries[0].status, "completed");
        assert_eq!(entries[0].priority, "medium");
        assert_eq!(entries[1].status, "in_progress");
        assert_eq!(entries[1].priority, "high");
        assert_eq!(entries[2].status, "pending");
    }

    #[test]
    fn a_preview_is_cut_on_a_character_boundary() {
        let long = "é".repeat(TOOL_PREVIEW_CHARS + 10);
        let cut = preview(&long);
        assert_eq!(cut.chars().count(), TOOL_PREVIEW_CHARS + 1);
        assert!(cut.ends_with('…'));
        assert_eq!(preview("short"), "short");
    }

    fn catalogue() -> CatalogueView {
        CatalogueView {
            providers: vec![
                ProviderModels {
                    provider: "deepseek".to_string(),
                    models: vec!["deepseek-flash".to_string(), "deepseek-v4-pro".to_string()],
                },
                ProviderModels {
                    provider: "openai".to_string(),
                    models: vec!["qwen3.8-flash".to_string()],
                },
            ],
            default_model: Some(ModelReference {
                provider: "deepseek".to_string(),
                model: "deepseek-v4-pro".to_string(),
            }),
            ..CatalogueView::default()
        }
    }

    #[test]
    fn the_model_selector_opens_on_the_model_the_host_resolves() {
        // A session that names no model runs the machine default; the selector
        // reports that resolved pair rather than the first row it happens to
        // list, so an editor's "current model" is what the next turn runs.
        let option = model_option(&catalogue(), &SessionConfig::default()).expect("an option");
        assert_eq!(option.id, "model");
        assert_eq!(option.kind, "select");
        assert_eq!(option.category.as_deref(), Some("model"));
        assert_eq!(option.current_value, "deepseek/deepseek-v4-pro");
        let values: Vec<&str> = option
            .options
            .iter()
            .map(|row| row.value.as_str())
            .collect();
        assert_eq!(
            values,
            vec![
                "deepseek/deepseek-flash",
                "deepseek/deepseek-v4-pro",
                "openai/qwen3.8-flash"
            ]
        );
        assert_eq!(option.options[2].description.as_deref(), Some("openai"));
    }

    #[test]
    fn a_sessions_own_model_beats_the_machine_default() {
        let config = SessionConfig {
            provider: Some("openai".to_string()),
            model: Some("qwen3.8-flash".to_string()),
            ..SessionConfig::default()
        };
        let option = model_option(&catalogue(), &config).expect("an option");
        assert_eq!(option.current_value, "openai/qwen3.8-flash");
        assert_eq!(option.options.len(), 3);
    }

    #[test]
    fn a_model_the_catalogue_dropped_stays_a_row_so_the_selector_can_name_it() {
        // A select whose current value is missing from its options is a control
        // that cannot say what it is set to, so the session's own pair keeps a
        // row of its own.
        let config = SessionConfig {
            provider: Some("deepseek".to_string()),
            model: Some("deepseek-v3-legacy".to_string()),
            ..SessionConfig::default()
        };
        let option = model_option(&catalogue(), &config).expect("an option");
        assert_eq!(option.current_value, "deepseek/deepseek-v3-legacy");
        assert_eq!(option.options.len(), 4);
        assert_eq!(option.options[0].value, "deepseek/deepseek-v3-legacy");
    }

    #[test]
    fn a_catalogue_with_no_models_publishes_no_selector() {
        assert!(model_option(&CatalogueView::default(), &SessionConfig::default()).is_none());
    }

    #[test]
    fn a_selector_value_names_a_whole_pair() {
        let pin = model_pin("openai/qwen3.8-flash").expect("a pair");
        assert_eq!(pin.provider, "openai");
        assert_eq!(pin.model, "qwen3.8-flash");
        assert_eq!(model_value(&pin), "openai/qwen3.8-flash");
        // Half a pair is no pair: a bare nickname cannot name a provider.
        assert!(model_pin("qwen3.8-flash").is_none());
        assert!(model_pin("openai/").is_none());
        assert!(model_pin("/qwen3.8-flash").is_none());
    }
}
