//! Transport-neutral Application Contract.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::ids::{
    ActionDigest, ApprovalId, ClientInstanceId, CommandId, EventId, ExecutionId, HostInstanceId,
    MessageId, OperationId, PayloadHash, SessionId, TaskId, WorkspaceId,
};

/// Protocol version negotiated on every connection.
pub const PROTOCOL_VERSION: u16 = 4;

/// The most images one user turn may carry.
pub const MAX_MESSAGE_IMAGES: usize = 20;

/// The largest payload one attached image may carry, in decoded bytes.
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

/// The most encoded image bytes one message may carry.
pub const MAX_MESSAGE_IMAGE_BYTES: usize = 30 * 1024 * 1024;

/// Room one `SendMessage` command frame needs beyond its image payloads: the
/// turn text, envelope ids and JSON framing.
pub const MESSAGE_FRAME_OVERHEAD_BYTES: usize = 1024 * 1024;

/// Maximum size of one encoded frame accepted by an adapter.
///
/// Sized so one `SendMessage` at the image limits fits in a single frame. The
/// same bound applies to every request frame on the connection.
pub const DEFAULT_MAX_FRAME_BYTES: usize = MAX_MESSAGE_IMAGE_BYTES + MESSAGE_FRAME_OVERHEAD_BYTES;

/// Which interface a client identifies itself as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    /// The GPUI desktop shell.
    Gui,
    /// A terminal client.
    Tui,
    /// A scripted or administrative command-line client.
    Cli,
    /// A browser/PWA client.
    Web,
    /// A native mobile client.
    Mobile,
}

/// Client-supplied registration data. It never establishes identity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientInfo {
    /// Human-readable client name shown in Host diagnostics.
    pub name: String,
    /// Interface family.
    pub kind: ClientKind,
    /// Client version string, for diagnostics only.
    pub version: String,
}

/// First request on a connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    /// Protocol version the client intends to speak.
    pub protocol_version: u16,
    /// Client registration data.
    pub client: ClientInfo,
}

/// Who is acting, as derived by the Host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalView {
    /// Stable principal identity string.
    pub id: String,
    /// Principal family.
    pub kind: PrincipalKind,
    /// Display label.
    pub display: String,
}

/// The identity families the contract distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    /// A local OS user, proven by local IPC peer credentials.
    LocalUser,
    /// An enrolled device acting for a principal.
    Device,
    /// A remote authenticated principal.
    Remote,
}

/// What a Host tells a freshly registered client.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Welcome {
    /// Negotiated protocol version (the Host's value).
    pub protocol_version: u16,
    /// Identity of the Host process; clients compare it with endpoint discovery.
    pub instance_id: HostInstanceId,
    /// Host-issued client instance id for this connection.
    pub client_instance_id: ClientInstanceId,
    /// Derived principal.
    pub principal: PrincipalView,
    /// Workspace this Host serves.
    pub workspace_id: WorkspaceId,
    /// Contract features available over this connection.
    pub capabilities: Vec<String>,
    /// The largest frame this Host accepts on this connection, in bytes.
    #[serde(default = "default_max_frame_bytes")]
    pub max_frame_bytes: usize,
    /// The largest payload one attached image may carry, in decoded bytes.
    #[serde(default = "default_max_image_bytes")]
    pub max_image_bytes: usize,
    /// The most encoded image bytes one message may carry.
    #[serde(default = "default_max_message_image_bytes")]
    pub max_message_image_bytes: usize,
    /// The most images one message may carry.
    #[serde(default = "default_max_message_images")]
    pub max_message_images: usize,
}

/// The frame bound a Host that names none is assumed to enforce.
fn default_max_frame_bytes() -> usize {
    DEFAULT_MAX_FRAME_BYTES
}

/// The per-image bound a Host that names none is assumed to enforce.
fn default_max_image_bytes() -> usize {
    MAX_IMAGE_BYTES
}

/// The per-message encoded image bound a Host that names none is assumed to enforce.
fn default_max_message_image_bytes() -> usize {
    MAX_MESSAGE_IMAGE_BYTES
}

/// The per-message image count a Host that names none is assumed to enforce.
fn default_max_message_images() -> usize {
    MAX_MESSAGE_IMAGES
}

/// The resource scope a command or query names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    /// Workspace the operation belongs to.
    pub workspace_id: WorkspaceId,
    /// Session the operation belongs to, when one is required.
    pub session_id: Option<SessionId>,
}

/// One mutating application command.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandEnvelope {
    /// Client-chosen idempotency key. Retries reuse it.
    pub command_id: CommandId,
    /// Connection-bound client identity issued at registration.
    pub client_instance_id: ClientInstanceId,
    /// Resource scope.
    pub target: Target,
    /// Optimistic-concurrency guard: the version the client last observed.
    pub expected_version: Option<u64>,
    /// The mutation.
    pub payload: CommandPayload,
}

/// One image a client attaches to the user turn it is sending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageAttachment {
    /// File name shown on the attachment row.
    pub name: String,
    /// MIME type the provider decodes: `image/png`, `image/jpeg`,
    /// `image/webp` or `image/gif`.
    pub mime: String,
    /// Base64 payload, without a `data:` prefix.
    pub base64: String,
}

impl ImageAttachment {
    /// The bytes the picture itself occupies, decoded from [`Self::base64`].
    #[must_use]
    pub fn decoded_len(&self) -> usize {
        let padding = self.base64.ends_with("==") as usize * 2
            + (self.base64.ends_with('=') && !self.base64.ends_with("==")) as usize;
        self.base64.len() * 3 / 4 - padding
    }

    /// Whether the payload is base64 at all, so a malformed command is refused
    /// here rather than by a provider that answers 400.
    #[must_use]
    pub fn is_well_formed(&self) -> bool {
        if !self.name.trim().is_empty() {
            // A name is a label, not a path: a client that sent a directory
            // separator would draw a row no file system backs.
            if self.name.contains('/') || self.name.contains('\\') {
                return false;
            }
        } else {
            return false;
        }
        if !is_sent_image_mime(&self.mime) {
            return false;
        }
        if self.base64.is_empty() || !self.base64.len().is_multiple_of(4) {
            return false;
        }
        // Padding only closes a payload: a `=` in the middle is not base64 the
        // providers decode, whatever a decoder that ignores it would accept.
        let body = self.base64.trim_end_matches('=');
        if body.contains('=') {
            return false;
        }
        body.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
    }

    /// The data URL a stored user row keeps for this picture.
    #[must_use]
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.base64)
    }
}

/// Why one message's pictures cannot be carried.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImageLimitError {
    /// The message attached more pictures than one turn may carry.
    #[error("a message carries at most {max} images; {count} were attached")]
    TooMany {
        /// Attached picture count.
        count: usize,
        /// The contract ceiling.
        max: usize,
    },
    /// One decoded picture is past the per-image ceiling.
    #[error("`{name}` is {bytes} bytes; one image carries at most {max}")]
    ImageTooLarge {
        /// Attachment name as the client sent it.
        name: String,
        /// Decoded bytes of the picture.
        bytes: usize,
        /// The contract ceiling.
        max: usize,
    },
    /// The pictures together are past the per-message encoded ceiling.
    #[error("the images total {bytes} encoded bytes; one message carries at most {max}")]
    MessageTooLarge {
        /// Total encoded base64 bytes.
        bytes: usize,
        /// The contract ceiling.
        max: usize,
    },
    /// A payload is not a base64 picture of a supported MIME type.
    #[error(
        "`{name}` is not an image bsh sends: a file name and a png, jpeg, webp or gif payload are required"
    )]
    Malformed {
        /// Attachment name as the client sent it.
        name: String,
    },
}

/// Check one message's pictures against the contract limits, rejecting the
/// byte-count bounds before any base64 payload is scanned.
pub fn check_message_images(images: &[ImageAttachment]) -> Result<(), ImageLimitError> {
    if images.len() > MAX_MESSAGE_IMAGES {
        return Err(ImageLimitError::TooMany {
            count: images.len(),
            max: MAX_MESSAGE_IMAGES,
        });
    }
    let encoded: usize = images
        .iter()
        .map(|image| image.base64.len())
        .fold(0usize, usize::saturating_add);
    for image in images {
        if image.decoded_len() > MAX_IMAGE_BYTES {
            return Err(ImageLimitError::ImageTooLarge {
                name: image.name.clone(),
                bytes: image.decoded_len(),
                max: MAX_IMAGE_BYTES,
            });
        }
    }
    if encoded > MAX_MESSAGE_IMAGE_BYTES {
        return Err(ImageLimitError::MessageTooLarge {
            bytes: encoded,
            max: MAX_MESSAGE_IMAGE_BYTES,
        });
    }
    for image in images {
        // A name is what the attachment row draws, and the payload has to be
        // base64 of a MIME type both providers decode.
        if !image.is_well_formed() {
            return Err(ImageLimitError::Malformed {
                name: image.name.clone(),
            });
        }
    }
    Ok(())
}

/// Whether one MIME type is a picture bsh sends to a provider.
#[must_use]
pub fn is_sent_image_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
    )
}

/// One attached image as a transcript row shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    /// File name the client attached.
    pub name: String,
    /// MIME type the row was sent as.
    pub mime: String,
    /// Decoded size of the picture, for the row's size label.
    pub bytes: u64,
}

impl ImageRef {
    /// The row's ref for one attachment.
    #[must_use]
    pub fn of(attachment: &ImageAttachment) -> Self {
        Self {
            name: attachment.name.clone(),
            mime: attachment.mime.clone(),
            bytes: attachment.decoded_len() as u64,
        }
    }

    /// The ref one stored data URL stands for.
    #[must_use]
    pub fn from_data_url(url: &str) -> Option<Self> {
        let rest = url.strip_prefix("data:")?;
        let (mime, base64) = rest.split_once(";base64,")?;
        if !is_sent_image_mime(mime) || base64.is_empty() {
            return None;
        }
        let padding = base64.ends_with("==") as usize * 2
            + (base64.ends_with('=') && !base64.ends_with("==")) as usize;
        let bytes = (base64.len() * 3 / 4).saturating_sub(padding) as u64;
        Some(Self {
            name: format!("image.{}", extension_of(mime)),
            mime: mime.to_string(),
            bytes,
        })
    }
}

/// The file extension one of the sent MIME types is named with.
#[must_use]
pub fn extension_of(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    }
}

/// One stored picture, as a client that asked to see it reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageView {
    /// `ready` when the bytes are here, `unknown` when no stored row holds a
    /// picture at that position, `unreadable` when it cannot be handed over.
    pub state: String,
    /// File name the attachment row drew.
    pub name: String,
    /// MIME type the turn sent it as.
    pub mime: String,
    /// Decoded size of the picture, the number the row labels.
    pub bytes: u64,
    /// The picture itself, as `data:<mime>;base64,<payload>`; empty unless
    /// `state` is `ready`.
    pub url: String,
    /// Why there is no picture, when there is none.
    pub error: String,
}

/// Mutations an interface may request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommandPayload {
    /// Create a session in the workspace.
    CreateSession {
        /// Display title.
        title: String,
    },
    /// Rename a session; `expected_version` guards the write.
    RenameSession {
        /// Session to rename.
        session_id: SessionId,
        /// New title.
        title: String,
    },
    /// Branch one session: create a new chat that opens with its transcript.
    ForkSession {
        /// Session whose transcript the fork opens with.
        session_id: SessionId,
    },
    /// Submit a user turn. The Host durably accepts it and owns the execution.
    SendMessage {
        /// Session receiving the turn.
        session_id: SessionId,
        /// User text.
        text: String,
        /// Pictures the reader attached, in the order they attached them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageAttachment>,
    },
    /// Cancel one Host-owned execution.
    CancelExecution {
        /// Execution to cancel.
        execution_id: ExecutionId,
    },
    /// Replace the fields of one session's configuration.
    ConfigureSession {
        /// Session to configure.
        session_id: SessionId,
        /// The fields to replace.
        change: SessionConfigChange,
    },
    /// Fold the session's older history into one durable checkpoint.
    CompactSession {
        /// Session whose history is folded.
        session_id: SessionId,
    },
    /// Give the session a goal.
    SetGoal {
        /// Session that takes the goal.
        session_id: SessionId,
        /// What the work is for, as one statement.
        objective: String,
    },
    /// Rewrite an existing goal's objective without restarting it.
    EditGoal {
        /// Session whose goal is edited.
        session_id: SessionId,
        /// The corrected objective.
        objective: String,
    },
    /// Stop the session's goal without dropping it.
    PauseGoal {
        /// Session whose goal is paused.
        session_id: SessionId,
    },
    /// Arm a paused or blocked goal again, provided its cap still has room.
    ResumeGoal {
        /// Session whose goal is resumed.
        session_id: SessionId,
    },
    /// Drop the session's goal.
    ClearGoal {
        /// Session whose goal is dropped.
        session_id: SessionId,
    },
    /// Start one round of the session's goal.
    AdvanceGoal {
        /// Session whose goal takes another round.
        session_id: SessionId,
    },
    /// Record the reader's note about one session, or clear it with blank text.
    SetFeedback {
        /// Session the note belongs to.
        session_id: SessionId,
        /// The note, taken verbatim after trimming; blank clears it.
        text: String,
    },
    /// Park one session in the workspace's bin.
    TrashSession {
        /// Session to park.
        session_id: SessionId,
    },
    /// Take one parked session back out of the bin.
    RestoreSession {
        /// Session to take back.
        session_id: SessionId,
    },
    /// Drop one parked session for good.
    PurgeSession {
        /// Session to drop.
        session_id: SessionId,
    },
    /// Pin or unpin one session in the workspace's list.
    PinSession {
        /// Session to pin or unpin.
        session_id: SessionId,
        /// Whether the session is pinned after this fact.
        pinned: bool,
    },
    /// Archive one session, or return it to the list.
    ArchiveSession {
        /// Session to archive or unarchive.
        session_id: SessionId,
        /// Whether the session is archived after this fact.
        archived: bool,
    },
    /// Change machine- or workspace-level settings through the Host.
    UpdateSettings {
        /// One edit per key, applied in order.
        edits: Vec<SettingEdit>,
    },
}

/// One settings field a client is writing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingEdit {
    /// The key the report's editable row carries.
    pub key: String,
    /// The text form of the new value; empty has the meaning each key gives it.
    pub value: String,
}

/// The permission mode a session runs under when nothing else decides it.
pub const DEFAULT_PERMISSION: &str = "workspace-write";

/// The permission modes every interface accepts, narrowest first.
pub const PERMISSION_MODES: [&str; 3] = ["read-only", "workspace-write", "danger-full-access"];

/// What one session's next turns run with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionConfig {
    /// Provider node the session's model belongs to; `None` follows the
    /// machine default.
    pub provider: Option<String>,
    /// Model nickname inside that provider.
    pub model: Option<String>,
    /// Agent preset the session runs; `None` follows the workspace default.
    pub preset: Option<String>,
    /// Permission mode the session's turns run under.
    pub permission: String,
    /// Whether the next turn is asked to inspect and plan before acting.
    pub plan_mode: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            provider: None,
            model: None,
            preset: None,
            permission: DEFAULT_PERMISSION.to_string(),
            plan_mode: false,
        }
    }
}

impl SessionConfig {
    /// The model reference this session names, when it names a whole one.
    #[must_use]
    pub fn model_ref(&self) -> Option<(String, String)> {
        match (self.provider.as_deref(), self.model.as_deref()) {
            (Some(provider), Some(model))
                if !provider.trim().is_empty() && !model.trim().is_empty() =>
            {
                Some((provider.to_string(), model.to_string()))
            }
            _ => None,
        }
    }
}

/// A patch to one session's configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionConfigChange {
    /// Provider to replace the session's provider with.
    pub provider: Option<String>,
    /// Model nickname to replace the session's model with.
    pub model: Option<String>,
    /// Preset id to replace the session's preset with.
    pub preset: Option<String>,
    /// Permission mode to replace the session's mode with.
    pub permission: Option<String>,
    /// Whether to enter or leave plan mode.
    pub plan_mode: Option<bool>,
}

/// One privileged control request. Controls carry stronger authorization and
/// an audit record on every path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlEnvelope {
    /// Client-chosen idempotency key.
    pub command_id: CommandId,
    /// Connection-bound client identity.
    pub client_instance_id: ClientInstanceId,
    /// Resource scope.
    pub target: Target,
    /// Optimistic-concurrency guard.
    pub expected_version: Option<u64>,
    /// The control.
    pub payload: ControlPayload,
}

/// Controls: approval decisions and Host lifecycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlPayload {
    /// Approve or reject one pending action, bound to its exact digest.
    DecideApproval {
        /// Pending approval.
        approval_id: ApprovalId,
        /// The verdict.
        decision: ApprovalVerdict,
        /// Digest shown to the operator; must match the pending action.
        action_digest: ActionDigest,
        /// Optional operator note, audited.
        note: Option<String>,
    },
    /// Put one message into a running turn's next-step inbox.
    Steer {
        /// The live execution to steer.
        execution_id: ExecutionId,
        /// The reader's text, taken verbatim.
        text: String,
    },
    /// Stop one running background job.
    KillJob {
        /// The job id a `Jobs` row carried.
        job_id: String,
    },
    /// Stop every running child agent of one conversation.
    StopAgents,
    /// Ask the Host to drain and stop.
    Shutdown {
        /// Shutdown policy.
        mode: ShutdownMode,
    },
}

/// The two decisions an operator can make.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalVerdict {
    /// Permit the action.
    Approve,
    /// Refuse the action.
    Reject,
}

/// How the Host should stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownMode {
    /// Stop accepting work, let in-flight turns finish within a grace period,
    /// then interrupt the remainder.
    Graceful,
    /// Interrupt in-flight turns immediately and flush durable state.
    Immediate,
}

/// One read-only query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryEnvelope {
    /// Resource scope.
    pub target: Target,
    /// The projection to read.
    pub payload: QueryPayload,
}

/// Read models an interface may request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QueryPayload {
    /// All sessions, newest activity first.
    ListSessions,
    /// One full session projection.
    Session {
        /// Session to read.
        session_id: SessionId,
    },
    /// One session projection sized for a timeline.
    SessionTimeline {
        /// Session to read.
        session_id: SessionId,
        /// Messages to send, the newest ones first; zero sends the whole
        /// loaded window.
        #[serde(default)]
        count: u64,
        /// The projection version the client already holds. Matching asks for
        /// nothing back, so a poll of an unchanged chat transfers no rows.
        #[serde(default)]
        known: Option<u64>,
    },
    /// Load one older page of a session's transcript into its stored window.
    LoadOlder {
        /// Session whose older rows are loaded.
        session_id: SessionId,
        /// Rows to load; zero asks for the Store's own page window.
        #[serde(default)]
        count: usize,
    },
    /// Load one older page and answer with the timeline-sized projection.
    LoadOlderTimeline {
        /// Session whose older rows are loaded.
        session_id: SessionId,
        /// Rows to load; zero asks for the Store's own page window.
        #[serde(default)]
        count: usize,
    },
    /// The audit view of one session: turns, calls and policy refusals. A
    /// page names one window of turns; no page sends the whole view.
    Audit {
        session_id: SessionId,
        #[serde(default)]
        page: Option<u64>,
    },
    /// One page of a session's stored trajectory log, newest page first.
    TrajectoryPage {
        /// Session whose trajectory is read.
        session_id: SessionId,
        /// Page counted from the newest end.
        page: usize,
    },
    /// One tool call's complete record.
    CallDetail {
        /// Session the call belongs to.
        session_id: SessionId,
        /// The call's position in the projection's tool-call order.
        index: usize,
    },
    /// One stored picture, the bytes a transcript row stands for.
    Image {
        /// Session whose transcript holds the row.
        session_id: SessionId,
        /// The stored row's global index - the number a message id is built
        /// from, not the index inside the loaded window.
        row: usize,
        /// The picture's place among the row's pictures.
        index: usize,
    },
    /// The workspace's bin: the sessions parked by `TrashSession`.
    Trash,
    /// The workspace's archived sessions: the desktop sidebar's Archived
    /// filter.
    Archived,
    /// Pending approvals, optionally scoped to one session.
    PendingApprovals {
        /// Optional session filter.
        session_id: Option<SessionId>,
    },
    /// Host lifecycle, activity and journal head.
    HostStatus,
    /// Completion of one accepted command's operation reference.
    Operation {
        /// Operation reference returned at acceptance.
        operation_id: OperationId,
    },
    /// Models and presets a session may be configured with.
    Catalogue,
    /// The workspace's durable memories.
    Memories {
        /// The search text; `None` lists instead of searching.
        #[serde(default)]
        query: Option<String>,
    },
    /// One directory of the workspace the Host serves, or one file in it.
    Files {
        /// Path relative to the workspace root; empty asks for the root.
        #[serde(default)]
        path: String,
    },
    /// The workspace's changed files, or one path's comparison.
    Diff {
        /// Path relative to the workspace root; empty asks for the change list.
        #[serde(default)]
        path: String,
    },
    /// The workspace's durable task board.
    Tasks,
    /// One task's full record: the desktop Tasks card's expanded row.
    TaskDetail {
        /// The id a board row carried; empty names no task.
        #[serde(default)]
        id: String,
    },
    /// The extensions this build has installed.
    Extensions,
    /// The federation node this Host runs and the peers it trusts.
    Federation,
    /// One session's latest review: every file its turns changed.
    Review {
        /// Session whose latest sealed changeset is read.
        session_id: SessionId,
        /// Change id whose diff the report should carry; absent lists only.
        #[serde(default)]
        change: Option<String>,
    },
    /// The delegated child runs a conversation started: the desktop's Tasks
    /// graph children.
    Subagents {
        /// Conversation whose lineage is read; absent lists every run this
        /// Host holds.
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    /// The browser's page: the desktop's Browser tab, in the form a terminal
    /// can read.
    Browser,
    /// What the Host's settings resolve to: the desktop settings dialog's read
    /// side.
    Settings {
        /// One section to read; `None` lists every section.
        #[serde(default)]
        section: Option<String>,
    },
    /// The live background-job roster: the processes this Host's turns
    /// started and did not wait for.
    Jobs {
        /// Conversation whose jobs are listed; absent lists every job this
        /// Host holds.
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    /// One background job's captured output.
    JobOutput {
        /// The job id a `Jobs` row carried.
        job_id: String,
        /// Bytes of the tail to send; absent sends the whole bounded ring.
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    /// Full snapshot for cursor-expired reconciliation.
    Snapshot,
}

/// The outcome of a mutating request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CommandOutcome {
    /// The Host durably accepted responsibility. Completion is separate.
    Accepted {
        /// Idempotency key echoed back.
        command_id: CommandId,
        /// Reference to query completion.
        operation_id: OperationId,
        /// Acceptance timestamp.
        accepted_at: DateTime<Utc>,
    },
    /// Nothing was mutated.
    Rejected {
        /// Idempotency key echoed back.
        command_id: CommandId,
        /// Typed refusal.
        rejection: Rejection,
    },
}

/// Why the Host refused a request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rejection {
    /// Machine-readable class.
    pub code: RejectionCode,
    /// Human-readable detail safe to show a client.
    pub message: String,
}

/// Refusal classes shared across transports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectionCode {
    /// The Host is initializing, recovering, draining or stopped.
    NotReady,
    /// The principal lacks authority for this operation.
    Unauthorized,
    /// The payload or target is structurally invalid.
    InvalidRequest,
    /// A conflicting command id, stale version, or already-decided approval.
    Conflict,
    /// The named resource does not exist.
    NotFound,
    /// The approval digest does not match the pending action.
    ApprovalDigestMismatch,
    /// The approval expired before a decision.
    ApprovalExpired,
    /// The approval already has a committed decision.
    ApprovalAlreadyDecided,
    /// The execution is not running.
    ExecutionNotRunning,
    /// The client exceeded its request budget.
    RateLimited,
    /// An unexpected Host failure.
    Internal,
}

impl RejectionCode {
    /// A short stable string for logs and tests.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotReady => "not_ready",
            Self::Unauthorized => "unauthorized",
            Self::InvalidRequest => "invalid_request",
            Self::Conflict => "conflict",
            Self::NotFound => "not_found",
            Self::ApprovalDigestMismatch => "approval_digest_mismatch",
            Self::ApprovalExpired => "approval_expired",
            Self::ApprovalAlreadyDecided => "approval_already_decided",
            Self::ExecutionNotRunning => "execution_not_running",
            Self::RateLimited => "rate_limited",
            Self::Internal => "internal",
        }
    }
}

/// Result of a query.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum QueryResult {
    /// Session summaries.
    Sessions {
        /// Summaries, newest activity first.
        sessions: Vec<SessionSummary>,
    },
    /// One session projection.
    Session {
        /// The projection, or `None` when the session does not exist.
        session: Option<Box<SessionProjection>>,
    },
    /// Approval views.
    Approvals {
        /// Pending and recently decided approvals.
        approvals: Vec<ApprovalView>,
    },
    /// The audit view of one session.
    Audit {
        view: Option<Box<crate::runtime::audit_view::AuditView>>,
    },
    /// One page of a session's stored trajectory log.
    Trajectory {
        rows: Vec<TrajectoryRowView>,
        pages: usize,
    },
    /// One tool call's complete record, or `None` for an unknown index.
    CallDetail {
        /// The call as the stored session holds it, with its full arguments
        /// and output.
        call: Option<Box<ToolCallView>>,
    },
    /// One stored picture, in the form the store keeps it.
    Image {
        /// The picture, or the reason there is none.
        image: ImageView,
    },
    /// Host status.
    Host {
        /// Lifecycle, activity and journal head.
        status: HostStatus,
    },
    /// Operation completion.
    Operation {
        /// The operation view, or `None` for an unknown reference.
        operation: Option<OperationView>,
    },
    /// Full reconciliation snapshot.
    Snapshot {
        /// Snapshot value.
        snapshot: Box<Snapshot>,
    },
    /// Models and presets a session may be configured with.
    Catalogue {
        /// Providers, models and presets.
        catalogue: CatalogueView,
    },
    /// The workspace's durable memories and the store's lifecycle.
    Memories {
        /// The records and the state that explains their count.
        report: MemoryReport,
    },
    /// One directory listing, or one file's text.
    Files {
        /// The listing or the document, plus the root it was resolved in.
        report: WorkspaceReport,
    },
    /// The workspace's changed files, or one path's comparison.
    Diff {
        /// The change list or the patch, plus what the VCS said.
        view: WorkspaceDiffView,
    },
    /// The workspace's durable task board and its sections.
    Tasks {
        /// The four sections and the rows each one holds.
        report: TaskBoardReport,
    },
    /// One task's full record, as the desktop's expanded row draws it.
    TaskDetail {
        /// The record, or the state that explains why there is none. Boxed for
        /// the same reason as a review: it carries every attempt a long-running
        /// task has made, so every other answer would pay its size.
        report: Box<TaskDetailReport>,
    },
    /// The installed extensions and whether each is in force.
    Extensions {
        /// The roster and the state that explains its count.
        report: ExtensionsReport,
    },
    /// One session's latest review: the files its turns changed.
    Review {
        /// The review report, boxed for the same reason as a session
        /// projection: it carries a change list and, when asked, a prepared
        /// diff with its rows, so every other answer would pay its size.
        report: Box<ReviewReport>,
    },
    /// The federation node and the peers it trusts.
    Federation {
        /// The node, its roster and the state that explains the count.
        report: FederationReport,
    },
    /// One conversation's delegated child runs.
    Subagents {
        /// The runs and the state that explains their count.
        report: SubagentReport,
    },
    /// The browser's page and its navigation state.
    Browser {
        /// The view, boxed because a page carries its whole extracted text and
        /// its elements, so every other answer would pay their size.
        view: Box<BrowserView>,
    },
    /// The settings the Host's turns resolve from.
    Settings {
        /// The sections and rows, boxed for the same reason as a projection:
        /// every other answer would otherwise pay the size of the whole rail.
        report: Box<SettingsReport>,
    },
    /// The live background-job roster.
    Jobs {
        /// The rows and the state that explains their count.
        report: JobReport,
    },
    /// One job's captured output.
    JobOutput {
        /// The output tail, boxed for the same reason as a projection: one
        /// job may hold the whole 64 KiB ring.
        output: Box<JobOutputView>,
    },
}

/// One provider's models, as a model picker shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModels {
    /// Provider id.
    pub provider: String,
    /// Model nicknames inside it.
    pub models: Vec<String>,
}

/// One provider and one model inside it, named together.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelReference {
    /// Provider id.
    pub provider: String,
    /// Model nickname inside it.
    pub model: String,
}

/// One skill a client may offer as a `/name` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillView {
    /// The skill's own name, from its manifest.
    pub name: String,
    /// The one-line description from its frontmatter.
    pub description: String,
    /// Whether the manifest restricts it to user invocation
    /// (`disable-model-invocation: true`).
    pub user_only: bool,
}

/// One MCP server this build knows about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerView {
    /// The server's name, which is also its tool namespace.
    pub name: String,
    /// How it is reached: `command args`, or the endpoint URL.
    pub transport: String,
    /// Whether the settings enable it. A disabled row is listed and never
    /// connected, the way the pane keeps a switched-off entry visible.
    pub enabled: bool,
    /// Whether an installed extension declares it rather than the settings.
    pub extension: bool,
    /// The exact tool names the model can call, once connected.
    pub tools: Vec<String>,
    /// Why it is not connected, when it is not.
    #[serde(default)]
    pub error: Option<String>,
}

/// One interactive element of a page, as the Browser pane lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserElementView {
    /// The ref, `e1`, `e2`, ...: what the model passes back.
    pub reference: String,
    /// `link`, `button`, `submit`, `input`, `textarea` or `select`.
    pub kind: String,
    /// The visible label: a link's text, a button's text, a field's label.
    pub label: String,
    /// Where a link goes.
    pub href: Option<String>,
    /// A field's current value. A password's value travels as `(hidden)`.
    pub value: Option<String>,
    /// A select's options.
    pub options: Vec<String>,
    /// A field's own type (text, search, password, submit, ...).
    pub input_type: Option<String>,
}

/// What the Browser pane shows: the page the agent's browser tools read.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserView {
    /// `empty`, `loading`, `ready` or `failed`.
    pub status: String,
    /// The address bar's value: where the browser is or is going.
    pub address: String,
    /// The page's title, or `(untitled)` when it has none.
    pub title: String,
    /// The URL that answered.
    pub url: String,
    /// Whether going back is possible.
    pub can_back: bool,
    /// Whether going forward is possible.
    pub can_forward: bool,
    /// The readable text, bounded by the browser's own cap.
    pub text: String,
    /// Characters actually returned.
    pub text_chars: usize,
    /// Characters the page held in total, so a cut page is not a short one.
    pub text_total_chars: usize,
    /// The interactive elements, bounded by the browser's own cap.
    pub elements: Vec<BrowserElementView>,
    /// Elements the page held in total.
    pub elements_total: usize,
    /// The focused ref, when one is.
    pub focused: Option<String>,
    /// Why the last navigation failed, in the browser's own words.
    pub error: Option<String>,
    /// The policy rule that refused the navigation, when a rule did.
    pub rule: Option<String>,
}

/// One durable memory record as a client lists it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryView {
    /// The record id.
    pub id: String,
    /// The remembered text.
    pub content: String,
    /// The kind label (`fact`, `preference`, `decision`, ...).
    pub kind: String,
    /// The scope level: `user`, `workspace`, `session` or `agent`.
    pub scope: String,
    /// The most specific scope id, shortened for a row.
    pub scope_id: String,
    /// The lifecycle label (`active`, `superseded`, `tombstoned`, ...).
    pub lifecycle: String,
    /// Where the content came from.
    pub source: String,
    /// The record's revision counter.
    pub revision: u32,
    /// Last committed update time.
    pub updated_at: DateTime<Utc>,
    /// The hybrid-recall score, when this row came from a search.
    #[serde(default)]
    pub score: Option<f64>,
    /// The score's named contributions, when this row came from a search.
    #[serde(default)]
    pub reasons: String,
}

/// The workspace's memories plus the store's lifecycle.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryReport {
    /// The records, newest first when listing and best first when searching.
    pub memories: Vec<MemoryView>,
    /// The memory lifecycle this Host resolved: `disabled`, `empty`, `ready`
    /// or `init_failed`.
    pub state: String,
    /// Why the store could not be opened, when it could not.
    pub error: Option<String>,
}

/// One directory listing, or one file's text, as the Host resolved it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceReport {
    /// The directory the Host serves, expanded, so a client can show it.
    pub root: String,
    /// The path this report is about, relative to the root; empty is the root.
    pub path: String,
    /// What was found, per the list in the type documentation.
    pub state: String,
    /// One directory's rows, directories first and each group by name.
    pub entries: Vec<WorkspaceEntryView>,
    /// A text file's rows, newline-joined, when `state` is `file`.
    pub content: Option<String>,
    /// Whether `content` holds only the head of a longer file.
    pub truncated: bool,
    /// Why the path could not be read, when it could not.
    pub error: Option<String>,
}

/// One row of a workspace listing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceEntryView {
    /// The file or directory name, without a parent path.
    pub name: String,
    /// Whether the row is a directory.
    pub dir: bool,
    /// Size in bytes, zero for a directory.
    pub size: u64,
}

/// One path the working copy changed, as the desktop Files tree badges it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceChangeView {
    /// The path, relative to the root and `/`-separated.
    pub path: String,
    /// The one-letter status.
    pub letter: String,
    /// The status in words.
    pub label: String,
}

/// The workspace's changed files, or one path's comparison against its
/// baseline.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceDiffView {
    /// The directory the Host serves, expanded, so a client can show it.
    pub root: String,
    /// What was found, per the list in the type documentation.
    pub state: String,
    /// The VCS in force: `git` or `jj`, empty when the root is no checkout.
    pub vcs: String,
    /// Every changed path, sorted by path.
    pub changes: Vec<WorkspaceChangeView>,
    /// The path this view compares, relative to the root; empty is the list.
    pub path: String,
    /// The unified patch, when `state` is `patch`.
    pub patch: Option<String>,
    /// Whether `patch` holds only the head of a longer comparison.
    pub truncated: bool,
    /// Why the comparison could not be read, when it could not.
    pub error: Option<String>,
}

/// The workspace's durable task board, section for section.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskBoardReport {
    /// The workspace root the board was read from, expanded.
    pub root: String,
    /// What was found, per the list in the type documentation.
    pub state: String,
    /// Running, queued, scheduled, history - always four.
    pub sections: Vec<TaskSectionView>,
    /// Why the store could not be read, when it could not.
    pub error: Option<String>,
}

/// One board section and the rows it holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskSectionView {
    /// `running`, `queued`, `scheduled` or `history`.
    pub section: String,
    /// The rows, in the order the board sorts them.
    pub rows: Vec<TaskRowView>,
}

/// One task as the board lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskRowView {
    /// Stable task id; the record is named after it.
    pub id: String,
    /// The short label the board shows.
    pub title: String,
    /// The attempt tier: `turn` or `child`.
    pub tier: String,
    /// The lifecycle state, in the record's snake_case spelling.
    pub status: String,
    /// Who executes it: `local` or `peer`.
    pub host: String,
    /// The origin session id, when the record names one.
    pub session: String,
    /// The parent task id, when the record names one: the edge the board's
    /// graph nests this row under, empty when it hangs off the board itself.
    pub parent: String,
    /// Tasks that must succeed first, in stored order.
    pub deps: Vec<String>,
    /// When it was created, in unix milliseconds.
    pub created_ms: u64,
    /// The next scheduled fire, for an at or every trigger.
    pub next_fire_ms: Option<u64>,
    /// How many attempts have been made.
    pub attempts: u32,
    /// The latest attempt's verification state.
    pub verification: String,
}

/// One task's full record: what the desktop's expanded Tasks row draws.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskDetailReport {
    /// The workspace root the record was read from, expanded.
    pub root: String,
    /// `ready`, `unknown`, `unsupported` or `unreadable`, per the query.
    pub state: String,
    /// The record's id, echoed from the query.
    pub id: String,
    /// The short label the board shows.
    pub title: String,
    /// The full prompt or objective the task was given.
    pub intent: String,
    /// The attempt tier: `turn` or `child`.
    pub tier: String,
    /// The lifecycle state, in the record's snake_case spelling.
    pub status: String,
    /// Who executes it: `local` or `peer`.
    pub host: String,
    /// The parent task id, when the record names one.
    pub parent: String,
    /// For a delegation: the peer node id.
    pub target: String,
    /// For a job: the command line.
    pub command: String,
    /// How it fires: `now`, `at <ms>` or `every <seconds>s`.
    pub trigger: String,
    /// The next scheduled fire, in unix milliseconds.
    pub next_fire_ms: Option<u64>,
    /// When it was created, in unix milliseconds.
    pub created_ms: u64,
    /// When it last changed, in unix milliseconds.
    pub updated_ms: u64,
    /// Tasks that must succeed first, in stored order.
    pub deps: Vec<String>,
    /// The caps one attempt runs under: steps, tokens and wall clock.
    pub max_steps: u32,
    /// The token cap.
    pub max_tokens: u64,
    /// The wall-clock cap, in milliseconds.
    pub deadline_ms: u64,
    /// The retry mode: `manual` or `automatic`.
    pub retry: String,
    /// The cap on attempts, including the first.
    pub max_attempts: u32,
    /// The latest verification state, in the record's spelling.
    pub verification: String,
    /// The contract a verifier must satisfy: `none`, `review` or `human`.
    pub verification_contract: String,
    /// Every attempt, oldest first.
    pub attempts: Vec<TaskAttemptView>,
    /// Why the record could not be read, when it could not.
    pub error: Option<String>,
}

/// One attempt of a task, as the expanded card lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskAttemptView {
    /// Stable attempt id.
    pub id: String,
    /// The tier this attempt bound to: `turn` or `child`.
    pub tier: String,
    /// The attempt's state, in the record's snake_case spelling.
    pub status: String,
    /// The tier object's id once started: subagent, job, delegation or turn.
    pub run: String,
    /// When it started, in unix milliseconds.
    pub started_ms: Option<u64>,
    /// When it ended, in unix milliseconds.
    pub ended_ms: Option<u64>,
    /// The bounded result text, when the attempt settled.
    pub result: String,
    /// The error or refusal reason, when it has one.
    pub error: String,
    /// The exact-change set the attempt produced, when review is available.
    pub change_set: String,
    /// This attempt's own verification state, in the record's spelling.
    pub verification: String,
}

/// One row of a settings view: what it is called, what it is set to, and where
/// that value comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsRowView {
    /// Stable row id, e.g. `provider` or `permission`.
    pub label: String,
    /// The effective value, already rendered for a one-line row.
    pub value: String,
    /// Where the value came from: `settings`, `workspace`, `vault`, `default`
    /// or `unset`.
    pub source: String,
    /// The key `UpdateSettings` writes this row with, or `None` for a row that
    /// is derived from other settings and has no field of its own.
    pub key: Option<String>,
}

/// One settings section: the desktop rail's cell, as rows a terminal lists.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsSectionView {
    /// Stable section id, e.g. `model` or `web-search`.
    pub section: String,
    /// The rows this section holds, in display order.
    pub rows: Vec<SettingsRowView>,
}

/// What the Host's settings currently resolve to, as a client reads them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsReport {
    /// The sections, in the rail's display order.
    pub sections: Vec<SettingsSectionView>,
    /// `ready` when the Host read its settings, `unsupported` for an executor
    /// that carries none.
    pub state: String,
    /// Why the requested section is not here, when a client named one the Host
    /// does not have.
    pub error: Option<String>,
}

/// One installed extension, as the desktop's extensions list draws it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtensionView {
    /// Extension id, the row's key.
    pub id: String,
    /// Display name; falls back to the id when the manifest names none.
    pub name: String,
    /// The version in force.
    pub version: String,
    /// Every installed version of this id, ascending.
    pub versions: Vec<String>,
    /// Runtime kind, in the host's spelling (`process`, `mcp`, `native`, ...).
    pub runtime: String,
    /// Trust level the host resolved for the package.
    pub trust: String,
    /// Signature verdict: `unsigned`, `verified`, `untrusted` or `invalid`.
    pub signature: String,
    /// Where the package came from.
    pub source: String,
    /// Lifecycle state: `active`, `installed`, `failed`, ...
    pub state: String,
    /// Health: `healthy`, `degraded`, `unhealthy` or `unknown`.
    pub health: String,
    /// Whether configuration enabled it.
    pub configured: bool,
    /// Whether it is loaded and its contributions applied.
    pub applied: bool,
    /// Qualified tool names it contributed.
    pub tools: Vec<String>,
    /// Qualified command names it contributed.
    pub commands: Vec<String>,
    /// Qualified panel names it contributed.
    pub panels: Vec<String>,
    /// Capability decisions resolved by the extension host's policy engine.
    #[serde(default)]
    pub capabilities: Vec<ExtensionCapabilityView>,
    /// The last failure, when it failed.
    pub error: Option<String>,
}

/// One extension capability's policy result and scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtensionCapabilityView {
    /// Stable capability name.
    pub capability: String,
    /// Whether policy currently allows the capability.
    pub allowed: bool,
    /// The decision in the capability browser's vocabulary: `available` when
    /// policy permits it but the extension is not applied, `granted` when the
    /// extension is applied under that permission, and `denied` otherwise.
    #[serde(default)]
    pub state: String,
    /// Granted scope, when allowed.
    pub scope: Option<String>,
    /// Policy's denial reason, when denied.
    pub reason: Option<String>,
    /// Risk class assigned by the capability registry.
    pub risk: String,
    /// Whether the extension requires this capability to activate.
    pub required: bool,
}

/// The extensions this build has installed, and whether each is in force.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtensionsReport {
    /// What was found, per the list in the type documentation.
    pub state: String,
    /// The rows, name-ordered.
    pub extensions: Vec<ExtensionView>,
    /// Why the roster could not be read, when it could not.
    pub error: Option<String>,
}

/// One delegated child run, as the desktop's task graph and header draw it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubagentRunView {
    /// Stable run id, the row's key.
    pub id: String,
    /// The conversation this run belongs to.
    pub session: String,
    /// The run id of the direct parent, or the session id at the root.
    pub parent: String,
    /// How deep below the session root this run sits; one is a direct child.
    pub depth: usize,
    /// The short description the model supplied.
    pub title: String,
    /// The task text handed to the child.
    pub prompt: String,
    /// Lifecycle state: `running`, `done` or `failed`.
    pub status: String,
    /// The finer phase a client draws: `planning`, `working`, `waiting`,
    /// `completed`, `failed` or `idle`.
    #[serde(default)]
    pub phase: String,
    /// When the child started, in unix milliseconds.
    pub started_at_ms: u64,
    /// When the child finished, in unix milliseconds, when it has.
    pub finished_at_ms: Option<u64>,
    /// A rough token estimate, shown while the child has not reported usage.
    pub estimated_tokens: u64,
    /// Prompt tokens the child reported.
    pub prompt_tokens: u64,
    /// Completion tokens the child reported.
    pub completion_tokens: u64,
    /// Monotonic counter for live updates; a client rebuilds when it moves.
    pub revision: u64,
    /// How many prompts the reader queued behind the child's current turn.
    pub pending: usize,
    /// Transcript rows the run has recorded, for the graph's step count.
    pub steps: usize,
    /// The final answer, clipped the way the desktop's hint is.
    pub result_hint: Option<String>,
    /// The failure text, when it failed.
    pub error: Option<String>,
}

/// A conversation's delegated child runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubagentReport {
    /// What was found, per the list in the type documentation.
    pub state: String,
    /// The runs, oldest first, filtered to the requested conversation.
    pub runs: Vec<SubagentRunView>,
}

/// One background job as a roster row draws it: metadata, not the output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobRowView {
    /// The job identity, a UUID the Host minted when the tool started it.
    pub job_id: String,
    /// The tool that started it, for example `bash`.
    pub tool: String,
    /// The command line, as the model sent it.
    pub command: String,
    /// `running`, `succeeded`, `failed` or `killed`.
    pub status: String,
    /// The process exit code, when it reported one.
    pub exit_code: Option<i32>,
    /// How long it has run, or ran before it settled.
    pub duration_ms: u64,
    /// When it was spawned.
    pub started_at: Option<DateTime<Utc>>,
    /// When it settled, if it has.
    pub finished_at: Option<DateTime<Utc>>,
    /// The process id, when the host assigned one.
    pub pid: Option<u32>,
    /// Bytes held in its output ring.
    pub output_len: usize,
    /// Bytes the ring bound already dropped.
    pub output_dropped: u64,
}

/// The live background-job roster, filtered to one conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobReport {
    /// What was found, per the list in the type documentation.
    pub state: String,
    /// The jobs, newest first.
    pub jobs: Vec<JobRowView>,
    /// How many of them are still running.
    pub running: u64,
    /// The registry's job bound: the oldest job is dropped past it.
    pub cap: usize,
    /// The output bytes one job keeps.
    pub output_cap: usize,
}

/// One job's captured output, as the registry's ring holds it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JobOutputView {
    /// The job the output belongs to.
    pub job_id: String,
    /// The captured tail, oldest byte first.
    pub text: String,
    /// Bytes held in this answer.
    pub bytes: usize,
    /// Bytes the bound dropped before this answer.
    pub dropped: u64,
    /// One of:
    /// - `ready` - the registry held the job and this is the tail it kept.
    /// - `unknown` - no job carries that id any more: the roster dropped it,
    ///   and the bytes it held went with it.
    /// - `unsupported` - this executor carries no job registry, so no job it
    ///   ran could have written output.
    pub state: String,
}

/// The federation node this Host runs and the peers it trusts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FederationReport {
    /// What was found, per the list in the type documentation.
    pub state: String,
    /// Whether this build's settings run a federation node.
    pub enabled: bool,
    /// The node profile these files belong to.
    pub profile: String,
    /// The node's own id, empty when no identity exists yet.
    pub node: String,
    /// The name the node shows to peers, as the desktop's hero row shows it.
    pub name: String,
    /// The peers, in store order.
    pub peers: Vec<FederationPeerView>,
    /// Why the store could not be read, when it could not.
    pub error: Option<String>,
}

/// One peer relationship, as the desktop's Federation tab lists it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FederationPeerView {
    /// The peer's node id, full length: a terminal has no clip to shorten it.
    pub node: String,
    /// The note the enrollment carried, when it carried one.
    pub name: Option<String>,
    /// The trust state: `invited`, `pending`, `trusted`, `suspended` or
    /// `revoked`.
    pub state: String,
    /// The capabilities it may invoke.
    pub grants: Vec<FederationGrantView>,
    /// When it was enrolled, in unix milliseconds.
    pub enrolled_ms: u64,
    /// When the enrollment stops being valid, when it does.
    pub expires_ms: Option<u64>,
}

/// One capability a peer may invoke, with the scope that bounds it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FederationGrantView {
    /// The granted capability id.
    pub capability: String,
    /// Operations it permits; empty permits every operation.
    pub operations: Vec<String>,
    /// Resource selectors it permits; empty permits every resource.
    pub resources: Vec<String>,
    /// Workspace selectors it permits; empty permits every workspace.
    pub workspaces: Vec<String>,
    /// When it stops being valid, when it does.
    pub expires_ms: Option<u64>,
}

/// One session's latest review, as the desktop's Review tab reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewReport {
    /// What was found, per the list in the type documentation.
    pub state: String,
    /// Why the review could not be read, or why the asked-for diff is empty.
    pub error: Option<String>,
    /// The session this report is about.
    pub session: String,
    /// The changeset id, when one exists.
    pub change_set: Option<String>,
    /// The turn that produced it, when the record names one.
    pub turn: Option<String>,
    /// The task that produced it, when the record names one.
    pub task: Option<String>,
    /// How the changes were captured: `exact`, `observed`, `mixed`, `legacy`.
    pub capture: String,
    /// The changeset lifecycle: `open`, `sealed`, `partial` or `failed`.
    pub changeset_status: String,
    /// Digest of the sealed manifest; the value a decision binds to.
    pub digest: Option<String>,
    /// The review lifecycle: `draft`, `in_review`, `changes_requested`,
    /// `approved`, `rejected` or `stale`.
    pub status: String,
    /// The deterministic risk level: `low`, `medium`, `high` or `critical`.
    pub risk: String,
    /// Whether the risk findings say a human must decide.
    pub requires_human: bool,
    /// The deterministic findings, in the order the review recorded them.
    pub findings: Vec<ReviewFindingView>,
    /// Verifications attached to this review, oldest first.
    pub verifications: Vec<ReviewVerificationView>,
    /// Decisions recorded against this review, oldest first.
    pub decisions: Vec<ReviewDecisionView>,
    /// Every changed file, in the order the changeset recorded them.
    pub changes: Vec<ReviewChangeView>,
    /// The prepared diff of the change the request named, when it named one.
    pub diff: Option<ReviewDiffView>,
}

/// One file a turn changed, as the review list draws it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewChangeView {
    /// Stable change id; a request names it to ask for the diff.
    pub id: String,
    /// Path relative to the workspace root, with forward slashes.
    pub path: String,
    /// The net effect: `created`, `modified`, `deleted`, `renamed`, `mode`
    /// or `unchanged`.
    pub kind: String,
    /// The previous path, for a rename.
    pub from: Option<String>,
    /// The tools whose calls touched this file, in first-use order.
    pub tools: Vec<String>,
    /// How many revisions the file has. A file edited twice in one turn is one
    /// row with two revisions, the way the desktop lists it.
    pub revisions: usize,
    /// Whether any side of a revision could not be captured.
    pub partial: bool,
}

/// One deterministic finding, as the review detail draws it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewFindingView {
    /// The affected change id, when the finding is narrow enough.
    pub change: Option<String>,
    /// Severity: `info`, `low`, `medium`, `high` or `critical`.
    pub severity: String,
    /// Category: `correctness`, `security`, `test`, `performance`, ...
    pub kind: String,
    /// Lifecycle: `open`, `accepted`, `dismissed`, `fixed` or `needs_human`.
    pub status: String,
    /// Short title.
    pub title: String,
    /// Explanation.
    pub detail: String,
}

/// One verification record attached to a review.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewVerificationView {
    /// Kind label: `build`, `test`, `lint`, `manual`, ...
    pub kind: String,
    /// Status label, in the recorder's spelling.
    pub status: String,
    /// The command that ran, when one did.
    pub command: Option<String>,
    /// Its exit code, when it reported one.
    pub exit_code: Option<i32>,
    /// One-line summary.
    pub summary: String,
}

/// One recorded review decision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewDecisionView {
    /// `approve`, `reject` or `request_changes`.
    pub decision: String,
    /// Who decided.
    pub actor: String,
    /// Why, when a rationale was recorded.
    pub rationale: String,
    /// The digest the decision was made against.
    pub digest: String,
    /// When it was recorded, in unix milliseconds.
    pub at_ms: u64,
}

/// The prepared diff of one changed file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewDiffView {
    /// Path relative to the workspace root.
    pub path: String,
    /// Net effect label.
    pub kind: String,
    /// Whether the content is binary, where a text diff cannot be built.
    pub binary: bool,
    /// Added lines, counted while the diff was built.
    pub added: usize,
    /// Removed lines, counted the same way.
    pub removed: usize,
    /// Old byte length.
    pub old_bytes: u64,
    /// New byte length.
    pub new_bytes: u64,
    /// Named definitions the change added, removed or modified.
    pub structural: Vec<ReviewNodeView>,
    /// The text rows, in one unified column.
    pub lines: Vec<ReviewDiffLineView>,
    /// Why a full diff is unavailable, when it is.
    pub note: Option<String>,
}

/// One text row of a prepared diff.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewDiffLineView {
    /// `+`, `-` or one space for context.
    pub mark: String,
    /// Old line number, one-based.
    pub old_line: Option<u32>,
    /// New line number, one-based.
    pub new_line: Option<u32>,
    /// The line's text.
    pub text: String,
}

/// One structural node the diff named.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewNodeView {
    /// Stable id inside the diff.
    pub id: String,
    /// Parent id, for indentation.
    pub parent: Option<String>,
    /// Kind label: `function`, `struct`, `config-key`, `section`, ...
    pub kind: String,
    /// Reader-facing qualified name.
    pub name: String,
    /// `added`, `removed`, `modified` or `moved`.
    pub change: String,
    /// Old line, one-based.
    pub old_line: Option<u32>,
    /// New line, one-based.
    pub new_line: Option<u32>,
    /// Extra detail.
    pub detail: String,
}

/// What a client needs to offer the desktop's model and preset pickers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CatalogueView {
    /// Providers that carry models, the active provider first.
    pub providers: Vec<ProviderModels>,
    /// The model a session that names none runs, when the Host can resolve one.
    pub default_model: Option<ModelReference>,
    /// Preset ids this workspace may run.
    pub presets: Vec<String>,
    /// Skills this build registered, name-ordered.
    pub skills: Vec<SkillView>,
    /// MCP servers the Host's build knows about, name-ordered.
    pub mcp: Vec<McpServerView>,
    /// The directory this Host serves, expanded.
    pub workspace_root: String,
}

/// Ask for an event subscription.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscribe {
    /// Resume position. `None` means "follow from the current head"; the
    /// client should already hold a snapshot in that case.
    pub cursor: Option<Cursor>,
}

/// A durable journal position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Cursor {
    /// Monotonic sequence within the Host's declared workspace stream.
    pub sequence: u64,
}

/// Successful subscription.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Subscribed {
    /// Connection-local subscription handle.
    pub subscription_id: u64,
    /// Events after the requested cursor, in sequence order. Empty when the
    /// client asked to follow from the current head.
    pub replay: Vec<EventEnvelope>,
    /// Position of the last replayed event (or the head when no replay was
    /// requested). Live events start at `next_cursor.sequence + 1`.
    pub next_cursor: Cursor,
}

/// The requested cursor fell outside the retained replay window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorExpired {
    /// Current head sequence.
    pub head: u64,
    /// Reconciliation snapshot; replace local state with it and resubscribe
    /// from `head`.
    pub snapshot: Snapshot,
}

/// Envelope fields required for every committed fact (RFC-013).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope {
    /// Stable event identity; consumers deduplicate on it.
    pub event_id: EventId,
    /// Workspace the event belongs to.
    pub workspace_id: WorkspaceId,
    /// Declared stream whose sequence this event advances.
    pub stream_id: String,
    /// Monotonic sequence within `stream_id`.
    pub sequence: u64,
    /// Session the event belongs to, when any.
    pub session_id: Option<SessionId>,
    /// Execution the event belongs to, when any.
    pub execution_id: Option<ExecutionId>,
    /// Task the event belongs to, when any.
    pub task_id: Option<TaskId>,
    /// The command or event that caused this event.
    pub causation_id: Option<String>,
    /// Correlation across a larger operation.
    pub correlation_id: Option<String>,
    /// Commit timestamp.
    pub occurred_at: DateTime<Utc>,
    /// Payload schema version.
    pub schema_version: u16,
    /// The fact.
    pub payload: EventPayload,
}

/// Durable domain facts.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventPayload {
    /// A session was created.
    SessionCreated {
        /// Display title.
        title: String,
        /// The configuration the session started with.
        #[serde(default)]
        config: SessionConfig,
        /// The session this one forked, when it is a branch rather than a fresh
        /// chat. The rows the fork opens with are not journalled twice: the fold
        /// reads them from the source session's own events, which already
        /// precede this one, so a branch costs one durable fact instead of a copy
        /// of the transcript.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        forked_from: Option<SessionId>,
        /// Idempotency key of the accepting command.
        command_id: CommandId,
        /// Hash of the accepted command payload.
        payload_hash: PayloadHash,
    },
    /// One session's model, preset, permission or plan mode changed.
    SessionConfigured {
        /// The configuration in force after the change.
        config: SessionConfig,
        /// Idempotency key.
        command_id: CommandId,
        /// Payload hash.
        payload_hash: PayloadHash,
    },
    /// The model asked for one tool call inside a turn.
    ToolCallStarted {
        /// Position of the call within its turn, counting from one.
        step: u64,
        /// Tool name the model called.
        tool: String,
        /// One-line description of the arguments.
        summary: String,
        /// The arguments as JSON, capped for transport.
        args: String,
    },
    /// A tool call returned its result.
    ToolCallFinished {
        /// Position of the call within its turn.
        step: u64,
        /// Tool name.
        tool: String,
        /// Whether the result reports a failure.
        ok: bool,
        /// Output text the model received, capped for transport.
        output: String,
        /// Wall-clock duration in milliseconds.
        duration_ms: u64,
    },
    /// The model replaced its working plan through `update_plan`.
    PlanUpdated {
        /// The whole plan as the model last wrote it.
        #[serde(default)]
        plan: Vec<PlanItemView>,
    },
    /// A session title changed.
    SessionRenamed {
        /// New title.
        title: String,
        /// Idempotency key.
        command_id: CommandId,
        /// Payload hash.
        payload_hash: PayloadHash,
    },
    /// One session was parked in the bin, or taken back out of it.
    SessionTrashChanged {
        /// Whether the session is parked after this fact.
        trashed: bool,
        /// Idempotency key.
        command_id: CommandId,
        /// Payload hash.
        payload_hash: PayloadHash,
    },
    /// One session was pinned or unpinned.
    SessionPinChanged {
        /// Whether the session is pinned after this fact.
        pinned: bool,
        /// Idempotency key.
        command_id: CommandId,
        /// Payload hash.
        payload_hash: PayloadHash,
    },
    /// One session was archived or returned to the list.
    SessionArchivedChanged {
        /// Whether the session is archived after this fact.
        archived: bool,
        /// Idempotency key.
        command_id: CommandId,
        /// Payload hash.
        payload_hash: PayloadHash,
    },
    /// One parked session was dropped for good.
    SessionPurged {
        /// Idempotency key.
        command_id: CommandId,
        /// Payload hash.
        payload_hash: PayloadHash,
    },
    /// The Host durably accepted one user turn and owns its execution.
    TurnRequested {
        /// Projected user message id.
        message_id: MessageId,
        /// User text.
        text: String,
        /// The pictures the turn carries, named for the row that opens it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageRef>,
        /// Whether this turn is a goal round instead of a reader's prompt.
        #[serde(default)]
        goal_round: bool,
        /// Idempotency key.
        command_id: CommandId,
        /// Payload hash.
        payload_hash: PayloadHash,
    },
    /// A running turn took one steered message at its next step.
    SteerTaken {
        /// Projected user message id.
        message_id: MessageId,
        /// The reader's text the turn took.
        text: String,
    },
    /// A steered message was not taken before the turn ended.
    SteerWithdrawn {
        /// The text handed back to the client.
        text: String,
    },
    /// A running turn's request was assembled with auto-injected context.
    ContextInjected {
        /// Projected id of the prompt row that opened the turn.
        message_id: MessageId,
        /// Context the harness injected into this request, one block per
        /// source, cut to the preview bound a timeline page carries.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        injections: Vec<ContextInjectionView>,
    },
    /// A turn produced its final assistant message. This event also commits
    /// `Completed`, so a crash cannot separate the text from its completion.
    TurnSucceeded {
        /// Projected assistant message id.
        message_id: MessageId,
        /// Assistant text.
        text: String,
        /// Provider-reported token usage for the turn, when the model reported
        /// one. The desktop's usage pill and its token dialog read a session's
        /// turns the same way, so the buckets ride on the message the turn
        /// committed rather than on a client-side counter a reconnect loses.
        /// Absent for a turn whose provider sent no usage block, and for a
        /// journal written before the field existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TurnUsage>,
        /// Context the harness auto-injected into this turn, one block per
        /// source. The fold hangs them on the row that opened the turn, so a
        /// client that reads the journal's projection - the terminal's first
        /// page - shows what the request was given. Empty for a turn that
        /// injected nothing, and for a journal written before the field
        /// existed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        injections: Vec<ContextInjectionView>,
        /// The turn's reasoning, when it wrote any.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        reasoning: String,
        /// The order the turn's thinking, text and calls arrived in.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        parts: Vec<MessagePart>,
    },
    /// A turn failed.
    TurnFailed {
        /// Error detail safe to show a client.
        error: String,
    },
    /// A turn was cancelled by an explicit command.
    ExecutionCancelled {
        /// Idempotency key of the cancelling command.
        command_id: CommandId,
        /// Payload hash.
        payload_hash: PayloadHash,
    },
    /// Recovery found an execution without a terminal event. Unknown side
    /// effects are never retried automatically.
    ExecutionInterrupted {
        /// Why recovery interrupted it.
        reason: String,
    },
    /// An executor is waiting for an operator decision.
    ApprovalRequested {
        /// Pending approval id.
        approval_id: ApprovalId,
        /// Human-readable action summary.
        summary: String,
        /// Exact action the decision authorizes.
        action: ApprovalTarget,
        /// Digest binding approval id, action, scope and expiry.
        action_digest: ActionDigest,
        /// Deadline.
        expires_at: DateTime<Utc>,
        /// The scope the decision authorises.
        #[serde(default)]
        scope: Option<String>,
        /// The capability or action class the request belongs to.
        #[serde(default)]
        capability: Option<String>,
        /// The agent that asked, by its configured name.
        #[serde(default)]
        requesting_agent: Option<String>,
        /// Risk class: `low`, `medium`, `high` or `critical`.
        #[serde(default)]
        risk: String,
    },
    /// An approval reached a terminal decision.
    ApprovalDecided {
        /// Approval id.
        approval_id: ApprovalId,
        /// Terminal decision.
        decision: ApprovalDecision,
        /// Digest the decision was bound to.
        action_digest: ActionDigest,
        /// Command id for operator decisions; absent for expiry/cancel.
        command_id: Option<CommandId>,
    },
    /// One session's older history was replaced by a checkpoint.
    SessionCompacted {
        /// The checkpoint text the summarizer wrote.
        summary: String,
        /// How many of the oldest transcript messages it replaced.
        folded: u64,
        /// Idempotency key of the accepting command.
        command_id: CommandId,
        /// Hash of the accepted command payload.
        payload_hash: PayloadHash,
    },
    /// One compaction attempt did not produce a checkpoint.
    SessionCompactionFailed {
        /// Why no checkpoint was installed.
        error: String,
        /// Idempotency key of the accepting command.
        command_id: CommandId,
        /// Hash of the accepted command payload.
        payload_hash: PayloadHash,
    },
    /// One session's goal was set, replaced, advanced or cleared.
    GoalChanged {
        /// The session's goal after the change.
        goal: Option<SessionGoalView>,
        /// Idempotency key of the accepting command; absent when a turn's own
        /// goal tools moved the goal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command_id: Option<CommandId>,
        /// Hash of the accepted command payload; absent with no command.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload_hash: Option<PayloadHash>,
    },
    /// The reader's note about one session was recorded or cleared.
    FeedbackChanged {
        /// The session's note after the change.
        feedback: Option<String>,
        /// Idempotency key of the accepting command.
        command_id: CommandId,
        /// Hash of the accepted command payload.
        payload_hash: PayloadHash,
    },
    /// The Host entered the `Ready` phase.
    HostReady {
        /// Host process identity.
        instance_id: HostInstanceId,
    },
    /// The Host began draining.
    HostDraining {
        /// Chosen shutdown mode.
        mode: ShutdownMode,
    },
    /// The Host stopped.
    HostStopped {
        /// Final lifecycle phase.
        phase: HostPhase,
    },
}

/// The exact operation an approval authorizes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalTarget {
    /// Tool or capability name.
    pub tool: String,
    /// Action within the tool.
    pub action: String,
    /// Resource the action touches, when any.
    pub resource: Option<String>,
}

/// An executor's request for operator approval.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    /// Human-readable action summary.
    pub summary: String,
    /// Exact action.
    pub action: ApprovalTarget,
    /// How long the request stays pending, in seconds.
    pub expires_in_secs: u64,
    /// The scope the action asks for: the roots, permission or resource set
    /// the operator would be authorising.
    #[serde(default)]
    pub scope: Option<String>,
    /// The capability or action class the request belongs to.
    #[serde(default)]
    pub capability: Option<String>,
    /// The agent that asked, by its configured name.
    #[serde(default)]
    pub requesting_agent: Option<String>,
    /// Risk class: `low`, `medium`, `high` or `critical`.
    #[serde(default)]
    pub risk: String,
}

/// Terminal approval state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// Operator allowed the action.
    Approved,
    /// Operator refused it.
    Rejected,
    /// The deadline passed.
    Expired,
    /// The owning execution was cancelled.
    Cancelled,
}

/// Projected chat role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    /// Human input.
    User,
    /// Assistant output.
    Assistant,
}

/// Provider-reported token usage for one turn, as a client sums it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TurnUsage {
    /// Prompt tokens the provider billed for, cached or not.
    pub prompt_tokens: u64,
    /// Prompt tokens it served from cache.
    pub cached_tokens: u64,
    /// Completion tokens.
    pub completion_tokens: u64,
    /// Prompt tokens the turn's last model call carried: the request's own
    /// context size, not the sum across its tool-loop calls.
    pub context_tokens: u64,
}

impl TurnUsage {
    /// Prompt tokens the provider did not serve from cache.
    #[must_use]
    pub fn uncached_input(&self) -> u64 {
        self.prompt_tokens.saturating_sub(self.cached_tokens)
    }

    /// Billed input plus output: the figure the desktop's pill counts.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.prompt_tokens + self.completion_tokens
    }

    /// Whether no provider reported a figure for this turn.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

/// One context block the harness auto-injected into a turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextInjectionView {
    /// What was injected: `persona`, `context`, `instructions`, `extension`.
    pub kind: String,
    /// The text the request carried, cut to the transport bound for a
    /// timeline page the way tool text is.
    pub content: String,
    /// The producer the durable source names (`AGENTS.md`, `runtime-context`).
    /// Empty on legacy rows, which fall back to the kind's own label.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
}

/// One segment of a turn's timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessagePart {
    /// This many bytes of `reasoning`, consumed in order by Thinking parts.
    Thinking(usize),
    /// This many bytes of `text`, consumed in order by Content parts.
    Content(usize),
    /// The call at this step of the message's own calls.
    Tool(usize),
}

/// One projected message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageView {
    /// Message identity.
    pub message_id: MessageId,
    /// Role.
    pub role: MessageRole,
    /// Text.
    pub text: String,
    /// The turn's reasoning, when it wrote any.
    #[serde(default)]
    pub reasoning: String,
    /// The order this turn's thinking, text and calls arrived in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<MessagePart>,
    /// When it was committed.
    pub at: DateTime<Utc>,
    /// Execution that produced or consumed it.
    pub execution_id: Option<ExecutionId>,
    /// Whether this message is a compaction checkpoint rather than something
    /// a participant said. The transcript renders it as its own row, and a
    /// resumed turn reads it as background instead of as the reader's words.
    #[serde(default)]
    pub compaction: bool,
    /// Usage the turn behind this assistant message reported, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
    /// Context the harness auto-injected into the turn this row opens.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub injections: Vec<ContextInjectionView>,
    /// Pictures attached to this user row, in the order they were attached.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
}

/// Execution lifecycle (RFC-014).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    /// Accepted, not yet started.
    Queued,
    /// Running normally.
    Running,
    /// Blocked on an operator decision.
    WaitingApproval,
    /// Finished successfully.
    Completed,
    /// Finished with an error.
    Failed,
    /// Cancelled by explicit command.
    Cancelled,
    /// Host restarted while the execution was live. External side effects are
    /// unknown; never retried automatically.
    Interrupted,
    /// Requires an operator to reconcile the unknown outcome.
    NeedsIntervention,
}

/// One projected execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionView {
    /// Execution identity.
    pub execution_id: ExecutionId,
    /// Current state.
    pub status: ExecutionStatus,
    /// When the turn was accepted.
    pub started_at: DateTime<Utc>,
    /// When it reached a terminal state.
    pub finished_at: Option<DateTime<Utc>>,
    /// Failure or interruption detail.
    pub detail: Option<String>,
}

/// Projected approval state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    /// Awaiting an operator.
    Pending,
    /// Approved.
    Approved,
    /// Rejected.
    Rejected,
    /// Deadline passed.
    Expired,
    /// Owning execution cancelled.
    Cancelled,
}

/// One projected approval.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalView {
    /// Approval identity.
    pub approval_id: ApprovalId,
    /// Owning session.
    pub session_id: SessionId,
    /// Owning execution.
    pub execution_id: ExecutionId,
    /// Summary shown to the operator.
    pub summary: String,
    /// Exact action.
    pub action: ApprovalTarget,
    /// Digest to echo back with the decision.
    pub action_digest: ActionDigest,
    /// Status.
    pub status: ApprovalStatus,
    /// Deadline.
    pub expires_at: DateTime<Utc>,
    /// The scope the decision authorises.
    #[serde(default)]
    pub scope: Option<String>,
    /// The capability or action class the request belongs to.
    #[serde(default)]
    pub capability: Option<String>,
    /// The agent that asked, by its configured name.
    #[serde(default)]
    pub requesting_agent: Option<String>,
    /// Risk class: `low`, `medium`, `high` or `critical`.
    #[serde(default)]
    pub risk: String,
}

/// The mark a timeline projection appends to a cut tool text.
pub const TOOL_PREVIEW_MARKER: &str = "… [truncated:";

/// One stored tool row.
/// Turns in one audit page. The terminal scrolls this many at a time, so the
/// Host only materialises a window's calls per request.
pub const AUDIT_PAGE: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrajectoryRowView {
    /// Tool name.
    pub name: String,
    /// The arguments as the model sent them.
    pub args: String,
    /// The output the tool returned, once it returned.
    pub output: Option<String>,
    /// Wall-clock duration once it returned.
    pub ms: Option<u64>,
}

/// One tool call a turn made, as the transcript shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallView {
    /// Execution whose turn made the call.
    #[serde(default)]
    pub execution_id: Option<ExecutionId>,
    /// The assistant message whose turn requested the call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<MessageId>,
    /// Position of the call within its turn, counting from one.
    pub step: u64,
    /// Tool name.
    pub tool: String,
    /// One-line description of the arguments.
    pub summary: String,
    /// The arguments as JSON.
    pub args: String,
    /// Where the call stands.
    pub status: ToolCallStatus,
    /// Output the model received, once the call returned.
    pub output: Option<String>,
    /// Wall-clock duration, once the call returned.
    pub duration_ms: Option<u64>,
    /// When the model asked for the call.
    pub started_at: DateTime<Utc>,
    /// When the call returned.
    pub finished_at: Option<DateTime<Utc>>,
}

/// Where one step of the model's working plan stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanItemStatus {
    /// Not started yet.
    #[default]
    Pending,
    /// The step the model is working on.
    InProgress,
    /// Finished.
    Completed,
}

/// One step of the model's working plan, as a panel draws it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItemView {
    /// Short, human-readable step description.
    pub text: String,
    /// Where the step stands.
    #[serde(default)]
    pub status: PlanItemStatus,
}

/// Where one projected tool call stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    /// The model asked for the call; the tool is running.
    Running,
    /// The call returned a non-error result.
    Completed,
    /// The call returned an error result.
    Failed,
}

/// The session's durable audit counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAuditView {
    /// Turn-opening rows counted.
    pub turns: u64,
    /// Tool calls counted.
    pub calls: u64,
    /// Calls that completed without an error.
    pub ok: u64,
    /// Calls whose stored output is an error.
    pub failed: u64,
}

/// Full projected session state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionProjection {
    /// Session identity.
    pub session_id: SessionId,
    /// Journal sequence this projection represents.
    pub version: u64,
    /// Display title.
    pub title: String,
    /// Creation time.
    pub created_at: DateTime<Utc>,
    /// Last mutation time.
    pub updated_at: DateTime<Utc>,
    /// Transcript.
    pub messages: Vec<MessageView>,
    /// Global row index the loaded window begins at; zero means the whole
    /// transcript is loaded and there is no older page.
    #[serde(default)]
    pub loaded_from: u64,
    /// Tool calls the loaded window leaves out, counted from the start of the
    /// stored transcript.
    #[serde(default)]
    pub tool_offset: u64,
    /// Durable audit counters for the whole conversation.
    #[serde(default)]
    pub audit: SessionAuditView,
    /// Tool calls the session's turns made, oldest first.
    #[serde(default)]
    pub tool_calls: Vec<ToolCallView>,
    /// The model's working plan as it last wrote it, empty before the first
    /// `update_plan` call or after a call that cleared it.
    #[serde(default)]
    pub plan: Vec<PlanItemView>,
    /// Executions, oldest first.
    pub executions: Vec<ExecutionView>,
    /// Approvals, oldest first.
    pub approvals: Vec<ApprovalView>,
    /// Configuration the session's next turns run with.
    #[serde(default)]
    pub config: SessionConfig,
    /// The last compaction outcome, when the session was ever compacted.
    #[serde(default)]
    pub compaction: Option<CompactionOutcomeView>,
    /// The objective the session pursues, once an operator or the model set
    /// one. Absent means this session has no goal.
    #[serde(default)]
    pub goal: Option<SessionGoalView>,
    /// The reader's note about this session, written by `/feedback`. Absent
    /// means no note was ever recorded, which is what makes clearing it
    /// different from storing an empty one.
    #[serde(default)]
    pub feedback: Option<String>,
    /// Whether the session is parked in the workspace's bin.
    #[serde(default)]
    pub trashed: bool,
    /// Whether the session is pinned ahead of the unpinned rows.
    #[serde(default)]
    pub pinned: bool,
    /// Whether the session is archived out of the list.
    #[serde(default)]
    pub archived: bool,
}

/// Where a session's goal stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalState {
    /// Being pursued; rounds may advance.
    #[default]
    Active,
    /// Deliberately stopped, resumable.
    Paused,
    /// The objective is achieved.
    Completed,
    /// Stopped by a concrete condition that must change first.
    Blocked,
}

impl GoalState {
    /// Whether further rounds may be counted from this state.
    #[must_use]
    pub fn is_open(self) -> bool {
        matches!(self, Self::Active)
    }

    /// Whether the goal is settled for good, rather than stopped and resumable.
    #[must_use]
    pub fn is_settled(self) -> bool {
        matches!(self, Self::Completed | Self::Blocked)
    }
}

/// The goal one session pursues, as a client renders it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGoalView {
    /// What the work is for, as one statement.
    pub objective: String,
    /// Where the goal stands.
    pub state: GoalState,
    /// Rounds spent pursuing it.
    #[serde(default)]
    pub rounds: u32,
    /// Cap on rounds; a goal always has one.
    #[serde(default = "default_max_goal_rounds")]
    pub max_rounds: u32,
    /// Why a blocked goal stopped, kept only while it is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
}

/// The round cap a goal takes when it names none.
fn default_max_goal_rounds() -> u32 {
    256
}

impl SessionGoalView {
    /// A fresh goal for `objective`, the way `/goal` creates one.
    #[must_use]
    pub fn active(objective: impl Into<String>) -> Self {
        Self {
            objective: objective.into(),
            state: GoalState::Active,
            rounds: 0,
            max_rounds: default_max_goal_rounds(),
            blocked_reason: None,
        }
    }
}

/// One session's last compaction outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionOutcomeView {
    /// Whether a checkpoint was installed.
    pub ok: bool,
    /// Transcript messages the checkpoint replaced; zero when it failed.
    pub folded: u64,
    /// Checkpoint text, when one was installed.
    pub summary: Option<String>,
    /// Why no checkpoint was installed.
    pub error: Option<String>,
    /// When the Host committed the outcome.
    pub at: DateTime<Utc>,
}

/// Compact session row for pickers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    /// Session identity.
    pub session_id: SessionId,
    /// Title.
    pub title: String,
    /// Version.
    pub version: u64,
    /// Last mutation time.
    pub updated_at: DateTime<Utc>,
    /// Message count.
    pub message_count: usize,
    /// The newest message's first line, if any.
    pub preview: Option<String>,
    /// An execution that is not terminal.
    pub active_execution: Option<ExecutionStatus>,
    /// Number of pending approvals.
    pub pending_approvals: usize,
    /// Whether the session is pinned ahead of the unpinned rows.
    #[serde(default)]
    pub pinned: bool,
    /// Whether the session left the list into the Archived filter.
    #[serde(default)]
    pub archived: bool,
}

/// Host lifecycle phase (RFC-011).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPhase {
    /// Starting up.
    Initializing,
    /// Rebuilding durable state; mutations are refused.
    Recovering,
    /// Accepting commands and queries.
    Ready,
    /// Refusing new work; finishing or interrupting in-flight work.
    Draining,
    /// Stopped cleanly.
    Stopped,
    /// Unusable.
    Failed,
}

/// Host activity, modeled separately from lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostActivity {
    /// No in-flight execution.
    Idle,
    /// At least one execution is running.
    Active,
    /// Running with a recorded degradation (for example executor errors).
    Degraded,
}

/// Host status projection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostStatus {
    /// Host process identity.
    pub instance_id: HostInstanceId,
    /// Workspace served.
    pub workspace_id: WorkspaceId,
    /// Negotiated protocol version.
    pub protocol_version: u16,
    /// Lifecycle phase.
    pub phase: HostPhase,
    /// Activity.
    pub activity: HostActivity,
    /// Current journal head.
    pub journal_head: u64,
    /// Process start time.
    pub started_at: DateTime<Utc>,
    /// Number of non-terminal executions.
    pub active_executions: usize,
}

/// One operation's completion view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationView {
    /// The reference.
    pub operation_id: OperationId,
    /// `session`, `execution` or `approval`.
    pub kind: String,
    /// Domain status string.
    pub status: String,
    /// Owning session, when any.
    pub session_id: Option<SessionId>,
    /// Owning execution, when any.
    pub execution_id: Option<ExecutionId>,
}

/// Reconciliation state for a client whose cursor expired.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    /// Journal head this snapshot represents.
    pub head: u64,
    /// Generation time.
    pub generated_at: DateTime<Utc>,
    /// Every session projection.
    pub sessions: Vec<SessionProjection>,
    /// Host status.
    pub status: HostStatus,
}

/// One client request frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientFrame {
    /// Client-chosen correlation for the response.
    pub request_id: u64,
    /// The request.
    pub request: Request,
}

/// Application requests, independent of transport.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    /// Register the connection. Must be first.
    Hello(Hello),
    /// Mutate state.
    Command(CommandEnvelope),
    /// Read a projection.
    Query(QueryEnvelope),
    /// Invoke a privileged control.
    Control(ControlEnvelope),
    /// Subscribe to durable events.
    Subscribe(Subscribe),
    /// Drop one subscription.
    Unsubscribe {
        /// Subscription handle.
        subscription_id: u64,
    },
    /// Liveness check.
    Ping,
}

/// One Host response frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseFrame {
    /// Echo of the client's request correlation.
    pub request_id: u64,
    /// The response.
    pub response: Response,
}

/// Responses to application requests.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    /// Registration succeeded.
    Welcome(Welcome),
    /// Mutating request outcome.
    Command(CommandOutcome),
    /// Query result.
    Query(QueryResult),
    /// Subscription established.
    Subscribed(Subscribed),
    /// Cursor outside the replay window.
    CursorExpired(CursorExpired),
    /// Subscription dropped.
    Unsubscribed {
        /// Subscription handle.
        subscription_id: u64,
    },
    /// A query was refused; no projection is disclosed.
    QueryRejected(Rejection),
    /// Liveness response.
    Pong,
    /// Transport or protocol error.
    Error(ProtocolError),
}

/// A protocol-level error response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolError {
    /// Machine-readable class.
    pub code: ProtocolErrorCode,
    /// Human-readable detail.
    pub message: String,
}

/// Protocol error classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolErrorCode {
    /// Dialect version mismatch.
    ProtocolVersion,
    /// Peer identity is not authorized.
    Unauthorized,
    /// Malformed frame or request.
    BadRequest,
    /// Frame exceeded the adapter bound.
    FrameTooLarge,
    /// Request budget exhausted.
    RateLimited,
    /// Host not ready for this request.
    NotReady,
    /// Unexpected internal failure.
    Internal,
}

impl ProtocolErrorCode {
    /// A short stable string for logs and client-side errors.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProtocolVersion => "protocol_version",
            Self::Unauthorized => "unauthorized",
            Self::BadRequest => "bad_request",
            Self::FrameTooLarge => "frame_too_large",
            Self::RateLimited => "rate_limited",
            Self::NotReady => "not_ready",
            Self::Internal => "internal",
        }
    }
}

/// One frame the Host sends, including asynchronous events.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerFrame {
    /// Response to a client request.
    Response(ResponseFrame),
    /// One committed event for a subscription.
    Event {
        /// Subscription handle.
        subscription_id: u64,
        /// The committed event.
        event: Box<EventEnvelope>,
    },
    /// One non-durable fact from a running turn.
    Activity {
        /// Subscription handle.
        subscription_id: u64,
        /// Session whose turn reported it.
        session_id: SessionId,
        /// Execution whose turn reported it.
        execution_id: ExecutionId,
        /// What the turn reported.
        activity: ExecutionActivity,
    },
    /// This subscriber fell behind and missed activity.
    ActivityReset {
        /// Subscription handle.
        subscription_id: u64,
    },
    /// The subscription ended; the client should resubscribe from its cursor.
    SubscriptionClosed {
        /// Subscription handle.
        subscription_id: u64,
        /// Why it ended.
        reason: SubscriptionClosedReason,
    },
}

/// What a running turn reports between its acceptance and its terminal fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionActivity {
    /// More assistant text arrived. Deltas concatenate in arrival order.
    AssistantText {
        /// The next piece of the answer.
        text: String,
    },
    /// More reasoning arrived. Deltas concatenate in arrival order.
    AssistantReasoning {
        /// The next piece of the trace.
        text: String,
    },
}

/// Why a subscription ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionClosedReason {
    /// The connection's bounded event queue overflowed. Durable events remain
    /// available by replay from the client's last cursor.
    SlowConsumer,
    /// The Host is stopping.
    HostShutdown,
    /// The client asked to unsubscribe.
    ClientUnsubscribed,
}

impl SessionProjection {
    /// Compact summary for pickers.
    #[must_use]
    pub fn summary(&self) -> SessionSummary {
        let active = self
            .executions
            .iter()
            .rev()
            .find(|execution| {
                matches!(
                    execution.status,
                    ExecutionStatus::Queued
                        | ExecutionStatus::Running
                        | ExecutionStatus::WaitingApproval
                )
            })
            .map(|execution| execution.status);
        let preview = self.messages.last().map(|message| {
            let first = message.text.lines().next().unwrap_or_default().trim();
            if first.chars().count() > 80 {
                let text: String = first.chars().take(80).collect();
                format!("{text}…")
            } else {
                first.to_string()
            }
        });
        SessionSummary {
            session_id: self.session_id,
            title: self.title.clone(),
            version: self.version,
            updated_at: self.updated_at,
            message_count: self.messages.len(),
            preview,
            active_execution: active,
            pending_approvals: self
                .approvals
                .iter()
                .filter(|approval| approval.status == ApprovalStatus::Pending)
                .count(),
            pinned: self.pinned,
            archived: self.archived,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_approval_frame_defaults_the_new_scope_fields() {
        let view = ApprovalView {
            approval_id: ApprovalId::new(),
            session_id: SessionId::new(),
            execution_id: ExecutionId::new(),
            summary: "write the build".to_string(),
            action: ApprovalTarget {
                tool: "files".to_string(),
                action: "write".to_string(),
                resource: Some("build".to_string()),
            },
            action_digest: ActionDigest::of(&"files.write"),
            status: ApprovalStatus::Pending,
            expires_at: Utc::now(),
            scope: Some("workspace".to_string()),
            capability: Some("files.write".to_string()),
            requesting_agent: Some("bsh".to_string()),
            risk: "high".to_string(),
        };
        let mut value = serde_json::to_value(&view).expect("the view serializes");
        for key in ["scope", "capability", "requesting_agent", "risk"] {
            value.as_object_mut().expect("an object").remove(key);
        }
        let decoded: ApprovalView =
            serde_json::from_value(value).expect("the old shape still decodes");
        assert_eq!(decoded.scope, None);
        assert_eq!(decoded.capability, None);
        assert_eq!(decoded.requesting_agent, None);
        assert!(decoded.risk.is_empty());
        assert_eq!(decoded.action_digest, view.action_digest);
        assert_eq!(decoded.expires_at, view.expires_at);
    }

    #[test]
    fn an_older_approval_request_defaults_the_new_scope_fields() {
        let request = ApprovalRequest {
            summary: "run a turn".to_string(),
            action: ApprovalTarget {
                tool: "turn".to_string(),
                action: "execute".to_string(),
                resource: None,
            },
            expires_in_secs: 60,
            scope: Some("workspace".to_string()),
            capability: Some("turn.execute".to_string()),
            requesting_agent: Some("bsh".to_string()),
            risk: "critical".to_string(),
        };
        let mut value = serde_json::to_value(&request).expect("the request serializes");
        for key in ["scope", "capability", "requesting_agent", "risk"] {
            value.as_object_mut().expect("an object").remove(key);
        }
        let decoded: ApprovalRequest =
            serde_json::from_value(value).expect("the old shape still decodes");
        assert_eq!(decoded.scope, None);
        assert_eq!(decoded.capability, None);
        assert_eq!(decoded.requesting_agent, None);
        assert!(decoded.risk.is_empty());
    }

    #[test]
    fn a_subagent_row_without_a_phase_keeps_its_status_vocabulary() {
        let run = SubagentRunView {
            id: "sub-1".to_string(),
            session: "session".to_string(),
            parent: "session".to_string(),
            depth: 1,
            title: "inspect".to_string(),
            prompt: "look".to_string(),
            status: "running".to_string(),
            phase: "working".to_string(),
            ..SubagentRunView::default()
        };
        let mut value = serde_json::to_value(&run).expect("the run serializes");
        value.as_object_mut().expect("an object").remove("phase");
        let decoded: SubagentRunView =
            serde_json::from_value(value).expect("an older frame decodes");
        assert!(decoded.phase.is_empty());
        assert_eq!(decoded.status, "running");
        assert_eq!(decoded.depth, 1);
    }

    #[test]
    fn an_extension_capability_without_a_state_keeps_its_decision() {
        let capability = ExtensionCapabilityView {
            capability: "memory.write".to_string(),
            allowed: true,
            state: "granted".to_string(),
            ..ExtensionCapabilityView::default()
        };
        let mut value = serde_json::to_value(&capability).expect("the row serializes");
        value.as_object_mut().expect("an object").remove("state");
        let decoded: ExtensionCapabilityView =
            serde_json::from_value(value).expect("an older frame decodes");
        assert!(decoded.state.is_empty());
        assert!(decoded.allowed);
    }

    /// Standard padded base64 whose decoded length is `decoded` bytes.
    fn base64_of_len(decoded: usize) -> String {
        let len = decoded.div_ceil(3) * 4;
        let pad = match decoded % 3 {
            0 => 0,
            1 => 2,
            _ => 1,
        };
        let mut body = "A".repeat(len - pad);
        body.push_str(&"=".repeat(pad));
        body
    }

    fn image_named(size: usize) -> ImageAttachment {
        ImageAttachment {
            name: "shot.png".to_string(),
            mime: "image/png".to_string(),
            base64: base64_of_len(size),
        }
    }

    #[test]
    fn the_default_frame_fits_a_message_at_the_image_limits() {
        assert_eq!(
            DEFAULT_MAX_FRAME_BYTES,
            MAX_MESSAGE_IMAGE_BYTES + MESSAGE_FRAME_OVERHEAD_BYTES
        );
        const {
            assert!(DEFAULT_MAX_FRAME_BYTES > MAX_MESSAGE_IMAGE_BYTES);
        }
    }

    #[test]
    fn one_picture_boundary_is_checked_against_the_decoded_count() {
        assert!(check_message_images(&[image_named(MAX_IMAGE_BYTES - 1)]).is_ok());
        assert!(check_message_images(&[image_named(MAX_IMAGE_BYTES)]).is_ok());
        let error = check_message_images(&[image_named(MAX_IMAGE_BYTES + 1)])
            .expect_err("one byte past the picture ceiling");
        assert!(
            matches!(error, ImageLimitError::ImageTooLarge { bytes, max, .. }
                if bytes == MAX_IMAGE_BYTES + 1 && max == MAX_IMAGE_BYTES),
            "{error:?}"
        );
    }

    #[test]
    fn the_message_encoded_total_is_a_cumulative_limit() {
        let first = ImageAttachment {
            name: "first.png".to_string(),
            mime: "image/png".to_string(),
            base64: "A".repeat(16 * 1024 * 1024),
        };
        let second = ImageAttachment {
            name: "second.png".to_string(),
            mime: "image/png".to_string(),
            base64: "A".repeat(14 * 1024 * 1024 - 4),
        };
        assert!(
            check_message_images(&[first.clone(), second.clone()]).is_ok(),
            "just under the message ceiling is accepted"
        );
        let mut exact = second.clone();
        exact.base64.push_str("AAAA");
        assert!(
            check_message_images(&[first.clone(), exact.clone()]).is_ok(),
            "the exact message ceiling is accepted"
        );
        exact.base64.push_str("AAAA");
        let error = check_message_images(&[first.clone(), exact])
            .expect_err("the cumulative encoded total crossed the ceiling");
        assert!(
            matches!(error, ImageLimitError::MessageTooLarge { bytes, max }
                if bytes == MAX_MESSAGE_IMAGE_BYTES + 4 && max == MAX_MESSAGE_IMAGE_BYTES),
            "{error:?}"
        );
    }

    #[test]
    fn the_image_count_boundary_is_checked_before_payloads() {
        let exact: Vec<ImageAttachment> = (0..MAX_MESSAGE_IMAGES).map(|_| image_named(3)).collect();
        assert!(check_message_images(&exact).is_ok());
        let mut over = exact;
        over.push(image_named(3));
        let error = check_message_images(&over).expect_err("one picture past the count ceiling");
        assert!(
            matches!(error, ImageLimitError::TooMany { count, max }
                if count == MAX_MESSAGE_IMAGES + 1 && max == MAX_MESSAGE_IMAGES),
            "{error:?}"
        );
    }

    #[test]
    fn malformed_base64_is_refused_after_the_size_bounds_are_met() {
        let mut image = image_named(3);
        image.base64 = "not base64".to_string();
        let error = check_message_images(&[image]).expect_err("malformed base64");
        assert!(
            matches!(error, ImageLimitError::Malformed { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn a_welcome_without_image_limits_defaults_to_the_contract() {
        let welcome = Welcome {
            protocol_version: PROTOCOL_VERSION,
            instance_id: HostInstanceId::new(),
            client_instance_id: ClientInstanceId::new(),
            principal: PrincipalView {
                id: "local:1".to_string(),
                kind: PrincipalKind::LocalUser,
                display: "reader".to_string(),
            },
            workspace_id: WorkspaceId::new(),
            capabilities: Vec::new(),
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            max_image_bytes: MAX_IMAGE_BYTES,
            max_message_image_bytes: MAX_MESSAGE_IMAGE_BYTES,
            max_message_images: MAX_MESSAGE_IMAGES,
        };
        let mut value = serde_json::to_value(&welcome).expect("the welcome serializes");
        let object = value.as_object_mut().expect("an object");
        object.remove("max_frame_bytes");
        object.remove("max_image_bytes");
        object.remove("max_message_image_bytes");
        object.remove("max_message_images");
        let decoded: Welcome =
            serde_json::from_value(value).expect("an older Host's welcome decodes");
        assert_eq!(decoded.max_frame_bytes, DEFAULT_MAX_FRAME_BYTES);
        assert_eq!(decoded.max_image_bytes, MAX_IMAGE_BYTES);
        assert_eq!(decoded.max_message_image_bytes, MAX_MESSAGE_IMAGE_BYTES);
        assert_eq!(decoded.max_message_images, MAX_MESSAGE_IMAGES);
    }
}
