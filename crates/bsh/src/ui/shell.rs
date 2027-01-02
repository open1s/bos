//! The root view: state ownership, layout, and the streaming pump.

use std::collections::BTreeSet;
use std::sync::Arc;

use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::text::TextViewState;
use gpui_kit::*;

use super::DivExt;
use super::paging::{PageFlow, PageKey};
use super::settings::{SettingsInputs, SkillFilter, TrustConfirm, VaultInputs};
use crate::runner::AgentEvent;
use crate::settings::mcp::McpScope;
use crate::state::{AppState, Overlay};
use crate::store::{OlderPage, TracePage};

/// How close to the end still counts as following the tail, in pixels.
const TAIL_EPSILON: f32 = 24.0;

/// How long a message row shows the copy check before returning to the glyph.
const COPY_FLASH: std::time::Duration = std::time::Duration::from_millis(1_000);

/// How long the settings footer's save confirmation stays on screen.
const SETTINGS_TOAST: std::time::Duration = std::time::Duration::from_secs(4);

/// How long a FAILED save's confirmation stays on screen.
const SETTINGS_TOAST_FAILED: std::time::Duration = std::time::Duration::from_secs(8);

/// How far a drag must travel before it counts as a selection rather than a click.
pub(crate) const SELECTION_DRAG_PX: f32 = 3.0;

// Bodies parsed since the process started, for the cache test.
#[cfg(test)]
thread_local! {
    static BODIES_PARSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many markdown bodies this thread has parsed.
#[cfg(test)]
pub(crate) fn bodies_parsed() -> usize {
    BODIES_PARSED.with(|parsed| parsed.get())
}

/// Which painted body a parsed markdown state belongs to.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum BodySlot {
    /// A message-level body: the kind tag (`BODY`, `THINK`, `COMPACTION`) and
    /// the index of the message row the body is painted in.
    Row(u8, usize),
    /// A tool step's code body: the message index, the tool index within it,
    /// and whether this is the step's output rather than its arguments.
    Step {
        /// The message row the step sits in.
        message: usize,
        /// The tool call's index within that row.
        tool: usize,
        /// Whether this body is the step's output (rather than its call).
        out: bool,
    },
    /// One segment of a turn's timeline: the kind tag, the message row, and the
    /// part index within it.
    Segment(u8, usize, usize),
    /// One auto-injection body: the message row and the injection's index within
    /// it, because a row can carry several sources and each scrolls alone.
    Inject {
        /// The message row the injection sits in.
        message: usize,
        /// The injection's index within that row.
        source: usize,
    },
}

/// The parsed markdown bodies still in use: text, the frame that last drew it,
/// and the state that parsed it.
type BodyStates = std::collections::BTreeMap<BodySlot, (String, u64, Entity<TextViewState>)>;

/// How many parsed markdown bodies the shell keeps, in age order.
const BODY_STATES_MAX: usize = 48;

/// One open body's eased scroll.
pub(crate) struct BodyScroll {
    /// The body's scroller: the range it can move in, and where it paints.
    handle: ScrollHandle,
    /// Where its offset is heading.
    smooth: super::smooth::Smooth,
    /// The offset the last frame painted. GPUI applies a wheel delta before the
    /// listener runs, so the handler measures that jump against this to take it
    /// back and ease from where the text actually is.
    last: f32,
    /// The frame that last drew this body, for the cache's age.
    seen: u64,
}

/// The open bodies' eased scrolls, by the slot each body is painted in.
type BodyScrolls = std::collections::BTreeMap<BodySlot, BodyScroll>;

/// Whether a pointer gesture travelled far enough to be a SELECTION drag.
pub(crate) fn selection_drag(dx: f32, dy: f32) -> bool {
    (dx * dx + dy * dy).sqrt() >= SELECTION_DRAG_PX
}

/// The MIME type and file extension one clipboard image format is sent as.
fn clipboard_image_mime(format: gpui_kit::ImageFormat) -> Option<(&'static str, &'static str)> {
    match format {
        gpui_kit::ImageFormat::Png => Some(("image/png", "png")),
        gpui_kit::ImageFormat::Jpeg => Some(("image/jpeg", "jpg")),
        gpui_kit::ImageFormat::Webp => Some(("image/webp", "webp")),
        gpui_kit::ImageFormat::Gif => Some(("image/gif", "gif")),
        _ => None,
    }
}

/// One clipboard image in a form a provider decodes.
fn normalized_clipboard_image(
    format: gpui_kit::ImageFormat,
    bytes: &[u8],
) -> Option<(&'static str, &'static str, std::borrow::Cow<'_, [u8]>)> {
    if let Some((mime, extension)) = clipboard_image_mime(format) {
        return Some((mime, extension, std::borrow::Cow::Borrowed(bytes)));
    }
    let decoded = image::load_from_memory(bytes).ok()?;
    let mut png = std::io::Cursor::new(Vec::new());
    decoded.write_to(&mut png, image::ImageFormat::Png).ok()?;
    Some((
        "image/png",
        "png",
        std::borrow::Cow::Owned(png.into_inner()),
    ))
}

/// The row text one classified compaction failure earns.
pub(crate) fn compact_failure_text(
    lang: crate::i18n::Lang,
    failure: &agent::agent::context::CompactionFailure,
) -> String {
    use agent::agent::context::CompactionFailure;
    match failure {
        CompactionFailure::Provider {
            detail,
            over_window,
        } => {
            let key = if *over_window {
                "slash.compactProviderWindow"
            } else {
                "slash.compactProvider"
            };
            crate::i18n::tr_args(lang, key, &[("error", detail.clone())])
        }
        CompactionFailure::MissingCredential { detail } => crate::i18n::tr_args(
            lang,
            "slash.compactNoCredential",
            &[("error", detail.clone())],
        ),
        CompactionFailure::EmptySummary => lang.tr("slash.compactEmpty"),
        CompactionFailure::IncompleteCheckpoint { reason } => crate::i18n::tr_args(
            lang,
            "slash.compactIncomplete",
            &[("reason", reason.clone())],
        ),
        CompactionFailure::InconclusiveCheckpoint { reason } => crate::i18n::tr_args(
            lang,
            "slash.compactInconclusive",
            &[("reason", reason.clone())],
        ),
        CompactionFailure::NotSmaller {
            framed_tokens,
            span_tokens,
        } => crate::i18n::tr_args(
            lang,
            "slash.compactNotSmaller",
            &[
                ("framed", framed_tokens.to_string()),
                ("span", span_tokens.to_string()),
            ],
        ),
    }
}

/// The row text any non-classified compaction error earns.
pub(crate) fn compact_error_text(lang: crate::i18n::Lang, error: &agent::AgentError) -> String {
    match error {
        agent::AgentError::Compaction(failure) => compact_failure_text(lang, failure),
        other => crate::i18n::tr_args(lang, "slash.compactFailed", &[("error", other.to_string())]),
    }
}

/// The window's only view.
/// The custom preset editor: one TOML buffer keyed by preset id.
pub(crate) struct PresetEditor {
    pub(crate) id: String,
    pub(crate) text: Entity<TextareaState>,
}

/// The confirmation a footer Save leaves beside the Save control.
pub(crate) struct SettingsToast {
    /// What the reader reads; the failure variant carries the write error.
    pub(crate) text: String,
    /// Whether this reports a failure, so the pill's ink and glyph say so.
    pub(crate) failed: bool,
    /// The save that produced it. A later save REPLACES this one, and the
    /// earlier save's expiry timer must not clear the newer confirmation -
    /// which is why the timer compares it before clearing.
    pub(crate) seq: u64,
}

/// What became of one submission.
enum Submit {
    /// Queued behind a running turn.
    Accepted,
    /// A new turn whose user row is already in the session: the build that
    /// starts it is left to the caller, so a keystroke can paint the row first.
    Turn(Box<PendingTurn>),
    /// Refused before a turn opened, with the attachments to put back.
    Refused(Vec<crate::state::Attachment>),
}

/// One submitted turn whose row is on screen and whose build has not run.
///
/// `caps::build_agent_for_session_*` and the extension projections behind it
/// read skills, tool schemas and extension manifests: measured at ~90ms of
/// every send, against ~2ms for the frame that draws the message. Building it
/// after that frame is what makes Enter show the reader their own message at
/// once.
struct PendingTurn {
    id: String,
    input: react::llm::Content,
    transcript: Vec<crate::model::ChatMessage>,
    budget: usize,
}

/// One foreground task the shell owns, plus how to detach its waker.
struct ForegroundTask {
    task: Task<()>,
    close: Option<Box<dyn Fn()>>,
}

/// The reader's in-progress answers on one ask_user card: which step is on
/// screen and the picks made at every step. Transient UI state; the settled
/// answers live on the message's question block.
#[derive(Debug, Clone, Default)]
pub(crate) struct QuestionProgress {
    /// The question currently on screen.
    pub(crate) step: usize,
    /// One pick list per question, in step order.
    pub(crate) picks: Vec<Vec<String>>,
}

/// How far the market download running now has got: the bytes on disk and the
/// archive size the server named, 0 when it named none. The download thread
/// writes it and the installing label reads it on each repaint, so a slow
/// archive shows it is moving instead of looking hung.
#[derive(Debug, Clone, Default)]
pub(crate) struct MarketDownloadProgress {
    received: std::sync::Arc<std::sync::atomic::AtomicU64>,
    total: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl MarketDownloadProgress {
    pub(crate) fn report(&self, received: u64, total: Option<u64>) {
        self.received
            .store(received, std::sync::atomic::Ordering::Relaxed);
        self.total
            .store(total.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
    }

    /// Bytes received and the archive's size, when the server named one.
    pub(crate) fn read(&self) -> (u64, Option<u64>) {
        let received = self.received.load(std::sync::atomic::Ordering::Relaxed);
        let total = self.total.load(std::sync::atomic::Ordering::Relaxed);
        (received, (total > 0).then_some(total))
    }

    pub(crate) fn reset(&self) {
        self.report(0, None);
    }
}

pub(crate) struct Shell {
    /// The model list the last successful fetch returned, if any.
    pub(crate) models_fetched: Option<Vec<String>>,
    /// Context windows the last successful fetch named, keyed by model id.
    pub(crate) models_fetched_windows: std::collections::BTreeMap<String, u32>,
    /// Whether the last fetch failed, which the pane explains.
    pub(crate) models_fetch_failed: bool,
    /// Whether the last fetch was asked for with no base URL.
    pub(crate) models_fetch_needs_base_url: bool,
    /// Whether a fetch is still in flight, so the trigger names the ask
    /// rather than repeating the request it is already running.
    pub(crate) models_fetching: bool,
    /// The fetched model ids currently ticked in the picker.
    pub(crate) models_selected: std::collections::BTreeSet<String>,
    /// All shell state.
    pub(crate) state: AppState,
    /// Foreground tasks this shell OWNS, so dropping it cancels them.
    foreground_tasks: Vec<ForegroundTask>,
    /// The host.runs service this shell installed, if any.
    pub(crate) task_runs: Option<Arc<crate::ui::task_runs::TaskRuns>>,
    /// The Tasks graph's zoom, 0.5 to 2.0.
    pub(crate) graph_zoom: f32,
    /// Whether the Tasks tab shows the run graph (true) or the store list.
    pub(crate) graph_tree: bool,
    /// The Tasks graph's pan, in pixels.
    pub(crate) graph_pan: (f32, f32),
    /// A pan in flight: the pan and mouse position when the drag began.
    pub(crate) graph_pan_drag: Option<((f32, f32), (f32, f32))>,
    /// The task graph node whose inspector is open.
    pub(crate) graph_selected: Option<String>,
    /// The durable task board, reached from the List view's header.
    pub(crate) graph_board: bool,
    /// Sessions with an extension-started run in flight, by run id.
    task_run_sessions: std::collections::BTreeMap<String, String>,
    /// Peer tasks this shell is running, by session.
    peer_task_runs: std::collections::BTreeMap<String, String>,
    /// The clamped deadline (unix ms) of each running peer task, by session.
    peer_task_deadlines: std::collections::BTreeMap<String, u64>,
    /// Objective delegations this shell is running, by session.
    peer_delegation_runs: std::collections::BTreeMap<String, String>,
    /// The composer's text engine.
    pub(crate) composer: Entity<TextareaState>,
    /// The placeholder key the composer currently carries, so the refresh only
    /// runs when the phase (hero, conversation, plan mode) actually flips.
    placeholder_key: &'static str,
    /// The field width and language the placeholder was fitted to.
    placeholder_fit: Option<(u32, crate::i18n::Lang)>,
    /// Whether the to-do panel's list is expanded. The reference starts it
    /// collapsed and keeps the state per mounted panel, not per session.
    pub(crate) todo_open: bool,
    /// The queue row's inline editor. The reference edits one queued row at a
    /// time, so a single engine serves the whole list.
    pub(crate) queue_edit: Entity<TextareaState>,
    /// The queued row being edited, named by its identity; None when none is.
    pub(crate) queue_edit_for: Option<u64>,
    /// Whether the queue dock's list is expanded. The reference starts it
    /// collapsed and shows a lone waiting message regardless.
    pub(crate) queue_open: bool,
    /// The session-name search field.
    pub(crate) search: Entity<InputState>,
    /// The plugin-name filter on the plugin list pane.
    pub(crate) plugin_search: Entity<InputState>,
    /// The egress allowlist entry field in the policy pane.
    pub(crate) policy_entry: Entity<InputState>,
    /// The default-model picker's search field.
    pub(crate) default_model_query: Entity<InputState>,
    /// Whether the default-model picker's list is expanded.
    pub(crate) default_model_open: bool,
    /// The browser pane's address bar.
    pub(crate) browser_url: Entity<InputState>,
    /// The federation pane's node-name field.
    pub(crate) federation_name: Entity<InputState>,
    /// The federation pane's expose search field.
    pub(crate) federation_expose_search: Entity<InputState>,
    /// The federation pane's capability search field.
    pub(crate) federation_capability_search: Entity<InputState>,
    /// The federation pane's knowledge query field.
    pub(crate) federation_knowledge: Entity<InputState>,
    /// The federation pane's knowledge publication payload.
    pub(crate) federation_knowledge_payload: Entity<InputState>,
    /// The federation pane's remote-task step cap.
    pub(crate) federation_task_steps: Entity<InputState>,
    /// The federation pane's remote-task token cap.
    pub(crate) federation_task_tokens: Entity<InputState>,
    /// The federation pane's remote-task deadline cap, in milliseconds.
    pub(crate) federation_task_deadline: Entity<InputState>,
    /// The memory pane's search field.
    pub(crate) memory_query: Entity<InputState>,
    /// The memory pane's add-record field.
    pub(crate) memory_add_input: Entity<InputState>,
    /// The memory pane's edit/supersede field.
    pub(crate) memory_edit_input: Entity<InputState>,
    /// The browser pane's view, rebuilt only when the browser changed.
    pub(crate) browser_pane: Option<crate::browser::PaneView>,
    /// The URL the address bar was last filled from, so a frame that did not
    /// navigate never rewrites the field the reader is typing in.
    pub(crate) browser_shown_url: String,
    /// The browser revision browser_pane was built from.
    pub(crate) browser_rev: u64,
    /// The frame sequence the pane last turned into an image.
    pub(crate) browser_frame_seq: u64,
    /// The live page's newest frame, decoded off the render path.
    pub(crate) browser_render: Option<std::sync::Arc<gpui_kit::RenderImage>>,
    /// Replaced frames whose sprite-atlas entry still has to be released.
    pub(crate) browser_render_stale: Vec<std::sync::Arc<gpui_kit::RenderImage>>,
    /// The pixel size of the frame that is drawn.
    pub(crate) browser_frame_size: (u32, u32),
    /// Where the page frame was laid out, so a pointer position on the window
    /// can become a position on the page.
    pub(crate) browser_bounds: std::rc::Rc<std::cell::Cell<Option<Bounds<Pixels>>>>,
    /// The window's device scale factor as of the last prepaint, so the
    /// engine's capture matches the screen one texture pixel to one screen
    /// pixel. Read where the bounds are read, applied with them.
    pub(crate) browser_scale: std::rc::Rc<std::cell::Cell<f32>>,
    /// When the last hover move was forwarded to the page.
    pub(crate) browser_last_move: Option<std::time::Instant>,
    /// The viewport the pane wants applied, once a geometry tick saw a
    /// different one. Applied OFF the UI thread at
    /// [`BROWSER_RESIZE_EVERY`](super::right_panel::BROWSER_RESIZE_EVERY),
    /// because a resize is a CDP round trip and a pane drag moves the bounds
    /// every frame.
    pub(crate) browser_resize_want: Option<(u32, u32, f32)>,
    /// When the last viewport override was applied, the rate limit for the
    /// next one.
    pub(crate) browser_resize_at: Option<std::time::Instant>,
    /// The page frame's keyboard focus. A press takes it, so the page receives
    /// keys only while the reader is actually in the page.
    pub(crate) browser_focus: FocusHandle,
    /// Which button of a press that started INSIDE the page frame is still down.
    pub(crate) browser_pressed: Option<MouseButton>,
    /// The last press, so its release can carry the platform's click count.
    pub(crate) browser_click: Option<super::right_panel::BrowserClick>,
    /// The chord the held gesture was made with.
    pub(crate) browser_modifiers: gpui_kit::Modifiers,
    /// The native browser view: WKWebView on macOS, WebView2 on Windows,
    /// WebKitGTK on Linux (X11 only).
    pub(crate) browser_webview: Option<gpui_kit::Entity<gpui_webview::WebView>>,
    /// A build is already deferred for a later frame, so render asks once.
    pub(crate) browser_webview_pending: bool,
    /// The native view's script channel: the agent tools queue commands here
    /// and this pane's clock runs them on the UI thread.
    pub(crate) browser_script: std::sync::Arc<crate::browser::script::ScriptBridge>,
    /// The last text the page received as a KEY.
    pub(crate) browser_typed: Option<(std::time::Instant, String)>,
    /// The preset card whose config details are expanded, if any.
    pub(crate) preset_details: Option<String>,
    /// The preset card whose Advanced block is expanded, if any. Mode details
    /// opens with this closed, so the card leads with its mode.
    pub(crate) preset_advanced: Option<String>,
    /// The custom preset being edited as TOML, if any.
    pub(crate) preset_editor: Option<PresetEditor>,
    /// The parse error from the last preset editor save.
    pub(crate) preset_editor_error: Option<String>,
    /// The Trajectory tab's own search field.
    pub(crate) traj_search: Entity<InputState>,
    /// Whether the timeline draws each block at its ACTUAL duration.
    pub(crate) traj_actual_duration: bool,
    /// Whether the timeline places blocks at their REAL timestamps rather than
    /// in sequence. The reference ships this switch hidden; bsh keeps the same
    /// four projections the pair produces (sequence / time / duration / actual).
    pub(crate) traj_actual_time: bool,
    /// Whether every turn in the trajectory table is folded to its summary row.
    pub(crate) traj_turns_collapsed: bool,
    /// Whether every assistant step in the trajectory table is folded.
    pub(crate) traj_calls_collapsed: bool,
    /// Whether the pointer is over a collapsed-turn summary row.
    pub(crate) traj_summary_hover: bool,
    /// The selected trajectory event (an index into the rendered log).
    /// Whether Trajectory opens on the run/step design instead of the timeline.
    pub(crate) traj_runs: bool,
    /// The run view's step page. A run can hold thousands of steps.
    pub(crate) traj_run_page: usize,
    /// The run (turn) the run view is showing; none follows the newest.
    pub(crate) traj_run: Option<usize>,
    pub(crate) traj_select: Option<usize>,
    /// The detail panel's tab: 0 summary, 1 preview, 2 raw, 3 source.
    pub(crate) traj_tab: usize,
    /// What the trajectory search field holds, kept beside the entity so the
    /// view can filter without reading it per row.
    pub(crate) traj_query: String,
    /// The trajectory lane track's width as of the last prepaint, in logical
    /// pixels.
    pub(crate) traj_lane_w: std::rc::Rc<std::cell::Cell<Option<f32>>>,
    /// The Audit tab's own search field.
    /// Whether Audit opens on the flat event table instead of the turn list.
    pub(crate) audit_table: bool,
    /// Result filter: 0 all, 1 success, 2 denied/failed.
    pub(crate) audit_result: usize,
    /// Time range: 0 all, 1 the last 24 hours.
    pub(crate) audit_range: usize,
    /// The flat event row the table's inspector shows.
    pub(crate) audit_event: Option<usize>,
    pub(crate) audit_search: Entity<InputState>,
    /// Which measure the audit toolbar shows: 0 duration, 1 turns, 2 calls.
    pub(crate) audit_mode: usize,
    /// What the audit search field holds, kept beside the entity so the view
    /// can filter without reading it per row.
    pub(crate) audit_query: String,
    /// Optional category filter for the audit call list.
    pub(crate) audit_category: Option<crate::runtime::audit_view::AuditCategory>,
    /// Current page of expanded or searched audit turns.
    pub(crate) audit_page: usize,
    /// The turns the reader has opened, by 1-based turn number.
    pub(crate) audit_turn_open: BTreeSet<usize>,
    /// The calls the reader has opened, by (turn, call) position.
    pub(crate) audit_open: BTreeSet<(usize, usize)>,
    /// The calls whose full stored text is showing.
    pub(crate) audit_full: BTreeSet<(usize, usize)>,
    /// Number of matching calls currently exposed for each expanded turn.
    pub(crate) audit_call_limits: std::collections::BTreeMap<usize, usize>,
    /// The model-id filter on the fetched-model picker.
    pub(crate) picker_search: Entity<InputState>,
    /// The Show All Tabs search field.
    pub(crate) catalog_query: Entity<InputState>,
    /// What that field holds, mirrored so the catalogue filters without reading
    /// the input on every card.
    pub(crate) catalog_query_text: String,
    /// The Show All Tabs category filter.
    pub(crate) catalog_filter: super::right_panel::CatalogFilter,
    /// The right pane's Finder-style search field.
    pub(crate) right_search: Entity<InputState>,
    /// What the right-pane search field holds, mirrored for render.
    pub(crate) right_search_text: String,
    /// Which right-pane items that field searches.
    pub(crate) right_search_scope: super::right_panel::RightSearchScope,
    /// The task-name filter on the Automation tasks pane.
    pub(crate) task_search: Entity<InputState>,
    /// The name/id filter on the Installed extensions pane.
    pub(crate) extension_search: Entity<InputState>,
    /// The name/description filter on the Tools and skills tab.
    pub(crate) tools_search: Entity<InputState>,
    /// The new-task name field.
    pub(crate) task_name: Entity<InputState>,
    /// The new-task instruction field.
    pub(crate) task_prompt: Entity<InputState>,
    /// The new-task repeat interval in minutes.
    pub(crate) task_every: Entity<InputState>,
    /// The status filter: 0 all, 1 enabled, 2 inactive.
    pub(crate) task_filter: usize,
    /// The task whose delete control is awaiting confirmation.
    pub(crate) task_delete: Option<String>,
    /// The permission mode awaiting the full-access risk gate, if any.
    pub(crate) permission_confirm: Option<String>,
    /// The installed package awaiting the trust confirmation, if any.
    pub(crate) trust_confirm: Option<TrustConfirm>,
    /// Why the last trust decision could not be saved, shown in that dialog.
    pub(crate) trust_error: Option<String>,
    /// Set when the Show coding view toggle could not be saved, so the row can
    /// report the reference's own `developerTools.error` beside it.
    pub(crate) developer_tools_failed: bool,
    /// The footer Save's confirmation, or none when nothing was saved this
    /// visit. At most ONE: a repeated save refreshes this instead of stacking a
    /// second notice.
    /// The settings file's last-write instant, read when the dialog opens.
    pub(crate) settings_activity_at: Option<u64>,
    /// The settings nav's own filter field.
    pub(crate) settings_search: Entity<InputState>,
    /// The settings nav filter; empty shows every cell.
    pub(crate) settings_query: String,
    pub(crate) settings_toast: Option<SettingsToast>,
    /// The generation of `settings_toast`, so a later save can tell the earlier
    /// save's expiry timer that its confirmation is gone.
    pub(crate) settings_toast_seq: u64,
    /// Whether the Keyboard shortcuts disclosure is open. The reference opens a
    /// shortcut sheet here; this shell has no key bindings to edit, so the row
    /// stays a disclosure and says what it can honestly report.
    pub(crate) shortcuts_open: bool,
    /// Set when the header action could not reach the settings file. The
    /// reference prints its own inline `openDocument.error` beside the button.
    pub(crate) config_open_failed: bool,

    /// Whether the Models pane's add-provider card is open. The reference
    /// swaps its dashed Add button for the card, so the two never show at once.
    pub(crate) models_add_open: bool,
    /// Which route the open add card offers: a shipped provider from the
    /// catalogue, or a hand-typed endpoint. The reference's segmented control.
    pub(crate) models_add_route: ModelsAddRoute,
    /// The provider id the add card is typed for.
    pub(crate) add_route: Entity<InputState>,
    /// The display name the add card is typed for; blank follows the id.
    pub(crate) add_display: Entity<InputState>,
    /// The base URL the add card is typed for.
    pub(crate) add_base_url: Entity<InputState>,
    /// The vault entry the add card chose for the provider it will create.
    pub(crate) add_key_vault: Option<String>,
    /// The protocol the add card's segments picked for the provider it will
    /// create. `None` means the reader never chose, and the create falls back
    /// to the default protocol instead of a control that only looks wired.
    pub(crate) add_api_mode: Option<String>,
    /// The model leaves the open provider editor or add card is editing, with
    /// one text engine per row so a keystroke repaints its own row.
    pub(crate) model_rows: Vec<ModelRowEditor>,
    /// The live subscriptions of those rows: typing a model id or a window
    /// repaints the row's resolved context length as it goes.
    pub(crate) model_row_subs: Vec<Subscription>,
    /// The model id the open provider editor is adding.
    pub(crate) new_model_id: Entity<InputState>,
    /// The display name the editor's new model row will take.
    pub(crate) new_model_name: Entity<InputState>,
    /// Whether the provider editor's Customized settings fold is open.
    pub(crate) models_advanced_open: bool,
    /// The third-party provider the add card picked from the catalogue.
    pub(crate) catalogue_choice: Option<String>,
    /// Whether the catalogue's provider select has its options open.
    pub(crate) catalogue_open: bool,
    /// The transcript scroll position, so the turn rail can jump within it.
    pub(crate) transcript_scroll: ScrollHandle,
    /// The changed-file preview's own scroll position, independent of the
    /// transcript behind it.
    pub(crate) changes_preview_scroll: ScrollHandle,
    /// The rail's turn indices, kept until the session's turn shape changes.
    pub(crate) turn_index_cache: std::cell::RefCell<TurnIndexCache>,
    /// The flattened trajectory log, kept until the session's shape changes.
    pub(crate) traj_events: std::cell::RefCell<super::trajectory::EventsCache>,
    /// The measured height of every transcript row, so offscreen rows cost a
    /// spacer instead of a full message element on every frame.
    pub(crate) transcript_layout: std::cell::RefCell<super::transcript::TranscriptLayout>,
    /// Decoded images for the transcript, keyed by durable row slot. A row's
    /// original data URL is decoded once and the resulting GPUI image reused;
    /// a repaint never base64-decodes, hashes or re-uploads the same picture.
    pub(crate) transcript_images: std::cell::RefCell<super::transcript::TranscriptImageCache>,
    /// The stored image the reader opened, drawn above the whole shell.
    pub(crate) image_lightbox: Option<super::transcript::CachedTranscriptImage>,
    /// Parsed markdown bodies, one state entity per text, reused across frames.
    pub(crate) body_states: std::cell::RefCell<BodyStates>,
    /// The open bodies' eased scrolls, by the same slot the body cache uses.
    pub(crate) body_scrolls: std::cell::RefCell<BodyScrolls>,
    /// The optional per-frame diagnostic, opened once at assembly when the
    /// owner asked for it with BSH_FRAME_TRACE. None on every ordinary launch,
    /// so the render path only matches the option.
    pub(crate) frame_trace: Option<super::frame_trace::FrameTrace>,
    /// This frame's number, for the body-state cache's age.
    pub(crate) frame_no: u64,
    /// The elapsed seconds the LAST frame painted under the live turn's
    /// running line, if it painted one.
    elapsed_painted: Option<u64>,
    /// The transcript content height as of the last frame. Following the tail
    /// compares against it, so content that grew this frame still counts as
    /// "the reader was at the bottom".
    pub(crate) tail_max: Option<Pixels>,
    /// The session the tail state belongs to, so switching sessions starts over.
    tail_session: Option<String>,
    /// Whether the newest message should stay in view. A rail jump clears it,
    /// and content growing while the reader is at the end sets it again.
    pub(crate) following_tail: bool,
    /// A transcript child the audit's jump asked for, and the Chat frames left
    /// to wait before asking.
    pub(crate) audit_jump_to: Option<(usize, u8)>,
    /// The reasoning disclosures the reader has opened, keyed by the message
    /// row and the Thinking segment within it: a turn that thinks, calls a
    /// tool and thinks again has more than one. A session switch closes them
    /// all, the way the reference resets a turn's disclosure state.
    pub(crate) think_open: std::collections::HashSet<(usize, usize)>,
    /// The prompt rows whose auto-injection event the reader has opened, by
    /// message index. Collapsed is the default; a session switch closes them.
    pub(crate) inject_open: std::collections::HashSet<(usize, usize)>,
    /// In-progress answers for unanswered ask_user cards, by session and
    /// message index: the current step and the picks made at each step.
    pub(crate) question_progress: std::collections::HashMap<(String, usize), QuestionProgress>,
    /// The settled turns whose process group the reader has opened, by message
    /// index. Collapsed is the default; a click is the only way in, and a
    /// session switch closes them with the reasoning disclosures.
    pub(crate) process_open: std::collections::HashSet<usize>,
    /// How many extra steps an open process group shows beyond the first page.
    /// A group can hold thousands of calls, and every step is a laid-out row:
    /// drawing them all made one frame cost the length of the run.
    pub(crate) process_page: std::cell::RefCell<std::collections::HashMap<usize, usize>>,
    /// Extra timeline rows an open turn shows beyond the first page (per
    /// message), for the same reason `process_page` exists.
    pub(crate) timeline_page: std::cell::RefCell<std::collections::HashMap<usize, usize>>,
    /// The body page an open segment (a thought or an answer) shows, by
    /// (message row, part index): one segment can be longer than a page even
    /// when the message's timeline holds a single row.
    pub(crate) segment_page: std::cell::RefCell<std::collections::HashMap<(usize, usize), usize>>,
    /// When the task-resume scan last ran; it parses task files on the UI thread.
    task_resume_checked: Option<std::time::Instant>,
    /// The compaction markers the reader has expanded, by record index.
    pub(crate) compaction_open: std::collections::HashSet<usize>,
    /// The offsets the eased scroll last settled on.
    pub(crate) chat_last_offset: f32,
    pub(crate) traj_last_offset: f32,
    /// The chat transcript's eased scroll, and the trajectory tab's.
    pub(crate) chat_smooth: super::smooth::Smooth,
    /// A rail jump awaiting its target row's first measurement, as (rows, row).
    /// Culled rows are placed by the average height, so the first jump is an
    /// estimate; once a frame builds the target row the jump re-aims at the
    /// measured top, so the tick lands on its turn, not near it.
    pub(crate) pending_jump: Option<(usize, usize)>,
    /// The rail mark the reader clicked, held until they scroll: the long bar
    /// names their choice even when the jump clamps at the transcript's end.
    pub(crate) rail_pinned: Option<usize>,
    pub(crate) traj_smooth: super::smooth::Smooth,
    /// The trajectory tab's scroll position, so its wheel can be eased and a test
    /// can read it.
    pub(crate) traj_scroll: ScrollHandle,
    /// The audit list's scroll position.
    pub(crate) audit_scroll: ScrollHandle,
    /// The audit page's built view model, kept until the facts it reads change.
    pub(crate) audit_cache: std::cell::RefCell<super::audit::AuditCache>,
    /// The Review tab's latest snapshot, keyed by session and review epoch.
    pub(crate) review_cache: std::cell::RefCell<super::review::ReviewCache>,
    /// A changeset the reader explicitly opened, rather than the session latest.
    pub(crate) review_requested: Option<String>,
    /// The change whose prepared diff is selected, if any.
    pub(crate) review_selected: Option<String>,
    /// The Review tab's change list, so its window can follow the reader.
    pub(crate) review_scroll: ScrollHandle,
    /// The selected change's prepared diff, built on click rather than per frame.
    pub(crate) review_diff:
        std::cell::RefCell<Option<(String, std::rc::Rc<crate::review::domain::FileDiff>)>>,
    /// The sidebar tree's scroll position, so the wheel, the keys and a test can
    /// all address the same offset.
    pub(crate) side_scroll: ScrollHandle,
    /// The tree's focus. Arrow, Page and Home/End scroll it while it holds focus,
    /// which is how a focused list behaves everywhere else.
    pub(crate) side_focus: FocusHandle,
    /// The rail's scroll position, so the active mark can be kept in view.
    pub(crate) rail_scroll: ScrollHandle,
    /// The settings dialog's options box, so a write inside the pane can be
    /// shown not to move it and a test can read the same offset the reader sees.
    pub(crate) settings_scroll: ScrollHandle,
    /// The turn whose mark the pointer is over, which opens its preview card.
    pub(crate) rail_hover: Option<usize>,
    pub(crate) rail_over_tick: Option<usize>,
    pub(crate) rail_over_preview: Option<usize>,
    /// The message whose copy control last copied, for the check mark.
    pub(crate) copied_message: Option<usize>,
    /// Where the pointer went down inside the transcript, for copy-on-selection.
    pub(crate) selection_start: Option<Point<Pixels>>,
    /// The changed-files cards whose fold the reader has opened, by message
    /// index. Scoped like the other disclosures: a session switch closes them,
    /// because the indices name rows in the transcript that just changed.
    pub(crate) changes_open: std::collections::HashSet<usize>,
    /// The changed-file row the pointer is over, with where and when it got
    /// there. The reference's card previews on pointer move after a 500ms
    /// delay, so the row that armed the timer and the moment it did are the
    /// two facts the timer needs.
    pub(crate) changes_hover: Option<ChangesHover>,
    /// The changed file whose preview has cleared that delay, the path it
    /// explains, and the rows the card draws for it.
    pub(crate) changes_preview:
        Option<(usize, usize, String, Vec<crate::ui::diff_pane::PreviewLine>)>,
    /// One changed-file summary per message, keyed on the steps it was built
    /// from. Parsing every write's arguments on every frame is exactly the
    /// per-frame work the crate's own rule forbids.
    pub(crate) changes_cache: std::cell::RefCell<ChangesCache>,
    /// The conversation column's width as of the last frame, less the sidebar.
    /// The rail's container rule and its card breadth are measured against it.
    pub(crate) conversation_w: Pixels,
    /// The chat content width a reader dragged out, or none while the column
    /// follows the reference's clamp. Loaded from settings.global.general.content_width.
    pub(crate) chat_user_w: Option<f32>,
    /// The width drag in flight, if any.
    pub(crate) chat_drag: Option<ChatDrag>,
    /// The handle the pointer is over, which is the reference's :hover half
    /// of the bar's visibility rule.
    pub(crate) chat_hover: Option<HandleSide>,
    /// The sidebar width a reader dragged out, before it is committed.
    /// Loaded from settings.global.general.sidebar_width.
    pub(crate) sidebar_user_w: Option<f32>,
    /// The sidebar resize in flight, if any.
    pub(crate) sidebar_drag: Option<SideDrag>,
    /// The terminal pane's own focus, so typing reaches its shell.
    pub(crate) terminal_focus: FocusHandle,
    /// Whether Ghostty's shell was alive at the last terminal-clock tick. The
    /// status line and the restart hint read it, so a shell that exits is
    /// noticed without touching the surface on the render path.
    pub(crate) terminal_running: bool,

    /// The session being renamed, by id, with the field that renames it.
    pub(crate) renaming_session: Option<String>,
    /// The workspace row being retitled, and its own engine for the same reason
    /// the session rename keeps one.
    pub(crate) renaming_workspace: Option<String>,
    /// Whether the recycle bin is open, and what it listed when it opened.
    pub(crate) trash_open: bool,
    /// The installed-plugin disclosures that are open, by settings id.
    pub(crate) installed_open: std::collections::BTreeSet<String>,
    /// The resolved installed-package view, cached by (path, mtime).
    pub(crate) installed_cache: crate::installed::InstalledCache,
    /// Which tab of the Extensions pane is showing: 0 = Plugin list,
    /// 1 = MCP, 2 = Skills, 3 = Plugin Market. The management surfaces live IN
    /// that pane, beside the list.
    pub(crate) plugins_tab: usize,
    /// The local market's discovered rows, empty until the tab is first opened.
    pub(crate) market: Vec<crate::market::MarketPlugin>,
    /// Whether a discovery pass has run, so a tab switch does not rescan.
    pub(crate) market_loaded: bool,
    /// Why some market sources could not be read, if any.
    pub(crate) market_error: Option<String>,
    /// The market's name filter.
    pub(crate) market_search: Entity<InputState>,
    /// What that field holds, kept beside the entity so the list can filter.
    pub(crate) market_query: String,
    /// How many filtered market rows are shown. The catalogs carry thousands of
    /// remote entries, so the pane renders a window and Show more grows it.
    pub(crate) market_limit: usize,
    /// The "add a remote index source" field.
    pub(crate) market_url: Entity<InputState>,
    /// How many remote index fetches are in flight. A count, not a flag:
    /// the built-in catalogs answer at different times, and the spinner must
    /// survive the first one finishing.
    pub(crate) market_fetching: usize,
    /// Why a remote index fetch failed, if one did.
    pub(crate) market_fetch_error: Option<String>,
    /// The remote plugin currently downloading, by package id.
    pub(crate) market_installing: Option<String>,
    /// Why the last remote install failed, if it did.
    pub(crate) market_install_error: Option<String>,
    /// Whether the market's source editor is expanded. Collapsed by default so
    /// the catalog gets the pane; the header still names the built-in count.
    pub(crate) market_sources_open: bool,
    /// Why the last immediate skills write failed, if it did.
    pub(crate) skills_save_error: Option<String>,
    /// Why the Web search pane's key write was refused, if it was.
    pub(crate) web_search_key_error: Option<&'static str>,
    /// The Skills pane's own sub-view: whether the browse-all list and the
    /// executor-dirs list are open. Both are disclosures over the card grid, so
    /// they are pane state rather than settings.
    pub(crate) skills_browse_open: bool,
    pub(crate) skills_dirs_open: bool,
    /// Which of All / Enabled / Disabled the browse-all list shows.
    pub(crate) skill_filter: SkillFilter,
    /// The skill-name filter on the browse-all list.
    pub(crate) skill_search: Entity<InputState>,
    /// What that field holds, kept beside the entity so the list can filter
    /// without reading the engine per row.
    pub(crate) skill_query: String,
    /// The source being added, as a path and a label, while the add control is
    /// open. Both are kept so the refusal can name what was typed.
    pub(crate) skill_add_open: bool,
    pub(crate) skill_add_path: Entity<InputState>,
    pub(crate) skill_add_name: Entity<InputState>,
    /// The row a just-loaded page of older messages should leave at the top,
    /// applied after it is painted so the reader's place does not jump.
    pub(crate) older_anchor: Option<usize>,
    /// The chat page flow: one read in flight plus one page read ahead. The
    /// Parquet read runs on the background executor, never on this thread.
    pub(crate) older: PageFlow<OlderPage>,
    /// Trajectory rows paged out of the Parquet log, oldest page first, and the
    /// number of pages loaded so far.
    pub(crate) trace_rows: Vec<crate::history::ToolRow>,
    /// The session the paged trace belongs to.
    pub(crate) trace_session: Option<String>,
    pub(crate) trace_pages: usize,
    /// The trajectory page flow: the same one-in-flight/one-ahead rule as the
    /// chat transcript.
    pub(crate) trace: PageFlow<TracePage>,
    /// Whether the log has no page past the ones already loaded.
    trace_done: bool,
    /// The histories this shell has already checked for one-time compaction.
    /// A history is opened once per selection, and the rewrite is asked for
    /// once, never from a frame.
    compaction_checked: std::collections::HashSet<String>,
    pub(crate) trash_entries: Vec<crate::trash::Entry>,
    pub(crate) workspace_rename: Entity<InputState>,
    /// The rename field's engine, built once so moving rows keeps focus.
    pub(crate) session_rename: Entity<InputState>,
    /// Whether the pointer is on the panel's seam, which reveals its bar.
    pub(crate) right_hover: bool,
    /// The right panel's own state.
    pub(crate) right: super::right_panel::RightPanel,
    /// The workspace browser's place in the tree.
    pub(crate) files: super::right_panel::FilesPane,
    /// The viewport width as of the last frame, which is what the reference's
    /// sidebar auto-collapse measures.
    pub(crate) viewport_w: f32,
    /// The background job whose stop button is armed (or showing a failure),
    /// with the instant that phase began.
    pub(crate) jobs_arm: Option<super::header::JobArm>,
    /// Whether the header's background-jobs popover is open.
    pub(crate) jobs_open: bool,
    /// The job ids whose output panel is expanded inline.
    pub(crate) jobs_expanded: BTreeSet<String>,
    /// Cached output per expanded job, keyed by id and re-read only when the
    /// ring's length moves, so a frame never clones 64 KiB of output twice.
    pub(crate) jobs_output_cache: std::collections::HashMap<String, (usize, u64, String, bool)>,
    /// The running and settled counts the last frame resolved, and the roster
    /// version and session they were resolved for. A frame compares two values
    /// instead of walking the roster, which is what keeps the header cheap.
    pub(crate) jobs_counts: (usize, usize),
    jobs_counts_for: Option<String>,
    jobs_counts_version: u64,
    /// The composer command menu (the reference's add listbox).
    pub(crate) command_menu: super::command_menu::CommandMenu,
    /// The `@` picker's workspace index: one flat path list per workspace,
    /// built off the input path and refreshed while the card is open.
    pub(crate) file_index: crate::workspace_index::FileIndex,
    /// The index build in flight; replacing it cancels the older build.
    pub(crate) index_build: Option<Task<()>>,
    /// The workspace watcher while the `@` card is open.
    pub(crate) index_watch: Option<notify::RecommendedWatcher>,
    /// The root that watcher watches.
    pub(crate) index_watch_root: Option<std::path::PathBuf>,
    /// The pump that turns watcher events into rescans.
    pub(crate) index_watch_task: Option<Task<()>>,
    /// Closes the watcher channel before the pump is cancelled.
    pub(crate) index_watch_close: Option<Box<dyn Fn()>>,
    /// The watcher generation, so a stale pump stops touching the index.
    pub(crate) index_watch_generation: u64,
    /// How many index builds this shell started, so a test can prove a frame
    /// and a key press never restart one.
    #[cfg(test)]
    pub(crate) index_builds: usize,
    /// The composer's slash palette: the grouped Add / Commands / Skills card.
    pub(crate) slash: super::slash_palette::SlashPalette,
    /// The inline note the composer is editing, if any.
    pub(crate) note: Option<super::slash_palette::NoteKind>,
    /// The note editor's text engine, built once at launch.
    pub(crate) note_input: Entity<InputState>,
    /// The extension quick inputs the shell draws over the window, and the
    /// text engine of the card's field.
    pub(crate) quick: super::quick_input::QuickInputOverlay,
    pub(crate) quick_input: Entity<InputState>,
    /// The window height as of the last frame, which caps the palette's list at
    /// about 60% of the surface it opens over.
    pub(crate) viewport_h: f32,
    /// The turn the rail was last scrolled to, so the follow fires once per
    /// change instead of every frame.
    rail_active: Option<usize>,
    /// The composer's current text, mirrored for the send button state.
    pub(crate) composer_value: String,
    /// The agent capabilities, read once when the settings dialog opens.
    pub(crate) caps: Vec<crate::caps::CapInfo>,
    /// The policy generation the cached capabilities were built for. A preset
    /// or permission switch rebakes the policy, and the pane must rebuild its
    /// tool list instead of showing the previous build's capabilities.
    pub(crate) caps_generation: u64,
    /// Whether the capability preview was built for the current generation.
    pub(crate) caps_ready: bool,
    pub(crate) plugins: Vec<crate::plugins::PluginInfo>,
    /// The policy generation the cached plugin list was built for.
    pub(crate) plugins_generation: u64,
    /// Whether the plugin preview was built for the current generation.
    pub(crate) plugins_ready: bool,
    /// Extension commands the composer palette can insert.
    pub(crate) extension_commands: Vec<crate::extension::CommandSurface>,
    /// Panels declared for the left sidebar.
    pub(crate) left_extension_panels:
        Option<Entity<crate::ui::extension_panel::ExtensionPanelView>>,
    /// Panels declared for the main column.
    pub(crate) center_extension_panels:
        Option<Entity<crate::ui::extension_panel::ExtensionPanelView>>,
    /// The extension panel epoch the mounted panels were built at.
    pub(crate) extension_panel_epoch: u64,
    /// Webview pages the shell has already revealed as their own tab. A page the
    /// extension disposes drops out of the set, so the same panel id listed
    /// again is a new page the reader has not seen.
    pub(crate) revealed_webview_pages: std::collections::BTreeSet<String>,
    /// Panels declared for the right panel mount.
    pub(crate) right_extension_panels:
        Option<Entity<crate::ui::extension_panel::ExtensionPanelView>>,
    /// Panels declared for the bottom dock.
    pub(crate) bottom_extension_panels:
        Option<Entity<crate::ui::extension_panel::ExtensionPanelView>>,
    /// Extension themes, resolved with the panels so a render does not re-open
    /// the host on every frame.
    pub(crate) extension_themes:
        Option<std::collections::BTreeMap<String, ferris_sdk::ui::ThemePalette>>,
    /// Extension status rows, resolved with the panels.
    pub(crate) extension_statuses: Option<Vec<crate::extension::host::ExtensionStatus>>,
    /// The Extensions pane's active sub-tab: installed, MCP, skills, market.
    pub(crate) extensions_tab: usize,
    /// Cached Git market entries, loaded only when the Market tab opens.
    pub(crate) extension_market: Option<Vec<crate::extension::market::MarketEntry>>,
    /// Why the market could not be read or refreshed.
    pub(crate) extension_market_error: Option<String>,
    /// Whether a market refresh is in flight.
    pub(crate) extension_market_fetching: bool,
    /// The Market tab's source: 0 for the BSH Git market, 1 for the VS Code
    /// marketplace. The two panes list different providers, so only one is
    /// drawn at a time.
    pub(crate) extension_market_tab: usize,
    /// VS Code marketplace results for the Market tab's search.
    pub(crate) extension_market_vscode: Option<Vec<crate::extension::market::MarketEntry>>,
    /// The search the VS Code marketplace answered, so a keystroke asks it
    /// again only when the text it would search changes.
    pub(crate) extension_market_vscode_answered: Option<String>,
    /// The search the VS Code marketplace is answering right now.
    pub(crate) extension_market_vscode_pending: Option<String>,
    /// The market entry currently being installed, as its id and version.
    pub(crate) extension_market_installing: Option<(String, String)>,
    /// How far that install's download has got, shown on the installing label.
    pub(crate) extension_market_download: MarketDownloadProgress,
    /// The market version the reader picked per extension id.
    pub(crate) extension_market_versions: std::collections::HashMap<String, String>,
    /// Editable Git URL for the extension market.
    pub(crate) extension_market_url_input: Entity<InputState>,
    /// The name/id/description filter on the Extensions pane's Market tab.
    pub(crate) extension_market_search: Entity<InputState>,
    /// The settings dialog's text fields.
    pub(crate) settings_inputs: SettingsInputs,
    /// The Vault pane's text fields.
    pub(crate) vault_inputs: VaultInputs,
    /// The vault entry whose value is revealed inline, if any.
    pub(crate) vault_revealed: Option<String>,
    /// The vault entry awaiting a delete confirmation, if any.
    pub(crate) vault_confirm_delete: Option<String>,
    /// The last vault refusal, as the locale key the pane shows.
    pub(crate) vault_error: Option<&'static str>,
    /// Whether a key derivation is running, so the pane can say why it waits.
    pub(crate) vault_busy: bool,
    /// The server-name filter on the MCP tab.
    pub(crate) mcp_search: Entity<InputState>,
    /// What that field holds, kept beside the entity so the list can filter
    /// without reading the engine per row.
    pub(crate) mcp_query: String,
    /// The MCP server whose disclosure is open, by name. One at a time, the
    /// same rule the installed-plugin rows follow.
    pub(crate) mcp_open: Option<String>,
    /// Whether the MCP pane's add/edit form is open.
    pub(crate) mcp_form_open: bool,
    /// The entry the form edits, as the document and name it started from.
    pub(crate) mcp_editing: Option<(McpScope, String)>,
    /// Where a new entry is saved.
    pub(crate) mcp_scope: McpScope,
    /// Whether the form is on the HTTP transport.
    pub(crate) mcp_http: bool,
    /// The standing form refusal, as the locale key the pane shows.
    pub(crate) mcp_refusal: Option<&'static str>,
    /// The form's text fields: name, command, arguments and URL.
    pub(crate) mcp_name: Entity<InputState>,
    pub(crate) mcp_command: Entity<InputState>,
    pub(crate) mcp_args: Entity<InputState>,
    pub(crate) mcp_url: Entity<InputState>,
    /// The form's child environment, one `NAME=value` per line (stdio only).
    pub(crate) mcp_env: Entity<TextareaState>,
    /// The form's request headers, one `Name: value` per line (HTTP only).
    pub(crate) mcp_headers: Entity<TextareaState>,
    /// Live subscriptions (input events).
    _subs: Vec<Subscription>,
}

/// Which route the add-provider card offers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ModelsAddRoute {
    /// One of the shipped providers, taking its family endpoint.
    Catalogue,
    /// A hand-typed provider id and endpoint.
    Custom,
}

/// One model row inside the open provider editor.
pub(crate) struct ModelRowEditor {
    /// The nickname this row is filed under in the provider's model map.
    pub(crate) key: String,
    /// The leaf in effect: model id, display name and declared input types.
    pub(crate) entry: crate::settings::global::ModelEntry,
    /// The model-id input.
    pub(crate) id: Entity<InputState>,
    /// The display-name input.
    pub(crate) name: Entity<InputState>,
    /// The model's declared context window input.
    pub(crate) context_window: Entity<InputState>,
    /// The model's auto-compaction threshold input.
    pub(crate) auto_compact_threshold: Entity<InputState>,
    /// Whether this row's advanced part is open.
    pub(crate) open: bool,
}

/// Which measured width handle a drag is working.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HandleSide {
    /// The handle left of the content column: dragging left widens it.
    Left,
    /// The handle right of the content column: dragging right widens it.
    Right,
}

/// A width drag in flight: the side being worked, the pointer x it started at
/// and the width the column had then - origin and base in the reference.
#[derive(Clone, Copy)]
pub(crate) struct ChatDrag {
    pub(crate) side: HandleSide,
    pub(crate) origin_x: f32,
    pub(crate) base: f32,
    /// Whether the pointer ever moved: the reference commits only a real drag.
    pub(crate) moved: bool,
}

/// A sidebar resize in flight: the reference records the pointer x and the
/// column width at pointerdown and then works from base + dx.
#[derive(Clone, Copy)]
pub(crate) struct SideDrag {
    pub(crate) origin_x: f32,
    pub(crate) base: f32,
    pub(crate) moved: bool,
}

/// The changed-file row the pointer is over.
#[derive(Clone, Copy)]
pub(crate) struct ChangesHover {
    /// The message whose card the row belongs to.
    pub(crate) message: usize,
    /// The row's ordinal within that card's file list.
    pub(crate) file: usize,
    /// The pointer's window position when it arrived.
    pub(crate) at: (f32, f32),
}

/// The rail's turn indices, kept until the session's turn shape changes.
#[derive(Default)]
pub(crate) struct TurnIndexCache {
    key: Option<(String, usize)>,
    turns: std::rc::Rc<Vec<usize>>,
}

impl TurnIndexCache {
    /// The user-message indices of `session`, oldest first.
    pub(crate) fn get(&mut self, session: &crate::model::Session) -> std::rc::Rc<Vec<usize>> {
        if self
            .key
            .as_ref()
            .is_some_and(|(id, count)| id == &session.id && *count == session.messages.len())
        {
            return self.turns.clone();
        }
        let turns: Vec<usize> = session
            .messages
            .iter()
            .enumerate()
            // A steering row belongs to the turn it interjected into, so it is
            // not a mark of its own.
            .filter(|(_, message)| message.role == crate::model::Role::User && !message.steering)
            .map(|(index, _)| index)
            .collect();
        self.key = Some((session.id.clone(), session.messages.len()));
        self.turns = std::rc::Rc::new(turns);
        self.turns.clone()
    }
}

/// One message's changed-file summary, and the steps it was built from.
#[derive(Default)]
pub(crate) struct ChangesCache {
    entries: std::collections::HashMap<usize, (usize, Vec<super::transcript::ChangedFile>)>,
}

impl ChangesCache {
    /// The summary for one message, rebuilt only when its steps changed.
    pub(crate) fn get(
        &mut self,
        message: usize,
        tools: &[crate::model::ToolEvent],
    ) -> std::rc::Rc<Vec<super::transcript::ChangedFile>> {
        let stamp = tools.len() * 4096
            + tools.iter().map(|tool| tool.args.len()).sum::<usize>()
            + tools
                .iter()
                .map(|tool| tool.output.as_deref().map_or(0, str::len))
                .sum::<usize>()
            + tools.iter().filter(|tool| tool.output.is_some()).count();
        let fresh = match self.entries.get(&message) {
            Some((cached, files)) if *cached == stamp => files.clone(),
            _ => {
                let files = super::transcript::turn_changes(tools);
                self.entries.insert(message, (stamp, files.clone()));
                files
            }
        };
        std::rc::Rc::new(fresh)
    }

    /// Drop everything: the message indices name rows in a transcript that
    /// just changed, so a session switch starts over.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }
}

impl Shell {
    /// Build the view, wiring the composer's input events.
    pub(crate) fn new(
        window: &mut Window,
        open_settings: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Self {
        let shell = Self::assemble(window, open_settings, AppState::new(), cx);
        shell.warm_application_icons(cx);
        shell
    }

    /// Decode the open-in-app icons away from every interaction.
    fn warm_application_icons(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for app in crate::open_in_app::installed() {
                cx.background_executor()
                    .spawn(async move {
                        let _ = app.warm();
                    })
                    .await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// Build the view over a supplied state. Tests point the store at a scratch
    /// directory through this, so no session file outside it is touched.
    #[cfg(test)]
    pub(crate) fn build_for_test(
        window: &mut Window,
        open_settings: Option<usize>,
        mut state: AppState,
        cx: &mut Context<Self>,
    ) -> Self {
        state.settings.global.general.launcher_on_start = false;
        let mut shell = Self::assemble(window, open_settings, state, cx);
        // The existing trajectory tests exercise the measured timeline; the run
        // view has its own test and is the production default.
        shell.traj_runs = false;
        shell.audit_table = false;
        shell
    }

    /// The one place the shell is wired up.
    fn assemble(
        window: &mut Window,
        open_settings: Option<usize>,
        mut state: AppState,
        cx: &mut Context<Self>,
    ) -> Self {
        state.restore_session();
        if let Some(text) = crate::store::recovery_notice(state.store.recovery_report()) {
            state.notice(text);
        }
        crate::caps::refresh_plugin_providers(&mut state.settings);
        // An extension theme is runtime state too: resolve the stored id against
        // the host's themes, and fall back to the kit palette when it is gone.
        let extension_themes = {
            let root = state.settings.active_workspace_root();
            let workspace = (!root.is_empty()).then(|| std::path::PathBuf::from(root));
            let themes = crate::extension::themes(&state.settings, workspace.as_deref());
            let selected = state.settings.global.general.extension_theme.clone();
            match selected.as_deref().and_then(|id| themes.get(id)) {
                Some(theme) => {
                    // An extension palette pins its own mode, so the saved
                    // appearance follows the palette that is actually shown.
                    if let Some(mode) = crate::theme::palette_mode(&theme.colors) {
                        state.settings.global.general.theme_mode = mode.to_string();
                    }
                    crate::theme::set_extension_tokens(&theme.colors);
                }
                None => crate::theme::clear_extension_tokens(),
            }
            themes
        };
        let extension_statuses = {
            let root = state.settings.active_workspace_root();
            let workspace = (!root.is_empty()).then(|| std::path::PathBuf::from(root));
            crate::extension::statuses(&state.settings, workspace.as_deref())
        };
        state.adopt_legacy_model();
        // MCP servers are committed configuration, so the live connections are
        // reconciled once at launch rather than on a render path.
        state.refresh_mcp();
        let chat_user_w = state.settings.global.general.content_width;
        let sidebar_user_w = state.settings.global.general.sidebar_width;
        let viewport_w = window.viewport_size().width.as_f32();
        let choice = state
            .active_id
            .as_deref()
            .map(|id| state.session_choice(id))
            .unwrap_or_default();
        let built = crate::caps::build_agent(&state.settings, &state.vault, &choice, &state.mcp);
        state.set_tools_schema(built.tools_schema_chars);
        state.set_persona_complete(built.persona_complete);
        state.set_policy(built.policy.clone());
        // The menu is read before any turn exists, so the launch build is what
        // seeds the package skills it offers.
        state.record_agent_skills_from(&built.agent);
        // The Agent build activates Ferris generations and commits the shared
        // publication root. Read panel surfaces only after that commit so the
        // mounted GUI panels carry the exact generation gate used by dispatch.
        let extension_panels = {
            let root = state.settings.active_workspace_root();
            let workspace = (!root.is_empty()).then(|| std::path::PathBuf::from(root));
            crate::extension::panels(&state.settings, workspace.as_deref(), None)
        };
        let extension_panel_epoch = crate::extension::panel_epoch();
        let mut center_panels = Vec::new();
        let mut left_panels = Vec::new();
        let mut right_panels = Vec::new();
        let mut bottom_panels = Vec::new();
        for panel in extension_panels {
            match panel.location {
                ferris_sdk::ui::PanelLocation::Center => center_panels.push(panel),
                ferris_sdk::ui::PanelLocation::Left => left_panels.push(panel),
                ferris_sdk::ui::PanelLocation::Right => right_panels.push(panel),
                ferris_sdk::ui::PanelLocation::Bottom => bottom_panels.push(panel),
            }
        }
        let center_extension_panels = (!center_panels.is_empty()).then(|| {
            cx.new(|_| {
                crate::ui::extension_panel::ExtensionPanelView::new(center_panels, state.lang)
            })
        });
        let left_extension_panels = (!left_panels.is_empty()).then(|| {
            cx.new(|_| crate::ui::extension_panel::ExtensionPanelView::new(left_panels, state.lang))
        });
        let right_extension_panels = (!right_panels.is_empty()).then(|| {
            cx.new(|_| {
                crate::ui::extension_panel::ExtensionPanelView::new(right_panels, state.lang)
            })
        });
        let bottom_extension_panels = (!bottom_panels.is_empty()).then(|| {
            cx.new(|_| {
                crate::ui::extension_panel::ExtensionPanelView::new(bottom_panels, state.lang)
            })
        });
        // The tree order the sidebar last chose, from the settings file.
        state.sort =
            crate::store::SessionSort::from_persisted(&state.settings.global.general.session_sort);
        let lang = state.lang;
        // Measured: the hero editor draws its own placeholder, so the phase
        // the restore landed in picks the string.
        let hero = state.hero_phase();
        // Plan mode outranks the blank/hero phase: the composer asks for a task
        // to plan while the mode is on.
        let placeholder_key = if state.active_plan_mode() {
            "composer.planPlaceholder"
        } else if hero {
            "composer.heroPlaceholder"
        } else {
            "composer.placeholder"
        };
        let placeholder = placeholder_key;
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, placeholder))
                .auto_grow(1, crate::theme::COMPOSER_INPUT_MAX_ROWS)
                .submit_on_enter(true)
        });
        // The queue row's editor shares that shape: the reference's own
        // `.editor` is a textarea capped at 127px.
        let queue_edit = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, crate::theme::QUEUE_EDITOR_MAX_ROWS)
                .submit_on_enter(true)
        });
        // A review note is prose, so the field grows: the reference's card is a
        // wrapping textarea, not a one-line input.
        let files_note = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "right.files.notePlaceholder"))
        });
        let search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "side.search"))
        });
        let plugin_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "settings.searchPlugins"))
        });
        let policy_entry = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "settings.policyAddHint"))
        });
        let default_model_query = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "settings.defaultModelSearch"))
        });
        // The browser's address bar. Its placeholder says what can be opened,
        // because an empty field would otherwise read as "anything goes".
        let browser_url = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "right.browser.urlPlaceholder"))
        });
        let federation_profile =
            crate::federation::resolve_profile(Some(&state.settings.global.federation.profile));
        let machine_name = crate::federation::display_name(
            state.settings.global.federation.node_name.as_deref(),
            &federation_profile,
        );
        let federation_name =
            cx.new(|cx| InputState::new(window, cx).placeholder(machine_name.clone()));
        let federation_expose_search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "right.federation.exposeSearch"))
        });
        let federation_capability_search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "right.federation.capabilitySearch"))
        });
        let federation_knowledge = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(
                lang,
                "right.federation.knowledgePlaceholder",
            ))
        });
        let federation_knowledge_payload = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(
                lang,
                "right.federation.knowledgePayloadPlaceholder",
            ))
        });
        let federation_task_steps = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(
                state.settings.global.federation.max_task_steps.to_string(),
                window,
                cx,
            );
            input
        });
        let federation_task_tokens = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(
                state.settings.global.federation.max_task_tokens.to_string(),
                window,
                cx,
            );
            input
        });
        let federation_task_deadline = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(
                state
                    .settings
                    .global
                    .federation
                    .max_task_deadline_ms
                    .to_string(),
                window,
                cx,
            );
            input
        });
        let memory_query = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "memory.searchPlaceholder"))
        });
        let memory_add_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "memory.addPlaceholder"))
        });
        let memory_edit_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "memory.editPlaceholder"))
        });
        let mcp_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "settings.mcpSearch"))
        });
        let market_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "settings.marketSearch"))
        });
        let market_url = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "settings.marketUrlHint"))
        });
        let current_market_url = state.settings.global.extension_market_url.clone();
        let extension_market_url_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::extension::market::DEFAULT_GIT_MARKET)
        });
        if !current_market_url.is_empty() {
            extension_market_url_input.update(cx, |input, cx| {
                input.set_value(current_market_url, window, cx);
            });
        }
        // Escape clears this field, the way the reference input's
        // type="search" does; the shell only sees the Change the clear emits.
        let extension_market_search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "settings.marketSearch"))
                .clean_on_escape()
        });
        let skill_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "settings.skillsSearch"))
        });
        let skill_add_path = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "settings.skillsPathHint"))
        });
        let skill_add_name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "settings.skillsNameHint"))
        });
        let traj_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "traj.search"))
        });
        let audit_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "audit.search"))
        });
        let picker_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "settings.fetchSearch"))
        });
        let catalog_query = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "right.tabs.search"))
                .clean_on_escape()
        });
        let right_search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "right.search.placeholder"))
                .clean_on_escape()
        });
        let settings_search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "settings.search"))
                .clean_on_escape()
        });
        let task_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "task.searchPlaceholder"))
        });
        let extension_search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(lang, "settings.extensionsSearch"))
        });
        let tools_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(lang, "settings.toolsSearch"))
        });
        let task_name = cx.new(|cx| InputState::new(window, cx));
        let task_prompt = cx.new(|cx| InputState::new(window, cx));
        let task_every = cx.new(|cx| InputState::new(window, cx));
        let mut subs = vec![
            cx.subscribe_in(
                &composer,
                window,
                |this: &mut Shell,
                 _state: &Entity<TextareaState>,
                 event: &InputEvent,
                 window: &mut Window,
                 cx: &mut Context<Shell>| match event {
                    InputEvent::Change => {
                        this.composer_value = this.composer.read(cx).value().to_string();
                        this.chip_open_draft(window, cx);
                        this.slash.sync(
                            this.composer_value.as_str(),
                            &this.state,
                            &this.extension_commands,
                        );
                        this.command_menu.sync(this.composer_value.as_str());
                        // The index and the row cache follow the draft: the
                        // next frame draws what this keystroke computed.
                        this.sync_file_index(cx);
                        this.refresh_command_rows(cx);
                        cx.notify();
                    }
                    InputEvent::PressEnter {
                        secondary,
                        shift: false,
                        ..
                    } => {
                        if *secondary && this.steer_all_queued(cx) {
                            return;
                        }
                        // The reference gives Enter to the open overlay first: the
                        // highlighted row runs, and the composer keeps its draft.
                        if this.slash.open {
                            this.run_slash_row(this.slash.active, window, cx);
                        } else if this.command_menu.open {
                            this.run_row(this.command_menu.active, window, cx);
                        } else if this.run_command_line(window, cx) {
                            // A typed /plan or /goal line is a command, not a
                            // message; its output stays in the UI.
                        } else {
                            this.send_from_key(window, cx);
                        }
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &queue_edit,
                window,
                |this: &mut Shell,
                 _state: &Entity<TextareaState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| match event {
                    InputEvent::Change => cx.notify(),
                    InputEvent::PressEnter { shift: false, .. } => this.save_queue_edit(cx),
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &search,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        this.state.search_query = this.search.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &plugin_search,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        this.state.plugin_query = this.plugin_search.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &mcp_search,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        this.mcp_query = this.mcp_search.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &market_search,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        this.market_query = this.market_search.read(cx).value().to_string();
                        // A new search starts the window over: keeping a grown
                        // limit would render hundreds of rows for a new query.
                        this.market_limit = 60;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &skill_search,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        this.skill_query = this.skill_search.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &catalog_query,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        this.catalog_query_text = this.catalog_query.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &right_search,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 window: &mut Window,
                 cx: &mut Context<Shell>| match event {
                    InputEvent::Change => {
                        this.right_search_text = this.right_search.read(cx).value().to_string();
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => {
                        this.open_first_right_search_result(window, cx);
                    }
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &settings_search,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        this.settings_query = this.settings_search.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &traj_search,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        this.traj_query = this.traj_search.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &audit_search,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        this.audit_query = this.audit_search.read(cx).value().to_string();
                        this.audit_page = 0;
                        this.audit_event = None;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &extension_search,
                window,
                |_this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                },
            ),
            // The Tools tab filters while it renders, like the Installed tab, so
            // a keystroke only has to schedule the frame that reads the field.
            cx.subscribe_in(
                &tools_search,
                window,
                |_this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                },
            ),
            // The Market tab reads its field's value while it renders, so a
            // keystroke only has to schedule the frame that reads it.
            cx.subscribe_in(
                &extension_market_search,
                window,
                |_this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &picker_search,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        this.state.picker_query = this.picker_search.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            // Both federation search fields are read while the pane renders;
            // a keystroke only has to schedule the frame that reads them.
            cx.subscribe_in(
                &federation_expose_search,
                window,
                |_this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &federation_capability_search,
                window,
                |_this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                },
            ),
        ];
        let add_route = cx.new(|cx| InputState::new(window, cx));
        let add_display = cx.new(|cx| InputState::new(window, cx));
        let add_base_url = cx.new(|cx| InputState::new(window, cx));

        // The models pane's add row: the id field carries the pane's own hint,
        // which is the only place the bare add row says what it takes.
        let model_id_hint = crate::i18n::tr(lang, "settings.modelId");
        let model_name_hint = crate::i18n::tr(lang, "settings.providerDisplayName");
        let new_model_id =
            cx.new(|cx| InputState::new(window, cx).placeholder(model_id_hint.clone()));
        let new_model_name =
            cx.new(|cx| InputState::new(window, cx).placeholder(model_name_hint.clone()));
        // The add row's optional display-name field appears once the id has
        // text, so the row stays one field until there is something to name.
        subs.push(cx.subscribe_in(
            &new_model_id,
            window,
            |_this: &mut Shell, _state, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        ));
        let mcp_name = cx.new(|cx| InputState::new(window, cx));
        let mcp_command = cx.new(|cx| InputState::new(window, cx));
        let mcp_args = cx.new(|cx| InputState::new(window, cx));
        let mcp_url = cx.new(|cx| InputState::new(window, cx));
        let mcp_headers = cx.new(|cx| TextareaState::new(window, cx));
        let mcp_env = cx.new(|cx| TextareaState::new(window, cx));
        let settings_inputs = SettingsInputs::new(window, state.lang, cx);
        let vault_inputs = VaultInputs::new(window, state.lang, cx);
        // The passphrase fields repaint the strength and mismatch notes as they
        // are typed; the add row validates on its press, not per keystroke.
        for input in [&vault_inputs.passphrase, &vault_inputs.confirm] {
            subs.push(cx.subscribe_in(
                input,
                window,
                |this: &mut Shell,
                 _state: &Entity<InputState>,
                 event: &InputEvent,
                 _window: &mut Window,
                 cx: &mut Context<Shell>| {
                    if matches!(event, InputEvent::Change) {
                        this.vault_error = None;
                        cx.notify();
                    }
                },
            ));
        }
        let files_new = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(state.lang, "right.files.newPlaceholder"))
        });
        let files_rename = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr(state.lang, "right.files.renamePlaceholder"))
        });
        // The session rename field: one engine, moved from row to row the way
        // the files pane's rename engine is, so a second rename reuses it.
        let session_rename = cx.new(|cx| InputState::new(window, cx));
        let workspace_rename = cx.new(|cx| InputState::new(window, cx));
        // The composer's inline note editor (the Goal and Feedback commands):
        // one engine, with its placeholder re-pointed when it opens.
        let note_input = cx.new(|cx| InputState::new(window, cx));
        subs.push(cx.subscribe_in(
            &note_input,
            window,
            |this: &mut Shell,
             _state: &Entity<InputState>,
             event: &InputEvent,
             window: &mut Window,
             cx: &mut Context<Shell>| {
                // Enter commits, which is the same contract the rename fields
                // follow. Escape is handled by the note card's key listener.
                if matches!(event, InputEvent::PressEnter { shift: false, .. }) {
                    this.commit_note(window, cx);
                }
            },
        ));
        // The extension quick input card: its field is the reader's way back to
        // whatever promise the runtime is holding open.
        let quick_input = cx.new(|cx| InputState::new(window, cx));
        subs.push(cx.subscribe_in(
            &quick_input,
            window,
            |this: &mut Shell,
             _state: &Entity<InputState>,
             event: &InputEvent,
             _window: &mut Window,
             cx: &mut Context<Shell>| match event {
                InputEvent::Change => this.quick_input_edited(cx),
                InputEvent::PressEnter { .. } => this.quick_input_accept(cx),
                _ => {}
            },
        ));
        subs.push(cx.subscribe_in(
            &workspace_rename,
            window,
            |this: &mut Shell,
             _state: &Entity<InputState>,
             event: &InputEvent,
             _window: &mut Window,
             cx: &mut Context<Shell>| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.commit_workspace_rename(cx);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &session_rename,
            window,
            |this: &mut Shell,
             _state: &Entity<InputState>,
             event: &InputEvent,
             _window: &mut Window,
             cx: &mut Context<Shell>| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.commit_session_rename(cx);
                }
            },
        ));
        subs.push(cx.subscribe_in(
            &browser_url,
            window,
            |this: &mut Shell,
             _state: &Entity<InputState>,
             event: &InputEvent,
             _window: &mut Window,
             cx: &mut Context<Shell>| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.browser_submit(cx);
                }
            },
        ));
        // Typing in the default-model picker filters its list, and the Shell
        // draws that list: the field's change must ask for a frame.
        subs.push(cx.subscribe_in(
            &default_model_query,
            window,
            |_this: &mut Shell,
             _state: &Entity<InputState>,
             event: &InputEvent,
             _window: &mut Window,
             cx: &mut Context<Shell>| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        ));
        let palette = cx.weak_entity();
        subs.push(cx.intercept_keystrokes(move |event, window, cx| {
            let Some(shell) = palette.upgrade() else {
                return;
            };
            if shell.read(cx).quick.is_open() {
                match event.keystroke.key.as_str() {
                    "escape" => {
                        shell.update(cx, |this, cx| this.quick_input_cancel(window, cx));
                        cx.stop_propagation();
                    }
                    "up" => {
                        shell.update(cx, |this, cx| this.quick_input_move(-1, cx));
                        cx.stop_propagation();
                    }
                    "down" => {
                        shell.update(cx, |this, cx| this.quick_input_move(1, cx));
                        cx.stop_propagation();
                    }
                    // Everything else belongs to the field the card focused.
                    _ => {}
                }
                return;
            }
            if shell.read(cx).image_lightbox.is_some() {
                if event.keystroke.key.as_str() == "escape" {
                    shell.update(cx, |this, cx| {
                        this.image_lightbox = None;
                        cx.notify();
                    });
                }
                cx.stop_propagation();
                return;
            }
            if !shell.read(cx).composer_focused(window, cx) {
                return;
            }
            if !shell.read(cx).slash.open && shell.read(cx).command_menu.trigger.is_some() {
                let key = event.keystroke.key.as_str();
                if matches!(key, "escape") {
                    // Dismissing the picker must leave no picker text: the
                    // `@query` token goes with the card.
                    shell.update(cx, |this, cx| this.dismiss_command_card(window, cx));
                    cx.stop_propagation();
                } else if matches!(key, "up" | "down") {
                    shell.update(cx, |this, cx| this.command_card_key(key, cx));
                    cx.stop_propagation();
                }
                return;
            }
            if !shell.read(cx).slash.open {
                return;
            }
            let keystroke = event.keystroke.clone();
            if keystroke.key.as_str() == "escape" {
                // The palette owns its query: dismissing it leaves an empty
                // composer, the same contract the reference card has.
                shell.update(cx, |this, cx| this.dismiss_slash_palette(window, cx));
                cx.stop_propagation();
                return;
            }
            let handled = shell.update(cx, |this, cx| this.slash_key(&keystroke, cx));
            if handled == super::slash_palette::SlashKey::Handled {
                cx.stop_propagation();
            }
        }));
        let (task_runs, task_requests) = crate::ui::task_runs::TaskRuns::new();
        let launcher_on_start = state.settings.global.general.launcher_on_start;
        let mut shell = Self {
            state,
            foreground_tasks: Vec::new(),
            task_runs: None,
            graph_zoom: 1.0,
            graph_tree: true,
            graph_pan: (0.0, 0.0),
            graph_pan_drag: None,
            graph_selected: None,
            graph_board: false,
            task_run_sessions: std::collections::BTreeMap::new(),
            peer_task_runs: std::collections::BTreeMap::new(),
            peer_task_deadlines: std::collections::BTreeMap::new(),
            peer_delegation_runs: std::collections::BTreeMap::new(),
            composer,
            placeholder_key,
            placeholder_fit: None,
            todo_open: false,
            queue_edit,
            queue_edit_for: None,
            queue_open: false,
            search,
            plugin_search,
            policy_entry,
            browser_url,
            default_model_query,
            default_model_open: false,
            federation_name,
            federation_expose_search,
            federation_capability_search,
            federation_knowledge,
            federation_knowledge_payload,
            federation_task_steps,
            federation_task_tokens,
            federation_task_deadline,
            memory_query,
            memory_add_input,
            memory_edit_input,
            browser_pane: None,
            browser_shown_url: String::new(),
            browser_rev: 0,
            browser_frame_seq: 0,
            browser_render: None,
            browser_render_stale: Vec::new(),
            browser_frame_size: (0, 0),
            browser_bounds: std::rc::Rc::new(std::cell::Cell::new(None)),
            browser_scale: std::rc::Rc::new(std::cell::Cell::new(1.0)),
            browser_last_move: None,
            browser_resize_want: None,
            browser_resize_at: None,
            browser_pressed: None,
            browser_click: None,
            browser_typed: None,
            browser_modifiers: gpui_kit::Modifiers::default(),
            browser_webview: None,
            browser_webview_pending: false,
            browser_script: std::sync::Arc::new(crate::browser::script::ScriptBridge::default()),
            preset_details: None,
            preset_advanced: None,
            preset_editor: None,
            preset_editor_error: None,
            market: Vec::new(),
            market_loaded: false,
            market_error: None,
            market_search,
            market_query: String::new(),
            market_limit: 60,
            market_url,
            market_fetching: 0,
            market_fetch_error: None,
            market_installing: None,
            market_install_error: None,
            market_sources_open: false,
            skills_save_error: None,
            web_search_key_error: None,
            skill_search,
            skill_query: String::new(),
            skill_add_open: false,
            skill_add_path,
            skill_add_name,
            traj_search,
            traj_actual_duration: false,
            traj_actual_time: true,
            traj_turns_collapsed: false,
            traj_calls_collapsed: false,
            traj_summary_hover: false,
            traj_runs: true,
            traj_run_page: 0,
            traj_run: None,
            traj_select: None,
            traj_tab: 0,
            traj_query: String::new(),
            traj_lane_w: std::rc::Rc::new(std::cell::Cell::new(None)),
            audit_table: true,
            audit_result: 0,
            audit_range: 0,
            audit_event: None,
            audit_search,
            audit_mode: 0,
            audit_query: String::new(),
            audit_category: None,
            audit_page: 0,
            audit_turn_open: BTreeSet::new(),
            audit_open: BTreeSet::new(),
            audit_full: BTreeSet::new(),
            audit_call_limits: std::collections::BTreeMap::new(),
            picker_search,
            catalog_query,
            catalog_query_text: String::new(),
            catalog_filter: super::right_panel::CatalogFilter::All,
            right_search,
            right_search_text: String::new(),
            right_search_scope: super::right_panel::RightSearchScope::All,
            task_search,
            extension_search,
            tools_search,
            task_name,
            task_prompt,
            task_every,
            task_filter: 0,
            task_delete: None,
            permission_confirm: None,
            trust_confirm: None,
            trust_error: None,
            developer_tools_failed: false,
            settings_activity_at: None,
            settings_search,
            settings_query: String::new(),
            settings_toast: None,
            settings_toast_seq: 0,
            shortcuts_open: false,
            config_open_failed: false,
            models_add_open: false,
            models_add_route: ModelsAddRoute::Catalogue,
            add_route,
            add_display,
            add_base_url,
            add_key_vault: None,
            add_api_mode: None,
            model_rows: Vec::new(),
            model_row_subs: Vec::new(),
            new_model_id,
            new_model_name,
            models_advanced_open: false,
            catalogue_choice: None,
            catalogue_open: false,
            composer_value: String::new(),
            caps: Vec::new(),
            caps_generation: 0,
            caps_ready: false,
            plugins: Vec::new(),
            plugins_generation: 0,
            plugins_ready: false,
            extension_commands: crate::extension::cached_commands(),
            extension_panel_epoch,
            revealed_webview_pages: std::collections::BTreeSet::new(),
            center_extension_panels,
            left_extension_panels,
            right_extension_panels,
            bottom_extension_panels,
            extension_themes: Some(extension_themes),
            extension_statuses: Some(extension_statuses),
            extensions_tab: 0,
            extension_market: None,
            extension_market_error: None,
            extension_market_fetching: false,
            extension_market_tab: 0,
            extension_market_vscode: None,
            extension_market_vscode_answered: None,
            extension_market_vscode_pending: None,
            extension_market_installing: None,
            extension_market_download: MarketDownloadProgress::default(),
            extension_market_versions: std::collections::HashMap::new(),
            extension_market_url_input,
            extension_market_search,
            settings_inputs,
            vault_inputs,
            vault_revealed: None,
            vault_confirm_delete: None,
            vault_error: None,
            vault_busy: false,
            mcp_search,
            mcp_query: String::new(),
            mcp_open: None,
            mcp_form_open: false,
            mcp_editing: None,
            mcp_scope: McpScope::Global,
            mcp_http: false,
            mcp_refusal: None,
            mcp_name,
            mcp_command,
            mcp_args,
            mcp_url,
            mcp_headers,
            mcp_env,
            transcript_scroll: ScrollHandle::new(),
            changes_preview_scroll: ScrollHandle::new(),
            turn_index_cache: std::cell::RefCell::new(TurnIndexCache::default()),
            traj_events: std::cell::RefCell::new(super::trajectory::EventsCache::default()),
            transcript_layout: std::cell::RefCell::new(
                super::transcript::TranscriptLayout::default(),
            ),
            transcript_images: std::cell::RefCell::new(
                super::transcript::TranscriptImageCache::default(),
            ),
            image_lightbox: None,
            body_states: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            body_scrolls: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            frame_trace: super::frame_trace::FrameTrace::from_env(),
            frame_no: 0,
            elapsed_painted: None,
            tail_max: None,
            tail_session: None,
            following_tail: true,
            audit_jump_to: None,
            think_open: std::collections::HashSet::new(),
            inject_open: std::collections::HashSet::new(),
            question_progress: std::collections::HashMap::new(),
            process_open: std::collections::HashSet::new(),
            process_page: std::cell::RefCell::new(std::collections::HashMap::new()),
            timeline_page: std::cell::RefCell::new(std::collections::HashMap::new()),
            segment_page: std::cell::RefCell::new(std::collections::HashMap::new()),
            task_resume_checked: None,
            compaction_open: std::collections::HashSet::new(),
            chat_last_offset: 0.0,
            traj_last_offset: 0.0,
            chat_smooth: super::smooth::Smooth::default(),
            pending_jump: None,
            rail_pinned: None,
            traj_smooth: super::smooth::Smooth::default(),
            traj_scroll: ScrollHandle::new(),
            audit_scroll: ScrollHandle::new(),
            audit_cache: std::cell::RefCell::new(super::audit::AuditCache::default()),
            review_cache: std::cell::RefCell::new(super::review::ReviewCache::default()),
            review_requested: None,
            review_selected: None,
            review_scroll: ScrollHandle::new(),
            review_diff: std::cell::RefCell::new(None),
            side_scroll: ScrollHandle::new(),
            side_focus: cx.focus_handle(),
            rail_scroll: ScrollHandle::new(),
            settings_scroll: ScrollHandle::new(),
            rail_hover: None,
            rail_over_tick: None,
            rail_over_preview: None,
            copied_message: None,
            selection_start: None,
            changes_open: std::collections::HashSet::new(),
            changes_hover: None,
            changes_preview: None,
            changes_cache: std::cell::RefCell::new(ChangesCache::default()),
            rail_active: None,
            conversation_w: px(0.0),
            chat_user_w,
            sidebar_user_w,
            viewport_w,
            jobs_arm: None,
            jobs_open: false,
            jobs_expanded: BTreeSet::new(),
            jobs_output_cache: std::collections::HashMap::new(),
            jobs_counts: (0, 0),
            jobs_counts_for: None,
            jobs_counts_version: 0,
            command_menu: super::command_menu::CommandMenu::default(),
            file_index: crate::workspace_index::FileIndex::default(),
            index_build: None,
            index_watch: None,
            index_watch_root: None,
            index_watch_task: None,
            index_watch_close: None,
            index_watch_generation: 0,
            #[cfg(test)]
            index_builds: 0,
            slash: super::slash_palette::SlashPalette::default(),
            note: None,
            note_input,
            quick: super::quick_input::QuickInputOverlay::default(),
            quick_input,
            viewport_h: window.viewport_size().height.as_f32(),
            chat_drag: None,
            chat_hover: None,
            sidebar_drag: None,
            renaming_session: None,
            session_rename,
            renaming_workspace: None,
            workspace_rename,
            trash_open: false,
            installed_open: std::collections::BTreeSet::new(),
            installed_cache: crate::installed::InstalledCache::default(),
            trace_rows: Vec::new(),
            trace_session: None,
            trace_pages: 0,
            trace: PageFlow::default(),
            trace_done: false,
            older_anchor: None,
            older: PageFlow::default(),
            compaction_checked: std::collections::HashSet::new(),
            plugins_tab: 0,
            skills_browse_open: false,
            skills_dirs_open: false,
            skill_filter: SkillFilter::All,
            trash_entries: Vec::new(),
            terminal_focus: cx.focus_handle(),
            terminal_running: false,
            browser_focus: cx.focus_handle(),
            right_hover: false,
            right: super::right_panel::RightPanel {
                graph_fit: true,
                open: launcher_on_start,
                ..super::right_panel::RightPanel::default()
            },
            files: super::right_panel::FilesPane::new(files_new, files_rename, files_note),
            models_fetched: None,
            models_fetched_windows: std::collections::BTreeMap::new(),
            models_fetch_failed: false,
            models_fetch_needs_base_url: false,
            models_fetching: false,
            models_selected: std::collections::BTreeSet::new(),
            _subs: subs,
        };
        crate::extension::runs::install_runs_service(task_runs.clone());
        shell.task_runs = Some(task_runs.clone());
        let pump = cx.spawn(async move |this, cx| {
            while let Ok(command) = task_requests.recv().await {
                match command {
                    crate::ui::task_runs::RunCommand::Start { id, spec } => {
                        let outcome =
                            this.update(cx, |shell, cx| shell.start_task_run(&id, &spec, cx));
                        match outcome {
                            Ok(Ok(())) => task_runs.record(
                                &id,
                                crate::extension::runs::RunState::Running,
                                None,
                                0,
                                0,
                                None,
                            ),
                            Ok(Err(why)) => task_runs.record(
                                &id,
                                crate::extension::runs::RunState::Failed,
                                None,
                                0,
                                0,
                                Some(why),
                            ),
                            Err(_) => task_runs.record(
                                &id,
                                crate::extension::runs::RunState::Failed,
                                None,
                                0,
                                0,
                                Some("the shell is gone".to_string()),
                            ),
                        }
                    }
                    crate::ui::task_runs::RunCommand::Cancel { id } => {
                        let _ = this.update(cx, |shell, cx| shell.cancel_task_run(&id, cx));
                    }
                }
            }
        });
        shell.keep_task(pump);
        let mut roots: std::collections::BTreeSet<std::path::PathBuf> =
            std::collections::BTreeSet::new();
        let active = shell.state.settings.active_workspace_root();
        if !active.is_empty() {
            roots.insert(std::path::PathBuf::from(active));
        }
        for workspace in &shell.state.settings.global.workspaces {
            if !workspace.root.is_empty() {
                roots.insert(std::path::PathBuf::from(&workspace.root));
            }
        }
        for root in roots {
            let count =
                crate::task_tools::reconcile(&root, &shell.state.subagents, &shell.state.jobs);
            if count > 0 {
                log::info!(
                    "tasks: {count} interrupted attempt(s) marked at {}",
                    root.display()
                );
            }
        }
        crate::theme::set_font_families(
            &shell.state.settings.global.general.ui_font_family,
            &shell.state.settings.global.general.code_font_family,
        );
        crate::theme::apply(&shell.state.settings.global.general.theme_mode, window, cx);
        shell
            ._subs
            .push(cx.observe_window_appearance(window, |this, window, cx| {
                this.appearance_changed(window, cx);
            }));
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(120))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        // The policy file's stamp is checked here, not per frame:
                        // an edited policy takes effect without a restart.
                        this.refresh_terminal_policy(cx);
                        this.sync_terminal(cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(2))
                    .await;
                let observed = this.update(cx, |this, cx| {
                    if !this.right.open
                        || this.right.tab != Some(super::right_panel::RightTab::Federation)
                    {
                        return false;
                    }
                    let before: Vec<String> = this
                        .right
                        .federation
                        .discovered
                        .iter()
                        .map(|row| row.node.clone())
                        .collect();
                    this.reload_federation_quiet();
                    let after: Vec<String> = this
                        .right
                        .federation
                        .discovered
                        .iter()
                        .map(|row| row.node.clone())
                        .collect();
                    if before == after {
                        false
                    } else {
                        cx.notify();
                        true
                    }
                });
                if observed.is_err() {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(1))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        this.tick_jobs(std::time::Instant::now(), cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(100))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        // Idle only when no child runs AND no child has a prompt
                        // waiting: a queued prompt is the clock's own work.
                        if this.state.subagents.running_count() == 0
                            && !this.state.subagents.any_pending()
                        {
                            return;
                        }
                        if this.state.subagent.is_some() {
                            this.state.refresh_subagent_preview();
                        }
                        if this.state.subagents.any_pending() {
                            this.drain_subagent_prompts(cx);
                        }
                        this.frame_notify("subagent-clock", cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(120))
                    .await;
                if this.update(cx, |this, cx| this.sync_browser(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        // Extension views ask for files (`vscode.open`) and comparisons
        // (`vscode.diff`) through the host's queues instead of holding the
        // shell, so the shell is what turns each request into a tab or pane.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                if this
                    .update_in(cx, |this, window, cx| {
                        this.open_extension_opens(window, cx);
                        this.open_extension_diffs(cx);
                        this.drain_extension_quick_inputs(window, cx);
                        // A generation published after the shell mounted its
                        // panels (a VS Code extension activating at startup,
                        // say) changes the panel list; the epoch says so
                        // without asking the host to rebuild every tick.
                        let epoch = crate::extension::panel_epoch();
                        if epoch != this.extension_panel_epoch {
                            this.extension_panel_epoch = epoch;
                            this.refresh_extension_command_panel_projections(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        let (frame_wake, frame_arrived) = async_channel::bounded::<()>(1);
        shell.state.browser.frames().set_wake(frame_wake);
        cx.spawn(async move |this, cx| {
            while frame_arrived.recv().await.is_ok() {
                if this.update(cx, |this, cx| this.sync_browser(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        // The scheduler: one check every 5 seconds, so a task comes due while the
        // window is open without needing a turn of its own to hang off.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(5))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        if !this.state.settings.global.schedules.is_empty() {
                            this.check_schedules(cx);
                        }
                        // Durable task records live in their own store and must
                        // fire whether or not any automation task exists.
                        this.check_task_schedules(cx);
                        this.expire_task_deadlines(cx);
                        // Peer work must not depend on the reader having a local
                        // schedule: an accepted delegation is claimed by this tick.
                        this.settle_observed_tasks();
                        this.check_peer_delegation_cancels();
                        let due = this.task_resume_checked.is_none_or(|last| {
                            last.elapsed() >= std::time::Duration::from_secs(30)
                        });
                        if due {
                            this.task_resume_checked = Some(std::time::Instant::now());
                            this.check_task_resumes(cx);
                        }
                        this.check_peer_tasks(cx);
                        this.check_peer_delegations(cx);
                        this.check_peer_task_deadlines();
                        this.refresh_peer_mirrors();
                        // A 24/7 window must not stay "running" on a dead
                        // task's stale marker; the watchdog ends it.
                        this.expire_stalled_turns(cx);
                        // The Tasks pane caches the store records; while it is
                        // on screen, one refresh per tick keeps a scheduled
                        // task's countdown and its firing live.
                        if this.right.open
                            && this.right.tab == Some(crate::ui::right_panel::RightTab::Tasks)
                        {
                            this.right.tasks.borrow_mut().take();
                            cx.notify();
                        }
                        // A chat/workspace switch only marks the settings
                        // dirty; one write per tick replaces one per click.
                        this.state.flush_settings();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        shell.caps = crate::caps::capabilities(&built.agent);
        shell.caps_generation = shell.state.policy_generation;
        shell.caps_ready = shell.state.settings.workspace.disabled.tools.is_empty()
            && shell.state.settings.workspace.disabled.skills.is_empty();
        shell.plugins = built.plugins;
        shell.plugins_generation = shell.state.policy_generation;
        shell.plugins_ready = true;
        if let Some(section) = open_settings {
            shell.open_settings_at(section, window, cx);
        }
        // Opening the restored session is the one moment a legacy log is
        // checked; the rewrite itself runs on the background executor.
        shell.maybe_compact_history(cx);
        // A debug-only launch seam for the frame trace: measure a tab without
        // clicking it. Release builds ignore it entirely.
        #[cfg(debug_assertions)]
        if let Ok(tab) = std::env::var("BSH_TAB") {
            shell.state.tab = match tab.as_str() {
                "trajectory" => crate::state::Tab::Trajectory,
                "review" => crate::state::Tab::Review,
                "audit" => crate::state::Tab::Audit,
                _ => crate::state::Tab::Chat,
            };
            if shell.state.tab == crate::state::Tab::Chat {
                shell.state.mark_active_session_viewed();
            }
        }
        shell
    }

    /// React to the host appearance changing.
    pub(crate) fn fetch_models(&mut self, provider: &str, cx: &mut Context<Self>) {
        let Some(node) = self.state.settings.global.providers.get(provider).cloned() else {
            return;
        };
        let endpoint = node.base_url.trim().to_string();
        if endpoint.is_empty() {
            self.models_fetch_needs_base_url = true;
            cx.notify();
            return;
        }
        let (api_key, _) = crate::caps::provider_credential(
            provider,
            node.api_key_vault.as_deref(),
            &self.state.vault,
        );
        let request =
            crate::settings::capability::list_request(provider, &node, Some(api_key), true);
        let (tx, rx) = async_channel::bounded(1);
        let closer = Self::channel_closer(&rx);
        self.state.runner.rt().spawn(async move {
            let service = crate::settings::capability::service();
            let _ = tx.send(service.discover(request).await).await;
        });
        self.models_fetch_failed = false;
        self.models_fetch_needs_base_url = false;
        self.models_fetching = true;
        let task = cx.spawn(async move |this, cx| {
            let outcome = rx.recv().await;
            let _ = this.update(cx, |this, cx| {
                match outcome {
                    Ok(Ok(result)) => {
                        this.models_fetched_windows =
                            crate::settings::capability::declared_windows(&result);
                        this.models_fetched = Some(
                            result
                                .models
                                .into_iter()
                                .map(|model| model.model_id)
                                .collect(),
                        );
                        this.models_selected.clear();
                    }
                    _ => {
                        this.models_fetched = None;
                        this.models_fetched_windows.clear();
                        this.models_fetch_failed = true;
                    }
                }
                // The ask is over whether it answered or refused, so the
                // trigger goes back to naming the request.
                this.models_fetching = false;
                cx.notify();
            });
        });
        self.keep_task_closing(task, Some(closer));
    }

    /// Tick or untick one fetched model in the picker.
    pub(crate) fn toggle_fetched_model(&mut self, model: &str) {
        if !self.models_selected.remove(model) {
            self.models_selected.insert(model.to_string());
        }
    }

    /// Add every ticked fetched model to the active provider catalog.
    pub(crate) fn add_selected_models(
        &mut self,
        provider: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ids: Vec<(String, Option<u32>)> = self
            .models_selected
            .iter()
            .map(|id| (id.clone(), self.models_fetched_windows.get(id).copied()))
            .collect();
        let draft = self.state.draft_mut();
        for (id, window) in ids {
            let _ = draft.global.add_model(provider, &id, &id, &id, "");
            if let Some(window) = window
                && let Some(leaf) = draft.global.model_entry_mut(provider, &id)
            {
                leaf.context_window = Some(window);
            }
        }
        self.models_selected.clear();
        self.models_fetched = None;
        self.models_fetched_windows.clear();
        self.reload_model_rows(provider, window, cx);
        cx.notify();
    }

    pub(crate) fn appearance_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.draft().global.general.theme_mode == "system" {
            crate::theme::apply("system", window, cx);
            cx.notify();
        }
    }

    /// Drop one pending attachment.
    pub(crate) fn remove_attachment(&mut self, index: usize) {
        if index < self.state.attachments.len() {
            self.state.attachments.remove(index);
        }
    }

    /// Ask for files and mention them in the composer.
    pub(crate) fn attach_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: true,
            prompt: Some("Attach to the message".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                this.intake_paths(&paths, window, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Whether the active session's model takes images.
    fn accepts_images(&self) -> bool {
        let choice = self
            .state
            .active_id
            .as_deref()
            .map(|id| self.state.session_choice(id))
            .unwrap_or_default();
        self.state.settings.accepts_image_for(&choice)
    }

    /// Add one image from the clipboard, or say why it cannot be added.
    fn attach_image(
        &mut self,
        name: String,
        mime: &str,
        bytes: &[u8],
        cx: &mut Context<Self>,
    ) -> bool {
        let attachment = crate::state::Attachment::from_bytes(name, mime, bytes);
        self.push_attachment(attachment, bytes.len(), cx)
    }

    /// Queue one attachment for the next turn, or say why it cannot be queued.
    fn push_attachment(
        &mut self,
        attachment: crate::state::Attachment,
        bytes: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if bytes > crate::state::MAX_ATTACHMENT_BYTES {
            let why = crate::i18n::tr(self.state.lang, "composer.imageTooLarge");
            self.state.notice(why);
            cx.notify();
            return false;
        }
        if !self.accepts_images() {
            let why = crate::i18n::tr(self.state.lang, "composer.imageRefused");
            self.state.notice(why);
            cx.notify();
            return false;
        }
        if self.state.attachments.len() >= crate::state::MAX_ATTACHMENTS {
            let why = crate::i18n::tr_args(
                self.state.lang,
                "composer.imageLimit",
                &[
                    ("count", crate::state::MAX_ATTACHMENTS.to_string()),
                    ("size", "20 MB".to_string()),
                ],
            );
            self.state.notice(why);
            cx.notify();
            return false;
        }
        if attachment.mime.starts_with("audio/") {
            crate::extension::publish(
                crate::extension::topics::AUDIO_CAPTURED,
                serde_json::json!({
                    "name": attachment.name,
                    "mime": attachment.mime,
                }),
            );
        }
        self.state.attachments.push(attachment);
        true
    }

    /// Take one list of picked or dropped paths: an image attaches, anything
    /// else becomes an @mention in the draft.
    fn intake_paths(
        &mut self,
        paths: &[std::path::PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut mention = String::new();
        for path in paths {
            if crate::state::image_mime(path).is_none() {
                mention.push_str(&format!(" @{}", path.display()));
                continue;
            }
            let size = std::fs::metadata(path)
                .map(|meta| meta.len() as usize)
                .unwrap_or(0);
            let Some(attachment) = crate::state::Attachment::from_path(path) else {
                continue;
            };
            self.push_attachment(attachment, size, cx);
        }
        self.mention(&mention, window, cx);
        cx.notify();
    }

    /// Append the paths an intake could not attach as @ mentions.
    fn mention(&mut self, mention: &str, window: &mut Window, cx: &mut Context<Self>) {
        if mention.is_empty() {
            return;
        }
        let current = self.composer.read(cx).value().to_string();
        // Appending a picked path is an INSERT: the caret belongs after it,
        // not back at the draft's start.
        self.set_composer_text(&format!("{current}{mention}"), window, cx);
    }

    /// Take a paste: an image attaches, a copied file attaches or is mentioned,
    /// and text falls through to the field.
    pub(crate) fn paste_clipboard(
        &mut self,
        item: &gpui_kit::ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut took = false;
        let mut mention = String::new();
        for entry in item.entries() {
            match entry {
                gpui_kit::ClipboardEntry::Image(image) => {
                    took = true;
                    let Some((mime, extension, bytes)) =
                        normalized_clipboard_image(image.format, &image.bytes)
                    else {
                        let why = crate::i18n::tr(self.state.lang, "composer.imageUnsupported");
                        self.state.notice(why);
                        continue;
                    };
                    self.attach_image(format!("image.{extension}"), mime, bytes.as_ref(), cx);
                }
                gpui_kit::ClipboardEntry::ExternalPaths(paths) => {
                    took = true;
                    for path in paths.paths() {
                        match crate::state::image_mime(path) {
                            Some(_) => {
                                let size = std::fs::metadata(path)
                                    .map(|meta| meta.len() as usize)
                                    .unwrap_or(0);
                                let Some(attachment) = crate::state::Attachment::from_path(path)
                                else {
                                    continue;
                                };
                                self.push_attachment(attachment, size, cx);
                            }
                            None => mention.push_str(&format!(" @{}", path.display())),
                        }
                    }
                }
                gpui_kit::ClipboardEntry::String(_) => {}
            }
        }
        self.mention(&mention, window, cx);
        cx.notify();
        let has_text = item.entries().iter().any(|entry| {
            matches!(entry, gpui_kit::ClipboardEntry::String(text) if !text.text.is_empty())
        });
        took && !has_text
    }

    /// Attach what the operating system dropped on the window.
    pub(crate) fn drop_files(
        &mut self,
        paths: &gpui_kit::ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.intake_paths(paths.paths(), window, cx);
    }

    /// Ask for a folder and add it as a workspace.
    pub(crate) fn add_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt: SharedString = self.state.lang.tr("side.addWorkspace").into();
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.first() else {
                return;
            };
            this.update_in(cx, |this, _window, cx| {
                this.adopt_workspace(path, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Register a directory as a workspace and switch to it.
    pub(crate) fn adopt_workspace(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        let root = path.to_string_lossy().to_string();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| root.clone());
        let existing = self
            .state
            .settings
            .global
            .workspaces
            .iter()
            .find(|workspace| workspace.root == root)
            .map(|workspace| workspace.id.clone());
        let id = existing.unwrap_or_else(|| self.state.adopt_workspace(&name, &root));
        self.state.settings.global.general.active_workspace = id;
        let _ = self.state.settings.save();
        self.state.refresh_egress_allowlist();
        self.state.ensure_workspace_templates();
        // A new workspace means a new tree and new notes, and the open file
        // tabs belonged to the old root.
        self.refile_workspace(cx);
        crate::extension::publish(
            crate::extension::topics::WORKSPACE_CHANGED,
            serde_json::json!({
                "workspace": self.state.settings.global.general.active_workspace,
                "root": root,
                "reason": "opened",
            }),
        );
        cx.notify();
    }

    /// Open the settings dialog on a given rail section.
    pub(crate) fn open_settings_at(
        &mut self,
        section: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_settings(window, cx);
        let mut section = section;
        if Some(section) == super::settings::section_index("mcp") {
            self.plugins_tab = 1;
            if let Some(plugins) = super::settings::section_index("plugins") {
                section = plugins;
            }
        }
        if Some(section) == super::settings::section_index("tools") {
            self.extensions_tab = 5;
            if let Some(extensions) = super::settings::section_index("extensions") {
                section = extensions;
            }
        }
        self.state.settings_section = section;
    }

    /// Open the settings dialog, loading the fields from the saved settings.
    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.open_settings();
        // The nav filter belongs to one visit; a fresh open shows every cell.
        self.settings_activity_at = super::settings::settings_activity_at();
        self.settings_query.clear();
        self.settings_search
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.preset_editor = None;
        self.preset_editor_error = None;
        self.preset_details = None;
        self.preset_advanced = None;
        self.skill_filter = SkillFilter::All;
        // A write failure belongs to the visit that saw it, like the filter.
        self.skills_save_error = None;
        self.web_search_key_error = None;
        // A confirmation names the save that produced it, so a fresh visit
        // starts with none: the toast never outlives the action it reports.
        self.settings_toast = None;
        self.installed_cache.clear();
        let draft = self.state.draft().clone();
        self.settings_inputs.sync(&draft, window, cx);
        cx.notify();
    }

    /// Close the settings dialog, discarding everything it edited.
    pub(crate) fn cancel_settings(&mut self, cx: &mut Context<Self>) {
        self.state.cancel_settings();
        self.preset_editor = None;
        self.preset_editor_error = None;
        self.preset_details = None;
        self.preset_advanced = None;
        let committed = self.state.settings.global.general.clone();
        self.state.lang = crate::i18n::Lang::from_locale(&committed.lang);
        // The dialog previews its draft's palette; a cancel restores the
        // committed one before the appearance is re-applied.
        let colors = committed
            .extension_theme
            .as_deref()
            .and_then(|id| self.extension_themes.as_ref()?.get(id))
            .map(|palette| palette.colors.clone());
        match colors {
            Some(colors) => crate::theme::set_extension_tokens(&colors),
            None => crate::theme::clear_extension_tokens(),
        }
        crate::theme::apply_here(&committed.theme_mode, cx);
        self.developer_tools_failed = false;
        // The confirmation belongs to the dialog it was drawn in, so closing
        // the dialog clears it rather than leaving it to a timer.
        self.settings_toast = None;
        cx.notify();
    }

    /// Re-read every extension surface a running build can change.
    pub(crate) fn refresh_extension_command_panel_projections(&mut self, cx: &mut Context<Self>) {
        use ferris_sdk::ui::PanelLocation;
        let root = self.state.settings.active_workspace_root();
        let workspace = (!root.is_empty()).then(|| std::path::PathBuf::from(root));
        self.extension_commands = crate::extension::cached_commands();
        let panels = crate::extension::panels(&self.state.settings, workspace.as_deref(), None);
        let lang = self.state.lang;
        self.reveal_extension_webview_pages(&panels, cx);
        let take = |location: PanelLocation| {
            panels
                .iter()
                .filter(|panel| panel.location == location)
                .cloned()
                .collect::<Vec<_>>()
        };
        let center = take(PanelLocation::Center);
        if center.is_empty() {
            self.center_extension_panels = None;
        } else if let Some(view) = self.center_extension_panels.as_ref() {
            view.update(cx, |view, cx| view.replace_surfaces(center, cx));
        } else {
            self.center_extension_panels =
                Some(cx.new(|_| crate::ui::extension_panel::ExtensionPanelView::new(center, lang)));
        }
        let left = take(PanelLocation::Left);
        if left.is_empty() {
            self.left_extension_panels = None;
        } else if let Some(view) = self.left_extension_panels.as_ref() {
            view.update(cx, |view, cx| view.replace_surfaces(left, cx));
        } else {
            self.left_extension_panels =
                Some(cx.new(|_| crate::ui::extension_panel::ExtensionPanelView::new(left, lang)));
        }
        let right = take(PanelLocation::Right);
        if right.is_empty() {
            self.right_extension_panels = None;
        } else if let Some(view) = self.right_extension_panels.as_ref() {
            view.update(cx, |view, cx| view.replace_surfaces(right, cx));
        } else {
            self.right_extension_panels =
                Some(cx.new(|_| crate::ui::extension_panel::ExtensionPanelView::new(right, lang)));
        }
        let bottom = take(PanelLocation::Bottom);
        if bottom.is_empty() {
            self.bottom_extension_panels = None;
        } else if let Some(view) = self.bottom_extension_panels.as_ref() {
            view.update(cx, |view, cx| view.replace_surfaces(bottom, cx));
        } else {
            self.bottom_extension_panels =
                Some(cx.new(|_| crate::ui::extension_panel::ExtensionPanelView::new(bottom, lang)));
        }
    }

    /// A webview page an extension opened (`createWebviewPanel`) becomes its own
    /// tab in the right strip, the way VS Code reveals a panel the extension
    /// created. A page the reader has already seen stays where they put it; a
    /// page the extension disposed takes its tab with it.
    fn reveal_extension_webview_pages(
        &mut self,
        panels: &[crate::extension::host::PanelSurface],
        cx: &mut Context<Self>,
    ) {
        use crate::extension::host::WebviewSpec;
        let pages: std::collections::BTreeSet<String> = panels
            .iter()
            .filter(|panel| matches!(panel.webview, Some(WebviewSpec::Page { .. })))
            .map(|panel| panel.panel_id.clone())
            .collect();
        let fresh: Vec<String> = pages
            .difference(&self.revealed_webview_pages)
            .cloned()
            .collect();
        let gone: Vec<String> = self
            .revealed_webview_pages
            .difference(&pages)
            .cloned()
            .collect();
        self.revealed_webview_pages = pages;
        for id in gone {
            self.close_extension_tab(&id, cx);
        }
        for id in fresh {
            self.open_extension_panel_tab(&id, cx);
        }
    }

    /// Re-read every extension surface a running build can change.
    pub(crate) fn refresh_extension_surfaces(&mut self, cx: &mut Context<Self>) {
        let root = self.state.settings.active_workspace_root();
        let workspace = (!root.is_empty()).then(|| std::path::PathBuf::from(root));
        self.extension_statuses = Some(crate::extension::statuses(
            &self.state.settings,
            workspace.as_deref(),
        ));
        let themes = crate::extension::themes(&self.state.settings, workspace.as_deref());
        let selected = self.state.settings.global.general.extension_theme.clone();
        match selected.as_deref().and_then(|id| themes.get(id)) {
            Some(theme) => {
                if let Some(mode) = crate::theme::palette_mode(&theme.colors) {
                    self.state.settings.global.general.theme_mode = mode.to_string();
                }
                crate::theme::set_extension_tokens(&theme.colors);
            }
            None => crate::theme::clear_extension_tokens(),
        }
        self.extension_themes = Some(themes);
        self.refresh_extension_command_panel_projections(cx);
        self.publish_config_changed();
    }

    /// Tell subscribers that the configuration document changed.
    fn publish_config_changed(&self) {
        crate::extension::publish(
            crate::extension::topics::CONFIG_CHANGED,
            serde_json::json!({}),
        );
    }

    /// Keep the dialog's settings, persist them, and rebuild the capability list.
    pub(crate) fn save_settings(&mut self, cx: &mut Context<Self>) {
        let dialog_open = self.state.draft.is_some();
        if let Some(mut draft) = self.state.draft.clone() {
            let refused = self.settings_inputs.read(&mut draft, cx);
            self.state.draft = Some(draft);
            if let Some(&key) = refused.first() {
                self.toast_settings(crate::i18n::tr(self.state.lang, key).to_string(), true, cx);
                cx.notify();
                return;
            }
        }
        match self.state.commit_settings() {
            Ok(()) => {
                self.preset_editor = None;
                self.preset_editor_error = None;
                self.preset_details = None;
                self.preset_advanced = None;
                self.caps.clear();
                self.plugins.clear();
                // A save can change the inventory (an installed package added
                // or removed in the draft), so the next list re-reads packages.
                self.installed_cache.clear();
                self.developer_tools_failed = false;
                // A full Save supersedes any earlier focused-write refusal.
                self.skills_save_error = None;
                // Extensions observe configuration changes through the bus; a
                // saved document is exactly that event.
                self.publish_config_changed();
                crate::theme::set_font_families(
                    &self.state.settings.global.general.ui_font_family,
                    &self.state.settings.global.general.code_font_family,
                );
                crate::theme::sync(cx);
                self.toast_settings(
                    crate::i18n::tr(self.state.lang, "settings.saved").to_string(),
                    false,
                    cx,
                );
            }
            Err(error) => {
                if !dialog_open {
                    self.state.draft = None;
                }
                self.developer_tools_failed = true;
                self.toast_settings(
                    format!(
                        "{} {error}",
                        crate::i18n::tr(self.state.lang, "settings.saveFailed")
                    ),
                    true,
                    cx,
                );
            }
        }
        cx.notify();
    }

    /// Show the footer's save confirmation, replacing the one already there.
    fn toast_settings(&mut self, text: String, failed: bool, cx: &mut Context<Self>) {
        self.settings_toast_seq = self.settings_toast_seq.wrapping_add(1);
        let seq = self.settings_toast_seq;
        self.settings_toast = Some(SettingsToast { text, failed, seq });
        let lifetime = if failed {
            SETTINGS_TOAST_FAILED
        } else {
            SETTINGS_TOAST
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(lifetime).await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .settings_toast
                    .as_ref()
                    .is_some_and(|toast| toast.seq == seq)
                {
                    this.settings_toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The one reveal path: the header action and the account pane's button
    /// both land here, so the inline error and the notice cannot disagree.
    pub(crate) fn open_config(&mut self, cx: &mut Context<Self>) {
        super::settings::reveal_config_shared(self, cx);
    }

    /// Open the bsh data directory in the platform file browser.
    pub(crate) fn open_data_dir(&mut self, cx: &mut Context<Self>) {
        let lang = self.state.lang;
        match crate::settings::reveal(&crate::settings::dir()) {
            Ok(()) => self.state.notice(lang.tr("settings.openedDataDir")),
            Err(error) => self
                .state
                .notice(format!("{} {error}", lang.tr("settings.revealFailed"))),
        }
        cx.notify();
    }

    /// Install this app as the `bsh` command on PATH - the account menu's item.
    pub(crate) fn install_cli(&mut self, cx: &mut Context<Self>) {
        let lang = self.state.lang;
        match crate::cli_install::install() {
            Ok(installed) => {
                let path = installed.path.display().to_string();
                let key = if installed.added_to_path {
                    "menu.installCliAddedPath"
                } else if installed.on_path {
                    "menu.installCliDone"
                } else {
                    "menu.installCliOnPath"
                };
                self.state
                    .notice(crate::i18n::tr_args(lang, key, &[("path", path)]))
            }
            Err(error) => self
                .state
                .notice(format!("{} {error}", lang.tr("menu.installCliFailed"))),
        }
        cx.notify();
    }

    /// Open the active workspace's egress allowlist in the platform browser.
    pub(crate) fn open_egress_allowlist(&mut self, cx: &mut Context<Self>) {
        let lang = self.state.lang;
        match self.state.egress_allowlist_file() {
            Some(path) => match crate::settings::reveal(&path) {
                Ok(()) => self.state.notice(lang.tr("settings.policyOpenedFile")),
                Err(error) => self
                    .state
                    .notice(format!("{} {error}", lang.tr("settings.revealFailed"))),
            },
            None => self.state.notice(lang.tr("settings.policyNoWorkspace")),
        }
        cx.notify();
    }

    /// The claim hint for a command token that fills the draft, which is the
    /// reference's `hint.<command>` placeholder.
    fn claim_hint(&self) -> Option<&'static str> {
        let text = self.composer_value.trim();
        if text == "/plan" {
            return Some("hint.plan");
        }
        if text == "/goal" {
            return Some(
                if self
                    .state
                    .active_session()
                    .and_then(|session| session.goal.as_ref())
                    .is_some()
                {
                    "hint.goal.active"
                } else {
                    "hint.goal"
                },
            );
        }
        None
    }

    /// In-progress picks for an unanswered question card, keyed by session
    /// and message index: the current step and the picks made at each step.
    pub(crate) fn question_progress_mut(
        &mut self,
        session: &str,
        index: usize,
    ) -> &mut QuestionProgress {
        self.question_progress
            .entry((session.to_string(), index))
            .or_default()
    }

    /// A single-select click: record the pick, then advance to the next
    /// question - or send the answers when it was the last one.
    pub(crate) fn pick_question_option(
        &mut self,
        session: &str,
        index: usize,
        option: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let total = self
            .state
            .store
            .session(session)
            .and_then(|s| s.messages.get(index))
            .and_then(|m| m.question.as_ref())
            .map(|q| q.questions.len())
            .unwrap_or(1);
        let (step, last) = {
            let progress = self.question_progress_mut(session, index);
            while progress.picks.len() < total {
                progress.picks.push(Vec::new());
            }
            progress.picks[progress.step] = vec![option];
            (progress.step, progress.step + 1 >= total)
        };
        if last {
            self.send_question_answers(session, index, window, cx);
        } else {
            let progress = self.question_progress_mut(session, index);
            progress.step = step + 1;
            cx.notify();
        }
    }

    /// A multi-select click: toggle the option in the current step's picks.
    pub(crate) fn toggle_question_option(&mut self, session: &str, index: usize, option: String) {
        let total = self
            .state
            .store
            .session(session)
            .and_then(|s| s.messages.get(index))
            .and_then(|m| m.question.as_ref())
            .map(|q| q.questions.len())
            .unwrap_or(1);
        let progress = self.question_progress_mut(session, index);
        while progress.picks.len() < total {
            progress.picks.push(Vec::new());
        }
        let step = progress.step.min(total.saturating_sub(1));
        progress.step = step;
        let picks = &mut progress.picks[step];
        if let Some(pos) = picks.iter().position(|p| *p == option) {
            picks.remove(pos);
        } else {
            picks.push(option);
        }
    }

    /// Jump to any step in the card, keeping every pick.
    pub(crate) fn question_goto(&mut self, session: &str, index: usize, step: usize) {
        let total = self
            .state
            .store
            .session(session)
            .and_then(|s| s.messages.get(index))
            .and_then(|m| m.question.as_ref())
            .map(|q| q.questions.len())
            .unwrap_or(1);
        let progress = self.question_progress_mut(session, index);
        while progress.picks.len() < total {
            progress.picks.push(Vec::new());
        }
        progress.step = step.min(total.saturating_sub(1));
    }

    /// Back one step, keeping the picks already made.
    pub(crate) fn question_back(&mut self, session: &str, index: usize) {
        let progress = self.question_progress_mut(session, index);
        progress.step = progress.step.saturating_sub(1);
    }

    /// The multi-select Next / Send button: advance, or send on the last step.
    pub(crate) fn question_next(
        &mut self,
        session: &str,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let total = self
            .state
            .store
            .session(session)
            .and_then(|s| s.messages.get(index))
            .and_then(|m| m.question.as_ref())
            .map(|q| q.questions.len())
            .unwrap_or(1);
        let (step, last) = {
            let progress = self.question_progress_mut(session, index);
            (progress.step, progress.step + 1 >= total)
        };
        if last {
            self.send_question_answers(session, index, window, cx);
        } else {
            let progress = self.question_progress_mut(session, index);
            progress.step = step + 1;
            cx.notify();
        }
    }

    /// Settle the card with every step's picks and send them as one message.
    fn send_question_answers(
        &mut self,
        session: &str,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let progress = self
            .question_progress
            .remove(&(session.to_string(), index))
            .unwrap_or_default();
        let text = self
            .state
            .store
            .session(session)
            .and_then(|s| s.messages.get(index))
            .and_then(|m| m.question.as_ref())
            .map(|q| {
                q.questions
                    .iter()
                    .enumerate()
                    .map(|(i, item)| {
                        let picks = progress.picks.get(i).cloned().unwrap_or_default();
                        format!("{}: {}", item.question, picks.join(", "))
                    })
                    .collect::<Vec<_>>()
                    .join(
                        "
",
                    )
            })
            .unwrap_or_default();
        self.answer_question(index, text, window, cx);
    }

    /// One click on a question option: settle the card with the choice and
    /// send it as the reader's next message, exactly as if they had typed it.
    pub(crate) fn answer_question(
        &mut self,
        index: usize,
        option: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.state.active_id.clone() {
            self.question_progress.remove(&(id.clone(), index));
            if let Some(session) = self.state.store.session_mut(&id)
                && let Some(message) = session.messages.get_mut(index)
                && let Some(question) = &mut message.question
            {
                question.answered = Some(option.clone());
            }
        }
        if let Some(id) = self.state.active_id.clone()
            && self.state.is_streaming(&id)
            && self.state.steers(&id).is_some()
            && !self.state.steer_blocked(&id)
        {
            let seq = self.state.enqueue(&id, option, Vec::new());
            self.steer_now(&id, seq, cx);
            cx.notify();
            return;
        }
        self.composer
            .update(cx, |input, cx| input.set_value(option, window, cx));
        self.send(window, cx);
    }

    /// Send the composer's text, or queue it while the session is running.
    pub(crate) fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.send_with(window, cx, false);
    }

    /// Enter's own send: the message is painted before the turn behind it is
    /// built, so the reader's own row answers the keystroke.
    fn send_from_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.send_with(window, cx, true);
    }

    /// Send the composer's text. `after_paint` holds the turn's build back to
    /// the frame after the one that paints the row (see [Self::open_turn_after_paint]).
    fn send_with(&mut self, window: &mut Window, cx: &mut Context<Self>, after_paint: bool) {
        let text = self.composer.read(cx).value().trim().to_string();
        // A subagent turn is text: an attachment belongs to the chat's own
        // composer, so an image-only draft has nothing to say there.
        if let Some(id) = self
            .state
            .subagent
            .as_ref()
            .map(|subagent| subagent.id.clone())
        {
            if !text.is_empty() {
                self.send_to_subagent(id, text, window, cx);
            }
            return;
        }
        // Measured: the reference's `empty = draft.trim() === "" &&
        // attachments.length === 0`, so an image with no words is a send.
        if text.is_empty() && self.state.attachments.is_empty() {
            return;
        }
        let attachments = std::mem::take(&mut self.state.attachments);
        let bytes = text.len();
        let model = self.state.effective().model_name;
        let turn = match self.submit(text, attachments, cx) {
            Submit::Accepted => None,
            Submit::Turn(turn) => Some(turn),
            // A refusal leaves the chips where the reader can retry them.
            Submit::Refused(attachments) => {
                self.state.attachments = attachments;
                return;
            }
        };
        let session_id = self.state.active_session();
        crate::extension::publish(
            crate::extension::topics::MODEL_REQUESTED,
            serde_json::json!({
                "model": model,
                "session": session_id,
                "bytes": bytes,
            }),
        );
        crate::extension::publish(
            crate::extension::topics::AGENT_STARTED,
            serde_json::json!({ "session": session_id }),
        );
        self.clear_composer(window, cx);
        if let Some(turn) = turn {
            if after_paint {
                self.open_turn_after_paint(*turn, window, cx);
            } else {
                self.open_turn(*turn, cx);
            }
        }
    }

    /// Send words the reader did not type into the composer, as a turn of its
    /// own.
    pub(crate) fn deliver_request(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        if let Some(id) = self
            .state
            .subagent
            .as_ref()
            .map(|subagent| subagent.id.clone())
        {
            self.send_to_subagent(id, text, window, cx);
            return true;
        }
        let bytes = text.len();
        let model = self.state.effective().model_name;
        let turn = match self.submit(text.clone(), Vec::new(), cx) {
            Submit::Accepted => None,
            Submit::Turn(turn) => Some(turn),
            Submit::Refused(_) => {
                self.composer
                    .update(cx, |state, cx| state.set_value(text.clone(), window, cx));
                self.composer_value = text;
                cx.notify();
                return false;
            }
        };
        if let Some(turn) = turn {
            self.open_turn(*turn, cx);
        }
        let session_id = self.state.active_session();
        crate::extension::publish(
            crate::extension::topics::MODEL_REQUESTED,
            serde_json::json!({
                "model": model,
                "session": session_id,
                "bytes": bytes,
            }),
        );
        crate::extension::publish(
            crate::extension::topics::AGENT_STARTED,
            serde_json::json!({ "session": session_id }),
        );
        cx.notify();
        true
    }

    /// Tell the reader when a leading `/name` token names no enabled skill.
    pub(crate) fn warn_unresolved_skill(&mut self, text: &str) {
        let Some(name) = crate::skill_invocation::leading_skill_name(text) else {
            return;
        };
        let known = super::slash_palette::slash_skills(&self.state)
            .iter()
            .any(|skill| skill.name == name);
        if known {
            return;
        }
        let notice = crate::i18n::tr(self.state.lang, "skill.notEnabled").replace("{name}", &name);
        self.state.notice(notice);
    }

    /// Tell the reader when a leading `/name` token has the qualified-command
    /// shape but no loaded extension answers for it.
    pub(crate) fn warn_unresolved_command(&mut self, text: &str) {
        let Some(name) = crate::command_invocation::unavailable(&self.extension_commands, text)
        else {
            return;
        };
        let notice =
            crate::i18n::tr(self.state.lang, "slash.commandUnavailable").replace("{name}", name);
        self.state.notice(notice);
    }

    /// The text one submission sends to the model.
    fn request_text(&self, text: &str, plan: bool) -> String {
        let composed = crate::command_invocation::compose(&self.extension_commands, text)
            .unwrap_or_else(|| text.to_string());
        let mut out = String::new();
        // A stopped turn keeps its rows and tool results; the note tells the
        // model to continue from them instead of re-reading the workspace.
        if let Some(note) = self.state.resume_note(&composed) {
            out.push_str(note);
            out.push_str("\n\n");
        }
        out.push_str(&crate::runtime::turn::turn_text(&composed, plan));
        out
    }

    /// Put one message into the session: queue it behind a running turn, or
    /// open a turn when the session is idle.
    fn submit(
        &mut self,
        text: String,
        attachments: Vec<crate::state::Attachment>,
        cx: &mut Context<Self>,
    ) -> Submit {
        self.warn_unresolved_skill(&text);
        self.warn_unresolved_command(&text);
        // A typed answer settles the open question card just like a click.
        let answered_question = if let Some(id) = self.state.active_id.clone() {
            let answered = self.state.answer_last_question(&id, &text);
            self.question_progress.retain(|(s, _), _| s != &id);
            answered
        } else {
            false
        };
        if let Some(id) = self.state.active_id.clone()
            && (self.state.is_streaming(&id) || self.state.is_compacting(&id))
        {
            if answered_question
                && self.state.is_streaming(&id)
                && self.state.steers(&id).is_some()
                && !self.state.steer_blocked(&id)
            {
                let seq = self.state.enqueue(&id, text, attachments);
                self.steer_now(&id, seq, cx);
                return Submit::Accepted;
            }
            self.state.enqueue(&id, text, attachments);
            return Submit::Accepted;
        }
        let plan = self.state.active_plan_mode();
        let request = self.request_text(&text, plan);
        let input = crate::state::turn_input(&request, &attachments);
        let images = crate::state::attachment_images(&attachments);
        // The session on screen is the one this send opens a turn in, so its
        // own model choice is what the gate and the build resolve.
        let choice = self
            .state
            .active_id
            .as_deref()
            .map(|id| self.state.session_choice(id))
            .unwrap_or_default();
        // A name the trees no longer define is refused where the reader can see
        // it, before a turn opens against a model nobody chose.
        if let Some(key) = self.state.settings.refusal_for(&choice) {
            let why = crate::i18n::tr(self.state.lang, key);
            self.state.notice(why);
            return Submit::Refused(attachments);
        }
        if let Some(error) =
            crate::caps::credential_error(&self.state.settings, &self.state.vault, &choice)
        {
            let why = error.message(self.state.lang);
            self.state.notice(why);
            return Submit::Refused(attachments);
        }
        let image_slot = self
            .state
            .active_session()
            .map(|session| session.loaded_from + session.messages.len())
            .unwrap_or(0);
        let Some((id, transcript, budget)) = self.state.begin_turn_with_images(&text, &images)
        else {
            return Submit::Refused(attachments);
        };
        self.transcript_images
            .borrow_mut()
            .invalidate_from(image_slot);
        Submit::Turn(Box::new(PendingTurn {
            id,
            input,
            transcript,
            budget,
        }))
    }

    /// Build the turn a submission prepared and start it running.
    fn open_turn(&mut self, turn: PendingTurn, cx: &mut Context<Self>) {
        let PendingTurn {
            id,
            input,
            transcript,
            budget,
        } = turn;
        self.spawn_turn(id, input, transcript, budget, cx);
    }

    /// Start the turn one Enter opened, on the frame after the one that paints
    /// its row.
    ///
    /// The platform runs next-frame callbacks BEFORE the frame's draw, so the
    /// build is handed on to a second callback: the first frame shows the
    /// reader their message, the second one builds the turn behind it.
    fn open_turn_after_paint(
        &mut self,
        turn: PendingTurn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.on_next_frame(window, move |_, window, cx| {
            cx.on_next_frame(window, move |this, _window, cx| {
                // A stop pressed inside those two frames already ended the
                // turn this build belongs to: its row stays, no agent starts.
                if this.state.is_streaming(&turn.id) {
                    this.open_turn(turn, cx);
                }
                cx.notify();
            });
            cx.notify();
        });
        cx.notify();
    }

    /// Send one waiting message to the running turn now - the reference's
    /// Steer.
    pub(crate) fn steer_now(&mut self, id: &str, seq: u64, cx: &mut Context<Self>) {
        if !self.state.is_streaming(id) {
            let Some(queued) = self.state.take_queued(id, seq) else {
                return;
            };
            match self.submit(queued.text.clone(), queued.attachments.clone(), cx) {
                Submit::Accepted => {}
                Submit::Turn(turn) => self.open_turn(*turn, cx),
                Submit::Refused(_) => self.state.restore_queued(id, queued),
            }
            cx.notify();
            return;
        }
        if self.state.steer_blocked(id) {
            let why = crate::i18n::tr(self.state.lang, "queue.settingsChanged");
            self.state.notice(why);
            cx.notify();
            return;
        }
        let Some(mailbox) = self.state.steers(id) else {
            let why = crate::i18n::tr(self.state.lang, "queue.steerStarting");
            self.state.notice(why);
            cx.notify();
            return;
        };
        let Some(queued) = self.state.take_queued(id, seq) else {
            return;
        };
        self.warn_unresolved_skill(&queued.text);
        self.warn_unresolved_command(&queued.text);
        let plan = self.state.plan_mode(id);
        let request = self.request_text(&queued.text, plan);
        let input = crate::state::turn_input(&request, &queued.attachments);
        let input = match self.state.turn_agent(id) {
            Some(agent) => crate::skill_invocation::expand(&agent, input).0,
            None => input,
        };
        let accepted = mailbox.push(agent::SteerMessage {
            content: input,
            ticket: seq,
        });
        if !accepted {
            // The turn is holding as many messages as it will take, so the row
            // goes back rather than disappearing into a mailbox no step reads.
            self.state.restore_queued(id, queued);
            let why = crate::i18n::tr(self.state.lang, "queue.steerFailed");
            self.state.notice(why);
            cx.notify();
            return;
        }
        self.state.mark_steering(id, queued);
        cx.notify();
    }

    /// Steer every waiting message, oldest first. True when there was anything
    /// to steer.
    pub(crate) fn steer_all_queued(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.state.active_id.clone() else {
            return false;
        };
        if self.state.subagent.is_some()
            || !self.state.is_streaming(&id)
            || !self.state.has_queued(&id)
        {
            return false;
        }
        if !self.composer.read(cx).value().trim().is_empty() || !self.state.attachments.is_empty() {
            return false;
        }
        if self.slash.open || self.command_menu.trigger.is_some() {
            return false;
        }
        let seqs: Vec<u64> = self
            .state
            .inbox(&id)
            .iter()
            .map(|queued| queued.seq)
            .collect();
        for seq in seqs {
            self.steer_now(&id, seq, cx);
        }
        true
    }

    /// Whether the accelerated chord would steer right now.
    pub(crate) fn expire_stalled_turns(&mut self, cx: &mut Context<Self>) {
        let ended = self.state.expire_stalled_turns(std::time::Instant::now());
        for id in &ended {
            self.state.disarm_goal(id);
            self.drain_inbox(id, cx);
        }
        if !ended.is_empty() {
            cx.notify();
        }
    }

    pub(crate) fn queued_steerable(&self) -> bool {
        self.state.subagent.is_none()
            && self
                .state
                .active_id
                .as_deref()
                .is_some_and(|id| self.state.is_streaming(id) && self.state.has_queued(id))
    }

    /// Continue the selected child run with a follow-up prompt.
    fn send_to_subagent(
        &mut self,
        id: String,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = self.state.subagents.run(&id) else {
            self.state
                .notice(crate::i18n::tr(self.state.lang, "subagents.unavailable").to_string());
            return;
        };
        if !run.hosted_locally() {
            self.state
                .notice(crate::i18n::tr(self.state.lang, "subagents.external").to_string());
            return;
        }
        if run.status.is_running() {
            if !self.state.subagents.queue_followup(&id, &prompt) {
                self.state
                    .notice(crate::i18n::tr(self.state.lang, "subagents.busy").to_string());
                return;
            }
            self.state.refresh_subagent_preview();
            self.clear_composer(window, cx);
            cx.notify();
            return;
        }
        let eff = self.state.effective_in(&run.session);
        let policy = crate::caps::policy_for_effective(&self.state.settings, &eff);
        if let Err(refusal) = crate::caps::check_spawn(
            &policy,
            "spawn_agent",
            &run.session,
            &eff.preset_id,
            &eff.root,
        ) {
            self.state.notice(refusal);
            return;
        }
        let agent = match self.child_agent_for(&run) {
            Ok(agent) => agent,
            Err(message) => {
                self.state.notice(message);
                return;
            }
        };
        if !self.state.subagents.begin_followup(&id, &prompt) {
            self.state
                .notice(crate::i18n::tr(self.state.lang, "subagents.busy").to_string());
            return;
        }
        self.state.refresh_subagent_preview();
        self.clear_composer(window, cx);
        self.spawn_child_turn(&id, agent, prompt, eff, cx);
    }

    /// The live child behind a run, rebuilt from its saved transcript when the
    /// process that ran it is gone.
    fn child_agent_for(
        &mut self,
        run: &crate::subagent::SubagentRun,
    ) -> Result<Arc<tokio::sync::Mutex<agent::Agent>>, String> {
        if let Some(agent) = self.state.subagents.agent(&run.id) {
            return Ok(agent);
        }
        // A child that was never saved has no Session to read a model from; it
        // ran on the parent's resolution, so that is the one to restore.
        let choice = if self.state.store.session(&run.id).is_some() {
            self.state.session_choice(&run.id)
        } else {
            self.state.session_choice(&run.session)
        };
        if let Some(key) = self.state.settings.refusal_for(&choice) {
            return Err(crate::i18n::tr(self.state.lang, key));
        }
        let child = crate::caps::rebuild_child_agent(
            &self.state.settings,
            &self.state.vault,
            &choice,
            &self.state.mcp,
            &run.session,
            &run.id,
            &run.parent,
            run.depth,
            self.state.subagents.clone(),
        )
        .map_err(|error| error.message(self.state.lang))?;
        let history = self
            .state
            .store
            .session(&run.id)
            .map(|session| session.messages.clone())
            .unwrap_or_else(|| run.chat_messages());
        crate::runner::Runner::seed_session(&child, &history);
        let agent = Arc::new(tokio::sync::Mutex::new(child));
        self.state.subagents.set_agent(&run.id, agent.clone());
        Ok(agent)
    }

    /// Start one child turn that answers the reader's prompt.
    fn spawn_child_turn(
        &mut self,
        id: &str,
        agent: Arc<tokio::sync::Mutex<agent::Agent>>,
        prompt: String,
        eff: crate::settings::Effective,
        cx: &mut Context<Self>,
    ) {
        let prompt = match crate::command_invocation::compose(&self.extension_commands, &prompt) {
            Some(composed) => composed,
            None => prompt,
        };
        // The UI task outlives this frame, so the id it reports against is
        // owned rather than borrowed from the caller.
        let id = id.to_string();
        let registry = self.state.subagents.clone();
        let stream_registry = self.state.subagents.clone();
        let stream_id = id.clone();
        let facts = crate::context::RuntimeFacts::from_effective(&eff);
        let handle = self.state.runner.spawn_task(async move {
            let turn_context = crate::context::TurnContext::from_facts(&facts, true);
            let guard = agent.lock().await;
            // A follow-up is a child turn too, so it ends on the child's own
            // rule: its model stops asking for tools.
            let result = crate::caps::stream_child(
                &guard,
                prompt,
                stream_registry,
                &stream_id,
                &turn_context,
            )
            .await;
            let usage = guard.last_token_usage().unwrap_or((0, 0));
            let transcript = crate::caps::child_transcript(&guard);
            (result, usage, transcript)
        });
        self.state.subagents.set_handle(&id, handle.abort_handle());
        let task = cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            let _ = this.update(cx, |this, cx| {
                match outcome {
                    Ok((Ok((text, usage)), _, transcript)) => {
                        registry.finish(&id, text, usage, transcript);
                    }
                    Ok((Err(error), usage, transcript)) => {
                        registry.fail(&id, error, Some(usage), transcript);
                    }
                    Err(error) => {
                        if registry
                            .status(&id)
                            .is_some_and(|status| status.is_running())
                        {
                            let transcript = registry
                                .run(&id)
                                .map(|run| run.transcript)
                                .unwrap_or_default();
                            registry.fail(
                                &id,
                                format!("subagent task ended: {error}"),
                                None,
                                transcript,
                            );
                        }
                    }
                }
                this.state.refresh_subagent_preview();
                this.state.persist_subagents();
                cx.notify();
            });
        });
        self.keep_task(task);
    }

    /// Start the prompt a child accepted while its last turn still streamed.
    pub(crate) fn drain_subagent_prompts(&mut self, cx: &mut Context<Self>) {
        for header in self.state.subagents.headers() {
            if header.status.is_running() || header.pending == 0 {
                continue;
            }
            let Some(run) = self.state.subagents.run(&header.id) else {
                continue;
            };
            let eff = self.state.effective_in(&run.session);
            let policy = crate::caps::policy_for_effective(&self.state.settings, &eff);
            if let Err(refusal) = crate::caps::check_spawn(
                &policy,
                "spawn_agent",
                &run.session,
                &eff.preset_id,
                &eff.root,
            ) {
                self.state.notice(refusal);
                self.state.subagents.drop_pending(&run.id);
                continue;
            }
            let agent = match self.child_agent_for(&run) {
                Ok(agent) => agent,
                Err(message) => {
                    self.state.notice(message);
                    self.state.subagents.drop_pending(&run.id);
                    continue;
                }
            };
            // One prompt per settled run; the rest wait for this turn, so the
            // child never writes two answers over one transcript.
            let Some(prompt) = self.state.subagents.take_pending(&run.id) else {
                continue;
            };
            self.state.refresh_subagent_preview();
            self.spawn_child_turn(&run.id, agent, prompt, eff, cx);
        }
    }

    /// Condense the active session's older history into a model-written
    /// checkpoint, the way the reference's `/compact` does.
    pub(crate) fn command_card_key(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.command_menu.trigger.is_none() {
            return;
        }
        let rows = self.command_menu.rows.len();
        if rows == 0 {
            return;
        }
        match key {
            "down" => {
                self.command_menu.active = (self.command_menu.active + 1) % rows;
            }
            "up" => {
                self.command_menu.active = (self.command_menu.active + rows - 1) % rows;
            }
            _ => {}
        }
        cx.notify();
    }

    /// Rebuild the workspace's code index, the Index row's handler.
    pub(crate) fn index_codel(&mut self, cx: &mut Context<Self>) {
        let lang = self.state.lang;
        let Some(root) = self.state.workspace_root() else {
            self.state.notice(lang.tr("slash.indexNoWorkspace"));
            cx.notify();
            return;
        };
        self.state.notice(lang.tr("slash.indexing"));
        cx.notify();
        let task = cx.spawn(async move |this, cx| {
            let report = cx
                .background_executor()
                .spawn(async move { crate::codel_index::rebuild(&root) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let lang = this.state.lang;
                let text = match report {
                    Ok(report) => crate::i18n::tr_args(
                        lang,
                        "slash.indexed",
                        &[
                            ("files", report.parsed_files.to_string()),
                            ("nodes", report.nodes.to_string()),
                            ("edges", report.edges.to_string()),
                            ("store", report.store.display().to_string()),
                        ],
                    ),
                    Err(error) => {
                        crate::i18n::tr_args(lang, "slash.indexFailed", &[("error", error)])
                    }
                };
                this.state.notice(text);
                cx.notify();
            });
        });
        self.keep_task(task);
    }

    /// Compact the active conversation, the /compact command's entry point.
    pub(crate) fn compact_history(&mut self, cx: &mut Context<Self>) {
        let lang = self.state.lang;
        let Some(id) = self.state.active_id.clone() else {
            self.state.notice(lang.tr("slash.nothingToCompact"));
            cx.notify();
            return;
        };
        self.compact_session(&id, cx);
    }

    /// Compact ONE named session.
    pub(crate) fn compact_session(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let lang = self.state.lang;
        let id = session_id.to_string();
        if self.state.is_streaming(&id)
            || self.state.is_compacting(&id)
            || self.state.has_queued(&id)
        {
            self.refuse_compact(&id, lang.tr("slash.compactBusy"), true, cx);
            return;
        }
        self.state.store.load_unfolded(&id);
        if self.state.store.unfolded_rows(&id) > 0 {
            self.refuse_compact(&id, lang.tr("slash.compactHistoryUnavailable"), true, cx);
            return;
        }
        if !self.state.has_compactable_history(&id) {
            self.refuse_compact(&id, lang.tr("slash.nothingToCompact"), false, cx);
            return;
        }
        let choice = self.state.session_choice(&id);
        if self.state.settings.refusal_for(&choice).is_some() {
            self.refuse_compact(&id, lang.tr("slash.compactNoModel"), true, cx);
            return;
        }
        // The summarizer is not the turn: it carries no goal tools, so no goal
        // store is built for it.
        let built = crate::caps::build_agent_for_session_with_subagents_and_jobs(
            &self.state.settings,
            &self.state.vault,
            &choice,
            &self.state.mcp,
            &id,
            &id,
            self.state.subagents.clone(),
            self.state.jobs.clone(),
            self.state.browser.clone(),
            None,
        );
        if let Some(error) = built.credential_error.as_ref() {
            // The vault's refusal is the real cause and names what is missing;
            // reporting it as a generic summary failure hid a locked vault.
            let text = crate::i18n::tr_args(
                lang,
                "slash.compactNoCredential",
                &[("error", error.to_string())],
            );
            self.refuse_compact(&id, text, true, cx);
            return;
        }
        let agent = built.agent;
        // Drop Fiber handles before the temporary summarizer Agent at scope exit.
        let _extension_activations = built.extension_activations;
        let retain = AppState::COMPACT_RETAIN;
        let (messages, start, replayed) = {
            let Some(session) = self.state.store.session(&id) else {
                self.state.notice(lang.tr("slash.nothingToCompact"));
                cx.notify();
                return;
            };
            let messages = self.state.request_transcript(session);
            let replayed = usize::from(self.state.has_replayed_checkpoint(session));
            let mut probe = agent::agent::AgentSession::new();
            probe.restore_messages(crate::caps::agent_messages(&messages));
            let Some((removed, _)) = probe.split_for_compaction_at(retain) else {
                self.refuse_compact(&id, lang.tr("slash.nothingToCompact"), false, cx);
                return;
            };
            let start = AppState::compaction_boundary(session, removed.len(), replayed);
            (messages, start, replayed)
        };
        agent
            .session()
            .restore_messages(crate::caps::agent_messages(&messages));

        self.state.begin_compact_command(&id);
        self.state.start_compacting(&id);
        self.state.notice(lang.tr("slash.compacting"));
        cx.notify();

        let signal = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handle = self
            .state
            .runner
            .spawn_task(async move { agent.compact_now(retain, &signal).await });
        let task = cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            let _ = this.update(cx, |this, cx| {
                let (text, error, landed) = match outcome {
                    Ok(Ok(Some(report))) => (
                        crate::i18n::tr_args(
                            lang,
                            "slash.compacted",
                            &[
                                ("count", report.replaced.to_string()),
                                ("tokens", report.before_tokens.to_string()),
                            ],
                        ),
                        false,
                        Some(crate::model::CompactionReport {
                            items: report.replaced.saturating_sub(replayed),
                            tokens: report.before_tokens,
                            summary: report.summary,
                            manual: true,
                        }),
                    ),
                    Ok(Ok(None)) => (lang.tr("slash.nothingToCompact"), false, None),
                    Ok(Err(agent::AgentError::Stopped)) => {
                        (lang.tr("slash.compactCancelled"), true, None)
                    }
                    Ok(Err(error)) => (compact_error_text(lang, &error), true, None),
                    Err(error) => (
                        crate::i18n::tr_args(
                            lang,
                            "slash.compactFailed",
                            &[("error", error.to_string())],
                        ),
                        true,
                        None,
                    ),
                };
                if let Some(report) = landed {
                    if this.state.land_manual_compaction(&id, start, report) == 0 {
                        let text = lang.tr("slash.nothingToCompact");
                        this.state.finish_compact_command(&id, text.clone(), false);
                    }
                    this.clear_body_scrolls();
                } else {
                    this.state.finish_compact_command(&id, text.clone(), error);
                }
                this.state.stop_compacting(&id);
                this.state.notice(text);
                // Prompts sent while the summarizer ran are accepted and start
                // after it finishes, which is the reference's inbox rule.
                this.drain_inbox(&id, cx);
                cx.notify();
            });
        });
        self.keep_task(task);
    }

    /// Report one `/compact` outcome that never opened a request.
    fn refuse_compact(
        &mut self,
        id: &str,
        text: impl Into<String>,
        error: bool,
        cx: &mut Context<Self>,
    ) {
        let text = text.into();
        self.state.begin_compact_command(id);
        self.state.finish_compact_command(id, text.clone(), error);
        self.state.notice(text);
        cx.notify();
    }

    /// The typed `/compact` line: the command takes NO arguments.
    pub(crate) fn compact_command_line(&mut self, args: &str, cx: &mut Context<Self>) {
        if !args.trim().is_empty() {
            let Some(id) = self.state.active_id.clone() else {
                return;
            };
            let text = self.state.lang.tr("slash.compactUsage");
            self.refuse_compact(&id, text, true, cx);
            return;
        }
        self.compact_history(cx);
    }

    /// Empty the composer after a submission left it.
    fn clear_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.composer_value.clear();
        cx.notify();
    }

    /// Spawn a turn whose transcript and budget the state has already opened.
    pub(crate) fn spawn_turn(
        &mut self,
        id: String,
        input: react::llm::Content,
        transcript: Vec<crate::model::ChatMessage>,
        budget: usize,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let choice = self.state.session_choice(&id);
        if let Some(key) = self.state.settings.refusal_for(&choice) {
            let why = crate::i18n::tr(self.state.lang, key);
            self.state
                .apply_event(&id, crate::runner::AgentEvent::Error(why.clone()));
            self.state.notice(why);
            return None;
        }
        let goal = self.state.goal(&id);
        let review = self.state.begin_review(&id);
        let change_set = review.as_ref().map(|runtime| runtime.change_set_id());
        let built = crate::caps::build_agent_for_session_with_subagents_jobs_and_review(
            &self.state.settings,
            &self.state.vault,
            &choice,
            &self.state.mcp,
            &id,
            &id,
            self.state.subagents.clone(),
            self.state.jobs.clone(),
            self.state.browser.clone(),
            goal,
            review,
        );
        self.refresh_extension_command_panel_projections(cx);
        if let Some(error) = &built.credential_error {
            let why = error.message(self.state.lang);
            self.state.abandon_review(&id);
            self.state
                .apply_event(&id, crate::runner::AgentEvent::Error(why.clone()));
            self.state.notice(why);
            // A goal round that cannot start keeps no armed round behind it;
            // the reader resumes once the credential is available.
            self.state.disarm_goal(&id);
            return None;
        }
        self.state.set_tools_schema(built.tools_schema_chars);
        self.state.set_persona_complete(built.persona_complete);
        self.state.set_policy(built.policy.clone());
        // The turn's build is the authoritative skill set: an extension that
        // was switched on since the last turn lands in the menu here.
        self.state.record_agent_skills_from(&built.agent);
        let facts = crate::context::RuntimeFacts::from_effective(&built.effective);
        self.state.record_turn_generation(&id);
        crate::extension::hooks::observe(
            "turn.start",
            serde_json::json!({
                "session": id,
                "agent": "bsh",
                "input_chars": transcript
                    .iter()
                    .rev()
                    .find(|message| matches!(message.role, crate::model::Role::User))
                    .map(|message| message.text.chars().count())
                    .unwrap_or(0),
            }),
        );
        let goal_store = built.goal.clone();
        let memory_state = built.memory_state.clone();
        let memory_capture = built.memory_capture.clone();
        let persona_complete = built.persona_complete;
        self.state
            .attach_turn_extensions(&id, built.extension_activations);
        let agent = built.agent;
        let (input, invoked) = crate::skill_invocation::expand(&agent, input);
        self.state.record_prompt_skills(&id, &invoked);
        crate::model_tune::apply_invoked_skill_tune(&agent, &invoked);
        // The agent shares this store with its `update_plan` tool, so the
        // to-do panel reads the running plan through it.
        self.state.attach_plan(&id, agent.plan());
        // The goal tools write through this store; settling it at the turn's
        // end is what lets a completed goal stop the round loop.
        if let Some(store) = goal_store {
            self.state.attach_goal(&id, store);
        }
        self.state.attach_steers(&id, agent.steers().clone());
        // A steer resolves its own `/name` gestures against THIS build, so the
        // turn's agent is kept beside the mailbox and dropped with it.
        self.state.attach_turn_agent(&id, agent.clone());
        let auto_retain = {
            // The two rows begin_turn_in appended, borrowed rather than cloned:
            // this runs on every send.
            let appended: &[crate::model::ChatMessage] = self
                .state
                .store
                .session(&id)
                .map(|session| &session.messages[session.messages.len().saturating_sub(2)..])
                .unwrap_or(&[]);
            self.state
                .auto_compaction_retain(&id, &transcript, appended, budget)
        };
        let (transcript, auto_retain) = match auto_retain {
            Some(retain) => {
                self.state.store.load_unfolded(&id);
                if self.state.store.unfolded_rows(&id) > 0 {
                    (transcript, None)
                } else {
                    match self.state.request_transcript_before(&id, 2) {
                        Some(rebuilt) => (rebuilt, Some(retain)),
                        None => (transcript, Some(retain)),
                    }
                }
            }
            None => (transcript, None),
        };
        let rx = self.state.runner.spawn(
            &id,
            agent,
            input,
            transcript,
            facts,
            auto_retain,
            memory_state,
            persona_complete,
            memory_capture,
        );
        self.pump(id, rx, cx);
        change_set
    }

    /// Save the queue row being edited, which is Enter in its own editor.
    fn save_queue_edit(&mut self, cx: &mut Context<Self>) {
        let Some(seq) = self.queue_edit_for else {
            return;
        };
        let text = self.queue_edit.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        if let Some(id) = self.state.active_id.clone() {
            self.state.edit_queued(&id, seq, text);
        }
        self.queue_edit_for = None;
        cx.notify();
    }

    /// Start the next queued message once a session's turn has ended.
    pub(crate) fn drain_inbox(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.state.is_streaming(id) {
            return;
        }
        let Some(queued) = self.state.pop_inbox(id) else {
            return;
        };
        let plan = self.state.plan_mode(id);
        let request = self.request_text(&queued.text, plan);
        let input = crate::state::turn_input(&request, &queued.attachments);
        let images = crate::state::attachment_images(&queued.attachments);
        let image_slot = self
            .state
            .store
            .session(id)
            .map(|session| session.loaded_from + session.messages.len())
            .unwrap_or(0);
        let Some((transcript, budget)) =
            self.state
                .begin_turn_in_with_images(id, &queued.text, &images)
        else {
            return;
        };
        if self.state.active_id.as_deref() == Some(id) {
            self.transcript_images
                .borrow_mut()
                .invalidate_from(image_slot);
        }
        self.spawn_turn(id.to_string(), input, transcript, budget, cx);
    }

    /// Apply the automation-task changes the model's tools queued.
    pub(crate) fn apply_schedule_requests(&mut self, cx: &mut Context<Self>) {
        let requests = crate::schedule::ScheduleQueue::global().drain();
        if requests.is_empty() {
            return;
        }
        let mut changed = false;
        for request in requests {
            match self.state.settings.global.apply_schedule_request(&request) {
                Ok(()) => changed = true,
                // The tool validated the same fields, so a refusal here is a
                // race with another writer, not a user error: log it and move on.
                Err(refusal) => {
                    log::warn!(
                        "automation task request refused ({}): {refusal:?}",
                        request.describe()
                    );
                }
            }
        }
        if changed && let Err(error) = self.state.settings.save_global() {
            log::warn!("automation task changes could not be saved: {error}");
        }
        cx.notify();
    }

    /// Start every automation task that has come due.
    pub(crate) fn check_schedules(&mut self, cx: &mut Context<Self>) {
        self.apply_schedule_requests(cx);
        let now = crate::settings::unix_now();
        let due = self.state.settings.global.due_schedules(now);
        let mut changed = false;
        for id in due {
            let Some(task) = self
                .state
                .settings
                .global
                .schedules
                .iter()
                .find(|entry| entry.id == id)
                .cloned()
            else {
                continue;
            };
            if self.state.streams.contains_key(&task.session_id) {
                continue;
            }
            // A session that no longer exists can never take the prompt, so the
            // task is switched off. A session merely held by another interface's
            // turn stays due and is retried on the next tick.
            if crate::session_access::SessionRead::new(&self.state.store)
                .session(&task.session_id)
                .is_none()
            {
                self.state.settings.global.toggle_schedule(&id);
                changed = true;
                continue;
            }
            let choice = self.state.session_choice(&task.session_id);
            if self.state.settings.refusal_for(&choice).is_some()
                || crate::caps::credential_error(&self.state.settings, &self.state.vault, &choice)
                    .is_some()
            {
                // A turn cannot open without a model or credential, so the task
                // stays due and fires once the reader fixes the configuration
                // instead of being consumed with an error in its transcript.
                continue;
            }
            let Some((transcript, budget)) =
                self.state.begin_turn_in(&task.session_id, &task.prompt)
            else {
                continue;
            };
            let plan = self.state.plan_mode(&task.session_id);
            let request = crate::runtime::turn::turn_text(&task.prompt, plan);
            let input = crate::state::turn_input(&request, &[]);
            self.spawn_turn(task.session_id.clone(), input, transcript, budget, cx);
            self.state.settings.global.mark_schedule_ran(&id, now);
            changed = true;
        }
        // A one-shot task turns itself off and a cadence task carries its last
        // run only if this lands: an unsaved mark would fire again at launch.
        if changed && let Err(error) = self.state.settings.save_global() {
            log::warn!("automation task state could not be saved: {error}");
        }
        cx.notify();
    }

    /// Fire the due task records of the active workspace.
    pub(crate) fn check_task_schedules(&mut self, cx: &mut Context<Self>) {
        let Some(service) = self.task_runs.clone() else {
            return;
        };
        let now_ms = crate::settings::unix_now().saturating_mul(1_000);
        // Every registered workspace, not only the active one: a task stored in
        // another workspace must still fire on its own clock.
        let mut changed = false;
        for root in self.task_roots() {
            changed |= self.schedule_tasks_at(root, service.clone(), now_ms, cx);
        }
        if changed {
            // A firing moves the row between board sections; the Tasks pane
            // must show it without waiting for a turn to end.
            self.right.tasks.borrow_mut().take();
            cx.notify();
        }
    }

    /// Schedule the due tasks in one workspace's store.
    fn schedule_tasks_at(
        &mut self,
        root: std::path::PathBuf,
        service: Arc<crate::ui::task_runs::TaskRuns>,
        now_ms: u64,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::extension::tasks::{
            Attempt, AttemptStatus, FileTasksStore, Host, TaskStatus, TasksStore, Tier, Trigger,
        };
        let mut changed = false;
        let Ok(tasks) = FileTasksStore.list(&root) else {
            return false;
        };
        let statuses: std::collections::BTreeMap<String, TaskStatus> = tasks
            .iter()
            .map(|task| (task.id.clone(), task.status))
            .collect();
        for task in tasks {
            if !matches!(task.status, TaskStatus::Scheduled | TaskStatus::Waiting)
                || task.host != Host::Local
                || !matches!(task.tier, Tier::Turn | Tier::Delegation | Tier::Job)
            {
                continue;
            }
            let due = match task.trigger {
                Trigger::At { at_ms } => at_ms <= now_ms,
                Trigger::Every {
                    every_seconds,
                    last_run_ms,
                } => last_run_ms.saturating_add(every_seconds.saturating_mul(1_000)) <= now_ms,
                Trigger::Now => false,
            };
            if !due {
                continue;
            }
            if !task.deps.is_empty() {
                let met = task.deps.iter().all(|dep| {
                    statuses
                        .get(dep)
                        .map(|status| *status == TaskStatus::Succeeded)
                        .unwrap_or(false)
                });
                if !met {
                    if task.status != TaskStatus::Waiting {
                        let mut waiting = task.clone();
                        waiting.status = TaskStatus::Waiting;
                        waiting.updated_ms = now_ms;
                        let _ = FileTasksStore.save(&root, &waiting);
                        changed = true;
                    }
                    continue;
                }
            }
            if task.tier == Tier::Delegation {
                self.fire_scheduled_delegation(root.clone(), task, now_ms);
                changed = true;
                continue;
            }
            if task.tier == Tier::Job {
                self.fire_scheduled_job(root.clone(), task, now_ms);
                changed = true;
                continue;
            }
            if self.state.streams.contains_key(&task.origin.session) {
                continue;
            }
            let spec = crate::extension::runs::RunSpec {
                session: task.origin.session.clone(),
                objective: task.intent.clone(),
                tier: crate::extension::runs::RunTier::Turn,
                limits: crate::extension::runs::Limits {
                    steps: task.budget.max_steps,
                    tokens: task.budget.max_tokens,
                    deadline_ms: task.budget.deadline_ms,
                },
                target: None,
                capability: None,
                trace: task.id.clone(),
            };
            let Ok(handle) = crate::extension::runs::Runs::with(service.clone()).start(spec) else {
                continue;
            };
            let mut record = task;
            record.status = TaskStatus::Running;
            let mut attempt = Attempt::queued(
                format!("{}-{}", record.id, record.attempts.len() + 1),
                Tier::Turn,
            );
            attempt.run = Some(handle.id.clone());
            attempt.status = AttemptStatus::Running;
            attempt.started_ms = Some(now_ms);
            record.attempts.push(attempt);
            if let Trigger::Every { last_run_ms, .. } = &mut record.trigger {
                *last_run_ms = now_ms;
            }
            record.updated_ms = now_ms;
            let _ = FileTasksStore.save(&root, &record);
            changed = true;
            self.watch_task_run(
                service.clone(),
                root.clone(),
                record.id.clone(),
                handle.id.clone(),
                cx,
            );
        }
        changed
    }

    /// Poll a scheduled run until it settles, then settle its record.
    fn watch_task_run(
        &mut self,
        service: Arc<crate::ui::task_runs::TaskRuns>,
        root: std::path::PathBuf,
        task: String,
        run: String,
        cx: &mut Context<Self>,
    ) {
        let watcher = cx.spawn(async move |_this, cx| {
            for _ in 0..1_200 {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(500))
                    .await;
                let runs = crate::extension::runs::Runs::with(service.clone());
                let Some(snapshot) = runs.observe(&run) else {
                    return;
                };
                if snapshot.state.is_settled() {
                    settle_scheduled_record(&root, &task, &run, &snapshot);
                    return;
                }
            }
        });
        self.keep_task(watcher);
    }

    /// Claim the objective delegations this node accepted and run each as a
    /// background turn. A delegation with a structured contract already
    /// executes inside the node; only an objective needs a model.
    pub(crate) fn check_peer_delegations(&mut self, cx: &mut Context<Self>) {
        let Some(runtime) = crate::federation_node::running() else {
            return;
        };
        let now_ms = crate::settings::unix_now().saturating_mul(1_000);
        for record in runtime.node().claim_objective_delegations(now_ms) {
            let id = record.request.id.to_string();
            if let Err(reason) = self.state.settings.global.federation.admits_delegation() {
                let _ =
                    runtime
                        .node()
                        .settle_objective_delegation(&id, None, Some(reason.to_string()));
                continue;
            }
            let origin = record
                .origin
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default();
            let Some(session) = self.background_session(&format!("Delegation: {origin}")) else {
                let _ = runtime.node().settle_objective_delegation(
                    &id,
                    None,
                    Some("a session could not be created".to_string()),
                );
                continue;
            };
            let choice = self.state.session_choice(&session);
            if let Some(key) = self.state.settings.refusal_for(&choice) {
                let _ = runtime.node().settle_objective_delegation(
                    &id,
                    None,
                    Some(crate::i18n::tr(self.state.lang, key)),
                );
                continue;
            }
            let Some((transcript, budget)) = self
                .state
                .begin_turn_in(&session, &record.request.objective)
            else {
                let _ = runtime.node().settle_objective_delegation(
                    &id,
                    None,
                    Some("the session could not open a turn".to_string()),
                );
                continue;
            };
            let plan = self.state.plan_mode(&session);
            let request = crate::runtime::turn::turn_text(&record.request.objective, plan);
            let input = crate::state::turn_input(&request, &[]);
            self.spawn_turn(session.clone(), input, transcript, budget, cx);
            self.peer_delegation_runs.insert(session, id);
        }
    }

    /// Settle the objective delegation a session was running.
    pub(crate) fn settle_peer_delegation(&mut self, session: &str, failed: bool) {
        let Some(id) = self.peer_delegation_runs.remove(session) else {
            return;
        };
        let Some(runtime) = crate::federation_node::running() else {
            return;
        };
        let text = self
            .state
            .store
            .session(session)
            .and_then(|session| session.messages.last())
            .map(|message| message.text.clone())
            .unwrap_or_default();
        if failed {
            let _ = runtime.node().settle_objective_delegation(
                &id,
                None,
                Some("the turn failed".to_string()),
            );
        } else {
            let _ = runtime.node().settle_objective_delegation(
                &id,
                Some(serde_json::json!({ "text": text })),
                None,
            );
        }
    }

    /// Start a due job task through the session's own shell tool.
    fn fire_scheduled_job(
        &mut self,
        root: std::path::PathBuf,
        task: crate::extension::tasks::Task,
        now_ms: u64,
    ) {
        use crate::extension::tasks::{
            Attempt, AttemptStatus, FileTasksStore, TaskStatus, TasksStore, Tier, Trigger,
        };
        let mut record = task;
        let attempt_id = format!("{}-{}", record.id, record.attempts.len() + 1);
        let mut attempt = Attempt::queued(attempt_id.clone(), Tier::Job);
        attempt.status = AttemptStatus::Running;
        attempt.started_ms = Some(now_ms);
        record.attempts.push(attempt);
        record.status = TaskStatus::Running;
        if let Trigger::Every { last_run_ms, .. } = &mut record.trigger {
            *last_run_ms = now_ms;
        }
        record.updated_ms = now_ms;
        let _ = FileTasksStore.save(&root, &record);

        let Some(command) = record.command.clone() else {
            fail_task_attempt(
                &root,
                &record.id,
                &attempt_id,
                "the task has no command".to_string(),
                now_ms,
            );
            return;
        };
        let Some(tool) = crate::extension::commands::command_tool(&record.origin.session) else {
            fail_task_attempt(
                &root,
                &record.id,
                &attempt_id,
                "the session has not built its shell tool yet; open a turn there first".to_string(),
                now_ms,
            );
            return;
        };
        match tool.run(&serde_json::json!({
            "command": command,
            "run_in_background": true,
        })) {
            Ok(response) => {
                let Some(job) = response.get("job_id").and_then(serde_json::Value::as_str) else {
                    fail_task_attempt(
                        &root,
                        &record.id,
                        &attempt_id,
                        "the shell did not report a job id".to_string(),
                        now_ms,
                    );
                    return;
                };
                if let Ok(Some(mut stored)) = FileTasksStore.load(&root, &record.id) {
                    if let Some(attempt) = stored
                        .attempts
                        .iter_mut()
                        .find(|attempt| attempt.id == attempt_id)
                    {
                        attempt.run = Some(job.to_string());
                    }
                    stored.updated_ms = now_ms;
                    let _ = FileTasksStore.save(&root, &stored);
                }
            }
            Err(error) => {
                fail_task_attempt(
                    &root,
                    &record.id,
                    &attempt_id,
                    format!("the command could not start: {error:?}"),
                    now_ms,
                );
            }
        }
    }

    /// Fire a due delegation task: mark the attempt, then hand the RPC to the
    /// runner's runtime so the UI thread never waits on the wire.
    fn fire_scheduled_delegation(
        &mut self,
        root: std::path::PathBuf,
        task: crate::extension::tasks::Task,
        now_ms: u64,
    ) {
        use crate::extension::tasks::{
            Attempt, AttemptStatus, FileTasksStore, TaskStatus, TasksStore, Tier, Trigger,
        };
        let Some(target) = task.target.clone() else {
            return;
        };
        let mut record = task;
        let attempt_id = format!("{}-{}", record.id, record.attempts.len() + 1);
        let mut attempt = Attempt::queued(attempt_id.clone(), Tier::Delegation);
        attempt.status = AttemptStatus::Running;
        attempt.started_ms = Some(now_ms);
        record.attempts.push(attempt);
        record.status = TaskStatus::Running;
        if let Trigger::Every { last_run_ms, .. } = &mut record.trigger {
            *last_run_ms = now_ms;
        }
        record.updated_ms = now_ms;
        let _ = FileTasksStore.save(&root, &record);

        if crate::federation_node::running().is_none() {
            // Report the refusal on the record instead of leaving it Running.
            if let Ok(Some(mut stored)) = FileTasksStore.load(&root, &record.id) {
                stored.status = TaskStatus::Failed;
                stored.updated_ms = now_ms;
                if let Some(attempt) = stored
                    .attempts
                    .iter_mut()
                    .find(|attempt| attempt.id == attempt_id)
                {
                    attempt.status = AttemptStatus::Failed;
                    attempt.ended_ms = Some(now_ms);
                    attempt.error = Some("the federation node is not running".to_string());
                }
                let _ = FileTasksStore.save(&root, &stored);
            }
            return;
        }

        let objective = record.intent.clone();
        let capability = record.capability.clone();
        let input = record.input.clone().unwrap_or(serde_json::Value::Null);
        let task_id = record.id.clone();
        self.state.runner.rt().spawn(async move {
            let outcome = crate::federation_tools::delegate_record(
                &target,
                &objective,
                capability.as_deref(),
                input,
            )
            .await;
            let Ok(Some(mut record)) = FileTasksStore.load(&root, &task_id) else {
                return;
            };
            let now = crate::settings::unix_now().saturating_mul(1_000);
            match outcome {
                Ok(remote) => {
                    if let Some(attempt) = record
                        .attempts
                        .iter_mut()
                        .find(|attempt| attempt.id == attempt_id)
                    {
                        attempt.run = Some(remote.request.id.to_string());
                    }
                    record.updated_ms = now;
                    let _ = FileTasksStore.save(&root, &record);
                }
                Err(error) => {
                    record.status = TaskStatus::Failed;
                    record.updated_ms = now;
                    if let Some(attempt) = record
                        .attempts
                        .iter_mut()
                        .find(|attempt| attempt.id == attempt_id)
                    {
                        attempt.status = AttemptStatus::Failed;
                        attempt.ended_ms = Some(now);
                        attempt.error = Some(format!("the delegation could not start: {error:?}"));
                    }
                    let _ = FileTasksStore.save(&root, &record);
                }
            }
        });
    }

    /// Map a delegation's state to a task outcome.
    fn delegation_outcome(
        state: federation::DelegationState,
        result: Option<serde_json::Value>,
        error: Option<String>,
    ) -> Option<(
        crate::extension::runs::RunState,
        Option<String>,
        Option<String>,
    )> {
        use federation::DelegationState;
        let text = result
            .as_ref()
            .and_then(|value| {
                value
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
            })
            .or_else(|| result.map(|value| value.to_string()));
        match state {
            DelegationState::Succeeded => {
                Some((crate::extension::runs::RunState::Succeeded, text, None))
            }
            DelegationState::Failed | DelegationState::Rejected => Some((
                crate::extension::runs::RunState::Failed,
                text,
                error.or_else(|| Some(format!("the delegation ended {state:?}"))),
            )),
            DelegationState::Cancelled => {
                Some((crate::extension::runs::RunState::Cancelled, text, error))
            }
            DelegationState::Created | DelegationState::Accepted | DelegationState::Running => None,
        }
    }

    /// Fail local runs past their deadline, and stop them where a stopper
    /// exists. The sweep runs on the same tick as the scheduler.
    pub(crate) fn expire_task_deadlines(&mut self, _cx: &mut Context<Self>) {
        let now_ms = crate::settings::unix_now().saturating_mul(1_000);
        let service = self.task_runs.clone();
        for root in self.task_roots() {
            self.expire_deadlines_in(root, now_ms, service.clone());
        }
    }

    /// Fail the local runs past their deadline in one workspace.
    fn expire_deadlines_in(
        &mut self,
        root: std::path::PathBuf,
        now_ms: u64,
        service: Option<Arc<crate::ui::task_runs::TaskRuns>>,
    ) {
        use crate::extension::runs::RunsService as _;
        use crate::extension::tasks::{
            AttemptStatus, FileTasksStore, Host, TaskStatus, TasksStore, Tier,
        };
        let Ok(tasks) = FileTasksStore.list(&root) else {
            return;
        };
        for mut task in tasks {
            if task.host != Host::Local || task.status != TaskStatus::Running {
                continue;
            }
            let Some(started) = task.attempts.last().and_then(|attempt| attempt.started_ms) else {
                continue;
            };
            if now_ms < started.saturating_add(task.budget.deadline_ms) {
                continue;
            }
            let run = task.attempts.last().and_then(|attempt| attempt.run.clone());
            if let Some(run) = &run {
                match task.tier {
                    Tier::Turn => {
                        if let Some(service) = &service {
                            let _ = service.cancel(run);
                        }
                    }
                    Tier::Subagent => {
                        let _ = self.state.subagents.interrupt(run);
                    }
                    Tier::Job => {
                        self.state.jobs.kill(run);
                    }
                    Tier::Delegation | Tier::PeerTask => {}
                }
            }
            task.status = TaskStatus::Failed;
            task.updated_ms = now_ms;
            if let Some(attempt) = task.attempts.last_mut() {
                attempt.status = AttemptStatus::Failed;
                attempt.ended_ms = Some(now_ms);
                attempt.error = Some("deadline exceeded".to_string());
            }
            let _ = FileTasksStore.save(&root, &task);
        }
    }

    /// Stop a peer delegation's turn when the owner cancels the record.
    pub(crate) fn check_peer_delegation_cancels(&mut self) {
        let Some(runtime) = crate::federation_node::running() else {
            return;
        };
        let cancelled: Vec<String> = {
            let store = runtime.node().delegations();
            let Ok(store) = store.read() else {
                return;
            };
            self.peer_delegation_runs
                .iter()
                .filter(|(_, id)| {
                    store
                        .record(&federation::DelegationId::new((*id).clone()))
                        .map(|record| {
                            matches!(record.state, federation::DelegationState::Cancelled)
                        })
                        .unwrap_or(false)
                })
                .map(|(session, _)| session.clone())
                .collect()
        };
        for session in cancelled {
            self.peer_delegation_runs.remove(&session);
            self.state.stop(&session);
        }
    }

    /// Claim the peer tasks due on this node and run each as a background turn.
    pub(crate) fn check_peer_tasks(&mut self, cx: &mut Context<Self>) {
        let Some(runtime) = crate::federation_node::running() else {
            return;
        };
        let now_ms = crate::settings::unix_now().saturating_mul(1_000);
        for task in runtime.node().claim_due_tasks(now_ms) {
            let policy = self.state.settings.global.federation.clone();
            if let Err(reason) =
                policy.admits_task(task.budget_steps, task.budget_tokens, task.deadline_ms)
            {
                let _ = runtime
                    .node()
                    .settle_task(&task.id, false, None, Some(reason.to_string()));
                continue;
            }
            let (_, _, deadline_ms) =
                policy.clamp_task_budget(task.budget_steps, task.budget_tokens, task.deadline_ms);
            let title = format!("Federation work: {}", task.origin);
            let Some(session) = self.background_session(&title) else {
                let _ = runtime.node().settle_task(
                    &task.id,
                    false,
                    None,
                    Some("a session could not be created".to_string()),
                );
                continue;
            };
            let choice = self.state.session_choice(&session);
            if let Some(key) = self.state.settings.refusal_for(&choice) {
                let _ = runtime.node().settle_task(
                    &task.id,
                    false,
                    None,
                    Some(crate::i18n::tr(self.state.lang, key)),
                );
                continue;
            }
            let Some((transcript, budget)) = self.state.begin_turn_in(&session, &task.objective)
            else {
                let _ = runtime.node().settle_task(
                    &task.id,
                    false,
                    None,
                    Some("the session could not open a turn".to_string()),
                );
                continue;
            };
            let plan = self.state.plan_mode(&session);
            let request = crate::runtime::turn::turn_text(&task.objective, plan);
            let input = crate::state::turn_input(&request, &[]);
            self.spawn_turn(session.clone(), input, transcript, budget, cx);
            self.peer_task_deadlines
                .insert(session.clone(), now_ms.saturating_add(deadline_ms));
            self.peer_task_runs.insert(session, task.id.clone());
        }
    }

    /// Pull the owner's state for non-terminal peer mirrors.
    pub(crate) fn refresh_peer_mirrors(&mut self) {
        use crate::extension::tasks::{FileTasksStore, Host, TaskStatus, TasksStore};
        let now_ms = crate::settings::unix_now().saturating_mul(1_000);
        let mut due = Vec::new();
        for root in self.task_roots() {
            let Ok(tasks) = FileTasksStore.list(&root) else {
                continue;
            };
            for mut task in tasks {
                let Host::Peer { node } = task.host.clone() else {
                    continue;
                };
                if matches!(
                    task.status,
                    TaskStatus::Succeeded | TaskStatus::Failed | TaskStatus::Cancelled
                ) {
                    continue;
                }
                if now_ms.saturating_sub(task.mirror_checked_ms) < 15_000 {
                    continue;
                }
                task.mirror_checked_ms = now_ms;
                task.updated_ms = now_ms;
                let _ = FileTasksStore.save(&root, &task);
                due.push((root.clone(), task.id.clone(), node));
            }
        }
        if due.is_empty() {
            return;
        }
        self.right.tasks.borrow_mut().take();
        let runtime = self.state.runner.rt();
        for (root, id, node) in due {
            runtime.spawn(async move {
                let outcome = crate::federation_tools::peer_task_status(&node, &id).await;
                let now = crate::settings::unix_now().saturating_mul(1_000);
                let Ok(Some(mut record)) = FileTasksStore.load(&root, &id) else {
                    return;
                };
                match outcome {
                    Ok(remote) => {
                        record.status = crate::task_tools::mirror_status(remote.state);
                        record.updated_ms = now;
                        if let Some(attempt) = record.attempts.last_mut() {
                            attempt.status = crate::task_tools::mirror_attempt_status(remote.state);
                            if remote.result.is_some() {
                                attempt.result = remote.result;
                            }
                            if matches!(
                                remote.state,
                                federation::FederatedTaskState::Succeeded
                                    | federation::FederatedTaskState::Failed
                                    | federation::FederatedTaskState::Cancelled
                            ) {
                                attempt.ended_ms = Some(now);
                            }
                        }
                        let _ = FileTasksStore.save(&root, &record);
                    }
                    Err(_) => {
                        record.status = TaskStatus::Unknown;
                        record.updated_ms = now;
                        let _ = FileTasksStore.save(&root, &record);
                    }
                }
            });
        }
    }

    /// Stop a peer task whose clamped deadline has passed.
    pub(crate) fn check_peer_task_deadlines(&mut self) {
        let now_ms = crate::settings::unix_now().saturating_mul(1_000);
        let expired: Vec<String> = self
            .peer_task_deadlines
            .iter()
            .filter(|(_, deadline)| **deadline <= now_ms)
            .map(|(session, _)| session.clone())
            .collect();
        for session in expired {
            self.peer_task_deadlines.remove(&session);
            if let Some(task) = self.peer_task_runs.remove(&session)
                && let Some(runtime) = crate::federation_node::running()
            {
                let _ = runtime.node().settle_task(
                    &task,
                    false,
                    None,
                    Some("the remote-work deadline was exceeded".to_string()),
                );
            }
            self.state.stop(&session);
        }
    }

    /// Create a session without making it the reader's active chat.
    fn background_session(&mut self, title: &str) -> Option<String> {
        let workspace = self
            .state
            .settings
            .active_workspace()
            .map(|record| record.id.clone())
            .unwrap_or_default();
        let session = crate::model::Session::new(&workspace, title);
        let id = session.id.clone();
        if self.state.store.save(&session).is_err() {
            return None;
        }
        self.state.store.insert(session);
        crate::extension::publish(
            crate::extension::topics::SESSION_CREATED,
            serde_json::json!({ "session": id, "workspace": workspace }),
        );
        Some(id)
    }

    /// Settle the peer task a session was running, from the turn's result.
    pub(crate) fn settle_peer_task(&mut self, session: &str, failed: bool) {
        self.peer_task_deadlines.remove(session);
        let Some(task_id) = self.peer_task_runs.remove(session) else {
            return;
        };
        let Some(runtime) = crate::federation_node::running() else {
            return;
        };
        let result = self
            .state
            .store
            .session(session)
            .and_then(|session| session.messages.last())
            .map(|message| message.text.clone());
        let error = failed.then(|| "the turn failed".to_string());
        let _ = runtime.node().settle_task(&task_id, !failed, result, error);
    }

    /// Deliver the settled results of armed tasks, one trigger turn per
    /// session per tick.
    pub(crate) fn check_task_resumes(&mut self, cx: &mut Context<Self>) {
        use crate::extension::runs::RunsService as _;
        use crate::extension::tasks::{FileTasksStore, TasksStore};
        let Some(service) = self.task_runs.clone() else {
            return;
        };
        // Every workspace: a task in another one must still deliver its result.
        let mut groups: std::collections::BTreeMap<
            String,
            Vec<(std::path::PathBuf, crate::extension::tasks::Task)>,
        > = std::collections::BTreeMap::new();
        for root in self.task_roots() {
            let Ok(tasks) = FileTasksStore.list(&root) else {
                continue;
            };
            for task in tasks
                .into_iter()
                .filter(|task| task.resume_armed_ms.is_some())
            {
                groups
                    .entry(task.origin.session.clone())
                    .or_default()
                    .push((root.clone(), task));
            }
        }
        let now_ms = crate::settings::unix_now().saturating_mul(1_000);
        for (session, group) in groups {
            if self.state.streams.contains_key(&session) {
                continue;
            }
            let mut settled: Vec<(
                std::path::PathBuf,
                crate::extension::tasks::Task,
                crate::extension::runs::RunSnapshot,
            )> = Vec::new();
            for (root, task) in &group {
                let Some(run) = task.attempts.last().and_then(|attempt| attempt.run.clone()) else {
                    continue;
                };
                let snapshot = service
                    .observe(&run)
                    .or_else(|| self.state.subagents.run(&run).map(|run| run.snapshot()))
                    .or_else(|| crate::federation_tools::delegation_snapshot(&run));
                if let Some(snapshot) = snapshot
                    && snapshot.state.is_settled()
                {
                    settled.push((root.clone(), task.clone(), snapshot));
                }
            }
            if settled.is_empty() {
                continue;
            }
            let choice = self.state.session_choice(&session);
            let undeliverable = self.state.settings.refusal_for(&choice).is_some()
                || self.state.store.session(&session).is_none();
            if undeliverable {
                for (root, mut task, _) in settled {
                    task.resume_armed_ms = None;
                    task.updated_ms = now_ms;
                    let _ = FileTasksStore.save(&root, &task);
                }
                continue;
            }
            let rows: Vec<(
                crate::extension::tasks::Task,
                crate::extension::runs::RunSnapshot,
            )> = settled
                .iter()
                .map(|(_, task, snapshot)| (task.clone(), snapshot.clone()))
                .collect();
            let text = crate::task_tools::resume_prompt(&rows);
            let Some((transcript, budget)) = self.state.begin_turn_in(&session, &text) else {
                for (root, mut task, _) in settled {
                    task.resume_armed_ms = None;
                    task.updated_ms = now_ms;
                    let _ = FileTasksStore.save(&root, &task);
                }
                continue;
            };
            let plan = self.state.plan_mode(&session);
            let request = crate::runtime::turn::turn_text(&text, plan);
            let input = crate::state::turn_input(&request, &[]);
            self.spawn_turn(session.clone(), input, transcript, budget, cx);
            for (root, mut task, _) in settled {
                task.resume_armed_ms = None;
                task.updated_ms = now_ms;
                if let Some(attempt) = task.attempts.last_mut() {
                    attempt.delivered_ms = Some(now_ms);
                }
                let _ = FileTasksStore.save(&root, &task);
            }
        }
    }

    /// Own a foreground task so THIS shell's drop cancels it.
    fn keep_task(&mut self, task: Task<()>) {
        self.keep_task_closing(task, None);
    }

    /// Own a task and, when it awaits a Tokio-fed channel, the way to close it.
    fn keep_task_closing(&mut self, task: Task<()>, close: Option<Box<dyn Fn()>>) {
        self.foreground_tasks.retain(|entry| !entry.task.is_ready());
        self.foreground_tasks.push(ForegroundTask { task, close });
    }

    /// The closer for a channel whose receiver a foreground task awaits.
    fn channel_closer<T: 'static>(rx: &async_channel::Receiver<T>) -> Box<dyn Fn()> {
        let rx = rx.clone();
        Box::new(move || {
            rx.close();
        })
    }

    /// The elapsed seconds the frame would paint under the live turn, if any.
    fn painted_elapsed_seconds(&self) -> Option<u64> {
        if self.state.tab != crate::state::Tab::Chat {
            return None;
        }
        let id = self.state.active_id.as_deref()?;
        if !self.state.is_streaming(id) {
            return None;
        }
        let last = self.state.active_session()?.messages.last()?;
        if last.role != crate::model::Role::Assistant
            || !last.text.is_empty()
            || last.error.is_some()
        {
            return None;
        }
        self.state.turn_elapsed_seconds()
    }

    /// Notify with the cause recorded for the optional frame trace.
    fn frame_notify(&mut self, source: &'static str, cx: &mut Context<Self>) {
        if let Some(trace) = self.frame_trace.as_mut() {
            trace.mark(source);
        }
        cx.notify();
    }

    /// Fold one batch's stream-event count into the frame trace.
    fn count_stream_deltas(&mut self, deltas: usize) {
        if deltas == 0 {
            return;
        }
        if let Some(trace) = self.frame_trace.as_mut() {
            trace.count_deltas(deltas);
        }
    }

    /// How long the streaming pump holds a batch to coalesce fast tokens.
    /// Bounds the transcript relayout/draw rate during a byte-by-byte stream
    /// (~60 refreshes/s) instead of one refresh per token.
    const STREAM_COALESCE_MS: u64 = 16;

    /// Forward runner events into the state until the turn ends.
    fn pump(
        &mut self,
        id: String,
        rx: async_channel::Receiver<AgentEvent>,
        cx: &mut Context<Self>,
    ) {
        let closer = Self::channel_closer(&rx);
        let clock = cx.spawn(async move |this, cx| {
            loop {
                let wait = this
                    .update(cx, |this, cx| {
                        // No stream, no clock. A dead channel clears its marker
                        // below, which is what lets this loop end.
                        if !this.state.any_streaming() {
                            return None;
                        }
                        let painted = this.painted_elapsed_seconds();
                        if let Some(seconds) = painted
                            && this.elapsed_painted != Some(seconds)
                        {
                            this.frame_notify("elapsed-clock", cx);
                        }
                        Some(match painted {
                            Some(_) => {
                                // Wake exactly when the label's second turns over.
                                let elapsed = this
                                    .state
                                    .turn_started
                                    .map(|started| started.elapsed())
                                    .unwrap_or_default();
                                let millis = u64::from(elapsed.subsec_millis());
                                std::time::Duration::from_millis(if millis == 0 {
                                    1_000
                                } else {
                                    1_000 - millis
                                })
                            }
                            None => std::time::Duration::from_millis(250),
                        })
                    })
                    .ok()
                    .flatten();
                match wait {
                    Some(wait) => cx.background_executor().timer(wait).await,
                    None => break,
                }
            }
        });
        self.keep_task(clock);

        let stream_ticket = self.state.streams.get(&id).copied();
        let events = cx.spawn(async move |this, cx| {
            let mut saw_terminal = false;
            let mut coalesce_next = false;
            while let Ok(first) = rx.recv().await {
                let mut batch = vec![first];
                loop {
                    match rx.try_recv() {
                        Ok(next) => batch.push(next),
                        Err(async_channel::TryRecvError::Empty) => break,
                        Err(async_channel::TryRecvError::Closed) => break,
                    }
                }
                if coalesce_next
                    && !batch
                        .iter()
                        .any(|e| matches!(e, AgentEvent::Done | AgentEvent::Error(_)))
                {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(Self::STREAM_COALESCE_MS))
                        .await;
                    loop {
                        match rx.try_recv() {
                            Ok(next) => batch.push(next),
                            Err(async_channel::TryRecvError::Empty) => break,
                            Err(async_channel::TryRecvError::Closed) => break,
                        }
                    }
                }
                let session_id = id.clone();
                let mut terminal: Option<bool> = None;
                let mut deltas = 0usize;
                let _ = this.update(cx, |shell, cx| {
                    for event in batch {
                        if terminal.is_some() {
                            break;
                        }
                        let failed = matches!(&event, AgentEvent::Error(_));
                        let done = matches!(&event, AgentEvent::Done);
                        let steered = matches!(&event, AgentEvent::Steered { .. });
                        let steered_slot = steered.then(|| {
                            shell
                                .state
                                .store
                                .session(&session_id)
                                .map(|session| session.loaded_from + session.messages.len())
                        });
                        shell.state.apply_event(&session_id, event);
                        if let Some(Some(slot)) = steered_slot {
                            shell.transcript_images.borrow_mut().invalidate_from(slot);
                        }
                        if failed || done {
                            terminal = Some(failed);
                        } else {
                            deltas += 1;
                        }
                    }
                    shell.count_stream_deltas(deltas);
                    if let Some(failed) = terminal {
                        crate::extension::hooks::observe(
                            "turn.end",
                            serde_json::json!({
                                "session": session_id,
                                "agent": "bsh",
                                "failed": failed,
                                "events": deltas,
                            }),
                        );
                        crate::extension::publish(
                            crate::extension::topics::MODEL_COMPLETED,
                            serde_json::json!({
                                "session": session_id,
                                "failed": failed,
                            }),
                        );
                        crate::extension::publish(
                            if failed {
                                crate::extension::topics::AGENT_FAILED
                            } else {
                                crate::extension::topics::AGENT_COMPLETED
                            },
                            serde_json::json!({ "session": session_id }),
                        );
                        crate::extension::publish(
                            crate::extension::topics::TRAJECTORY_RECORDED,
                            serde_json::json!({
                                "session": session_id,
                                "failed": failed,
                            }),
                        );
                        shell.state.finish_plan(&session_id);
                        // Build and persist the Audit page now, so opening the
                        // tab reads its cache instead of showing a loading row.
                        shell.prewarm_audit(&session_id, cx);
                        // A turn can create tasks; the pane's cache is stale
                        // until the next open, so refresh it with the turn.
                        shell.right.tasks.borrow_mut().take();
                        shell.settle_task_run(&session_id, failed);
                        shell.settle_peer_task(&session_id, failed);
                        shell.settle_peer_delegation(&session_id, failed);
                        shell.state.settle_goal(&session_id);
                        // A task the model created during this turn lands now,
                        // before the composer returns to the reader.
                        shell.apply_schedule_requests(cx);
                        shell.state.persist_subagents();
                        // A finished turn can append trajectory rows, so a page
                        // the trace had exhausted is worth asking for again.
                        shell.trace_done = false;
                        shell.drain_inbox(&session_id, cx);
                        // An armed goal keeps going: a completed round starts the
                        // next one, and a failed round disarms rather than looping.
                        if failed {
                            shell.disarm_goal_on_error(&session_id, cx);
                        } else {
                            let open = shell.state.goal(&session_id).is_some_and(|goal| {
                                goal.state.is_open() && goal.activation.is_armed()
                            });
                            if shell.state.was_goal_round(&session_id)
                                && open
                                && !shell.state.round_edits(&session_id)
                            {
                                let why = crate::i18n::tr(shell.state.lang, "goal.noProgress");
                                shell.state.block_goal(&session_id, "no-progress", &why);
                                shell.state.notice(why);
                            } else {
                                shell.continue_goal(&session_id, cx);
                            }
                        }
                        if terminal == Some(false) && !shell.session_ongoing(&session_id) {
                            shell.state.record_session_completion(&session_id);
                        }
                    }
                    shell.frame_notify(
                        if terminal.is_some() {
                            "stream-ended"
                        } else {
                            "stream-delta"
                        },
                        cx,
                    );
                });
                coalesce_next = !rx.is_empty();
                if terminal.is_some() {
                    saw_terminal = true;
                    break;
                }
            }
            let _ = this.update(cx, |shell, cx| {
                if !saw_terminal && shell.state.end_stream(&id, stream_ticket) {
                    shell.frame_notify("stream-ended", cx);
                }
                shell.state.finish_plan(&id);
                shell.state.finish_review(&id);
                shell.state.settle_goal(&id);
                shell.apply_schedule_requests(cx);
                shell.state.persist_subagents();
                shell.trace_done = false;
                shell.drain_inbox(&id, cx);
                cx.notify();
            });
        });
        self.keep_task_closing(events, Some(closer));
    }

    /// Install a per-frame trace at an explicit path from a test.
    #[cfg(test)]
    pub(crate) fn trace_frames_to(&mut self, path: &std::path::Path) -> std::io::Result<()> {
        self.frame_trace = Some(super::frame_trace::FrameTrace::open(path)?);
        Ok(())
    }

    /// Arm the streaming pump from a test with a channel the test owns.
    #[cfg(test)]
    pub(crate) fn pump_for_test(
        &mut self,
        id: String,
        rx: async_channel::Receiver<AgentEvent>,
        cx: &mut Context<Self>,
    ) {
        self.pump(id, rx, cx);
    }

    /// The reference's chat content width for the column measured on this
    /// frame, `clamp(680px, conversation-column * .64, 920px)` over a
    /// conversation column of the viewport less the sidebar. See
    /// `crate::theme::chat_width_at`.
    pub(crate) fn chat_w(&self) -> f32 {
        crate::theme::resolve_content_width(self.conversation_w.as_f32(), self.chat_user_w)
    }

    /// The composer card's width for this frame.
    pub(crate) fn composer_w(&self) -> f32 {
        crate::theme::composer_width_at(self.conversation_w.as_f32(), self.chat_w())
    }

    /// The hero stack's width: the card plus its clearance a side, capped at
    /// the column the way the reference's `min(card + 2 * clearance, 100%)` is.
    pub(crate) fn hero_w(&self) -> f32 {
        crate::theme::hero_width_at(self.conversation_w.as_f32(), self.composer_w())
    }

    /// Ask for the one-time legacy compaction, off the UI thread.
    pub(crate) fn maybe_compact_history(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.state.active_id.clone() else {
            return;
        };
        if !self.compaction_checked.insert(id.clone()) {
            return;
        }
        if !self.state.store.history_needs_compaction(&id) {
            return;
        }
        let Some(dir) = self.state.store.history_dir(&id) else {
            return;
        };
        let target = dir.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::history::compact_directory(&target) })
                .await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(crate::history::Compaction::Noop) => {
                    this.state.store.forget_history(&dir);
                }
                Ok(crate::history::Compaction::Rewritten { .. }) => {
                    this.state.store.forget_history(&dir);
                    cx.notify();
                }
                // Busy: another compactor owns the marker and the live
                // directory is still readable, so the cached index stays.
                Ok(crate::history::Compaction::Busy) | Err(_) => {}
            });
        })
        .detach();
    }

    /// Ask for the first trajectory page, or the next older one.
    pub(crate) fn request_trace_page(&mut self, cx: &mut Context<Self>) -> bool {
        if self.trace_done {
            return false;
        }
        let Some(id) = self.state.active_id.clone() else {
            return false;
        };
        let page = self.trace_pages;
        if self.trace.is_busy() {
            return false;
        }
        let key = PageKey {
            session: id.clone(),
            key: page,
        };
        if let Some(pending) = self
            .trace
            .take_ahead(|pending| pending.session == id && pending.page == page)
        {
            return self.land_trace(pending, cx);
        }
        self.trace.clear_ahead();
        let Some(read) = self.state.begin_trace_page(&id, page) else {
            self.trace_done = true;
            return false;
        };
        if !self.trace.begin(key) {
            return false;
        }
        cx.spawn(async move |this, cx| {
            let page = cx
                .background_executor()
                .spawn(async move { read.read() })
                .await;
            let key = PageKey {
                session: page.session.clone(),
                key: page.page,
            };
            let _ = this.update(cx, |this, cx| {
                if this.trace.finish(&key) {
                    this.land_trace(page, cx);
                }
            });
        })
        .detach();
        true
    }

    /// Apply one decoded trajectory page above the loaded one.
    fn land_trace(&mut self, page: TracePage, cx: &mut Context<Self>) -> bool {
        if self.state.active_id.as_deref() != Some(page.session.as_str())
            || page.page != self.trace_pages
        {
            return false;
        }
        if let Some(failure) = page.failure() {
            let text = failure.to_string();
            self.state.notice(text);
            cx.notify();
            return false;
        }
        if page.rows.is_empty() {
            self.trace_done = true;
            return false;
        }
        let added = page.rows.len();
        let mut rows = page.rows;
        rows.extend(std::mem::take(&mut self.trace_rows));
        const TRACE_MAX_ROWS: usize = 4 * crate::history::PAGE;
        rows.truncate(TRACE_MAX_ROWS);
        self.trace_rows = rows;
        self.trace_pages += 1;
        self.trace_session = self.state.active_id.clone();
        self.start_trace_ahead(cx);
        cx.notify();
        added > 0
    }

    /// Read the next trajectory page ahead of the reader.
    pub(crate) fn start_trace_ahead(&mut self, cx: &mut Context<Self>) {
        if self.trace_done || self.trace.has_ahead() {
            return;
        }
        let Some(id) = self.state.active_id.clone() else {
            return;
        };
        let page = self.trace_pages;
        let Some(read) = self.state.begin_trace_page(&id, page) else {
            self.trace_done = true;
            return;
        };
        let key = PageKey {
            session: id,
            key: page,
        };
        if !self.trace.begin_ahead(key) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let page = cx
                .background_executor()
                .spawn(async move { read.read() })
                .await;
            let key = PageKey {
                session: page.session.clone(),
                key: page.page,
            };
            let _ = this.update(cx, |this, _cx| {
                if this.trace.finish_ahead(&key) {
                    this.trace.store_ahead(page);
                }
            });
        })
        .detach();
    }

    /// Jump to a turn from the rail.
    pub(crate) fn jump_to_turn(&mut self, row: usize, newest: bool) {
        if newest {
            self.following_tail = true;
            self.transcript_scroll.scroll_to_bottom();
        } else {
            self.scroll_transcript_to_row(row);
        }
    }

    /// Put one transcript row at the top of the viewport.
    pub(crate) fn scroll_transcript_to_row(&mut self, row: usize) {
        let Some(session) = self.state.active_session() else {
            return;
        };
        let rows = 1 + session.messages.len();
        let top = self.transcript_layout.borrow().row_top(rows, row);
        self.following_tail = false;
        self.tail_max = None;
        let max = f32::from(self.transcript_scroll.max_offset().y);
        let target = (-top).clamp(-max, 0.0);
        self.transcript_scroll
            .set_offset(point(px(0.0), px(target)));
        self.chat_last_offset = target;
        self.chat_smooth.aim(target);
        self.pending_jump = Some((rows, row));
    }

    /// Re-aim a pending rail jump once its target row has been measured.
    pub(crate) fn settle_pending_jump(&mut self) {
        let Some((rows, row)) = self.pending_jump else {
            return;
        };
        let current_rows = self
            .state
            .active_session()
            .map(|session| 1 + session.messages.len());
        if current_rows != Some(rows) {
            self.pending_jump = None;
            return;
        }
        if !self.transcript_layout.borrow().built_rows().contains(&row) {
            return;
        }
        let top = self.transcript_layout.borrow().row_top(rows, row);
        let max = f32::from(self.transcript_scroll.max_offset().y);
        let target = (-top).clamp(-max, 0.0);
        self.transcript_scroll
            .set_offset(point(px(0.0), px(target)));
        self.chat_last_offset = target;
        self.chat_smooth.aim(target);
        self.pending_jump = None;
    }

    /// Page in the window of messages above the transcript when the reader
    /// reaches its top.
    pub(crate) fn page_older_at_the_top(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(anchor) = self.older_anchor.take() {
            self.scroll_transcript_to_row(anchor);
            cx.notify();
            return false;
        }
        if self.state.active_id != self.trace_session {
            self.trace_session = self.state.active_id.clone();
            self.trace_pages = 0;
            self.trace_rows.clear();
            self.trace_done = false;
            self.trace.reset();
            self.older.reset();
        }
        if self.state.tab == crate::state::Tab::Trajectory {
            let at_top = f32::from(self.traj_scroll.offset().y) > -crate::theme::PAGE_TRIGGER;
            return at_top && self.request_older_page(cx);
        }
        if self.following_tail {
            return false;
        }
        // Near the top: the scroller's offset is zero at the oldest painted
        // row and negative going down.
        if self.chat_last_offset < -(crate::theme::PAGE_TRIGGER) {
            return false;
        }
        let at_start = self
            .state
            .active_session()
            .map(|session| session.paged_from == Some(0))
            .unwrap_or(true);
        if at_start {
            return false;
        }
        self.request_older_page(cx)
    }

    /// Ask for the window of older messages above the transcript.
    pub(crate) fn request_older_page(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(read) = self.state.begin_older_read() else {
            return false;
        };
        if self.older.is_busy() {
            return false;
        }
        let key = PageKey {
            session: read.session().to_string(),
            key: read.from(),
        };
        if let Some(pending) = self
            .older
            .take_ahead(|pending| pending.session == key.session && pending.from == key.key)
        {
            return self.land_older(pending, cx);
        }
        self.older.clear_ahead();
        self.start_older_read(read, key, cx);
        true
    }

    /// Schedule one decoded window above the loaded chat.
    fn start_older_read(
        &mut self,
        read: crate::store::OlderRead,
        key: PageKey,
        cx: &mut Context<Self>,
    ) {
        if !self.older.begin(key) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let page = cx
                .background_executor()
                .spawn(async move { read.read() })
                .await;
            let key = PageKey {
                session: page.session.clone(),
                key: page.from,
            };
            let _ = this.update(cx, |this, cx| {
                if this.older.finish(&key) {
                    this.land_older(page, cx);
                }
            });
        })
        .detach();
    }

    /// Apply one decoded window above the loaded chat and keep the reader's
    /// place.
    fn land_older(&mut self, page: OlderPage, cx: &mut Context<Self>) -> bool {
        if self.state.active_id.as_deref() != Some(page.session.as_str()) {
            return false;
        }
        if let Some(failure) = page.failure() {
            let text = failure.to_string();
            self.state.notice(text);
            cx.notify();
            return false;
        }
        let added = self
            .state
            .finish_older_read(page, crate::theme::WINDOWS_KEPT);
        if added == 0 {
            return false;
        }
        if self.state.tab == crate::state::Tab::Trajectory {
            self.traj_select = None;
            self.traj_scroll.scroll_to_top_of_item(0);
        } else {
            // The anchor is the row the reader was looking at: it becomes the
            // top of the viewport once the older rows are above it.
            self.older_anchor = Some(added.saturating_sub(1));
        }
        self.start_older_ahead(cx);
        cx.notify();
        true
    }

    /// Read the window before the loaded one, ahead of the reader.
    pub(crate) fn start_older_ahead(&mut self, cx: &mut Context<Self>) {
        if self.older.has_ahead() {
            return;
        }
        let Some(read) = self.state.begin_older_read() else {
            return;
        };
        let key = PageKey {
            session: read.session().to_string(),
            key: read.from(),
        };
        if !self.older.begin_ahead(key) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let page = cx
                .background_executor()
                .spawn(async move { read.read() })
                .await;
            let key = PageKey {
                session: page.session.clone(),
                key: page.from,
            };
            let _ = this.update(cx, |this, _cx| {
                if this.older.finish_ahead(&key) {
                    this.older.store_ahead(page);
                }
            });
        })
        .detach();
    }

    /// The left inset the transcript keeps, narrower than the right band.
    pub(crate) fn chat_left_inset(&self) -> f32 {
        crate::theme::chat_left_inset(self.conversation_w.as_f32(), self.chat_w())
    }

    /// The measured width-handle strip for the live column.
    pub(crate) fn handle_w(&self) -> f32 {
        crate::theme::handle_width_at(self.conversation_w.as_f32(), self.chat_w())
    }

    /// A pointer landed on a width handle: remember the side, the x it started
    /// at and the width the column had then - origin and base in the reference.
    pub(crate) fn begin_chat_drag(
        &mut self,
        side: HandleSide,
        pointer_x: f32,
        cx: &mut Context<Self>,
    ) {
        self.chat_drag = Some(ChatDrag {
            side,
            origin_x: pointer_x,
            base: self.chat_w(),
            moved: false,
        });
        cx.notify();
    }

    /// The pointer moved with a drag in flight. The reference's outwardWidth is
    /// base + outward * 2, where outward is the dx signed toward the dragged
    /// side, because the content column stays centred while one edge moves.
    pub(crate) fn drag_chat_width(&mut self, pointer_x: f32, cx: &mut Context<Self>) {
        let Some(drag) = self.chat_drag else { return };
        let dx = pointer_x - drag.origin_x;
        let outward = match drag.side {
            HandleSide::Right => dx,
            HandleSide::Left => -dx,
        };
        if dx != 0.0 {
            self.chat_drag = Some(ChatDrag {
                moved: true,
                ..drag
            });
        }
        let width = drag.base + outward * 2.0;
        self.chat_user_w = Some(crate::theme::resolve_content_width(
            self.conversation_w.as_f32(),
            Some(width),
        ));
        cx.notify();
    }

    /// The pointer lifted. The reference commits only when the pointer actually
    /// moved, and stores the RESOLVED width, under the measured client-store key
    /// dsh.conversation.contentWidth; bsh's store is the settings file.
    pub(crate) fn commit_chat_width(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.chat_drag.take() else {
            return;
        };
        if drag.moved {
            self.state.draft_mut().global.general.content_width = self.chat_user_w;
            let _ = self.state.commit_settings();
            // The drag kept the previous width's row heights so it could stay
            // cheap; now that the width is settled, measure them exactly once.
            self.transcript_layout.get_mut().request_remeasure();
        }
        cx.notify();
    }

    /// The pointer entered a width handle: the reference reveals the bar on
    /// :hover. The strip stops the move's propagation, so the body's own move
    /// (which clears this) is what makes leaving the strip hide it again.
    pub(crate) fn hover_chat_handle(&mut self, side: HandleSide, cx: &mut Context<Self>) {
        if self.chat_hover != Some(side) {
            self.chat_hover = Some(side);
            cx.notify();
        }
    }

    /// The pointer moved somewhere the handles are not, ending the reference's
    /// :hover. A drag keeps the bar up on its own, through chat_drag.
    pub(crate) fn clear_chat_hover(&mut self, cx: &mut Context<Self>) {
        if self.chat_hover.take().is_some() {
            cx.notify();
        }
    }

    /// The reference's resolved sidebar column: the dragged width, or its own
    /// 280 store default, inside the measured 264..420 contract.
    pub(crate) fn sidebar_w(&self) -> f32 {
        crate::theme::resolve_sidebar_width(self.sidebar_user_w)
    }

    /// The reference's `pressKill`: the first press arms the button, the
    /// confirming press stops the job. bsh's stop is local (the runner's stop
    /// plus the stream removal), so the only failure it can observe is a job that
    /// is already gone - and the reference's failed phase is the same shape, a
    /// hint held for its measured window.
    pub(crate) fn press_job_kill_at(
        &mut self,
        id: &str,
        at: std::time::Instant,
        cx: &mut Context<Self>,
    ) {
        let armed = self.jobs_arm.as_ref().is_some_and(|arm| {
            arm.id == id && arm.phase == super::header::JobPhase::Armed && !arm.expired(at)
        });
        if armed {
            self.jobs_arm = None;
            if !self.state.jobs.kill(id) {
                self.jobs_arm = Some(super::header::JobArm {
                    id: id.to_string(),
                    phase: super::header::JobPhase::Failed,
                    at,
                });
            }
        } else {
            self.jobs_arm = Some(super::header::JobArm {
                id: id.to_string(),
                phase: super::header::JobPhase::Armed,
                at,
            });
        }
        cx.notify();
    }

    /// Drop an arming or failure hint that has outlived its measured window,
    /// reporting whether one went.
    pub(crate) fn expire_job_arm(&mut self, at: std::time::Instant) -> bool {
        if self.jobs_arm.as_ref().is_some_and(|arm| arm.expired(at)) {
            self.jobs_arm = None;
            return true;
        }
        false
    }

    /// One tick of the jobs panel's own clock: it re-renders the elapsed figures
    /// and drops an expired kill hint. The reference runs this once a second
    /// while the popover is open over a live row; the kit popover carries no
    /// open-change seam here, so bsh ticks while a background job exists at all -
    /// which is the only state in which the trigger, and so the popover, can be
    /// drawn.
    pub(crate) fn tick_jobs(&mut self, at: std::time::Instant, cx: &mut Context<Self>) {
        let version = self.state.jobs.version();
        let live = self.state.has_running_jobs();
        let changed = version != self.jobs_counts_version;
        if changed {
            self.refresh_jobs_snapshot();
            self.prune_job_output_cache();
        }
        let subagents = self.state.subagents.running_count() > 0;
        if self.state.subagent.is_some() {
            self.state.refresh_subagent_preview();
        }
        self.state.persist_subagents();
        let expired = self.expire_job_arm(at);
        let browser_moved = self.state.browser.revision() != self.browser_rev;
        let discovered = self.state.refresh_sessions_from_disk();
        let settings_moved = self.state.refresh_settings_from_disk();
        if settings_moved {
            crate::theme::set_font_families(
                &self.state.settings.global.general.ui_font_family,
                &self.state.settings.global.general.code_font_family,
            );
            crate::theme::sync(cx);
        }
        if live || changed || subagents || expired || browser_moved || discovered || settings_moved
        {
            self.frame_notify("jobs-clock", cx);
        }
    }

    /// Resolve the chip counts once per roster version or session switch, so
    /// the header does not walk the job roster on every frame.
    pub(crate) fn refresh_jobs_snapshot(&mut self) {
        let version = self.state.jobs.version();
        let active = self.state.active_id.clone();
        if version == self.jobs_counts_version && active == self.jobs_counts_for {
            return;
        }
        self.jobs_counts = self.state.job_counts();
        self.jobs_counts_for = active;
        self.jobs_counts_version = version;
    }

    /// Re-read the output of every expanded row, rebuilding a cached string
    /// only when its ring moved. The popover calls this once per frame; a
    /// static row compares two integers and copies nothing.
    pub(crate) fn refresh_job_output_cache(&mut self) {
        if !self.jobs_open || self.jobs_expanded.is_empty() {
            self.jobs_output_cache.clear();
            return;
        }
        let ids: Vec<String> = self.jobs_expanded.iter().cloned().collect();
        for id in ids {
            match self.state.jobs.output_state(&id) {
                Some((bytes, dropped)) => {
                    let stale = self
                        .jobs_output_cache
                        .get(&id)
                        .is_none_or(|(held, gone, _, _)| *held != bytes || *gone != dropped);
                    if stale && let Some(output) = self.state.jobs.output_for(&id) {
                        self.jobs_output_cache.insert(
                            id,
                            (
                                output.bytes,
                                output.dropped,
                                output.text,
                                output.dropped > 0,
                            ),
                        );
                    }
                }
                None => {
                    self.jobs_output_cache.remove(&id);
                }
            }
        }
        let expanded = self.jobs_expanded.clone();
        self.jobs_output_cache.retain(|id, _| expanded.contains(id));
    }

    /// The exact text the expanded row draws, or None when it is not expanded.
    pub(crate) fn job_output_cached(&self, id: &str) -> Option<(&str, bool)> {
        self.jobs_output_cache
            .get(id)
            .map(|(_, _, text, truncated)| (text.as_str(), *truncated))
    }

    /// Drop cache entries for jobs the active session no longer lists.
    fn prune_job_output_cache(&mut self) {
        let live: std::collections::HashSet<String> = self
            .state
            .active_id
            .as_deref()
            .map(|id| {
                self.state
                    .jobs
                    .list_for_session(id)
                    .into_iter()
                    .map(|job| job.id)
                    .collect()
            })
            .unwrap_or_default();
        self.jobs_expanded.retain(|id| live.contains(id));
        let expanded = self.jobs_expanded.clone();
        self.jobs_output_cache
            .retain(|id, _| live.contains(id) && expanded.contains(id));
    }

    /// The reference's own fold resolution: below the 1024 breakpoint the
    /// column folds unless the reader expanded it over the squeezed centre.
    pub(crate) fn sidebar_folded(&self) -> bool {
        crate::theme::sidebar_folded(
            self.viewport_w,
            self.state.sidebar_collapsed,
            self.state.narrow_expanded,
        )
    }

    /// The reference's own toggleSidebar: a narrow viewport flips the runtime
    /// narrowExpanded flag so the column can expand over the centre, and only a
    /// wide one flips the stored collapse.
    pub(crate) fn toggle_sidebar_at(&mut self, viewport: f32, cx: &mut Context<Self>) {
        if viewport < crate::theme::SIDEBAR_AUTO_COLLAPSE {
            self.state.narrow_expanded = !self.state.narrow_expanded;
        } else {
            self.state.sidebar_collapsed = !self.state.sidebar_collapsed;
        }
        cx.notify();
    }

    /// A mousedown on the sidebar's own handle: the reference records the
    /// column width and the pointer x and then works from that pair.
    pub(crate) fn begin_sidebar_drag(&mut self, pointer_x: f32, cx: &mut Context<Self>) {
        self.sidebar_drag = Some(SideDrag {
            origin_x: pointer_x,
            base: self.sidebar_w(),
            moved: false,
        });
        cx.notify();
    }

    /// The reference's own onSidebarDrag: setSidebar(base + dx), clamped by
    /// clampWidth, applied live and stored once the pointer is released.
    pub(crate) fn drag_sidebar_width(&mut self, pointer_x: f32, cx: &mut Context<Self>) {
        let Some(drag) = self.sidebar_drag.as_mut() else {
            return;
        };
        drag.moved = true;
        let width =
            crate::theme::resolve_sidebar_width(Some(drag.base + (pointer_x - drag.origin_x)));
        if self.sidebar_user_w != Some(width) {
            self.sidebar_user_w = Some(width);
            cx.notify();
        }
    }

    /// A pointerup ends the resize with the reference's final dx applied, and
    /// only a real move is worth a store write.
    pub(crate) fn commit_sidebar_width(&mut self, pointer_x: f32, cx: &mut Context<Self>) {
        let Some(drag) = self.sidebar_drag.take() else {
            return;
        };
        let width =
            crate::theme::resolve_sidebar_width(Some(drag.base + (pointer_x - drag.origin_x)));
        if drag.moved {
            self.sidebar_user_w = Some(width);
            self.state.draft_mut().global.general.sidebar_width = self.sidebar_user_w;
            // Same as the content width: the value lives in the draft now, so
            // only a commit writes it where the next launch reads it.
            let _ = self.state.commit_settings();
            self.transcript_layout.get_mut().request_remeasure();
        }
        cx.notify();
    }

    /// Stop the turn the active session is running, and the children it
    /// started: the turn's own work ends with it.
    pub(crate) fn stop_active(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.state.active_id.clone() {
            self.stop_turn(&id, cx);
        }
    }

    /// Stop everything the active session still runs.
    pub(crate) fn stop_session_active(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.state.active_id.clone() {
            self.stop_session(&id, cx);
        }
    }

    /// Stop one session's live turn. The turn's children are its work, so they
    /// stop with it; agents a settled turn left behind are not this stop's
    /// business - [`stop_session`](Self::stop_session) is. A child on screen is
    /// a turn of its own, so the same control ends that child.
    pub(crate) fn stop_turn(&mut self, id: &str, cx: &mut Context<Self>) {
        let child = self.state.subagent.as_ref().map(|view| view.id.clone());
        if let Some(child) = child
            && self
                .state
                .subagents
                .interrupt_because(&child, "stopped by the turn stop")
        {
            self.state.refresh_subagent_preview();
            self.state.persist_subagents();
        }
        // The child's row is not the parent's stream: a selected child must not
        // turn the turn stop into a session stop.
        if self.state.streams.contains_key(id) {
            self.state.stop(id);
        }
        cx.notify();
    }

    /// Whether a session still has work in flight, for the sidebar's ongoing
    /// mark: the turn, its compaction, background jobs and subagents, plus any
    /// extension or peer task run this shell is driving for it.
    pub(crate) fn session_ongoing(&self, id: &str) -> bool {
        self.state.session_busy(id)
            || self.task_run_sessions.contains_key(id)
            || self.peer_task_runs.contains_key(id)
            || self.peer_delegation_runs.contains_key(id)
    }

    /// Stop everything one session still runs: the live turn, if there is one,
    /// every agent it started at any depth, and the background jobs it owns.
    pub(crate) fn stop_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.state.is_streaming(id) {
            self.state.stop(id);
        }
        let agents = self.state.stop_agents(id);
        if agents > 0 {
            log::info!("session {id}: {agents} agent(s) stopped by the session stop");
        }
        let jobs: Vec<String> = self
            .state
            .jobs
            .list_for_session(id)
            .into_iter()
            .filter(|job| job.is_running())
            .map(|job| job.id)
            .collect();
        for job in &jobs {
            self.state.jobs.kill(job);
        }
        if !jobs.is_empty() {
            log::info!(
                "session {id}: {} job(s) stopped by the session stop",
                jobs.len()
            );
        }
        cx.notify();
    }

    /// Start an extension-requested run. Only the turn tier is wired on this
    /// host so far; the seam refuses anything else rather than pretending.
    pub(crate) fn start_task_run(
        &mut self,
        run: &str,
        spec: &crate::extension::runs::RunSpec,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if !matches!(spec.tier, crate::extension::runs::RunTier::Turn) {
            return Err("only the turn tier is wired on this host".to_string());
        }
        if self.state.streams.contains_key(&spec.session) {
            return Err("the session is busy".to_string());
        }
        if self.state.store.session(&spec.session).is_none() {
            return Err("the session is gone".to_string());
        }
        let choice = self.state.session_choice(&spec.session);
        if let Some(key) = self.state.settings.refusal_for(&choice) {
            return Err(crate::i18n::tr(self.state.lang, key));
        }
        let Some((transcript, budget)) = self.state.begin_turn_in(&spec.session, &spec.objective)
        else {
            return Err("the session is gone".to_string());
        };
        let plan = self.state.plan_mode(&spec.session);
        let request = crate::runtime::turn::turn_text(&spec.objective, plan);
        let input = crate::state::turn_input(&request, &[]);
        let change_set = self.spawn_turn(spec.session.clone(), input, transcript, budget, cx);
        if let Some(change_set) = change_set {
            self.link_task_change(&spec.trace, run, &change_set);
        }
        self.task_run_sessions
            .insert(spec.session.clone(), run.to_string());
        Ok(())
    }

    /// Attach a task attempt to the changeset its turn produced.
    fn link_task_change(&mut self, task_id: &str, run: &str, change_set: &str) {
        use crate::extension::tasks::{FileTasksStore, TasksStore};
        for root in self.task_roots() {
            let Ok(Some(mut record)) = FileTasksStore.load(&root, task_id) else {
                continue;
            };
            let Some(attempt) = record
                .attempts
                .iter_mut()
                .find(|attempt| attempt.run.as_deref() == Some(run))
            else {
                return;
            };
            let attempt_id = attempt.id.clone();
            attempt.change_set_id = Some(change_set.to_string());
            record.updated_ms = crate::settings::unix_now().saturating_mul(1_000);
            let _ = FileTasksStore.save(&root, &record);
            self.state
                .link_review_task(change_set, task_id, &attempt_id);
            return;
        }
    }

    /// Settle the run this shell started for a session, after its turn ended.
    /// Every workspace root a task record may live in.
    fn task_roots(&self) -> Vec<std::path::PathBuf> {
        let mut roots = std::collections::BTreeSet::new();
        let active = self.state.settings.active_workspace_root();
        if !active.is_empty() {
            roots.insert(std::path::PathBuf::from(active));
        }
        for workspace in &self.state.settings.global.workspaces {
            if !workspace.root.is_empty() {
                roots.insert(std::path::PathBuf::from(&workspace.root));
            }
        }
        roots.into_iter().collect()
    }

    /// Settle local records whose child run or job has finished.
    pub(crate) fn settle_observed_tasks(&mut self) {
        use crate::extension::runs::RunState;
        use crate::extension::tasks::{FileTasksStore, Host, TaskStatus, TasksStore, Tier};
        use crate::subagent::SubagentStatus;
        let roots = self.task_roots();
        let mut finished = Vec::new();
        for root in &roots {
            let Ok(tasks) = FileTasksStore.list(root) else {
                continue;
            };
            for record in tasks {
                if record.host != Host::Local || record.status != TaskStatus::Running {
                    continue;
                }
                let Some(run) = record
                    .attempts
                    .last()
                    .and_then(|attempt| attempt.run.clone())
                else {
                    continue;
                };
                match record.tier {
                    Tier::Subagent => {
                        if let Some(child) = self.state.subagents.run(&run) {
                            match child.status {
                                SubagentStatus::Done => finished.push((
                                    run,
                                    RunState::Succeeded,
                                    child.result,
                                    child.error,
                                )),
                                SubagentStatus::Failed => finished.push((
                                    run,
                                    RunState::Failed,
                                    child.result,
                                    child.error,
                                )),
                                SubagentStatus::Running => {}
                            }
                        }
                    }
                    Tier::Job => {
                        if let Some(job) = self.state.jobs.job(&run) {
                            let output = self
                                .state
                                .jobs
                                .output_for(&run)
                                .map(|output| output.text.chars().take(4_000).collect::<String>())
                                .filter(|text| !text.trim().is_empty());
                            match job.status {
                                agent::jobs::JobStatus::Succeeded { .. } => {
                                    finished.push((run, RunState::Succeeded, output, None))
                                }
                                agent::jobs::JobStatus::Failed { code } => finished.push((
                                    run,
                                    RunState::Failed,
                                    output,
                                    Some(format!("the job exited with {code}")),
                                )),
                                agent::jobs::JobStatus::Killed => finished.push((
                                    run,
                                    RunState::Cancelled,
                                    output,
                                    Some("the job was stopped".to_string()),
                                )),
                                agent::jobs::JobStatus::Running => {}
                            }
                        }
                    }
                    Tier::Delegation => {
                        if let Some(runtime) = crate::federation_node::running() {
                            let id = federation::DelegationId::new(run.clone());
                            let store = runtime.node().delegations();
                            let found = store.read().ok().and_then(|store| {
                                store.record(&id).map(|record| {
                                    (record.state, record.result.clone(), record.error.clone())
                                })
                            });
                            if let Some((state, result, error)) = found
                                && let Some((run_state, result, error)) =
                                    Self::delegation_outcome(state, result, error)
                            {
                                finished.push((run, run_state, result, error));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        for (run, state, result, error) in finished {
            crate::task_tools::settle_by_run(&roots, &run, state, result, error, 0);
            self.right.tasks.borrow_mut().take();
        }
    }

    pub(crate) fn settle_task_run(&mut self, session: &str, failed: bool) {
        let Some(run) = self.task_run_sessions.remove(session) else {
            return;
        };
        let Some(service) = self.task_runs.clone() else {
            return;
        };
        // The result is the last assistant row; its meta carries the usage the
        // turn reported, so the board shows what the run actually cost.
        let (result, tokens) = self
            .state
            .store
            .session(session)
            .and_then(|session| session.messages.last())
            .map(|message| {
                let tokens = message
                    .meta
                    .as_ref()
                    .and_then(|meta| meta.usage.as_ref())
                    .map(|usage| usage.prompt_tokens + usage.completion_tokens)
                    .unwrap_or(0);
                (Some(message.text.clone()), tokens)
            })
            .unwrap_or((None, 0));
        let state = if failed {
            crate::extension::runs::RunState::Failed
        } else {
            crate::extension::runs::RunState::Succeeded
        };
        let error = failed.then(|| "the turn failed".to_string());
        service.record(&run, state, result.clone(), tokens, 0, error.clone());
        // The durable record must not wait for a join to learn the outcome.
        let roots = self.task_roots();
        if crate::task_tools::settle_by_run(&roots, &run, state, result, error, tokens) {
            self.right.tasks.borrow_mut().take();
            if failed {
                self.auto_retry_failed_turns();
            }
        }
    }

    /// Stop an extension-started run of this shell.
    pub(crate) fn cancel_task_run(&mut self, run: &str, cx: &mut Context<Self>) {
        let Some(session) = self
            .task_run_sessions
            .iter()
            .find(|(_, id)| id.as_str() == run)
            .map(|(session, _)| session.clone())
        else {
            return;
        };
        self.task_run_sessions.remove(&session);
        if let Some(service) = self.task_runs.clone() {
            service.record(
                run,
                crate::extension::runs::RunState::Cancelled,
                None,
                0,
                0,
                None,
            );
        }
        self.state.stop(&session);
        cx.notify();
    }

    /// Put a session's title into the rename field, in place on its row.
    pub(crate) fn begin_session_rename(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(title) = self.state.session_title(id) else {
            return;
        };
        self.renaming_session = Some(id.to_string());
        let field = self.session_rename.clone();
        field.update(cx, |state, cx| state.set_value(title, window, cx));
        window.defer(cx, move |window, cx| {
            field.update(cx, |state, cx| {
                state.focus_handle(cx).focus(window, cx);
            });
        });
        cx.notify();
    }

    /// Apply the rename; a blank field leaves the title alone.
    /// Ease the transcript towards its wheel target, one frame at a time.
    pub(crate) fn settle_anchor(&mut self) {
        if self.following_tail {
            return;
        }
        let height = self.transcript_scroll.bounds().size.height;
        if height <= px(0.0) {
            return;
        }
        let mut layout = self.transcript_layout.borrow_mut();
        layout.observe(&self.transcript_scroll);
        let Some(delta) = layout.anchor_delta() else {
            return;
        };
        let current = self.transcript_scroll.offset().y;
        let max = self.transcript_scroll.max_offset().y;
        let next = current - px(delta);
        if next > px(0.0) || next < -max {
            return;
        }
        self.transcript_scroll.set_offset(point(px(0.0), next));
        self.chat_smooth.shift(-delta);
    }

    pub(crate) fn advance_smooth(&mut self) -> bool {
        let mut animating = false;
        if self.chat_smooth.animating() {
            let current = f32::from(self.transcript_scroll.offset().y);
            if let Some(next) = self.chat_smooth.step(current) {
                self.transcript_scroll.set_offset(point(px(0.0), px(next)));
                animating = self.chat_smooth.animating();
            }
        }
        if self.traj_smooth.animating() {
            let current = f32::from(self.traj_scroll.offset().y);
            if let Some(next) = self.traj_smooth.step(current) {
                self.traj_scroll.set_offset(point(px(0.0), px(next)));
                animating = animating || self.traj_smooth.animating();
            }
        }
        {
            let mut scrolls = self.body_scrolls.borrow_mut();
            for entry in scrolls.values_mut() {
                let max = f32::from(entry.handle.max_offset().y);
                if let Some(target) = entry.smooth.target() {
                    let clamped = target.clamp(-max, 0.0);
                    if (clamped - target).abs() > 0.5 {
                        entry.smooth.aim(clamped);
                    }
                }
                let current = f32::from(entry.handle.offset().y);
                if let Some(next) = entry.smooth.step(current) {
                    entry
                        .handle
                        .set_offset(point(px(0.0), px(next.clamp(-max, 0.0))));
                }
                // A body GPUI itself clamped (content that shrank) must not keep
                // an offset outside the range either.
                let painted = f32::from(entry.handle.offset().y);
                let clamped = painted.clamp(-max, 0.0);
                if (clamped - painted).abs() > 0.5 {
                    entry.handle.set_offset(point(px(0.0), px(clamped)));
                }
                entry.last = f32::from(entry.handle.offset().y);
                animating = animating || entry.smooth.animating();
            }
        }
        animating
    }

    /// Take a wheel delta aimed at a chat body: the body moves what fits and the
    /// transcript takes the surplus in the same event.
    pub(crate) fn scroll_body(&mut self, slot: BodySlot, dy: f32, cx: &mut Context<Self>) {
        if dy == 0.0 {
            return;
        }
        let outcome = {
            let mut scrolls = self.body_scrolls.borrow_mut();
            scrolls.get_mut(&slot).map(|entry| {
                // The scroller already moved by the event's own delta; put it back
                // so the ease continues from the frame that was painted.
                let max = f32::from(entry.handle.max_offset().y);
                let current = f32::from(entry.handle.offset().y);
                if (current - entry.last).abs() > 0.5 {
                    entry.handle.set_offset(point(px(0.0), px(entry.last)));
                }
                let target = entry.smooth.target().unwrap_or(entry.last);
                let (next, surplus) = super::smooth::split_wheel(target, dy, max);
                entry.smooth.aim(next);
                surplus
            })
        };
        // No entry means the body never painted, so it has no range to clamp
        // against and the whole delta belongs to the transcript.
        let Some(surplus) = outcome else {
            self.wheel_chat(dy, cx);
            return;
        };
        if surplus == 0.0 {
            // The body took all of it: only its ease needs a frame.
            cx.notify();
        } else {
            // The body ran out of room (or was already out): the transcript takes
            // the rest of THIS event.
            self.wheel_chat(surplus, cx);
        }
    }

    /// Take a wheel delta meant for the chat transcript.
    pub(crate) fn wheel_chat(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.pending_jump = None;
        self.rail_pinned = None;
        if delta == 0.0 {
            return;
        }
        self.following_tail = false;
        // `jumped` is what the scroller itself did before this listener ran; taking
        // it back leaves the easing as the only thing that moves the transcript.
        let jumped = self.take_back_chat_jump();
        let step = if jumped != 0.0 { jumped } else { delta };
        let max = f32::from(self.transcript_scroll.max_offset().y);
        self.chat_smooth.aim(super::smooth::wheel_target(
            self.chat_last_offset,
            step,
            max,
        ));
        cx.notify();
    }

    /// Take a wheel delta meant for the trajectory tab.
    pub(crate) fn wheel_trajectory(&mut self, delta: f32, cx: &mut Context<Self>) {
        if delta == 0.0 {
            return;
        }
        let current = f32::from(self.traj_scroll.offset().y);
        let jumped = current - self.traj_last_offset;
        if jumped.abs() > 0.5 {
            self.traj_scroll
                .set_offset(point(px(0.0), px(self.traj_last_offset)));
        }
        let step = if jumped.abs() > 0.5 { jumped } else { delta };
        let max = f32::from(self.traj_scroll.max_offset().y);
        self.traj_smooth.aim(super::smooth::wheel_target(
            self.traj_last_offset,
            step,
            max,
        ));
        cx.notify();
    }

    /// Undo whatever the scroller did on its own; returns how far it jumped.
    fn take_back_chat_jump(&mut self) -> f32 {
        let current = f32::from(self.transcript_scroll.offset().y);
        let jumped = current - self.chat_last_offset;
        if jumped.abs() > 0.5 {
            self.transcript_scroll
                .set_offset(point(px(0.0), px(self.chat_last_offset)));
        }
        jumped
    }

    /// The chat target for a delta, clamped to the scroller's range.
    /// Open the workspace row's title for editing.
    pub(crate) fn begin_workspace_rename(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(name) = self
            .state
            .settings
            .global
            .workspaces
            .iter()
            .find(|workspace| workspace.id == id)
            .map(|workspace| workspace.name.clone())
        else {
            return;
        };
        self.renaming_workspace = Some(id.to_string());
        let field = self.workspace_rename.clone();
        field.update(cx, |state, cx| state.set_value(name, window, cx));
        // Focus after this frame, for the reason the session field documents:
        // the menu closes in the same dispatch and hands focus back first.
        window.defer(cx, move |window, cx| {
            field.update(cx, |state, cx| {
                state.focus_handle(cx).focus(window, cx);
            });
        });
        cx.notify();
    }

    /// Commit the workspace rename, if the field is open.
    pub(crate) fn commit_workspace_rename(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.renaming_workspace.take() else {
            return;
        };
        let name = self.workspace_rename.read(cx).value().to_string();
        if !self.state.rename_workspace(&id, &name) {
            // A blank name is not a rename; keep the field open rather than
            // silently discarding the edit.
            self.renaming_workspace = Some(id);
        }
        cx.notify();
    }

    /// Remove a workspace from the list, rehoming its chats.
    pub(crate) fn delete_workspace(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(prepared) = self.state.prepare_delete_workspace(id) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let parked = {
                let prepared = prepared.clone();
                cx.background_executor()
                    .spawn(async move {
                        let sessions: Vec<(crate::model::Session, std::path::PathBuf)> = prepared
                            .sessions
                            .iter()
                            .map(|parked| (parked.session.clone(), parked.log_from.clone()))
                            .collect();
                        crate::trash::park_workspace_with_sessions(
                            &prepared.record,
                            &sessions,
                            &prepared.trash_dir,
                        )
                        .is_ok()
                    })
                    .await
            };
            let _ = this.update(cx, |shell, cx| {
                if parked {
                    shell.state.finish_delete_workspace(&prepared);
                    // The file pane's paths belonged to the deleted root.
                    shell.refile_workspace(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Delete a chat, out of the menu that asked for it.
    pub(crate) fn delete_session(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.renaming_session.as_deref() == Some(id) {
            self.renaming_session = None;
        }
        let Some(prepared) = self.state.prepare_delete_session(id) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let prepared = prepared;
            let parked_session = prepared.session.clone();
            let workspace_name = prepared.workspace_name.clone();
            let trash_dir = prepared.trash_dir.clone();
            let log_from = prepared.log_from.clone();
            let parked = cx
                .background_executor()
                .spawn(async move {
                    crate::trash::park_session(
                        &parked_session,
                        &workspace_name,
                        &trash_dir,
                        &log_from,
                    )
                    .is_ok()
                })
                .await;
            let _ = this.update(cx, |shell, cx| {
                if parked {
                    shell.state.finish_delete_session(&prepared.session);
                }
                cx.notify();
            });
        })
        .detach();
    }
    /// Open a chat in a named workspace from its own row.
    pub(crate) fn new_session_in_workspace(&mut self, id: &str, cx: &mut Context<Self>) {
        self.record_workspace_recent(id);
        if let Some(session) = self.state.new_session_in(id) {
            self.state.select(&session);
        }
        self.refile_workspace(cx);
        cx.notify();
    }

    pub(crate) fn commit_session_rename(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.renaming_session.take() else {
            return;
        };
        let title = self.session_rename.read(cx).value().to_string();
        self.state.rename_session(&id, &title);
        cx.notify();
    }

    /// Drop the rename without touching the title.
    pub(crate) fn cancel_session_rename(&mut self, cx: &mut Context<Self>) {
        if self.renaming_session.take().is_some() {
            cx.notify();
        }
    }

    /// Branch a session and open the copy, which is what Fork session means.
    pub(crate) fn fork_session_at(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(forked) = self.state.fork_session(id) else {
            return;
        };
        // The fork carries the same rows at the same geometry, so it inherits the
        // source's measured heights instead of re-measuring a long chat.
        self.transcript_layout.get_mut().adopt(id, &forked);
        self.state.select(&forked);
        self.maybe_compact_history(cx);
        self.renaming_session = None;
        cx.notify();
    }

    /// Copy one message's text and mark that row as copied for a moment.
    pub(crate) fn copy_message(&mut self, index: usize, text: &str, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        self.copied_message = Some(index);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPY_FLASH).await;
            let _ = this.update(cx, |this, cx| {
                if this.copied_message == Some(index) {
                    this.copied_message = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Branch the conversation at one assistant message and open the branch.
    pub(crate) fn branch_into_session(
        &mut self,
        id: &str,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(forked) = self.state.branch_session_at(id, index) else {
            return;
        };
        self.transcript_layout.get_mut().adopt(id, &forked);
        self.state.select(&forked);
        self.composer
            .update(cx, |input, cx| input.focus(window, cx));
        self.maybe_compact_history(cx);
        self.renaming_session = None;
        self.rail_hover = None;
        self.rail_over_tick = None;
        self.rail_over_preview = None;
        cx.notify();
    }

    /// The parsed body for one slot, reused while its text matches.
    pub(crate) fn body_state(
        &self,
        slot: BodySlot,
        text: &str,
        cx: &mut Context<Self>,
    ) -> Entity<TextViewState> {
        let frame = self.frame_no;
        let mut states = self.body_states.borrow_mut();
        if let Some((snapshot, used, state)) = states.get_mut(&slot) {
            if snapshot != text {
                snapshot.clear();
                snapshot.push_str(text);
                state.update(cx, |state, cx| state.set_text(text, cx));
            }
            *used = frame;
            return state.clone();
        }
        #[cfg(test)]
        BODIES_PARSED.with(|parsed| parsed.set(parsed.get() + 1));
        let state = cx.new(|cx| TextViewState::markdown(text, cx));
        states.insert(slot, (text.to_string(), frame, state.clone()));
        if states.len() > BODY_STATES_MAX {
            let oldest = states
                .iter()
                .filter(|(_, (_, used, _))| *used != frame)
                .min_by_key(|(_, (_, used, _))| *used)
                .map(|(slot, _)| *slot);
            if let Some(oldest) = oldest {
                states.remove(&oldest);
            }
        }
        state
    }

    /// The eased scroll for one painted body, reused across frames.
    pub(crate) fn body_scroll(&self, slot: BodySlot) -> ScrollHandle {
        let frame = self.frame_no;
        let mut scrolls = self.body_scrolls.borrow_mut();
        if let Some(entry) = scrolls.get_mut(&slot) {
            entry.seen = frame;
            return entry.handle.clone();
        }
        let handle = ScrollHandle::new();
        scrolls.insert(
            slot,
            BodyScroll {
                handle: handle.clone(),
                smooth: super::smooth::Smooth::default(),
                last: 0.0,
                seen: frame,
            },
        );
        if scrolls.len() > BODY_STATES_MAX {
            let oldest = scrolls
                .iter()
                .filter(|(_, entry)| entry.seen != frame)
                .min_by_key(|(_, entry)| entry.seen)
                .map(|(slot, _)| *slot);
            if let Some(oldest) = oldest {
                scrolls.remove(&oldest);
            }
        }
        handle
    }

    /// Drop every body's scroll state.
    pub(crate) fn clear_body_scrolls(&mut self) {
        self.body_scrolls.borrow_mut().clear();
    }

    /// Take the window's current text selection to the clipboard, if a drag
    /// left one.
    pub(crate) fn copy_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let text = gpui_kit::base::TextSelection::selected_text(window, cx)
            .trim()
            .to_string();
        if text.is_empty() {
            return false;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }
    /// Put a session's id on the clipboard, which is what a bug report needs.
    pub(crate) fn copy_session_id(&mut self, id: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(id.to_string()));
        cx.notify();
    }
    /// Select a session and focus the composer.
    pub(crate) fn open_session(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        // A rename belongs to the row it was opened on; moving to another
        // session puts it away rather than leaving a field on an unselected row.
        if self.renaming_session.as_deref() != Some(id) {
            self.cancel_session_rename(cx);
        }
        // Selecting a chat can move the active workspace (the session owns
        // one); when it does, the workspace-aware extension panels must follow.
        let before = self.state.settings.active_workspace_root();
        self.state.select(id);
        if self.state.settings.active_workspace_root() != before {
            self.refresh_extension_surfaces(cx);
            self.refile_extension_tabs(cx);
        }
        self.review_requested = None;
        self.review_selected = None;
        self.maybe_compact_history(cx);
        self.composer
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// Create a chat and focus the composer.
    pub(crate) fn new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.new_session();
        self.review_requested = None;
        self.review_selected = None;
        self.composer
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    /// The message index of every user turn, in order.
    pub(crate) fn turn_indices(&self) -> std::rc::Rc<Vec<usize>> {
        let Some(session) = self.state.active_session() else {
            return std::rc::Rc::new(Vec::new());
        };
        self.turn_index_cache.borrow_mut().get(session)
    }

    /// Keep the active mark in the rail's view unless the pointer is on it.
    pub(crate) fn follow_rail(&mut self) {
        let turns = self.turn_indices();
        let active = self.rail_pinned.or_else(|| self.visible_turn(&turns));
        if active == self.rail_active {
            return;
        }
        self.rail_active = active;
        if self.rail_hover.is_none()
            && let Some(index) = active.and_then(|turn| turns.iter().position(|item| *item == turn))
        {
            self.rail_scroll_to(index);
        }
    }

    /// Keep one rail mark inside the frame, centred when it is out of view.
    fn rail_scroll_to(&self, ordinal: usize) {
        let pitch = crate::theme::TURN_PITCH;
        let inset = crate::theme::TURN_RAIL_INSET;
        let view = f32::from(self.rail_scroll.bounds().size.height);
        if view <= 0.0 {
            return;
        }
        let top = inset + pitch * ordinal as f32;
        let offset = -f32::from(self.rail_scroll.offset().y);
        if top >= offset && top + pitch <= offset + view {
            return;
        }
        let content = inset * 2.0 + pitch * self.turn_indices().len() as f32;
        let target = (top - (view - pitch) / 2.0).clamp(0.0, (content - view).max(0.0));
        self.rail_scroll.set_offset(point(px(0.0), px(-target)));
    }
}

impl Shell {
    /// The stored image the reader opened, over the whole shell.
    fn render_image_lightbox(
        &self,
        viewport_w: f32,
        viewport_h: f32,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let image = self.image_lightbox.as_ref()?;
        let available_w = (viewport_w - 96.0).max(64.0);
        let available_h = (viewport_h - 96.0).max(64.0);
        let scale = (available_w / image.width as f32).min(available_h / image.height as f32);
        let width = (image.width as f32 * scale).max(1.0);
        let height = (image.height as f32 * scale).max(1.0);
        let close_label = self.state.lang.tr("chat.closeImage");
        let aria = close_label.clone();
        Some(
            div()
                .id("image-lightbox")
                .debug_selector(|| "image-lightbox".to_string())
                .absolute()
                .inset_0()
                .occlude()
                .role(gpui_kit::Role::Dialog)
                .aria_label(self.state.lang.tr("chat.imagePreview"))
                .bg(rgba(0x0F1115E6))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.image_lightbox = None;
                    cx.notify();
                }))
                .child(
                    div()
                        .id("image-lightbox-image")
                        .on_click(cx.listener(|_this, _event, _window, cx| {
                            cx.stop_propagation();
                        }))
                        .child(
                            img(image.source.clone())
                                .w(px(width))
                                .h(px(height))
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .child(
                    div()
                        .id("image-lightbox-close")
                        .debug_selector(|| "image-lightbox-close".to_string())
                        .absolute()
                        .top(px(20.0))
                        .right(px(20.0))
                        .w(px(32.0))
                        .h(px(32.0))
                        .rounded_full()
                        .bg(rgba(0xFFFFFF1A))
                        .hover(|style| style.bg(rgba(0xFFFFFF2E)))
                        .role(gpui_kit::Role::Button)
                        .aria_label(aria)
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .justify_center()
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.image_lightbox = None;
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .child(super::icon(super::IconName::X, 16.0, 0xFFFFFF)),
                )
                .into_any_element(),
        )
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.stop_files_watch();
        if let Some(service) = &self.task_runs {
            let service: Arc<dyn crate::extension::runs::RunsService> = service.clone();
            crate::extension::runs::clear_runs_service_if(&service);
        }
        for entry in self.foreground_tasks.drain(..) {
            if let Some(close) = entry.close {
                close();
            }
        }
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Non-blocking: a decision written since the last frame joins the
        // settings row's tail. This is a channel receive, not disk I/O.
        while let Ok(event) = self.state.federation_events.try_recv() {
            crate::federation_audit::push_recent(&mut self.state.federation_recent, event);
        }
        if let Some(view) = self.right.terminal_view.clone() {
            let wanted = self.terminal_surface_wanted();
            view.update(cx, |view, _| view.set_visible(wanted));
        }
        self.sync_extension_webviews(cx);
        self.browser_ensure_webview(window, cx);
        for stale in self.browser_render_stale.drain(..) {
            let _ = window.drop_image(stale);
        }
        self.frame_no = self.frame_no.wrapping_add(1);
        self.elapsed_painted = self.painted_elapsed_seconds();
        let frame_clock = self
            .frame_trace
            .as_ref()
            .map(|trace| (std::time::Instant::now(), trace.frame_clock()));
        let previous_frame_ms = frame_clock.as_ref().map_or(0.0, |(_, clock)| clock.get());
        if let Some(trace) = self.frame_trace.as_mut() {
            let view = f32::from(self.transcript_scroll.bounds().size.height);
            let max = f32::from(self.transcript_scroll.max_offset().y);
            let streaming = self.state.any_streaming();
            let session = self.state.active_session();
            trace.record(super::frame_trace::FrameFacts {
                frame: self.frame_no,
                tab: match self.state.tab {
                    crate::state::Tab::Chat => "chat",
                    crate::state::Tab::Trajectory => "trajectory",
                    crate::state::Tab::Audit => "audit",
                    crate::state::Tab::Review => "review",
                    crate::state::Tab::Extensions => "extensions",
                },
                streaming,
                offset: f32::from(self.transcript_scroll.offset().y),
                max,
                content: max + view,
                rows: session.map_or(0, |session| session.messages.len() + 1),
                body: if streaming {
                    session
                        .and_then(|session| session.messages.last())
                        .map_or(0, |message| message.reasoning.len())
                } else {
                    0
                },
                frame_ms: previous_frame_ms,
            });
        }
        self.browser_refresh_pane();
        self.browser_sync_address(window, cx);
        self.refresh_jobs_snapshot();
        self.refresh_job_output_cache();
        if let Some(policy) = &self.state.policy {
            let stale = self
                .state
                .policy_audit
                .as_ref()
                .is_none_or(|view| view.advisories_total != policy.advisories_total());
            if stale {
                self.state.refresh_policy_audit();
                if let Some(entry) = self
                    .state
                    .policy_audit
                    .as_ref()
                    .and_then(|view| view.advisories.last())
                    .cloned()
                {
                    let text = crate::i18n::tr_args(
                        self.state.lang,
                        "settings.policyAdvisoryNotice",
                        &[("rule", entry.rule.unwrap_or_else(|| "-".to_string()))],
                    );
                    self.state.notice(text);
                }
            }
        }
        self.viewport_w = window.viewport_size().width.as_f32();
        self.viewport_h = window.viewport_size().height.as_f32();
        let placeholder = match self.claim_hint() {
            Some(claim) => claim,
            // The reference's own order: a steerable queue outranks plan mode,
            // because the key is one press away from acting on it.
            None if self.queued_steerable() => "composer.placeholderSteerQueue",
            None if self.state.active_plan_mode() => "composer.planPlaceholder",
            None if self.state.hero_phase() => "composer.heroPlaceholder",
            None => "composer.placeholder",
        };
        if let Some(text) = self.slash.pending.take() {
            self.set_composer_text(&text, window, cx);
        }
        let sidebar = if self.sidebar_folded() {
            px(0.0)
        } else {
            px(self.sidebar_w())
        };
        let panel = if self.right.open {
            px(self.right_panel_w())
        } else {
            px(0.0)
        };
        self.conversation_w = window.viewport_size().width - sidebar - panel;
        let field_w = crate::theme::composer_field_width(self.composer_w());
        let fit = (field_w.to_bits(), self.state.lang);
        if placeholder != self.placeholder_key || self.placeholder_fit != Some(fit) {
            self.placeholder_key = placeholder;
            self.placeholder_fit = Some(fit);
            let size =
                crate::theme::body_size_at(self.state.draft().global.general.content_font_size);
            let text = self.state.lang.tr(placeholder);
            let fitted = super::composer::fit_placeholder(window, size, &text, field_w);
            self.composer
                .update(cx, |input, cx| input.set_placeholder(fitted, window, cx));
        }
        // The rail follows the active mark, unless the pointer is working it.
        self.follow_rail();
        let active = self.state.active_id.clone();
        if active != self.tail_session {
            self.tail_session = active;
            self.tail_max = None;
            self.following_tail = true;
            self.think_open.clear();
            self.inject_open.clear();
            // A body is addressed by row, so the offsets belong to the session
            // that just closed.
            self.clear_body_scrolls();
            self.question_progress.clear();
            self.process_open.clear();
            self.process_page.borrow_mut().clear();
            self.timeline_page.borrow_mut().clear();
            self.segment_page.borrow_mut().clear();
            self.image_lightbox = None;
            self.compaction_open.clear();
            self.audit_turn_open.clear();
            self.audit_open.clear();
            self.audit_event = None;
            self.audit_full.clear();
            self.audit_query.clear();
            self.audit_jump_to = None;
            self.audit_search
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.rail_hover = None;
            self.rail_over_tick = None;
            self.rail_over_preview = None;
            self.rail_active = None;
            self.rail_pinned = None;
            self.pending_jump = None;
            self.changes_open.clear();
            self.changes_hover = None;
            self.changes_preview = None;
            self.changes_cache.borrow_mut().clear();
            self.right.diff.turn = None;
            self.state.stat_open = false;
            self.state.meter_open = false;
            // The jobs popover is scoped to the session it was opened in, so a
            // switch closes it and drops the expanded rows with its output.
            self.jobs_open = false;
            self.jobs_expanded.clear();
            self.jobs_output_cache.clear();
        }
        if self.state.tab == crate::state::Tab::Chat {
            match self.audit_jump_to {
                Some((row, 0)) => {
                    self.audit_jump_to = None;
                    self.scroll_transcript_to_row(row);
                }
                Some((child, wait)) => self.audit_jump_to = Some((child, wait - 1)),
                None => {}
            }
        }
        let scroll = &self.transcript_scroll;
        let offset = scroll.offset().y;
        let max = scroll.max_offset().y;

        let was_at_end = self
            .tail_max
            .is_none_or(|previous| previous + offset <= px(TAIL_EPSILON));
        if was_at_end && self.tail_max.is_some_and(|previous| max > previous) {
            self.following_tail = true;
        }
        if self.following_tail {
            scroll.scroll_to_bottom();
            if max <= px(0.0) && self.tail_max.is_none() {
                self.frame_notify("tail", cx);
            }
        }
        self.tail_max = Some(max);
        // A rail jump settles on its measured row before the easing runs.
        self.settle_pending_jump();
        // The wheel's easing runs after the tail decision, and asks for the next
        // frame while it is still moving.
        if self.advance_smooth() {
            self.frame_notify("wheel-ease", cx);
        }
        if self.state.tab == crate::state::Tab::Chat {
            self.settle_anchor();
        }
        self.chat_last_offset = f32::from(self.transcript_scroll.offset().y);
        self.traj_last_offset = f32::from(self.traj_scroll.offset().y);
        self.page_older_at_the_top(cx);
        // A rail whose marks overflow keeps the NEWEST mark in view: the reader
        // is at the tail, and the last mark is the one they press to come back.
        if self.following_tail {
            let max = self.rail_scroll.max_offset().y;
            if max > px(0.0) && self.rail_scroll.offset().y > -max {
                self.rail_scroll.scroll_to_bottom();
            }
        }
        let overlay = if self.state.overlay == Overlay::Settings {
            // The panel is sized against the viewport, like the reference's
            // own min(800px, 100vh - 48px) height.
            let viewport = window.viewport_size();
            Some(self.render_settings(viewport.width.as_f32(), viewport.height.as_f32(), cx))
        } else {
            None
        };
        // The delete confirmation sits over the settings dialog: the reference
        // draws a dialog there rather than deleting on the row control.
        let confirm_delete =
            if self.state.overlay == Overlay::Settings && self.task_delete.is_some() {
                Some(self.render_task_delete(cx))
            } else {
                None
            };
        // The full-access risk gate is reachable from the General pane's row and
        // from the composer chip, so it is hosted here rather than inside either.
        let trash = self.trash_open.then(|| self.render_trash(cx));
        let confirm_permission = if self.permission_confirm.is_some() {
            Some(self.render_permission_confirm(cx))
        } else {
            None
        };
        let confirm_preset = if self.state.pending_preset.is_some() {
            Some(self.render_preset_confirm(cx))
        } else {
            None
        };
        // The provider delete confirmation: the card it guards stays in the
        // list and the reference's own dialog is drawn over the panel.
        let confirm_provider_delete =
            if self.state.overlay == Overlay::Settings && self.state.removing_provider.is_some() {
                Some(self.render_provider_delete(cx))
            } else {
                None
            };
        // The trust confirmation: an installed package's commands are shown
        // and approved here, over the panel that listed them.
        let confirm_trust =
            if self.state.overlay == Overlay::Settings && self.trust_confirm.is_some() {
                Some(self.render_trust_confirm(cx))
            } else {
                None
            };
        // The vault's own delete confirmation, drawn over the same panel.
        let confirm_vault_delete =
            if self.state.overlay == Overlay::Settings && self.vault_confirm_delete.is_some() {
                Some(self.render_vault_delete(cx))
            } else {
                None
            };
        let viewport = window.viewport_size();
        let image_lightbox =
            self.render_image_lightbox(viewport.width.as_f32(), viewport.height.as_f32(), cx);
        div()
            .id("shell-frame")
            .flex()
            .flex_row()
            .size_full()
            .overflow_hidden()
            .relative()
            .on_drop::<gpui_kit::ExternalPaths>(cx.listener(
                |this, paths: &gpui_kit::ExternalPaths, window, cx| {
                    this.drop_files(paths, window, cx);
                },
            ))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                if event.pressed_button.is_none() && this.right.drag.take().is_some() {
                    cx.notify();
                }
                this.drag_sidebar_width(event.position.x.as_f32(), cx);
                this.drag_right_panel_width(event.position.x.as_f32(), cx);
                if event.pressed_button.is_none()
                    && let Some(button) = this.browser_pressed
                {
                    this.browser_release_outside(event.position, button);
                    cx.notify();
                }
                this.browser_drag_outside(event.position);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                    if this.browser_pressed == Some(event.button) {
                        this.browser_release_outside(event.position, event.button);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                    if this.browser_pressed == Some(event.button) {
                        this.browser_release_outside(event.position, event.button);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                    if this.browser_pressed == Some(event.button) {
                        this.browser_release_outside(event.position, event.button);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                    if this.browser_pressed == Some(event.button) {
                        this.browser_release_outside(event.position, event.button);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Right,
                cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                    if this.browser_pressed == Some(event.button) {
                        this.browser_release_outside(event.position, event.button);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Middle,
                cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                    if this.browser_pressed == Some(event.button) {
                        this.browser_release_outside(event.position, event.button);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _event, _window, cx| {
                    if this.jobs_open {
                        this.jobs_open = false;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, event: &MouseDownEvent, window, _cx| {
                    super::window_chrome::strip_pressed(event, window);
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, _cx| {
                let seam = this.sidebar_drag.is_some()
                    || this.right.drag.is_some()
                    || this.chat_drag.is_some();
                if seam {
                    super::window_chrome::disarm_drag();
                } else {
                    super::window_chrome::drag_moved(event, window);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|_this, _event: &MouseUpEvent, _window, _cx| {
                    super::window_chrome::disarm_drag();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|_this, _event: &MouseUpEvent, _window, _cx| {
                    super::window_chrome::disarm_drag();
                }),
            )
            .on_action(
                cx.listener(|this, _: &super::right_panel::BrowserTab, window, cx| {
                    this.open_right_tab(super::right_panel::RightTab::Browser, window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &super::right_panel::FocusLauncher, window, cx| {
                    if this.state.overlay == crate::state::Overlay::Settings {
                        this.settings_search
                            .update(cx, |state, cx| state.focus_handle(cx).focus(window, cx));
                        return;
                    }
                    this.focus_launcher(window, cx);
                }),
            )
            .on_action(
                cx.listener(|this, _: &super::session_menu::RenameSession, window, cx| {
                    if let Some(id) = this.state.active_id.clone() {
                        this.begin_session_rename(&id, window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &super::session_menu::ForkSession, _window, cx| {
                    if let Some(id) = this.state.active_id.clone() {
                        this.fork_session_at(&id, cx);
                    }
                }),
            )
            .on_action(cx.listener(
                |this, _: &super::session_menu::ArchiveSession, _window, cx| {
                    if let Some(id) = this.state.active_id.clone() {
                        this.state.archive_session(&id);
                        cx.notify();
                    }
                },
            ))
            .bg(if cfg!(target_os = "macos") && crate::theme::is_dark() {
                rgba(crate::theme::page() << 8)
            } else {
                rgb(crate::theme::page())
            })
            .text_color(rgb(crate::theme::text()))
            .when(!self.sidebar_folded(), |root| {
                root.child(self.render_sidebar(cx))
            })
            .when(!self.right_panel_owns_the_corner(), |root| {
                root.child(self.render_main_column(cx))
            })
            .when_some(self.render_right_panel(cx), |root, panel| root.child(panel))
            .when_some(self.render_jobs_panel(cx), |root, panel| root.child(panel))
            // The reference draws its DragHandle over the seam at z-index 11,
            // and only while the column is expanded.
            .when(!self.sidebar_folded(), |root| {
                root.child(self.render_sidebar_handle(cx))
            })
            .when_some(overlay, |root, overlay| root.child(overlay))
            .when_some(confirm_delete, |root, confirm| root.child(confirm))
            .when_some(confirm_permission, |root, confirm| root.child(confirm))
            .when_some(confirm_preset, |root, confirm| root.child(confirm))
            .when_some(confirm_provider_delete, |root, confirm| root.child(confirm))
            .when_some(confirm_trust, |root, confirm| root.child(confirm))
            .when_some(confirm_vault_delete, |root, confirm| root.child(confirm))
            .when_some(trash, |root, panel| root.child(panel))
            .when_some(image_lightbox, |root, lightbox| root.child(lightbox))
            .when_some(self.render_quick_input(cx), |root, card| root.child(card))
            .when_some(
                super::window_chrome::buttons(window, cx),
                |root, buttons| root.child(buttons),
            )
            .when_some(frame_clock, |root, (started, clock)| {
                root.child(gpui_kit::canvas(
                    |_, _, _| (),
                    move |_, _, _, _| clock.set(started.elapsed().as_secs_f32() * 1_000.0),
                ))
            })
    }
}

/// Settle a scheduled task's record from its finished run.
/// Mark a task attempt failed with a reason, keeping the record truthful.
fn fail_task_attempt(
    root: &std::path::Path,
    task: &str,
    attempt: &str,
    reason: String,
    now_ms: u64,
) {
    use crate::extension::tasks::{AttemptStatus, FileTasksStore, TaskStatus, TasksStore};
    let Ok(Some(mut record)) = FileTasksStore.load(root, task) else {
        return;
    };
    record.status = TaskStatus::Failed;
    record.updated_ms = now_ms;
    if let Some(attempt) = record
        .attempts
        .iter_mut()
        .find(|candidate| candidate.id == attempt)
    {
        attempt.status = AttemptStatus::Failed;
        attempt.ended_ms = Some(now_ms);
        attempt.error = Some(reason);
    }
    let _ = FileTasksStore.save(root, &record);
}

fn settle_scheduled_record(
    root: &std::path::Path,
    task_id: &str,
    run_id: &str,
    snapshot: &crate::extension::runs::RunSnapshot,
) {
    use crate::extension::runs::RunState;
    use crate::extension::tasks::{
        AttemptStatus, FileTasksStore, TaskStatus, TasksStore, Trigger, Usage,
    };
    let Ok(Some(mut record)) = FileTasksStore.load(root, task_id) else {
        return;
    };
    let status = match snapshot.state {
        RunState::Succeeded => TaskStatus::Succeeded,
        RunState::Failed => TaskStatus::Failed,
        RunState::Cancelled => TaskStatus::Cancelled,
        RunState::Unknown => TaskStatus::Unknown,
        RunState::Queued | RunState::Running => return,
    };
    let now_ms = crate::settings::unix_now().saturating_mul(1_000);
    if let Some(attempt) = record
        .attempts
        .iter_mut()
        .find(|attempt| attempt.run.as_deref() == Some(run_id))
    {
        attempt.status = match status {
            TaskStatus::Succeeded => AttemptStatus::Succeeded,
            TaskStatus::Failed => AttemptStatus::Failed,
            TaskStatus::Cancelled => AttemptStatus::Cancelled,
            TaskStatus::Unknown => AttemptStatus::Unknown,
            _ => attempt.status,
        };
        attempt.ended_ms = Some(now_ms);
        if snapshot.result.is_some() {
            attempt.result = snapshot.result.clone();
        }
        if snapshot.error.is_some() {
            attempt.error = snapshot.error.clone();
        }
        if snapshot.tokens != 0 || snapshot.steps != 0 {
            attempt.usage = Some(Usage {
                tokens: snapshot.tokens,
                steps: snapshot.steps,
                wall_ms: 0,
            });
        }
    }
    record.status = if matches!(record.trigger, Trigger::Every { .. }) {
        TaskStatus::Scheduled
    } else {
        status
    };
    record.updated_ms = now_ms;
    let _ = FileTasksStore.save(root, &record);
}

#[cfg(test)]
mod tests {
    // Named import: a glob would pull in gpui's re-export of the test attribute
    // macro, which shadows the builtin one its own expansion emits.
    use super::selection_drag;
    use super::{ChangesCache, compact_error_text, compact_failure_text};

    /// A delegation's terminal state maps to a task outcome; a live one maps
    /// to nothing so the record stays Running.
    #[test]
    fn a_delegation_outcome_maps_to_a_task_state() {
        use super::Shell;
        use crate::extension::runs::RunState;
        use federation::DelegationState;

        let (state, text, error) = Shell::delegation_outcome(
            DelegationState::Succeeded,
            Some(serde_json::json!({ "text": "answer" })),
            None,
        )
        .expect("a terminal outcome");
        assert!(matches!(state, RunState::Succeeded));
        assert_eq!(text.as_deref(), Some("answer"));
        assert!(error.is_none());

        let (state, _text, error) =
            Shell::delegation_outcome(DelegationState::Rejected, None, Some("no".to_string()))
                .expect("a terminal outcome");
        assert!(matches!(state, RunState::Failed));
        assert_eq!(error.as_deref(), Some("no"));

        assert!(Shell::delegation_outcome(DelegationState::Running, None, None).is_none());
    }

    use crate::i18n::Lang;
    use agent::agent::context::CompactionFailure;

    /// One row sentence per failure class, with the provider's own message and
    /// the shrink gate's two counts carried through. A generic sentence would
    /// make every class look like a useless summary.
    #[test]
    fn compaction_failures_name_the_real_cause() {
        let provider = compact_failure_text(
            Lang::En,
            &CompactionFailure::Provider {
                detail: "HTTP 400: maximum context length exceeded".to_string(),
                over_window: false,
            },
        );
        assert!(provider.contains("summarizer request failed"), "{provider}");
        assert!(
            provider.contains("maximum context length exceeded"),
            "the provider's text survives: {provider}"
        );

        let window = compact_failure_text(
            Lang::En,
            &CompactionFailure::Provider {
                detail: "request too large".to_string(),
                over_window: true,
            },
        );
        assert!(window.contains("model window"), "{window}");
        assert_ne!(window, provider, "an over-window error reads differently");

        let empty = compact_failure_text(Lang::En, &CompactionFailure::EmptySummary);
        assert!(empty.contains("empty summary"), "{empty}");

        let smaller = compact_failure_text(
            Lang::En,
            &CompactionFailure::NotSmaller {
                framed_tokens: 900,
                span_tokens: 800,
            },
        );
        assert!(smaller.contains("900"), "{smaller}");
        assert!(smaller.contains("800"), "{smaller}");
        assert_ne!(smaller, empty);

        // An unclassified error still surfaces its own text rather than
        // falling back to the old generic sentence.
        let other = compact_error_text(
            Lang::En,
            &agent::AgentError::Session("join failed".to_string()),
        );
        assert!(other.contains("join failed"), "{other}");
    }

    /// The rail's turn indices are computed once per session shape, and one
    /// more message is a new shape.
    #[test]
    fn the_turn_indices_are_reused_until_the_session_grows() {
        let mut session = crate::model::Session::new("w", "turns");
        session
            .messages
            .push(crate::model::ChatMessage::user("one"));
        session
            .messages
            .push(crate::model::ChatMessage::assistant());
        session
            .messages
            .push(crate::model::ChatMessage::user("two"));
        let mut cache = super::TurnIndexCache::default();
        let first = cache.get(&session);
        assert_eq!(*first, vec![0, 2]);
        let again = cache.get(&session);
        assert!(
            std::rc::Rc::ptr_eq(&first, &again),
            "the same session shape reuses the vector"
        );
        session
            .messages
            .push(crate::model::ChatMessage::assistant());
        let grown = cache.get(&session);
        assert!(
            !std::rc::Rc::ptr_eq(&first, &grown),
            "a new message recomputes the indices"
        );
        assert_eq!(*grown, vec![0, 2]);
    }

    /// A tool result lands after its call, and sed's diff lives only in that
    /// result; the changed-files cache key must notice the output arriving or
    /// a live turn's card stays empty.
    #[test]
    fn a_sed_result_rebuilds_the_changed_files_card() {
        use crate::model::ToolEvent;

        let mut cache = ChangesCache::default();
        let mut tool = ToolEvent {
            name: "sed".to_string(),
            args: r#"{"path":"a.txt","script":"s/a/b/"}"#.to_string(),
            output: None,
            ms: None,
            at: None,
        };
        assert!(
            cache.get(0, std::slice::from_ref(&tool)).is_empty(),
            "a running sed step has no result to preview"
        );
        tool.output = Some(
            r#"{"path":"a.txt","outcome":"changed","mode":"applied","added":1,"deleted":1,"diff":[{"sign":"-","line":"a"},{"sign":"+","line":"b"}]}"#
                .to_string(),
        );
        assert_eq!(
            cache.get(0, std::slice::from_ref(&tool)).len(),
            1,
            "the result's diff rebuilds the card"
        );
    }

    /// Copy-on-selection copies on a DRAG and not on a click.
    #[test]
    fn a_click_is_not_a_selection_drag() {
        assert!(!selection_drag(0.0, 0.0), "a still press is a click");
        assert!(!selection_drag(1.0, 1.0), "and a wobbling one still is");
        assert!(selection_drag(4.0, 0.0), "travelling sideways is a drag");
        assert!(selection_drag(0.0, 4.0), "and so is travelling down");
        assert!(selection_drag(300.0, 0.0), "a real selection always counts");
    }
}
