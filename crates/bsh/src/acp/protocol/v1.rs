//! ACP v1 wire types used by the Agent role.
//!
//! Only the shapes this adapter actually sends or accepts are modelled: the
//! stable v1 surface from `docs/rfc/acp-shared-runtime.md` §8.3 - every
//! agent-side method the published schema ships ungated (`initialize`,
//! `authenticate`, `logout`, `session/new`, `session/load`, `session/resume`,
//! `session/list`, `session/delete`, `session/close`, `session/set_mode`,
//! `session/set_config_option`, `session/prompt`, `session/cancel`), the
//! `session/update` notifications behind them, modes, the model selector and
//! the client-side `session/request_permission`.
//!
//! What stays absent is what BSH cannot enforce: the client-side `fs/*`,
//! `terminal/*` and `elicitation/*` callbacks (RFC §9.3) and the unstable
//! methods the schema gates behind `unstable_*` features (`session/fork`,
//! `session/status`, `providers/*`, proxy chains). Those are never advertised,
//! and a client that calls one is told `method not found`.
//!
//! Wire names follow the published v1 schema
//! (<https://agentclientprotocol.com/protocol/v1/overview>): JSON-RPC frames in
//! [`super::super::jsonrpc`], camelCase members here, and `sessionUpdate` as the
//! update discriminator.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The ACP version this adapter negotiates.
pub(crate) const PROTOCOL_VERSION: u16 = 1;

/// Method names of the negotiated profile.
pub(crate) mod method {
    /// First request on a connection; negotiates the version.
    pub(crate) const INITIALIZE: &str = "initialize";
    /// Log in through one of the advertised methods. This agent has none.
    pub(crate) const AUTHENTICATE: &str = "authenticate";
    /// Log out of the current account. This agent has none.
    pub(crate) const LOGOUT: &str = "logout";
    /// Create a BSH session behind a new ACP session id.
    pub(crate) const SESSION_NEW: &str = "session/new";
    /// Adopt an existing BSH session and replay its history.
    pub(crate) const SESSION_LOAD: &str = "session/load";
    /// Adopt an existing BSH session without replaying its history.
    pub(crate) const SESSION_RESUME: &str = "session/resume";
    /// List the sessions this workspace holds.
    pub(crate) const SESSION_LIST: &str = "session/list";
    /// Delete one session for good.
    pub(crate) const SESSION_DELETE: &str = "session/delete";
    /// Release one session from this connection.
    pub(crate) const SESSION_CLOSE: &str = "session/close";
    /// Switch one session's mode, i.e. the Host's permission mode.
    pub(crate) const SESSION_SET_MODE: &str = "session/set_mode";
    /// Submit one user turn and stream its progress.
    pub(crate) const SESSION_PROMPT: &str = "session/prompt";
    /// Cancel the active turn (a notification, so it takes no answer).
    pub(crate) const SESSION_CANCEL: &str = "session/cancel";
    /// Set one session configuration option, the model selector among them.
    pub(crate) const SESSION_SET_CONFIG_OPTION: &str = "session/set_config_option";
    /// Notification carrying one [`SessionUpdate`] to the client.
    pub(crate) const SESSION_UPDATE: &str = "session/update";
    /// Request asking the client's user to decide a pending approval.
    pub(crate) const SESSION_REQUEST_PERMISSION: &str = "session/request_permission";
    /// General notification cancelling one outstanding request by its id.
    ///
    /// It is the protocol-wide cancellation, so a client that does not know a
    /// session can still stop the request it is waiting on; `session/cancel`
    /// remains the session-scoped form and both end the same turn.
    pub(crate) const CANCEL_REQUEST: &str = "$/cancel_request";
}

/// The mode vocabulary.
///
/// ACP modes are the one place an editor can switch how much a session may do,
/// and BSH already has exactly that concept: the Host's permission mode, which
/// every tool call is policed against. The ids are the Host's own strings, so a
/// `session/set_mode` is a `ConfigureSession` command with the value the Host
/// validates, and no adapter-private vocabulary sits between the two.
pub(crate) mod mode {
    /// The Host's permission mode strings, in the order a picker draws them.
    pub(crate) fn all() -> [&'static str; 3] {
        crate::runtime::contract::PERMISSION_MODES
    }

    /// The label an editor draws for one mode.
    pub(crate) fn name(id: &str) -> &'static str {
        match id {
            "read-only" => "Read only",
            "workspace-write" => "Workspace write",
            _ => "Full access",
        }
    }

    /// One sentence saying what the mode permits, for the editor's tooltip.
    pub(crate) fn description(id: &str) -> &'static str {
        match id {
            "read-only" => "Turns inspect the workspace and change nothing in it.",
            "workspace-write" => {
                "Turns may write inside the workspace; anything else needs approval."
            }
            _ => "Turns may run anything the Host's policy allows, inside the workspace or out.",
        }
    }
}

/// `stopReason` values this adapter reports.
pub(crate) mod stop_reason {
    /// The turn finished; the assistant message (if any) is already sent.
    pub(crate) const END_TURN: &str = "end_turn";
    /// The turn was cancelled by `session/cancel` or by the Host.
    pub(crate) const CANCELLED: &str = "cancelled";
}

/// `status` values of a tool call update.
pub(crate) mod tool_status {
    /// The call is queued or the tool has not returned yet.
    pub(crate) const IN_PROGRESS: &str = "in_progress";
    /// The call returned a non-error result.
    pub(crate) const COMPLETED: &str = "completed";
    /// The call returned an error result.
    pub(crate) const FAILED: &str = "failed";
}

/// `priority` values of a plan entry, from high to low.
pub(crate) mod plan_priority {
    /// The step the model is working on.
    pub(crate) const HIGH: &str = "high";
    /// A step the plan names without a rank.
    pub(crate) const MEDIUM: &str = "medium";
}

/// `status` values of a plan entry.
pub(crate) mod plan_status {
    /// Not started.
    pub(crate) const PENDING: &str = "pending";
    /// The step in progress.
    pub(crate) const IN_PROGRESS: &str = "in_progress";
    /// Finished.
    pub(crate) const COMPLETED: &str = "completed";
}

/// Permission option kinds; the adapter offers only the once-scoped pair
/// because the Host's approval is bound to one exact action digest.
pub(crate) mod permission_kind {
    /// Allow this one action.
    pub(crate) const ALLOW_ONCE: &str = "allow_once";
    /// Refuse this one action.
    pub(crate) const REJECT_ONCE: &str = "reject_once";
}

/// Option ids the adapter presents and recognises.
pub(crate) mod permission_option {
    /// The user approved the pending action.
    pub(crate) const ALLOW: &str = "allow";
    /// The user refused the pending action.
    pub(crate) const REJECT: &str = "reject";
}

/// The `_meta` member that makes one tool call a question the reader answers.
///
/// ACP has no question kind, and a client that reads only the standard members
/// sees an ordinary `other`-kind tool call. The protocol reserves `_meta` for
/// exactly this kind of extension, so the marker rides there: a client that
/// reads the key draws the options as buttons, and one that does not reads the
/// same call it read before.
pub(crate) mod ask_user {
    /// Key under a `tool_call` update's `_meta`.
    pub(crate) const META_KEY: &str = "bsh.askUser";
    /// The value of the marker's `answers` member: the reader's reply arrives
    /// as the next `session/prompt`, not as this call's result.
    pub(crate) const ANSWERS_NEXT_PROMPT: &str = "next_prompt";
}

/// Configuration options this adapter publishes.
pub(crate) mod config_option {
    /// The model selector: one row per provider-and-model the Host offers.
    pub(crate) const MODEL: &str = "model";
    /// The label the client draws above the selector.
    pub(crate) const MODEL_NAME: &str = "Model";
    /// The select payload's discriminator.
    pub(crate) const SELECT_KIND: &str = "select";
    /// The semantic category a client may use to place the selector in its own
    /// model control instead of a general settings list.
    pub(crate) const MODEL_CATEGORY: &str = "model";
}

/// Who is calling, as the client reports itself.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Implementation {
    /// Programmatic name.
    pub(crate) name: String,
    /// Display title, when the client has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    /// Version string.
    pub(crate) version: String,
}

/// `initialize` params.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeParams {
    /// Version the client intends to speak.
    pub(crate) protocol_version: u16,
    /// Client capabilities; recorded for diagnostics, never trusted for
    /// authorization.
    #[serde(default)]
    pub(crate) client_capabilities: Value,
    /// Client identity, for logs only.
    #[serde(default)]
    pub(crate) client_info: Option<Implementation>,
}

/// Prompt-related capabilities the adapter supports.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PromptCapabilities {
    /// Whether image content blocks are accepted. The Host's turns carry
    /// pictures and police them itself, so an image block becomes one of its
    /// attachments rather than being refused.
    pub(crate) image: bool,
    /// Whether audio blocks are accepted.
    pub(crate) audio: bool,
    /// Whether embedded resource blocks are accepted.
    pub(crate) embedded_context: bool,
}

/// MCP transport capabilities the adapter supports. The Host owns its own MCP
/// configuration, so the ACP peer cannot inject servers.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpCapabilities {
    /// HTTP MCP servers.
    pub(crate) http: bool,
    /// SSE MCP servers.
    pub(crate) sse: bool,
}

/// What the Agent can do after `initialize`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentCapabilities {
    /// Whether `session/load` replays history.
    pub(crate) load_session: bool,
    /// Prompt content the adapter accepts.
    pub(crate) prompt_capabilities: PromptCapabilities,
    /// MCP transports the adapter accepts.
    pub(crate) mcp_capabilities: McpCapabilities,
    /// The session-management methods this adapter answers.
    pub(crate) session_capabilities: SessionCapabilities,
}

/// The session-management methods this adapter answers.
///
/// A capability is advertised by its presence, as the schema defines it: an
/// absent member is a method the client must not call. Every member here is a
/// method `server.rs` dispatches, so the advertisement and the dispatch cannot
/// drift apart without a test failing.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionCapabilities {
    /// `session/list`: the workspace's sessions, read from the Host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) list: Option<Empty>,
    /// `session/delete`: permanent removal of one session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) delete: Option<Empty>,
    /// `session/resume`: adopting an existing session without replay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) resume: Option<Empty>,
    /// `session/close`: releasing a session from this connection.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) close: Option<Empty>,
}

/// A capability object with nothing in it, which is how the schema says
/// "yes": support is the member's presence, not a boolean inside it.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Empty {}

/// Every session-management capability this adapter answers.
impl SessionCapabilities {
    /// The supported set.
    pub(crate) fn all() -> Self {
        Self {
            list: Some(Empty {}),
            delete: Some(Empty {}),
            resume: Some(Empty {}),
            close: Some(Empty {}),
        }
    }
}

/// `initialize` result.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeResult {
    /// The version both sides will speak.
    pub(crate) protocol_version: u16,
    /// What this Agent supports.
    pub(crate) agent_capabilities: AgentCapabilities,
    /// Login methods; empty because a stdio adapter runs as the local user the
    /// Host already authorized.
    pub(crate) auth_methods: Vec<Value>,
    /// This Agent's identity.
    pub(crate) agent_info: Implementation,
}

impl InitializeResult {
    /// The capability profile this adapter answers: every stable v1 method it
    /// can serve through the Host, and nothing it cannot.
    pub(crate) fn current() -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            agent_capabilities: AgentCapabilities {
                load_session: true,
                prompt_capabilities: PromptCapabilities {
                    // The Host takes pictures with a turn and checks them where
                    // it checks the desktop's own paste, so an editor may send
                    // them. Embedded context is the only channel context that
                    // is not a file on disk has - an editor's terminal
                    // selection, a buffer with unsaved edits - and an editor
                    // that is told `false` sends a link the model cannot open
                    // instead, so the turn loses the reader's own selection.
                    image: true,
                    audio: false,
                    embedded_context: true,
                },
                mcp_capabilities: McpCapabilities {
                    http: false,
                    sse: false,
                },
                session_capabilities: SessionCapabilities::all(),
            },
            auth_methods: Vec::new(),
            agent_info: Implementation {
                name: "bsh".to_string(),
                title: Some("BSH".to_string()),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
        }
    }
}

/// `initialize` params, as the CLIENT role sends them.
///
/// The server role inverts the same members: it reads a peer's
/// [`InitializeParams`] and answers with [`InitializeResult`]. A connection
/// between BSH and an external Agent is those two views of one exchange, so the
/// wire names here are the same ones.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClientInitializeParams {
    /// Version the client intends to speak.
    pub(crate) protocol_version: u16,
    /// What this client will answer. Empty in phase 1.
    pub(crate) client_capabilities: ClientCapabilities,
    /// This client's identity, for the agent's log.
    pub(crate) client_info: Implementation,
}

/// What this Client advertises to an external Agent.
///
/// Deliberately empty. ACP v1's optional client capabilities are the filesystem
/// and terminal ones - callbacks the Agent uses to read, write and spawn through
/// the Client. BSH may not advertise them until it can enforce their
/// authorization and sandbox semantics (RFC §9.3), and an adapter that claimed
/// them while refusing every call would be lying about what it can do. The
/// struct exists rather than a `Value::Object` so advertising one later is a
/// field plus its enforcement, not a hand-written JSON blob.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClientCapabilities {}

/// `initialize` result, as the CLIENT role reads it.
///
/// Every optional member is defaulted: an Agent that omits `agentCapabilities`,
/// `agentInfo` or `authMethods` is a valid peer that simply says less, and a
/// client that refused it would be insisting on fields the schema does not
/// require.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClientInitializeResult {
    /// The version both sides will speak.
    pub(crate) protocol_version: u16,
    /// What the Agent says it supports. Recorded, never trusted for
    /// authorization.
    #[serde(default)]
    pub(crate) agent_capabilities: Value,
    /// The Agent's identity, when it offers one.
    #[serde(default)]
    pub(crate) agent_info: Option<Implementation>,
    /// Login methods it offers.
    #[serde(default)]
    pub(crate) auth_methods: Vec<Value>,
}

/// `session/new` params.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionNewParams {
    /// Directory the session works in. Must be the Host's own workspace root.
    pub(crate) cwd: String,
    /// Further directories the client wants the session to reach. Must be
    /// empty: the Host polices one root, and a second one would be a boundary
    /// this adapter cannot enforce, so it is refused by name in `server.rs`
    /// rather than dropped.
    #[serde(default)]
    pub(crate) additional_directories: Vec<String>,
    /// MCP servers the client wants the Agent to use. Must be empty: the Host
    /// owns its MCP configuration, and an ACP-supplied server would be an
    /// untrusted executable configuration (RFC §9.3).
    #[serde(default)]
    pub(crate) mcp_servers: Vec<Value>,
    /// Instructions the client wants appended to the session's system prompt.
    /// Must be absent: the Host owns a turn's prompt, and instructions a client
    /// injected here would be a policy change it cannot see or police.
    #[serde(default)]
    pub(crate) system_prompt: Option<Value>,
}

/// `session/new` result.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionNewResult {
    /// The new session's id: the canonical BSH `SessionId`, carried opaquely.
    pub(crate) session_id: String,
    /// The modes the client may switch between, which are the Host's own
    /// permission modes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) modes: Option<SessionModeState>,
    /// The configuration options the client may change, when this Host has any.
    ///
    /// Absent for a Host whose catalogue carries no models: an empty selector
    /// is a control a reader can open and find nothing in, so the client is
    /// told nothing rather than told nothing is available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) config_options: Option<Vec<SessionConfigOption>>,
}

/// One mode, i.e. one Host permission mode an editor may switch to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionMode {
    /// The id `session/set_mode` names: the Host's own permission string.
    pub(crate) id: String,
    /// The label the client draws.
    pub(crate) name: String,
    /// What the mode permits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
}

/// The mode set and the one in force, as `session/new`, `session/load` and
/// `session/resume` report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionModeState {
    /// The mode the next turn runs under.
    pub(crate) current_mode_id: String,
    /// Every mode the client may switch to.
    pub(crate) available_modes: Vec<SessionMode>,
}

/// `session/load` params.
///
/// `session/load` is `session/new` for a session that already exists: the same
/// working-directory and MCP members, plus the id to adopt.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionLoadParams {
    /// The session to adopt.
    pub(crate) session_id: String,
    /// Directory the session works in. Must be inside the Host's workspace.
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    /// Further directories; must be empty, as in [`SessionNewParams`].
    #[serde(default)]
    pub(crate) additional_directories: Vec<String>,
    /// MCP servers the client wants the Agent to use; must be empty, as in
    /// [`SessionNewParams`].
    #[serde(default)]
    pub(crate) mcp_servers: Vec<Value>,
    /// Instructions for the system prompt; must be absent, as in
    /// [`SessionNewParams`].
    #[serde(default)]
    pub(crate) system_prompt: Option<Value>,
}

/// `session/resume` params.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionResumeParams {
    /// The session to adopt.
    pub(crate) session_id: String,
    /// Directory the session works in. Must be inside the Host's workspace.
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    /// Further directories; must be empty, as in [`SessionNewParams`].
    #[serde(default)]
    pub(crate) additional_directories: Vec<String>,
    /// MCP servers the client wants the Agent to use; must be empty.
    #[serde(default)]
    pub(crate) mcp_servers: Vec<Value>,
    /// Instructions for the system prompt; must be absent, as in
    /// [`SessionNewParams`].
    #[serde(default)]
    pub(crate) system_prompt: Option<Value>,
}

/// The params of every session method that names one session and nothing else.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionIdParams {
    /// The session the request is about.
    pub(crate) session_id: String,
}

/// `session/resume` and `session/load` results: the session's modes and the
/// options its client may change, so an editor that attached to an existing
/// session draws the same controls a new session gets.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionAttachResult {
    /// The modes the client may switch between.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) modes: Option<SessionModeState>,
    /// The configuration options the client may change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) config_options: Option<Vec<SessionConfigOption>>,
}

/// One session a `session/list` answer describes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionInfo {
    /// The session's id, which `session/load` and `session/resume` name.
    pub(crate) session_id: String,
    /// Directory the session works in: the workspace this agent serves.
    pub(crate) cwd: String,
    /// The title a reader recognises.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    /// Last mutation time, RFC 3339.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) updated_at: Option<String>,
    /// The `_meta` bag ACP reserves for a field its schema does not name.
    ///
    /// Archive state is such a field: the Host knows the difference between an
    /// archived session and a deleted one, and v1 has no slot for it, so it
    /// rides here rather than being dropped - a client that groups by it draws
    /// the same two lists the window does.
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub(crate) meta: Option<Value>,
}

impl SessionInfo {
    /// One row of a `session/list` answer.
    pub(crate) fn new(
        session_id: String,
        cwd: String,
        title: String,
        updated_at: String,
        archived: bool,
    ) -> Self {
        Self {
            session_id,
            cwd,
            title: Some(title),
            updated_at: Some(updated_at),
            meta: Some(serde_json::json!({ "archived": archived })),
        }
    }
}

/// `session/list` params.
///
/// Both members are optional: a client that sends `{}` gets the first page of
/// every session, and one that names a `cwd` gets the rows that run there.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionListParams {
    /// The page after this cursor, when the client holds one.
    #[serde(default)]
    pub(crate) cursor: Option<String>,
    /// Only the sessions working in this directory.
    #[serde(default)]
    pub(crate) cwd: Option<String>,
}

/// `session/list` result.
///
/// `nextCursor` is present exactly when a further page exists, and it names the
/// last row this page carried: a token that advances the same list rather than a
/// promise the next call may not keep.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionListResult {
    /// The sessions on this page, newest activity first.
    pub(crate) sessions: Vec<SessionInfo>,
    /// The cursor for the next page, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_cursor: Option<String>,
}

/// `session/set_mode` params.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetSessionModeParams {
    /// Session whose mode changes.
    pub(crate) session_id: String,
    /// The mode to switch to: one of the Host's permission modes.
    pub(crate) mode_id: String,
}

/// One value a select option offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionConfigSelectOption {
    /// The id the client sends back when this row is chosen.
    pub(crate) value: String,
    /// The row's label.
    pub(crate) name: String,
    /// The fact drawn beside the label, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
}

/// One settable session configuration option and its current state.
///
/// The adapter publishes one: the model selector. The `type` member is the
/// payload discriminator the schema requires, and this adapter only ever sends
/// `select`, so the payload is flat rather than an enum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionConfigOption {
    /// The option's id, which `session/set_config_option` names.
    pub(crate) id: String,
    /// The label the client draws.
    pub(crate) name: String,
    /// What the option is for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    /// Where a client may place the control (`model`, `mode`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) category: Option<String>,
    /// The payload's discriminator.
    #[serde(rename = "type")]
    pub(crate) kind: String,
    /// The value in force: one of `options`' ids.
    pub(crate) current_value: String,
    /// Every value the client may choose.
    pub(crate) options: Vec<SessionConfigSelectOption>,
}

/// `session/set_config_option` params.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetSessionConfigOptionParams {
    /// Session whose configuration changes.
    pub(crate) session_id: String,
    /// Which option: [`config_option::MODEL`] is the only one this adapter has.
    pub(crate) config_id: String,
    /// The chosen value.
    pub(crate) value: ConfigOptionValue,
}

/// The value of a configuration-option change.
///
/// The schema names the shape with a `type` discriminator and puts the value in
/// a member beside it; clients in the wild also send the bare id, so both forms
/// parse. A boolean toggle is not modelled because this adapter publishes none.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum ConfigOptionValue {
    /// The bare value id.
    Id(String),
    /// The object form: `{ "type": "select", "value": "<id>" }`.
    Setting {
        /// The value id.
        value: String,
    },
}

impl ConfigOptionValue {
    /// The value id either form carries.
    pub(crate) fn id(&self) -> &str {
        match self {
            Self::Id(id) => id,
            Self::Setting { value } => value,
        }
    }
}

/// `session/set_config_option` result: the options and their new state.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetSessionConfigOptionResult {
    /// The full set of options, with the change applied.
    pub(crate) config_options: Vec<SessionConfigOption>,
}

/// One prompt content block, as far as this adapter inspects it.
///
/// The v1 schema sets the floor: every agent MUST take text and `resource_link`
/// blocks in a prompt, and MUST take `image` blocks when it advertises
/// `promptCapabilities.image`. This adapter does all three - text and links
/// become the turn's words, an image becomes one of the Host's attachments -
/// and takes `resource` (embedded) blocks too, because that is the only channel
/// an editor has for context that is not a file on disk: Zed sends every file
/// and selection an `@`-mention names inline once the agent advertises
/// `promptCapabilities.embeddedContext`. Only `audio` is refused by name in
/// [`super::super::server`], because the Host has no channel for it and a
/// silently dropped block is worse than a named refusal.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PromptContentBlock {
    /// Block discriminator (`text`, `image`, `audio`, `resource`, ...).
    #[serde(rename = "type")]
    pub(crate) kind: String,
    /// The text, for `type: "text"`.
    #[serde(default)]
    pub(crate) text: Option<String>,
    /// The picture's base64 payload, for `type: "image"`.
    #[serde(default)]
    pub(crate) data: Option<String>,
    /// The picture's MIME type, for `type: "image"`.
    #[serde(default)]
    pub(crate) mime_type: Option<String>,
    /// Where a resource lives: an `image` block's address, or a
    /// `resource_link`'s target.
    #[serde(default)]
    pub(crate) uri: Option<String>,
    /// A `resource_link`'s name, which the reader saw the client draw.
    #[serde(default)]
    pub(crate) name: Option<String>,
    /// A `resource_link`'s title, when the client has one to give.
    #[serde(default)]
    pub(crate) title: Option<String>,
    /// The file itself, for `type: "resource"`: an editor that was told the
    /// agent takes embedded context sends the content inline instead of a
    /// link, so the turn carries what the reader actually selected.
    #[serde(default)]
    pub(crate) resource: Option<EmbeddedResource>,
}

/// One embedded resource, as the v1 schema defines it: a URI, the MIME type
/// when the client knows it, and either text or base64 bytes - never both.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EmbeddedResource {
    /// Where the content came from: a `file://` path for a file, or the
    /// editor's own scheme for context that lives only in its process.
    #[serde(default)]
    pub(crate) uri: String,
    /// The content's MIME type, when the client has one to give.
    #[serde(default)]
    pub(crate) mime_type: Option<String>,
    /// The content, for a text resource.
    #[serde(default)]
    pub(crate) text: Option<String>,
    /// The content, base64, for a binary resource.
    #[serde(default)]
    pub(crate) blob: Option<String>,
}

/// `session/prompt` params.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionPromptParams {
    /// Session the turn belongs to.
    pub(crate) session_id: String,
    /// The user's content.
    #[serde(default)]
    pub(crate) prompt: Vec<PromptContentBlock>,
}

/// `session/prompt` result.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PromptResult {
    /// Why the turn ended.
    pub(crate) stop_reason: String,
}

impl PromptResult {
    /// A result for one terminal reason.
    pub(crate) fn new(stop_reason: &'static str) -> Self {
        Self {
            stop_reason: stop_reason.to_string(),
        }
    }
}

/// `session/cancel` params.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionCancelParams {
    /// Session whose active turn is cancelled.
    pub(crate) session_id: String,
}

/// `$/cancel_request` params.
///
/// The protocol-wide cancellation: the id is the one the cancelled request was
/// sent with, in whichever form the client chose (`Id` is untagged, so a number
/// and a string both parse into the same key the request table uses).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CancelRequestParams {
    /// The request to cancel.
    pub(crate) request_id: super::super::jsonrpc::Id,
}

/// A text content block, the only kind this adapter sends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ContentChunk {
    /// Plain text.
    Text {
        /// The text itself.
        text: String,
    },
}

impl ContentChunk {
    /// A text chunk.
    pub(crate) fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

/// A place a tool call touched.
///
/// `path` is optional in the schema, and this adapter fills it only from a path
/// the call itself declared, so an editor that jumps to the location gets an
/// honest hint rather than a guess about which file a command touched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolCallLocation {
    /// The file or directory the call named.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) path: Option<String>,
}

/// One command a session accepts, as the client lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AvailableCommand {
    /// The name the reader picks and the client sends, without the slash.
    pub(crate) name: String,
    /// What the command does.
    pub(crate) description: String,
    /// How the argument is shaped, when the command takes one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) input: Option<AvailableCommandInput>,
}

/// The argument model of an [`AvailableCommand`].
///
/// ACP v1 defines one variant, `unstructured`: the client lets the reader type
/// words and the agent parses them. That is exactly how a Host skill is invoked,
/// with the `/name` gesture and the reader's own words around it, so a skill is
/// announced with this shape and no `hint`, because the words are the reader's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum AvailableCommandInput {
    /// Free-form words the agent parses.
    Unstructured {
        /// What the reader should type, when the command prescribes it.
        #[serde(skip_serializing_if = "Option::is_none")]
        hint: Option<String>,
    },
}

/// One piece of content attached to a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ToolCallContent {
    /// A content block the client renders inline.
    Content {
        /// The block.
        content: ContentChunk,
    },
}

impl ToolCallContent {
    /// A text block for a tool result or argument preview.
    pub(crate) fn text(text: impl Into<String>) -> Self {
        Self::Content {
            content: ContentChunk::text(text),
        }
    }
}

/// One plan row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlanEntry {
    /// What the step is.
    pub(crate) content: String,
    /// How the plan ranks it.
    pub(crate) priority: String,
    /// Where it stands.
    pub(crate) status: String,
}

/// One update to the client's view of a session.
// A projected call carries four strings, two optionals and the payload it was
// called with; boxing it to even out the variants would cost an allocation per
// tool call of a turn and buy a smaller enum no one keeps.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "sessionUpdate", rename_all = "snake_case")]
pub(crate) enum SessionUpdate {
    /// A chunk of the reader's own message, replayed by `session/load`.
    UserMessageChunk {
        /// The next piece of the user's text.
        content: ContentChunk,
    },
    /// More assistant text arrived.
    AgentMessageChunk {
        /// The next piece of the answer.
        content: ContentChunk,
    },
    /// More reasoning arrived.
    AgentThoughtChunk {
        /// The next piece of the trace.
        content: ContentChunk,
    },
    /// The model asked for one tool call.
    ToolCall {
        /// Stable id of the call within its turn.
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        /// One-line title.
        title: String,
        /// Call kind (`read`, `edit`, `execute`, `search`, `other`, ...).
        kind: String,
        /// Where the call stands.
        status: String,
        /// Content attached to the call.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Vec<ToolCallContent>>,
        /// Where the call touched the workspace.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        locations: Vec<ToolCallLocation>,
        /// The model's arguments.
        #[serde(rename = "rawInput", skip_serializing_if = "Option::is_none")]
        raw_input: Option<Value>,
        /// Adapter-to-client metadata, under the protocol's reserved `_meta`
        /// key.
        ///
        /// Only a marker BSH defines rides here - today the one that makes an
        /// `ask_user` call a question (`ask_user`) - so a client that does not
        /// read it sees exactly the call it saw before, and a client that does
        /// reads the same standard members plus one extension.
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Value>,
    },
    /// A known call advanced.
    ToolCallUpdate {
        /// Id of the call.
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        /// Where it stands now.
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        /// Content the call produced.
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Vec<ToolCallContent>>,
    },
    /// The model replaced its working plan.
    Plan {
        /// The whole plan.
        entries: Vec<PlanEntry>,
    },
    /// The commands the session accepts changed.
    AvailableCommandsUpdate {
        /// The whole set, in the order the client lists it.
        #[serde(rename = "availableCommands")]
        available_commands: Vec<AvailableCommand>,
    },
    /// The session's configuration options changed.
    ConfigOptionUpdate {
        /// The full set of options and their current values.
        #[serde(rename = "configOptions")]
        config_options: Vec<SessionConfigOption>,
    },
    /// The session's mode changed.
    CurrentModeUpdate {
        /// The mode the session now runs under.
        #[serde(rename = "currentModeId")]
        current_mode_id: String,
    },
    /// The session's title, or its last mutation time, changed.
    ///
    /// Only `title` is ever carried: the Host journals a rename, and a
    /// timestamp it already stamps on every event would be this adapter
    /// inventing a second clock.
    SessionInfoUpdate {
        /// The new title, when a rename is what changed.
        #[serde(skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
}

/// The `session/update` notification params for one update.
pub(crate) fn session_update_params(session_id: &str, update: &SessionUpdate) -> Value {
    serde_json::json!({
        "sessionId": session_id,
        "update": update,
    })
}

/// One permission choice presented to the client's user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PermissionOption {
    /// Id the client sends back in its outcome.
    pub(crate) option_id: String,
    /// Label the client shows.
    pub(crate) name: String,
    /// Option kind (`allow_once`, `reject_once`).
    pub(crate) kind: String,
}

impl PermissionOption {
    /// The pair the adapter offers: one-shot approval or refusal, because the
    /// Host's approval is digest-bound to this exact action.
    pub(crate) fn once_pair() -> Vec<Self> {
        vec![
            Self {
                option_id: permission_option::ALLOW.to_string(),
                name: "Allow once".to_string(),
                kind: permission_kind::ALLOW_ONCE.to_string(),
            },
            Self {
                option_id: permission_option::REJECT.to_string(),
                name: "Reject".to_string(),
                kind: permission_kind::REJECT_ONCE.to_string(),
            },
        ]
    }
}

/// The tool call a permission request is about.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PermissionToolCall {
    /// Stable id, derived from the Host's approval id.
    pub(crate) tool_call_id: String,
    /// Human-readable action summary.
    pub(crate) title: String,
    /// Call kind.
    pub(crate) kind: String,
    /// Always `pending` when the request is sent.
    pub(crate) status: String,
    /// The exact action, scope, risk and requesting agent.
    pub(crate) raw_input: Value,
}

/// `session/request_permission` params.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PermissionRequestParams {
    /// Session whose turn asked.
    pub(crate) session_id: String,
    /// The action waiting for a decision.
    pub(crate) tool_call: PermissionToolCall,
    /// The choices the client presents.
    pub(crate) options: Vec<PermissionOption>,
}

/// How the client's user answered a permission request.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum PermissionOutcome {
    /// The user picked an option.
    Selected {
        /// The chosen option id.
        #[serde(rename = "optionId")]
        option_id: String,
    },
    /// The user dismissed the request.
    Cancelled,
}

/// `session/request_permission` result.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PermissionResponse {
    /// What the user decided.
    pub(crate) outcome: PermissionOutcome,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_result_matches_the_v1_shape() {
        let result = serde_json::to_value(InitializeResult::current()).expect("serialize");
        assert_eq!(result["protocolVersion"], 1);
        assert_eq!(result["agentCapabilities"]["loadSession"], true);
        assert_eq!(
            result["agentCapabilities"]["promptCapabilities"]["image"],
            true
        );
        assert_eq!(
            result["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            true
        );
        assert_eq!(
            result["agentCapabilities"]["mcpCapabilities"]["http"],
            false
        );
        // A session capability is advertised by its presence, which is an
        // empty object rather than `true`.
        assert_eq!(
            result["agentCapabilities"]["sessionCapabilities"]["list"],
            serde_json::json!({})
        );
        assert_eq!(
            result["agentCapabilities"]["sessionCapabilities"]["delete"],
            serde_json::json!({})
        );
        assert_eq!(
            result["agentCapabilities"]["sessionCapabilities"]["resume"],
            serde_json::json!({})
        );
        assert_eq!(
            result["agentCapabilities"]["sessionCapabilities"]["close"],
            serde_json::json!({})
        );
        assert_eq!(result["authMethods"], serde_json::json!([]));
        assert_eq!(result["agentInfo"]["name"], "bsh");
    }

    #[test]
    fn a_session_reports_the_host_permission_modes_as_its_modes() {
        let state = SessionModeState {
            current_mode_id: "workspace-write".to_string(),
            available_modes: mode::all()
                .iter()
                .map(|id| SessionMode {
                    id: id.to_string(),
                    name: mode::name(id).to_string(),
                    description: Some(mode::description(id).to_string()),
                })
                .collect(),
        };
        assert_eq!(
            serde_json::to_value(&state).expect("serialize"),
            serde_json::json!({
                "currentModeId": "workspace-write",
                "availableModes": [
                    {
                        "id": "read-only",
                        "name": "Read only",
                        "description": "Turns inspect the workspace and change nothing in it."
                    },
                    {
                        "id": "workspace-write",
                        "name": "Workspace write",
                        "description": "Turns may write inside the workspace; anything else needs approval."
                    },
                    {
                        "id": "danger-full-access",
                        "name": "Full access",
                        "description": "Turns may run anything the Host's policy allows, inside the workspace or out."
                    }
                ]
            })
        );
    }

    #[test]
    fn the_mode_ids_are_the_host_permission_modes() {
        // The adapter invents no vocabulary of its own: what `session/set_mode`
        // accepts is what a `ConfigureSession` command carries.
        assert_eq!(mode::all(), crate::runtime::contract::PERMISSION_MODES);
    }

    #[test]
    fn session_new_parses_cwd_and_mcp_servers() {
        let params: SessionNewParams = serde_json::from_value(serde_json::json!({
            "cwd": "/tmp/project",
            "mcpServers": []
        }))
        .expect("parse");
        assert_eq!(params.cwd, "/tmp/project");
        assert!(params.mcp_servers.is_empty());
    }

    #[test]
    fn a_prompt_block_names_its_kind() {
        let params: SessionPromptParams = serde_json::from_value(serde_json::json!({
            "sessionId": "abc",
            "prompt": [
                {"type": "text", "text": "hello"},
                {"type": "image", "data": "AAAA", "mimeType": "image/png"}
            ]
        }))
        .expect("parse");
        assert_eq!(params.prompt[0].kind, "text");
        assert_eq!(params.prompt[0].text.as_deref(), Some("hello"));
        assert_eq!(params.prompt[1].kind, "image");
        assert!(params.prompt[1].text.is_none());
        assert_eq!(params.prompt[1].data.as_deref(), Some("AAAA"));
        assert_eq!(params.prompt[1].mime_type.as_deref(), Some("image/png"));
    }

    #[test]
    fn updates_serialize_with_the_session_update_discriminator() {
        let chunk = SessionUpdate::AgentMessageChunk {
            content: ContentChunk::text("hi"),
        };
        assert_eq!(
            serde_json::to_value(&chunk).expect("serialize"),
            serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "hi"}
            })
        );

        let call = SessionUpdate::ToolCall {
            tool_call_id: "e-1".to_string(),
            title: "read src/main.rs".to_string(),
            kind: "read".to_string(),
            status: tool_status::IN_PROGRESS.to_string(),
            content: Some(vec![ToolCallContent::text("{\"path\":\"src/main.rs\"}")]),
            locations: vec![ToolCallLocation {
                path: Some("src/main.rs".to_string()),
            }],
            raw_input: Some(serde_json::json!({"path": "src/main.rs"})),
            meta: None,
        };
        let value = serde_json::to_value(&call).expect("serialize");
        assert_eq!(value["sessionUpdate"], "tool_call");
        assert_eq!(value["toolCallId"], "e-1");
        assert_eq!(value["rawInput"]["path"], "src/main.rs");
        assert_eq!(value["locations"][0]["path"], "src/main.rs");
        // A call with nothing to say to a client that reads `_meta` sends no
        // `_meta` member at all, so the standard members stay exactly as the
        // schema draws them.
        assert!(value.get("_meta").is_none(), "{value}");

        let plan = SessionUpdate::Plan {
            entries: vec![PlanEntry {
                content: "write the adapter".to_string(),
                priority: plan_priority::HIGH.to_string(),
                status: plan_status::IN_PROGRESS.to_string(),
            }],
        };
        let value = serde_json::to_value(&plan).expect("serialize");
        assert_eq!(value["sessionUpdate"], "plan");
        assert_eq!(value["entries"][0]["priority"], "high");
    }

    #[test]
    fn a_question_serializes_under_the_reserved_meta_key() {
        // The marker is BSH's own extension on a standard update: one `_meta`
        // member, and the standard members unchanged around it.
        let call = SessionUpdate::ToolCall {
            tool_call_id: "e-2".to_string(),
            title: "Ask: Ship it?".to_string(),
            kind: "other".to_string(),
            status: tool_status::IN_PROGRESS.to_string(),
            content: None,
            locations: Vec::new(),
            raw_input: Some(serde_json::json!({
                "questions": [{"question": "Ship it?", "options": ["Ship", "Hold"]}]
            })),
            meta: Some(serde_json::json!({
                "bsh.askUser": {
                    "questions": [{
                        "question": "Ship it?",
                        "options": ["Ship", "Hold"],
                        "multiSelect": false
                    }],
                    "answers": ask_user::ANSWERS_NEXT_PROMPT,
                }
            })),
        };
        let value = serde_json::to_value(&call).expect("serialize");
        assert_eq!(ask_user::META_KEY, "bsh.askUser");
        assert_eq!(value["sessionUpdate"], "tool_call");
        assert_eq!(value["kind"], "other");
        assert_eq!(value["_meta"]["bsh.askUser"]["answers"], "next_prompt");
        assert_eq!(
            value["_meta"]["bsh.askUser"]["questions"][0]["options"][1],
            "Hold"
        );
    }

    #[test]
    fn the_model_selector_serializes_with_the_type_discriminator() {
        let option = SessionConfigOption {
            id: config_option::MODEL.to_string(),
            name: config_option::MODEL_NAME.to_string(),
            description: None,
            category: Some(config_option::MODEL_CATEGORY.to_string()),
            kind: config_option::SELECT_KIND.to_string(),
            current_value: "deepseek/deepseek-v4-pro".to_string(),
            options: vec![SessionConfigSelectOption {
                value: "deepseek/deepseek-v4-pro".to_string(),
                name: "deepseek-v4-pro".to_string(),
                description: Some("deepseek".to_string()),
            }],
        };
        assert_eq!(
            serde_json::to_value(&option).expect("serialize"),
            serde_json::json!({
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "deepseek/deepseek-v4-pro",
                "options": [{
                    "value": "deepseek/deepseek-v4-pro",
                    "name": "deepseek-v4-pro",
                    "description": "deepseek"
                }]
            })
        );

        // The update and the result carry the option list under the same name.
        let update = SessionUpdate::ConfigOptionUpdate {
            config_options: vec![option.clone()],
        };
        let value = serde_json::to_value(&update).expect("serialize");
        assert_eq!(value["sessionUpdate"], "config_option_update");
        assert_eq!(value["configOptions"][0]["id"], "model");
        let result = SetSessionConfigOptionResult {
            config_options: vec![option],
        };
        let value = serde_json::to_value(&result).expect("serialize");
        assert_eq!(
            value["configOptions"][0]["currentValue"],
            "deepseek/deepseek-v4-pro"
        );
    }

    #[test]
    fn a_new_session_omits_config_options_it_has_none_of() {
        let result = SessionNewResult {
            session_id: "s-1".to_string(),
            modes: None,
            config_options: None,
        };
        assert_eq!(
            serde_json::to_value(result).expect("serialize"),
            serde_json::json!({ "sessionId": "s-1" })
        );
    }

    #[test]
    fn a_session_list_answer_carries_ids_titles_and_work_directories() {
        let row = SessionInfo::new(
            "s-1".to_string(),
            "/tmp/project".to_string(),
            "a chat".to_string(),
            "2026-12-05T00:00:00Z".to_string(),
            true,
        );
        let result = SessionListResult {
            sessions: vec![row.clone()],
            next_cursor: None,
        };
        assert_eq!(
            serde_json::to_value(result).expect("serialize"),
            serde_json::json!({
                "sessions": [{
                    "sessionId": "s-1",
                    "cwd": "/tmp/project",
                    "title": "a chat",
                    "updatedAt": "2026-12-05T00:00:00Z",
                    "_meta": { "archived": true }
                }]
            }),
            "a list answer promises no cursor it cannot advance"
        );

        // Archive state has no v1 member, so it rides in `_meta` instead of
        // being dropped on the floor.
        assert_eq!(
            serde_json::to_value(&row).expect("serialize")["_meta"]["archived"],
            true
        );

        // A page that has a successor names it; the member is absent otherwise.
        let paged = SessionListResult {
            sessions: vec![row],
            next_cursor: Some("s-1".to_string()),
        };
        assert_eq!(
            serde_json::to_value(paged).expect("serialize")["nextCursor"],
            "s-1"
        );
    }

    #[test]
    fn a_session_list_parses_a_cursor_and_a_directory() {
        let empty: SessionListParams =
            serde_json::from_value(serde_json::json!({})).expect("parse");
        assert!(empty.cursor.is_none() && empty.cwd.is_none());
        let named: SessionListParams = serde_json::from_value(serde_json::json!({
            "cursor": "s-9",
            "cwd": "/tmp/project"
        }))
        .expect("parse");
        assert_eq!(named.cursor.as_deref(), Some("s-9"));
        assert_eq!(named.cwd.as_deref(), Some("/tmp/project"));
    }

    #[test]
    fn a_command_list_serializes_as_the_client_reads_it() {
        let update = SessionUpdate::AvailableCommandsUpdate {
            available_commands: vec![AvailableCommand {
                name: "review".to_string(),
                description: "Review the change".to_string(),
                input: Some(AvailableCommandInput::Unstructured { hint: None }),
            }],
        };
        assert_eq!(
            serde_json::to_value(&update).expect("serialize"),
            serde_json::json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": [{
                    "name": "review",
                    "description": "Review the change",
                    "input": { "type": "unstructured" }
                }]
            })
        );
    }

    #[test]
    fn a_mode_change_and_a_rename_serialize_with_their_own_names() {
        let mode = SessionUpdate::CurrentModeUpdate {
            current_mode_id: "read-only".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&mode).expect("serialize"),
            serde_json::json!({
                "sessionUpdate": "current_mode_update",
                "currentModeId": "read-only"
            })
        );
        let renamed = SessionUpdate::SessionInfoUpdate {
            title: Some("a better title".to_string()),
        };
        assert_eq!(
            serde_json::to_value(&renamed).expect("serialize"),
            serde_json::json!({
                "sessionUpdate": "session_info_update",
                "title": "a better title"
            })
        );
        let replay = SessionUpdate::UserMessageChunk {
            content: ContentChunk::text("what the reader asked"),
        };
        assert_eq!(
            serde_json::to_value(&replay).expect("serialize"),
            serde_json::json!({
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": "what the reader asked"}
            })
        );
    }

    #[test]
    fn a_load_and_a_resume_name_their_session() {
        let load: SessionLoadParams = serde_json::from_value(serde_json::json!({
            "sessionId": "s-1",
            "cwd": "/tmp/project",
            "mcpServers": []
        }))
        .expect("parse");
        assert_eq!(load.session_id, "s-1");
        assert_eq!(load.cwd.as_deref(), Some("/tmp/project"));
        assert!(load.mcp_servers.is_empty());

        // A client that names no cwd still names a session: the adapter serves
        // one workspace, so the member is optional on the wire.
        let resume: SessionResumeParams = serde_json::from_value(serde_json::json!({
            "sessionId": "s-1"
        }))
        .expect("parse");
        assert_eq!(resume.session_id, "s-1");
        assert!(resume.cwd.is_none());

        let mode: SetSessionModeParams = serde_json::from_value(serde_json::json!({
            "sessionId": "s-1",
            "modeId": "read-only"
        }))
        .expect("parse");
        assert_eq!(mode.mode_id, "read-only");
    }

    #[test]
    fn a_config_option_change_parses_both_value_forms() {
        let bare: SetSessionConfigOptionParams = serde_json::from_value(serde_json::json!({
            "sessionId": "s-1",
            "configId": "model",
            "value": "openai/qwen3.8-flash"
        }))
        .expect("parse");
        assert_eq!(bare.config_id, "model");
        assert_eq!(bare.value.id(), "openai/qwen3.8-flash");

        let typed: SetSessionConfigOptionParams = serde_json::from_value(serde_json::json!({
            "sessionId": "s-1",
            "configId": "model",
            "value": {"type": "select", "value": "openai/qwen3.8-flash"}
        }))
        .expect("parse");
        assert_eq!(typed.value.id(), "openai/qwen3.8-flash");
    }

    #[test]
    fn a_permission_response_parses_both_outcomes() {
        let selected: PermissionResponse = serde_json::from_value(serde_json::json!({
            "outcome": {"outcome": "selected", "optionId": "allow"}
        }))
        .expect("parse");
        assert!(matches!(
            selected.outcome,
            PermissionOutcome::Selected { ref option_id } if option_id == "allow"
        ));

        let cancelled: PermissionResponse = serde_json::from_value(serde_json::json!({
            "outcome": {"outcome": "cancelled"}
        }))
        .expect("parse");
        assert!(matches!(cancelled.outcome, PermissionOutcome::Cancelled));
    }
}
