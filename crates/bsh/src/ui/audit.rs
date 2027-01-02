//! The Audit tab.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::*;

use super::shell::Shell;
use super::{DivExt, IconName, icon, txt};
use crate::i18n::tr_args;
use crate::runtime::audit_view::{
    self as audit, AuditAllows, AuditCall, AuditCategory, AuditOutcome, AuditPolicy, AuditRefusal,
    AuditTurn, AuditView,
};
use crate::state::Tab;
use crate::theme;

/// The facts the audit page's view model is built from.
#[derive(Debug, Clone, PartialEq)]
struct AuditKey {
    session: String,
    messages: usize,
    /// The newest message's own shape: the only message a live turn changes.
    /// A tool result FILLS an existing call in place, so the byte count and the
    /// recorded clocks are part of the shape, not only the call count.
    last_tools: usize,
    last_bytes: usize,
    last_clocks: usize,
    last_start: Option<u64>,
    last_ms: Option<u64>,
    /// The denial ring's shape, and how many of it blocked a call.
    denials: usize,
    blocking: usize,
    denials_total: u64,
    /// The applied policy, which the page and its export print.
    policy: AuditPolicy,
    /// The MCP namespaces, which decide a tools's category.
    mcp: Vec<String>,
    /// The language the page's own row labels are written in.
    lang: crate::i18n::Lang,
}

/// The audit page's built view model, kept between frames.
#[derive(Default)]
pub(crate) struct AuditCache {
    key: Option<AuditKey>,
    view: std::rc::Rc<AuditView>,
    /// The flat event table's rows, derived from `view` in the same build.
    flat: std::rc::Rc<Vec<FlatEvent>>,
    /// The counts the summary strip prints, built with the model.
    stats: FlatStats,
    /// The filter the table last narrowed the model with, and the row indices
    /// it admitted. An active search or category used to rescan every event on
    /// every repaint; typing one word made the cost follow the history.
    filter: Option<FlatFilterKey>,
    filtered: std::rc::Rc<Vec<usize>>,
    /// The key a background build is running for, so a page never starts the
    /// same build twice and can draw a loading frame while it waits.
    building: Option<AuditKey>,
    /// When a live refresh last ran, so a stream refreshes on a clock rather
    /// than once per event.
    refreshed_at: Option<std::time::Instant>,
}

/// Above this many calls a settled audit page is built on the background
/// executor instead of inside the frame. Small pages are cheaper to build than
/// to schedule; a page this size is what used to stall the UI thread.
const AUDIT_ASYNC_EVENTS: usize = 800;

/// How often a live turn refreshes the audit page. Chat and trajectory update
/// per event; the audit model is a full walk, so it follows on a slower clock
/// instead of being frozen until the turn settles (which is what it did).
#[cfg(not(test))]
const AUDIT_LIVE_EVERY: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(test)]
const AUDIT_LIVE_EVERY: std::time::Duration = std::time::Duration::ZERO;

/// The audit model as it sits on disk beside the session's history pages.
#[derive(serde::Serialize, serde::Deserialize)]
struct AuditDisk {
    fingerprint: String,
    view: AuditView,
    flat: Vec<FlatEvent>,
    stats: FlatStats,
}

/// Read a built page from disk if its fingerprint matches. Free function so
/// the whole read runs on the background executor, never on a frame.
fn read_audit_disk(
    path: &std::path::Path,
    fingerprint: &str,
) -> Option<(AuditView, Vec<FlatEvent>, FlatStats)> {
    let bytes = std::fs::read(path).ok()?;
    let disk: AuditDisk = serde_json::from_slice(&bytes).ok()?;
    if disk.fingerprint != fingerprint {
        return None;
    }
    Some((disk.view, disk.flat, disk.stats))
}

/// The summary strip's four counts, derived once per model build.
#[derive(Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
struct FlatStats {
    total: usize,
    succeeded: usize,
    denied: usize,
    failed: usize,
}

/// The filter state the flat table is narrowed by.
#[derive(Clone)]
struct FlatFilterKey {
    flat: std::rc::Rc<Vec<FlatEvent>>,
    query: String,
    category: Option<AuditCategory>,
    result: usize,
    range: usize,
    /// The clock the 24-hour window is measured against. Minutes, so a repaint
    /// on the same minute reuses the rows while the window still moves.
    minute: u64,
    lang: crate::i18n::Lang,
}

impl FlatFilterKey {
    fn same(&self, other: &Self) -> bool {
        std::rc::Rc::ptr_eq(&self.flat, &other.flat)
            && self.query == other.query
            && self.category == other.category
            && self.result == other.result
            && self.range == other.range
            && self.minute == other.minute
            && self.lang == other.lang
    }
}

/// One flat event the table shows, built from the audit view's turns,
/// calls and refusals. The row is owned so sorting and filtering never touch
/// the view model.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct FlatEvent {
    ordinal: usize,
    turn: usize,
    at: Option<u64>,
    kind: FlatKind,
    actor: String,
    target: String,
    tool: String,
    ok: bool,
    denied: bool,
    rule: Option<String>,
    reason: Option<String>,
    preview: String,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum FlatKind {
    Session,
    Call(AuditCategory),
    Permission,
}

impl FlatKind {
    fn label(self, lang: crate::i18n::Lang) -> String {
        match self {
            FlatKind::Session => crate::i18n::tr(lang, "audit.type.session"),
            FlatKind::Permission => crate::i18n::tr(lang, "audit.type.permission"),
            FlatKind::Call(category) => match category {
                AuditCategory::FileRead | AuditCategory::FileWrite => {
                    crate::i18n::tr(lang, "audit.type.file")
                }
                AuditCategory::Shell => crate::i18n::tr(lang, "audit.type.shell"),
                AuditCategory::Network => crate::i18n::tr(lang, "audit.type.network"),
                AuditCategory::Browser => crate::i18n::tr(lang, "audit.type.browser"),
                AuditCategory::Mcp => crate::i18n::tr(lang, "audit.type.mcp"),
                AuditCategory::Subagent => crate::i18n::tr(lang, "audit.type.agent"),
                AuditCategory::Other => crate::i18n::tr(lang, "audit.type.other"),
            },
        }
    }
}

impl Shell {
    /// The audit view for the active session, built from persisted records.
    fn audit_key(&self, session: &crate::model::Session) -> AuditKey {
        let mcp = self.mcp_namespaces();
        let last = session.messages.last();
        AuditKey {
            session: session.id.clone(),
            messages: session.messages.len(),
            last_tools: last.map_or(0, |message| message.tools.len()),
            last_bytes: last.map_or(0, |message| {
                message
                    .tools
                    .iter()
                    .map(|tool| tool.args.len() + tool.output.as_deref().map_or(0, str::len))
                    .sum()
            }),
            last_clocks: last.map_or(0, |message| {
                message
                    .tools
                    .iter()
                    .map(|tool| usize::from(tool.ms.is_some()) + usize::from(tool.at.is_some()))
                    .sum()
            }),
            last_start: last.and_then(|message| {
                message
                    .timing()
                    .and_then(|timing: &crate::model::MessageTiming| timing.start)
            }),
            last_ms: last.and_then(|message| {
                message
                    .timing()
                    .and_then(|timing: &crate::model::MessageTiming| timing.ms)
            }),
            denials: self
                .state
                .policy_audit
                .as_ref()
                .map_or(0, |audit| audit.denials.len()),
            blocking: self.blocking_denials_count(),
            denials_total: self
                .state
                .policy_audit
                .as_ref()
                .map_or(0, |audit| audit.denials_total),
            policy: self.audit_policy(),
            mcp,
            lang: self.state.lang,
        }
    }

    /// Build the page into `cache` from the session's window and denial ring.
    fn build_audit_into(
        &self,
        cache: &mut AuditCache,
        session: &crate::model::Session,
        key: &AuditKey,
    ) {
        let denials = self.blocking_denials();
        let view = AuditView::build(session, &denials, &key.mcp).with_policy(key.policy.clone());
        let rows = Self::flat_events(&view, key.lang);
        cache.stats = Self::stats_of(&rows);
        cache.flat = std::rc::Rc::new(rows);
        cache.key = Some(key.clone());
        cache.view = std::rc::Rc::new(view);
    }

    /// The summary strip's counts for a row list.
    fn stats_of(rows: &[FlatEvent]) -> FlatStats {
        FlatStats {
            total: rows.len(),
            succeeded: rows.iter().filter(|event| event.ok).count(),
            denied: rows.iter().filter(|event| event.denied).count(),
            failed: rows
                .iter()
                .filter(|event| !event.ok && !event.denied)
                .count(),
        }
    }

    /// The page's view model, built here and now.
    pub(crate) fn audit_view(&self) -> std::rc::Rc<AuditView> {
        let Some(session) = self.state.active_session() else {
            return std::rc::Rc::new(AuditView::default());
        };
        let key = self.audit_key(session);
        // A live stream changes the key on every event; the sync path (tests,
        // export, a jump) also keeps its snapshot until the turn settles.
        let streaming = self.state.is_streaming(&session.id);
        let mut cache = self.audit_cache.borrow_mut();
        if cache.key.as_ref() != Some(&key) && !(streaming && cache.key.is_some()) {
            self.build_audit_into(&mut cache, session, &key);
        }
        cache.view.clone()
    }

    /// The page's view model for a frame.
    pub(crate) fn audit_view_cached(&self, cx: &mut Context<Self>) -> std::rc::Rc<AuditView> {
        let Some(session) = self.state.active_session() else {
            return std::rc::Rc::new(AuditView::default());
        };
        let key = self.audit_key(session);
        {
            let cache = self.audit_cache.borrow();
            if cache.key.as_ref() == Some(&key) || cache.building.is_some() {
                return cache.view.clone();
            }
        }
        let streaming = self.state.is_streaming(&session.id);
        let events: usize = session
            .messages
            .iter()
            .map(|message| message.tools.len())
            .sum();
        if streaming {
            let due = self
                .audit_cache
                .borrow()
                .refreshed_at
                .is_none_or(|at| at.elapsed() >= AUDIT_LIVE_EVERY);
            let stale = {
                let cache = self.audit_cache.borrow();
                cache.key.as_ref() != Some(&key) && cache.building.is_none()
            };
            if due && stale {
                self.spawn_audit_build(session, key, cx, false);
            }
            return self.audit_cache.borrow().view.clone();
        }
        if events <= AUDIT_ASYNC_EVENTS {
            let mut cache = self.audit_cache.borrow_mut();
            if cache.key.as_ref() != Some(&key) {
                self.build_audit_into(&mut cache, session, &key);
            }
            return cache.view.clone();
        }
        self.spawn_audit_build(session, key, cx, true);
        self.audit_cache.borrow().view.clone()
    }

    /// The file the built page is kept in, beside the session's history pages.
    fn audit_cache_path(&self, session: &crate::model::Session) -> std::path::PathBuf {
        crate::history::History::dir_for(&self.state.store.dir_for_id(&session.id), &session.id)
            .join("audit-cache.json")
    }

    /// The identity of a built page: every key field that changes the page.
    fn audit_fingerprint(key: &AuditKey) -> String {
        format!("{key:?}")
    }

    /// Build the page off the UI thread and persist it before installing.
    fn spawn_audit_build(
        &self,
        session: &crate::model::Session,
        key: AuditKey,
        cx: &mut Context<Self>,
        persist: bool,
    ) {
        let denials = self.blocking_denials();
        let snapshot = session.clone();
        let mcp = key.mcp.clone();
        let policy = key.policy.clone();
        let lang = key.lang;
        let build_key = key.clone();
        let path = self.audit_cache_path(session);
        let fingerprint = Self::audit_fingerprint(&key);
        {
            let mut cache = self.audit_cache.borrow_mut();
            cache.building = Some(key);
            cache.refreshed_at = Some(std::time::Instant::now());
        }
        cx.spawn(async move |this, cx| {
            let built = cx
                .background_executor()
                .spawn(async move {
                    if persist && let Some(built) = read_audit_disk(&path, &fingerprint) {
                        return built;
                    }
                    let view = AuditView::build(&snapshot, &denials, &mcp).with_policy(policy);
                    let rows = Shell::flat_events(&view, lang);
                    let stats = Shell::stats_of(&rows);
                    let disk = AuditDisk {
                        fingerprint,
                        view: view.clone(),
                        flat: rows.clone(),
                        stats,
                    };
                    if persist && let Ok(bytes) = serde_json::to_vec(&disk) {
                        if let Some(dir) = path.parent() {
                            let _ = std::fs::create_dir_all(dir);
                        }
                        let _ = std::fs::write(&path, bytes);
                    }
                    (view, rows, stats)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.install_audit(build_key, built);
                cx.notify();
            });
        })
        .detach();
    }

    /// Build the next page before the tab asks for it, at a settled turn.
    pub(crate) fn prewarm_audit(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(session) = self.state.store.session(id) else {
            return;
        };
        let key = self.audit_key(session);
        {
            let cache = self.audit_cache.borrow();
            if cache.key.as_ref() == Some(&key) || cache.building.is_some() {
                return;
            }
        }
        self.spawn_audit_build(session, key, cx, true);
    }
    /// Install a background build if it still describes the session on screen.
    fn install_audit(&mut self, key: AuditKey, built: (AuditView, Vec<FlatEvent>, FlatStats)) {
        let current = self
            .state
            .active_session()
            .map(|session| self.audit_key(session));
        let mut cache = self.audit_cache.borrow_mut();
        if current.as_ref() == Some(&key) {
            cache.view = std::rc::Rc::new(built.0);
            cache.flat = std::rc::Rc::new(built.1);
            cache.stats = built.2;
            cache.key = Some(key.clone());
        }
        if cache.building.as_ref() == Some(&key) {
            cache.building = None;
        }
    }
    /// The flat table's rows, derived with (and cached beside) the view model.
    fn audit_flat(&self) -> std::rc::Rc<Vec<FlatEvent>> {
        self.audit_cache.borrow().flat.clone()
    }

    /// The summary counts, built with the model.
    fn audit_stats(&self) -> FlatStats {
        self.audit_cache.borrow().stats
    }

    /// The summary counts the header prints: the session's persisted counters
    /// when they exist, so showing the totals never walks the log; the cached
    /// model's ring-derived denial count is added on top.
    fn audit_summary_stats(&self) -> FlatStats {
        let Some(session) = self.state.active_session() else {
            return self.audit_stats();
        };
        if session.audit.upto == 0 || self.state.is_streaming(&session.id) {
            return self.audit_stats();
        }
        let model = self.audit_stats();
        FlatStats {
            total: session.audit.turns as usize + session.audit.calls as usize + model.denied,
            succeeded: session.audit.turns as usize + session.audit.ok as usize,
            denied: model.denied,
            failed: session.audit.failed as usize,
        }
    }

    /// The row indices the current search, category, result and range admit.
    fn audit_filtered(&self, all: &std::rc::Rc<Vec<FlatEvent>>) -> std::rc::Rc<Vec<usize>> {
        let key = FlatFilterKey {
            flat: std::rc::Rc::clone(all),
            query: self.audit_query.trim().to_lowercase(),
            category: self.audit_category,
            result: self.audit_result,
            range: self.audit_range,
            minute: if self.audit_range == 1 {
                crate::runtime::clock::now_ms() / 60_000
            } else {
                0
            },
            lang: self.state.lang,
        };
        let mut cache = self.audit_cache.borrow_mut();
        let stale = cache
            .filter
            .as_ref()
            .is_none_or(|current| !current.same(&key));
        if stale {
            #[cfg(test)]
            AUDIT_FILTER_BUILDS.with(|builds| builds.set(builds.get() + 1));
            let query = &key.query;
            let rows: Vec<usize> = all
                .iter()
                .enumerate()
                .filter(|(_, event)| {
                    if let Some(category) = key.category
                        && !matches!(event.kind, FlatKind::Call(call) if call == category)
                    {
                        return false;
                    }
                    match key.result {
                        1 if !event.ok => return false,
                        2 if event.ok => return false,
                        _ => {}
                    }
                    if key.range == 1 {
                        let cutoff = key.minute.saturating_mul(60_000).saturating_sub(86_400_000);
                        if let Some(at) = event.at
                            && at < cutoff
                        {
                            return false;
                        }
                    }
                    if query.is_empty() {
                        return true;
                    }
                    let label = event.kind.label(key.lang).to_lowercase();
                    label.contains(query)
                        || event.actor.to_lowercase().contains(query)
                        || event.target.to_lowercase().contains(query)
                        || event.tool.to_lowercase().contains(query)
                        || event
                            .rule
                            .as_deref()
                            .is_some_and(|rule| rule.to_lowercase().contains(query))
                })
                .map(|(index, _)| index)
                .collect();
            cache.filtered = std::rc::Rc::new(rows);
            cache.filter = Some(key);
        }
        cache.filtered.clone()
    }

    /// The live MCP namespaces, sorted and deduped: the classifier's own input.
    fn mcp_namespaces(&self) -> Vec<String> {
        let mut mcp: Vec<String> = self
            .state
            .mcp
            .tools()
            .map(|tool| tool.namespace.clone())
            .collect();
        mcp.sort();
        mcp.dedup();
        mcp
    }

    /// The denials that blocked a call: the advisory ring is not one of them.
    fn blocking_denials(&self) -> Vec<agent::policy::PolicyAuditEntry> {
        self.state
            .policy_audit
            .as_ref()
            .map(|audit| {
                audit
                    .denials
                    .iter()
                    .filter(|entry| !entry.advisory)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// How many ring entries blocked a call, without cloning the ring.
    fn blocking_denials_count(&self) -> usize {
        self.state.policy_audit.as_ref().map_or(0, |audit| {
            audit.denials.iter().filter(|entry| !entry.advisory).count()
        })
    }

    /// The policy that was applied and the results it counted.
    pub(crate) fn audit_policy(&self) -> AuditPolicy {
        let mut policy = if let Some(view) = self.state.policy_audit.as_ref() {
            AuditPolicy {
                permission: view.permission.clone(),
                preset: view.preset.clone(),
                presets_disabled: view.presets_disabled,
                evaluator: view.evaluator.clone(),
                error: view.error.clone(),
                allows: AuditAllows {
                    total: view.allows.total,
                    reads: view.allows.reads,
                    writes: view.allows.writes,
                    egress: view.allows.egress,
                    spawns: view.allows.spawns,
                    capabilities: view.allows.capabilities,
                },
                denials_total: view.denials_total,
                ..AuditPolicy::default()
            }
        } else if let Some(live) = self.state.policy.as_ref() {
            let allows = live.allows();
            AuditPolicy {
                permission: live.data().permission.clone(),
                evaluator: live.evaluator().to_string(),
                error: live.error().map(ToString::to_string),
                allows: AuditAllows {
                    total: allows.total,
                    reads: allows.reads,
                    writes: allows.writes,
                    egress: allows.egress,
                    spawns: allows.spawns,
                    capabilities: allows.capabilities,
                },
                denials_total: live.denials_total(),
                ..AuditPolicy::default()
            }
        } else {
            AuditPolicy::default()
        };
        if let Some(live) = self.state.policy.as_ref() {
            let data = live.data();
            policy.preset = data.preset.clone();
            policy.presets_disabled = data.presets_disabled;
            policy.read_scope = data.preset_read_roots.len();
            policy.write_scope = data.preset_write_roots.len();
            policy.deny_roots = data.preset_deny_roots.len();
            policy.egress_allowlist = data.egress_allowlist.len();
            policy.egress_restricted = data.preset_egress_restricted || !data.egress_unrestricted;
        }
        policy
    }

    /// Jump to the turn in Chat, reusing the rail's own scroll machinery.
    pub(crate) fn jump_to_audit_turn(&mut self, index: usize, cx: &mut Context<Self>) {
        let view = self.audit_view();
        let Some(turn) = view.turns.iter().find(|turn| turn.index == index) else {
            return;
        };
        let turns = self.turn_indices();
        if turns.is_empty() {
            return;
        }
        let ordinal = turns
            .iter()
            .position(|message| *message >= turn.message)
            .unwrap_or(turns.len() - 1);
        let newest = ordinal == turns.len() - 1;
        self.state.tab = Tab::Chat;
        self.state.mark_active_session_viewed();
        if newest {
            // The tail is re-engaged, and the render pass brings the newest
            // turn into view from wherever the reader was.
            self.jump_to_turn(1 + turns[ordinal], true);
        } else {
            self.following_tail = false;
            // One mounted Chat frame first, then the request: see
            // Shell::audit_jump_to.
            self.audit_jump_to = Some((1 + turns[ordinal], 1));
        }
        cx.notify();
    }

    /// Open or close one turn's calls.
    pub(crate) fn toggle_audit_turn(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.audit_turn_open.remove(&index) {
            self.audit_turn_open.insert(index);
        }
        cx.notify();
    }

    /// Open or close one call's preview.
    pub(crate) fn toggle_audit_call(&mut self, turn: usize, call: usize, cx: &mut Context<Self>) {
        let key = (turn, call);
        if !self.audit_open.remove(&key) {
            self.audit_open.insert(key);
        }
        cx.notify();
    }

    /// Show or hide one call's full stored text.
    pub(crate) fn toggle_audit_full(&mut self, turn: usize, call: usize, cx: &mut Context<Self>) {
        let key = (turn, call);
        if !self.audit_full.remove(&key) {
            self.audit_full.insert(key);
        }
        cx.notify();
    }

    /// Export the audit as Markdown plus JSON through the platform save dialog.
    pub(crate) fn export_audit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A copy, not the shared cache: the export runs on the background
        // executor, which wants an owned, Send value.
        let view = (*self.audit_view()).clone();
        if view.totals.calls == 0 && view.totals.refusals == 0 {
            let notice = self.state.lang.tr("audit.exportEmpty");
            self.state.notice(notice);
            cx.notify();
            return;
        }
        let dir = self
            .state
            .workspace_root()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        let target = cx.prompt_for_new_path(&dir, Some("audit.md"));
        let lang = self.state.lang;
        let compositions = self
            .state
            .settings
            .compositions_path()
            .map(|path| crate::compositions::load(&path, 50))
            .unwrap_or_default();
        // The federation records are the same kind of diagnostic: the last 50
        // decisions, so an export explains a cross-node call without the peer.
        let federation = self
            .state
            .settings
            .federation_audit_path()
            .map(|path| crate::federation_audit::load(&path, 50))
            .unwrap_or_default();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = target.await else {
                return;
            };
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::export::write_audit(&view, lang, &path, &compositions, &federation)
                })
                .await;
            let _ = this.update_in(cx, |this, _window, cx| {
                let text = match result {
                    Ok((markdown, json)) => tr_args(
                        this.state.lang,
                        "audit.exported",
                        &[
                            ("path", markdown.display().to_string()),
                            ("json", json.display().to_string()),
                        ],
                    ),
                    Err(_) => this.state.lang.tr("audit.exportFailed"),
                };
                this.state.notice(text);
                cx.notify();
            });
        })
        .detach();
    }

    /// The filter toolbar: the reference-style measure toggles, search, export.
    /// Padding inside one audit card.
    const CARD_PAD: f32 = 12.0;
    /// A card's corner radius, matching the rest of the shell's surfaces.
    const CARD_RADIUS: f32 = 12.0;
    /// The minimum width one summary cell needs before the row wraps.
    const STAT_CELL_MIN_W: f32 = 96.0;
    /// The height of a summary cell's value line.
    const STAT_VALUE_H: f32 = 22.0;
    /// The turn row's own height: exact, which is what lets the window place a
    /// row it does not build.
    pub(crate) const TURN_ROW_H: f32 = 38.0;
    /// The flat table's row height: exact for the same reason. The row draws its
    /// separator inside this box, so the measurement is the constant.
    pub(crate) const FLAT_ROW_H: f32 = 46.0;

    /// Rows a page control jumps in the event table. The table stays windowed;
    /// a page is a jump of this many rows, not a different render mode.
    const AUDIT_PAGE_ROWS: usize = 20;
    /// The width the flat table's own columns need before its detail card
    /// stops being parked beside it.
    const AUDIT_TABLE_MIN_W: f32 = 430.0;
    /// The measure bar's full width.
    const MEASURE_W: f32 = 96.0;
    /// The measure bar's thickness.
    const MEASURE_H: f32 = 5.0;

    /// The additive content-font delta the Audit tab follows, so its text grows
    /// and shrinks with the General content font size.
    fn audit_delta(&self) -> f32 {
        theme::delta_at(self.state.draft().global.general.content_font_size)
    }

    /// The rendered height of one turn row at the current content font size.
    fn audit_turn_row_h(&self) -> f32 {
        Self::TURN_ROW_H + self.audit_delta() * 2.0
    }

    /// The rendered height of one flat table row at the current font size.
    fn audit_flat_row_h(&self) -> f32 {
        Self::FLAT_ROW_H + self.audit_delta() * 2.0
    }
    /// The flat event list the table filters: one row per turn opening, tool
    /// call and policy refusal, newest first.
    fn flat_events(view: &AuditView, lang: crate::i18n::Lang) -> Vec<FlatEvent> {
        let mut rows = Vec::new();
        for turn in &view.turns {
            rows.push(FlatEvent {
                ordinal: rows.len(),
                turn: turn.index,
                at: turn.started_at,
                kind: FlatKind::Session,
                actor: lang.tr("audit.actorUser"),
                target: format!("Session #{}", turn.index),
                tool: String::new(),
                ok: true,
                denied: false,
                rule: None,
                reason: None,
                preview: String::new(),
            });
            for call in &turn.calls {
                rows.push(FlatEvent {
                    ordinal: rows.len(),
                    turn: turn.index,
                    at: call.at.or(turn.started_at),
                    kind: FlatKind::Call(call.category),
                    actor: lang.tr("audit.actorAgent"),
                    target: call.target.clone(),
                    tool: call.tool.clone(),
                    ok: matches!(call.outcome, AuditOutcome::Ok),
                    denied: false,
                    rule: None,
                    reason: None,
                    preview: call.preview.clone(),
                });
            }
            for refusal in &turn.refusals {
                rows.push(FlatEvent {
                    ordinal: rows.len(),
                    turn: turn.index,
                    at: Some(refusal.at_ms),
                    kind: FlatKind::Permission,
                    actor: lang.tr("audit.actorPolicy"),
                    target: refusal.target.clone(),
                    tool: refusal.tool.clone(),
                    ok: false,
                    denied: true,
                    rule: refusal.rule.clone(),
                    reason: refusal.reason.clone(),
                    preview: String::new(),
                });
            }
        }
        rows.sort_by_key(|row| std::cmp::Reverse(row.at));
        rows
    }

    /// The audit overview: statistics, filters, the flat event table and the
    /// selected event's inline inspector.
    fn render_audit_table(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let delta = self.audit_delta();
        let Some(_session) = self.state.active_session() else {
            return div()
                .debug_selector(|| "audit".to_string())
                .id("audit")
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(txt(lang.tr("empty.none"), 12.0 + delta, theme::muted()))
                .into_any_element();
        };
        let view = self.audit_view_cached(cx);
        // The rows are the cached model's: filtering borrows them, so a repaint
        // of an unchanged page copies no event, no target and no preview.
        let all = self.audit_flat();
        let stats = self.audit_summary_stats();
        let total = stats.total;
        let succeeded = stats.succeeded;
        let denied = stats.denied;
        let failed = stats.failed;
        let security = denied;
        let filtered = self.audit_filtered(&all);
        let selected = self.audit_event.filter(|index| *index < filtered.len());

        let pane_w = self.conversation_w.as_f32();
        let measured = pane_w > 0.0;
        let parked_w = crate::theme::pane_side(pane_w, 380.0, 0.40, 260.0);
        let detail_floats = measured && pane_w - 36.0 - parked_w < Self::AUDIT_TABLE_MIN_W;
        // A floating card answers to the pane, not to the design width: the
        // body's rect less its padding, capped at the parked 380.
        let detail_w = if detail_floats {
            (pane_w - 36.0).clamp(0.0, 380.0)
        } else {
            parked_w
        };

        let control = |id: &'static str, label: String, active: bool| -> Button {
            Button::new(id)
                .ghost()
                .h(px(34.0 + delta * 1.2))
                .px(px(12.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(rgb(if active {
                    theme::accent()
                } else {
                    theme::border_soft()
                }))
                .bg(rgb(theme::page()))
                .child(txt(label, 11.5 + delta, theme::text()))
                .child(icon(IconName::ChevronDown, 11.0, theme::faint()))
        };

        let type_label = match self.audit_category {
            Some(category) => FlatKind::Call(category).label(lang),
            None => lang.tr("audit.allEvents"),
        };
        let categories = [
            None,
            Some(AuditCategory::FileRead),
            Some(AuditCategory::FileWrite),
            Some(AuditCategory::Shell),
            Some(AuditCategory::Network),
            Some(AuditCategory::Browser),
            Some(AuditCategory::Mcp),
            Some(AuditCategory::Subagent),
            Some(AuditCategory::Other),
        ];
        let current_category = self.audit_category;
        let menu_shell = cx.entity();
        let type_control = control("audit-filter-type", type_label, false)
            .dropdown_menu_with_anchor(Anchor::BottomLeft, {
                let shell = menu_shell.clone();
                move |menu, _, _| {
                    let mut menu = menu;
                    for category in categories {
                        let pick = shell.clone();
                        let label = match category {
                            Some(category) => FlatKind::Call(category).label(lang),
                            None => lang.tr("audit.allEvents"),
                        };
                        menu = menu.item(
                            PopupMenuItem::new(label)
                                .checked(category == current_category)
                                .on_click(move |_, _window, cx| {
                                    pick.update(cx, |this, cx| {
                                        this.audit_category = category;
                                        this.audit_event = None;
                                        this.audit_page = 0;
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    menu
                }
            });
        let result_label = match self.audit_result {
            1 => lang.tr("audit.success"),
            2 => lang.tr("audit.deniedFailed"),
            _ => lang.tr("audit.allResults"),
        };
        let current_result = self.audit_result;
        let result_control = control("audit-filter-result", result_label, false)
            .dropdown_menu_with_anchor(Anchor::BottomLeft, {
                let shell = menu_shell.clone();
                move |menu, _, _| {
                    let mut menu = menu;
                    for (value, key) in [
                        (0, "audit.allResults"),
                        (1, "audit.success"),
                        (2, "audit.deniedFailed"),
                    ] {
                        let pick = shell.clone();
                        menu = menu.item(
                            PopupMenuItem::new(lang.tr(key))
                                .checked(value == current_result)
                                .on_click(move |_, _window, cx| {
                                    pick.update(cx, |this, cx| {
                                        this.audit_result = value;
                                        this.audit_event = None;
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    menu
                }
            });
        let range_label = if self.audit_range == 1 {
            lang.tr("audit.last24h")
        } else {
            lang.tr("audit.allTime")
        };
        let current_range = self.audit_range;
        let range_control = control("audit-filter-range", range_label, self.audit_range == 1)
            .dropdown_menu_with_anchor(Anchor::BottomLeft, {
                let shell = menu_shell;
                move |menu, _, _| {
                    let mut menu = menu;
                    for (value, key) in [(0, "audit.allTime"), (1, "audit.last24h")] {
                        let pick = shell.clone();
                        menu = menu.item(
                            PopupMenuItem::new(lang.tr(key))
                                .checked(value == current_range)
                                .on_click(move |_, _window, cx| {
                                    pick.update(cx, |this, cx| {
                                        this.audit_range = value;
                                        this.audit_event = None;
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    menu
                }
            });

        let stat = |label: String, value: String, color: u32| {
            div()
                .flex_1()
                .min_w_0()
                .p(px(14.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(rgb(theme::border_soft()))
                .bg(rgb(theme::page()))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(txt(label, 11.0 + delta, theme::muted()))
                .child(txt(value, 24.0 + delta, color).font_weight(FontWeight::SEMIBOLD))
        };
        let integrity = if view.policy.error.is_some() {
            lang.tr("audit.degraded")
        } else {
            lang.tr("audit.normal")
        };
        let stats = div()
            .flex()
            .flex_row()
            .gap(px(12.0))
            .child(stat(
                lang.tr("audit.totalEvents"),
                total.to_string(),
                theme::text(),
            ))
            .child(stat(
                lang.tr("audit.success"),
                succeeded.to_string(),
                theme::success(),
            ))
            .child(stat(
                lang.tr("audit.deniedFailed"),
                (denied + failed).to_string(),
                theme::warn(),
            ))
            .child(stat(
                lang.tr("audit.securityEvents"),
                security.to_string(),
                theme::error(),
            ))
            .child(stat(
                lang.tr("audit.integrity"),
                integrity,
                if view.policy.error.is_some() {
                    theme::error()
                } else {
                    theme::success()
                },
            ));

        let view_h = f32::from(self.audit_scroll.bounds().size.height);
        let view_h = if view_h > 0.0 {
            view_h
        } else {
            AUDIT_FIRST_VIEWPORT
        };
        let view_top = -f32::from(self.audit_scroll.offset().y);
        let mut table_rows: Vec<AnyElement> = Vec::new();
        if filtered.is_empty() {
            let building = self.audit_cache.borrow().building.is_some();
            table_rows.push(
                div()
                    .h(px(120.0 + delta * 4.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(txt(
                        lang.tr(if building {
                            "audit.building"
                        } else {
                            "audit.empty"
                        }),
                        11.5 + delta,
                        theme::muted(),
                    ))
                    .into_any_element(),
            );
        } else {
            let row_h = self.audit_flat_row_h();
            let (first, end, leading, trailing) =
                audit_band_from(filtered.len(), row_h, 0.0, view_top, view_h);
            if leading > 0.0 {
                table_rows.push(audit_spacer(leading));
            }
            for (index, row) in filtered.iter().enumerate().take(end).skip(first) {
                let event = &all[*row];
                table_rows.push(self.audit_flat_row(index, event, lang, cx));
            }
            if trailing > 0.0 {
                table_rows.push(audit_spacer(trailing));
            }
        }

        let table = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .border_1()
            .border_color(rgb(theme::border_soft()))
            .rounded(px(12.0))
            .bg(rgb(theme::page()))
            .child(
                div()
                    .h(px(38.0 + delta * 1.2))
                    .px(px(14.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .border_b_1()
                    .border_color(rgb(theme::border_soft()))
                    .child(txt(lang.tr("audit.eventsTitle"), 12.0 + delta, theme::text()).flex_1())
                    .child(txt(
                        crate::i18n::tr_args(
                            lang,
                            "audit.records",
                            &[("count", filtered.len().to_string())],
                        ),
                        10.5 + delta,
                        theme::faint(),
                    )),
            )
            .child(
                div()
                    .h(px(30.0 + delta * 1.2))
                    .px(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .border_b_1()
                    .border_color(rgb(theme::border_soft()))
                    .child(
                        txt(lang.tr("audit.time"), 10.0 + delta, theme::faint())
                            .w(px(audit_text_w(86.0, delta)))
                            .flex_none(),
                    )
                    .child(
                        txt(lang.tr("audit.eventType"), 10.0 + delta, theme::faint())
                            .w(px(audit_text_w(132.0, delta)))
                            .flex_none(),
                    )
                    .child(
                        txt(lang.tr("audit.actor"), 10.0 + delta, theme::faint())
                            .w(px(audit_text_w(104.0, delta)))
                            .flex_none(),
                    )
                    .child(txt(lang.tr("audit.resource"), 10.0 + delta, theme::faint()).flex_1())
                    .child(
                        txt(lang.tr("audit.result"), 10.0 + delta, theme::faint())
                            .w(px(audit_text_w(76.0, delta)))
                            .flex_none(),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| "audit-list".to_string())
                    .id("audit-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.audit_scroll)
                    .flex()
                    .flex_col()
                    .children(table_rows),
            )
            .child({
                let older = self
                    .state
                    .active_session()
                    .and_then(|session| session.paged_from)
                    .is_some_and(|floor| floor > 0);
                let rows = filtered.len();
                let pages = rows.div_ceil(Self::AUDIT_PAGE_ROWS).max(1);
                let row_h = self.audit_flat_row_h();
                let stride = Self::AUDIT_PAGE_ROWS as f32 * row_h;
                let view = f32::from(self.audit_scroll.bounds().size.height);
                let current = ((-f32::from(self.audit_scroll.offset().y)) / stride)
                    .round()
                    .max(0.0) as usize;
                let current = current.min(pages - 1);
                let target =
                    |page: usize| (page as f32 * stride).min((rows as f32 * row_h - view).max(0.0));
                let button = |id: &'static str, label: String, page: usize| {
                    let to = target(page);
                    let selector = id.to_string();
                    div()
                        .id(SharedString::from(id))
                        .debug_selector(move || selector.clone())
                        .h(px(22.0 + delta * 1.2))
                        .px(px(6.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(theme::hover())))
                        .child(txt(label, 10.5 + delta, theme::muted()))
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.audit_scroll.set_offset(point(px(0.0), px(-to)));
                            cx.notify();
                        }))
                };
                let mut footer = div()
                    .h(px(32.0 + delta * 1.2))
                    .px(px(14.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .border_t_1()
                    .border_color(rgb(theme::border_soft()));
                if pages > 1 {
                    footer = footer
                        .child(button("audit-first", lang.tr("paging.first"), 0))
                        .child(button(
                            "audit-prev",
                            lang.tr("paging.prev"),
                            current.saturating_sub(1),
                        ))
                        .child(txt(
                            format!("{}/{}", current + 1, pages),
                            10.5 + delta,
                            theme::faint(),
                        ))
                        .child(button(
                            "audit-next",
                            lang.tr("paging.next"),
                            (current + 1).min(pages - 1),
                        ))
                        .child(button("audit-last", lang.tr("paging.last"), pages - 1));
                }
                footer
                    .child(txt(lang.tr("audit.partialNote"), 10.0 + delta, theme::faint()).flex_1())
                    .when(older, |row| {
                        row.child(
                            div()
                                .id("audit-older")
                                .cursor_pointer()
                                .child(txt(
                                    lang.tr("audit.loadOlder"),
                                    10.0 + delta,
                                    theme::accent(),
                                ))
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.request_older_page(cx);
                                })),
                        )
                    })
            });

        let inspector = if let Some(index) = selected {
            let event = &all[filtered[index]];
            let ink = if event.denied {
                theme::error()
            } else if event.ok {
                theme::success()
            } else {
                theme::warn()
            };
            let status = if event.denied {
                lang.tr("audit.denied")
            } else if event.ok {
                lang.tr("audit.success")
            } else {
                lang.tr("audit.outcome.failed")
            };
            let field = |label: String, value: String, color: u32, mono: bool| {
                let value = txt(value, 11.5 + delta, color);
                let value = if mono {
                    value.font_family("monospace")
                } else {
                    value
                };
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(txt(label, 9.5 + delta, theme::faint()))
                    .child(value)
            };
            let at = event
                .at
                // `0` is an absent instant, not 1970: the row keeps its dash.
                .filter(|at| *at > 0)
                .map(|at| {
                    format!(
                        "{}:{:02}",
                        crate::state::local_stamp(at / 1000),
                        (at / 1000) % 60
                    )
                })
                .unwrap_or_else(|| "\u{2014}".to_string());
            let authorization = if event.denied {
                match (event.rule.as_deref(), event.reason.as_deref()) {
                    (Some(rule), _) => format!(
                        "{} · {} {rule}",
                        lang.tr("audit.denied"),
                        lang.tr("audit.policyRule")
                    ),
                    (None, Some(reason)) => {
                        format!("{} · {reason}", lang.tr("audit.denied"))
                    }
                    (None, None) => lang.tr("audit.denied"),
                }
            } else if event.ok {
                lang.tr("audit.granted")
            } else {
                lang.tr("audit.outcome.failed")
            };
            let turn = event.turn;
            div()
                .debug_selector(|| "audit-detail".to_string())
                .w(px(detail_w))
                .min_w_0()
                .flex_none()
                .h_full()
                .ml(px(14.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(rgb(theme::border_soft()))
                .bg(rgb(theme::page()))
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(42.0 + delta * 1.2))
                        .px(px(14.0))
                        .flex()
                        .items_center()
                        .border_b_1()
                        .border_color(rgb(theme::border_soft()))
                        .child(
                            txt(lang.tr("audit.detailTitle"), 12.0 + delta, theme::text()).flex_1(),
                        )
                        .child(
                            div()
                                .id("audit-detail-close")
                                .debug_selector(|| "audit-detail-close".to_string())
                                .w(px(24.0))
                                .h(px(24.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::hover())))
                                .child(icon(IconName::Close, 12.0, theme::muted()))
                                .on_click(cx.listener(|this, _event, _window, cx| {
                                    this.audit_event = None;
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .m(px(12.0))
                        .p(px(12.0))
                        .rounded(px(10.0))
                        .bg(rgb(theme::soft(theme::accent())))
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().w(px(7.0)).h(px(7.0)).rounded_full().bg(rgb(ink)))
                        .child(
                            txt(
                                format!("{} · {status}", event.kind.label(lang)),
                                12.0 + delta,
                                theme::text(),
                            )
                            .font_weight(FontWeight::MEDIUM),
                        ),
                )
                .child(
                    div()
                        .id("audit-detail-body")
                        .px(px(14.0))
                        .pb(px(12.0))
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .child(field(
                            lang.tr("audit.eventId"),
                            format!("evt_{:04}{:03}", event.turn, event.ordinal),
                            theme::text(),
                            true,
                        ))
                        .child(field(
                            lang.tr("audit.actorLabel"),
                            event.actor.clone(),
                            theme::text(),
                            false,
                        ))
                        .child(field(
                            lang.tr("audit.capability"),
                            if event.tool.is_empty() {
                                event.kind.label(lang)
                            } else {
                                event.tool.clone()
                            },
                            theme::text(),
                            true,
                        ))
                        .child(field(
                            lang.tr("audit.authorization"),
                            authorization,
                            ink,
                            false,
                        ))
                        .child(field(
                            lang.tr("audit.resourceLabel"),
                            event.target.clone(),
                            theme::text(),
                            true,
                        ))
                        .child(field(lang.tr("audit.timestamp"), at, theme::muted(), false))
                        .when(!event.preview.is_empty(), |column| {
                            column.child(field(
                                lang.tr("audit.preview"),
                                event.preview.clone(),
                                theme::muted(),
                                false,
                            ))
                        })
                        .child(
                            div()
                                .pt(px(10.0))
                                .border_t_1()
                                .border_color(rgb(theme::border_soft()))
                                .flex()
                                .flex_col()
                                .gap(px(8.0))
                                .child(txt(lang.tr("audit.related"), 10.0 + delta, theme::faint()))
                                .child(
                                    div()
                                        .id("audit-view-trajectory")
                                        .debug_selector(|| "audit-view-trajectory".to_string())
                                        .h(px(34.0 + delta * 1.2))
                                        .px(px(10.0))
                                        .rounded(px(8.0))
                                        .bg(rgb(theme::new_session_fill()))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(theme::hover())))
                                        .child(txt(
                                            format!("{} #{turn}", lang.tr("traj.run")),
                                            11.0 + delta,
                                            theme::text(),
                                        ))
                                        .child(div().flex_1())
                                        .child(txt(
                                            lang.tr("audit.viewTrajectory"),
                                            10.5 + delta,
                                            theme::accent(),
                                        ))
                                        .on_click(cx.listener(move |this, _event, _window, cx| {
                                            this.state.tab = Tab::Trajectory;
                                            this.traj_runs = true;
                                            this.traj_run = Some(turn);
                                            this.traj_select = None;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .debug_selector(|| "audit-detail".to_string())
                .w(px(detail_w))
                .min_w_0()
                .flex_none()
                .h_full()
                .ml(px(14.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(rgb(theme::border_soft()))
                .bg(rgb(theme::page()))
                .p(px(14.0))
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(txt(
                    lang.tr("audit.detailTitle"),
                    12.0 + delta,
                    theme::text(),
                ))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(txt(
                            lang.tr("audit.selectEvent"),
                            11.0 + delta,
                            theme::muted(),
                        )),
                )
                .into_any_element()
        };

        div()
            .debug_selector(|| "audit".to_string())
            .id("audit")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(
                div()
                    .px(px(18.0))
                    .pt(px(14.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(txt(lang.tr("audit.overview"), 11.0 + delta, theme::faint()))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .child(type_control)
                            .child(result_control)
                            .child(range_control)
                            .child(
                                div()
                                    .h(px(34.0 + delta * 1.2))
                                    .flex_1()
                                    .min_w(px(140.0))
                                    .max_w(px(340.0))
                                    .px(px(10.0))
                                    .rounded(px(10.0))
                                    .border_1()
                                    .border_color(rgb(theme::border_soft()))
                                    .bg(rgb(theme::page()))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(icon(IconName::Search, 11.0, theme::faint()))
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Input::new(&self.audit_search).appearance(false),
                                        ),
                                    ),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id("audit-export")
                                    .debug_selector(|| "audit-export".to_string())
                                    .h(px(34.0 + delta * 1.2))
                                    .px(px(12.0))
                                    .rounded(px(10.0))
                                    .border_1()
                                    .border_color(rgb(theme::border_soft()))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(theme::hover())))
                                    .child(txt(
                                        lang.tr("audit.export"),
                                        11.0 + delta,
                                        theme::muted(),
                                    ))
                                    .child(icon(IconName::ExternalLink, 11.0, theme::muted()))
                                    .on_click(cx.listener(|this, _event, window, cx| {
                                        this.export_audit(window, cx);
                                    })),
                            )
                            .child(
                                div()
                                    .id("audit-refresh")
                                    .debug_selector(|| "audit-refresh".to_string())
                                    .h(px(34.0 + delta * 1.2))
                                    .px(px(12.0))
                                    .rounded(px(10.0))
                                    .border_1()
                                    .border_color(rgb(theme::border_soft()))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(theme::hover())))
                                    .child(txt(
                                        lang.tr("audit.refresh"),
                                        11.0 + delta,
                                        theme::muted(),
                                    ))
                                    .child(icon(IconName::RefreshCw, 11.0, theme::muted()))
                                    .on_click(cx.listener(|this, _event, _window, cx| {
                                        this.audit_cache.borrow_mut().key = None;
                                        this.audit_event = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(stats),
            )
            .child({
                let body = div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .p(px(18.0))
                    .relative()
                    .flex()
                    .child(table);
                if !detail_floats {
                    body.child(inspector)
                } else if selected.is_some() {
                    body.child(
                        div()
                            .debug_selector(|| "audit-detail-float".to_string())
                            .occlude()
                            .absolute()
                            .top(px(18.0))
                            .bottom(px(18.0))
                            .right(px(18.0))
                            .w(px(detail_w))
                            .shadow_lg()
                            .child(inspector),
                    )
                } else {
                    body
                }
            })
            .into_any_element()
    }

    /// One row of the flat event table.
    fn audit_flat_row(
        &self,
        index: usize,
        event: &FlatEvent,
        lang: crate::i18n::Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        #[cfg(test)]
        AUDIT_FLAT_ROWS_BUILT.with(|built| built.set(built.get() + 1));
        let active = self.audit_event == Some(index);
        let delta = self.audit_delta();
        let ink = if event.denied {
            theme::error()
        } else if event.ok {
            theme::success()
        } else {
            theme::warn()
        };
        let status = if event.denied {
            lang.tr("audit.denied")
        } else if event.ok {
            lang.tr("audit.success")
        } else {
            lang.tr("audit.outcome.failed")
        };
        let time = event
            .at
            // Same rule as the detail pane: no instant, no clock, no date.
            .filter(|at| *at > 0)
            .map(|at| {
                format!(
                    "{}:{:02}",
                    crate::state::clock_at(at / 1000, lang),
                    (at / 1000) % 60
                )
            })
            .unwrap_or_else(|| "\u{2014}".to_string());
        div()
            .id(SharedString::from(format!("audit-event-{index}")))
            .debug_selector(move || format!("audit-event-{index}"))
            .relative()
            .h(px(self.audit_flat_row_h()))
            .flex_none()
            .px(px(12.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .when(active, |row| row.bg(rgb(theme::soft(theme::accent()))))
            .when(!active, |row| row.hover(|s| s.bg(rgb(theme::hover()))))
            .cursor_pointer()
            .child(
                div()
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .h(px(1.0))
                    .bg(rgb(theme::border_soft())),
            )
            .child(
                txt(time, 11.0 + delta, theme::faint())
                    .w(px(audit_text_w(86.0, delta)))
                    .flex_none(),
            )
            .child(
                txt(event.kind.label(lang), 11.5 + delta, theme::text())
                    .w(px(audit_text_w(132.0, delta)))
                    .flex_none()
                    .truncate(),
            )
            .child(
                txt(event.actor.clone(), 11.5 + delta, theme::muted())
                    .w(px(audit_text_w(104.0, delta)))
                    .flex_none()
                    .truncate(),
            )
            .child(
                txt(
                    if event.target.is_empty() {
                        event.tool.clone()
                    } else {
                        event.target.clone()
                    },
                    11.5 + delta,
                    theme::text(),
                )
                .flex_1()
                .min_w_0()
                .truncate(),
            )
            .child(
                div()
                    .w(px(audit_text_w(76.0, delta)))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child(
                        div()
                            .h(px(20.0 + delta * 1.2))
                            .px(px(8.0))
                            .rounded(px(999.0))
                            .bg(rgb(theme::soft(ink)))
                            .flex()
                            .items_center()
                            .child(txt(status, 10.0 + delta, ink).whitespace_nowrap()),
                    ),
            )
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.audit_event = Some(index);
                cx.notify();
            }))
            .into_any_element()
    }

    fn audit_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let delta = self.audit_delta();
        let modes = [
            self.state.lang.tr("traj.duration"),
            self.state.lang.tr("traj.turns"),
            self.state.lang.tr("traj.calls"),
        ];
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .min_h(px(38.0 + delta * 1.2))
            .py(px(6.0))
            .px(px(10.0))
            .gap(px(8.0))
            .flex_none()
            .border_b_1()
            .border_color(rgb(theme::border_soft()))
            .bg(rgb(theme::page()))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .children(modes.into_iter().enumerate().map(|(index, label)| {
                        let on = self.audit_mode == index;
                        let other = label.clone();
                        div()
                            .debug_selector(|| format!("audit-mode-{index}"))
                            .id(SharedString::from(format!("audit-mode-{index}")))
                            .h(px(24.0 + delta * 1.2))
                            .px(px(9.0))
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .rounded(px(8.0))
                            .when(on, |cell| {
                                cell.bg(rgb(theme::soft(theme::accent()))).child(txt(
                                    label,
                                    12.0 + delta,
                                    theme::accent(),
                                ))
                            })
                            .when(!on, |cell| {
                                cell.child(txt(other, 12.0 + delta, theme::faint()))
                            })
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.audit_mode = index;
                                cx.notify();
                            }))
                    })),
            )
            .child(
                div()
                    .id("audit-categories")
                    .flex_1()
                    .min_w_0()
                    .overflow_x_scroll()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .children(
                        [
                            (None, "audit.category.all"),
                            (Some(AuditCategory::FileRead), "audit.category.fileRead"),
                            (Some(AuditCategory::FileWrite), "audit.category.fileWrite"),
                            (Some(AuditCategory::Shell), "audit.category.shell"),
                            (Some(AuditCategory::Network), "audit.category.network"),
                            (Some(AuditCategory::Browser), "audit.category.browser"),
                            (Some(AuditCategory::Mcp), "audit.category.mcp"),
                            (Some(AuditCategory::Subagent), "audit.category.subagent"),
                            (Some(AuditCategory::Other), "audit.category.other"),
                        ]
                        .into_iter()
                        .map(|(category, key)| {
                            let label = self.state.lang.tr(key);
                            let on = self.audit_category == category;
                            div()
                                .id(SharedString::from(format!("audit-category-{}", key)))
                                .flex_none()
                                .h(px(22.0 + delta * 1.2))
                                .px(px(7.0))
                                .flex()
                                .items_center()
                                .cursor_pointer()
                                .rounded(px(999.0))
                                .when(on, |cell| {
                                    cell.bg(rgb(theme::soft(theme::accent()))).child(txt(
                                        label.clone(),
                                        10.0 + delta,
                                        theme::accent(),
                                    ))
                                })
                                .when(!on, |cell| {
                                    cell.child(txt(label.clone(), 10.0 + delta, theme::faint()))
                                })
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.audit_category = category;
                                    this.audit_page = 0;
                                    this.audit_scroll.set_offset(gpui_kit::point(
                                        gpui_kit::px(0.0),
                                        gpui_kit::px(0.0),
                                    ));
                                    cx.notify();
                                }))
                        }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .px(px(8.0))
                    .h(px(26.0 + delta * 1.2))
                    .w(px(180.0))
                    .min_w(px(140.0))
                    .flex_none()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(theme::border()))
                    .bg(rgb(theme::page()))
                    .child(icon(IconName::Search, 11.0, theme::faint()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.audit_search).appearance(false)),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| "audit-review".to_string())
                    .id("audit-review")
                    .h(px(24.0 + delta * 1.2))
                    .px(px(9.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .flex_none()
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .hover(|cell| cell.bg(rgb(theme::hover())))
                    .child(icon(IconName::GitCompareArrows, 11.0, theme::muted()))
                    .child(txt(
                        self.state.lang.tr("review.openReview"),
                        12.0 + delta,
                        theme::muted(),
                    ))
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.review_requested = None;
                        this.state.tab = crate::state::Tab::Review;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .debug_selector(|| "audit-export".to_string())
                    .id("audit-export")
                    .h(px(24.0 + delta * 1.2))
                    .px(px(9.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .flex_none()
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .hover(|cell| cell.bg(rgb(theme::hover())))
                    .child(icon(IconName::Download, 11.0, theme::muted()))
                    .child(txt(
                        self.state.lang.tr("audit.export"),
                        12.0 + delta,
                        theme::muted(),
                    ))
                    .on_click(cx.listener(|this, _event, window, cx| {
                        this.export_audit(window, cx);
                    })),
            )
    }

    /// The deterministic summary line: every figure is a count over the records.
    fn audit_summary(&self, view: &AuditView) -> impl IntoElement {
        let lang = self.state.lang;
        let delta = self.audit_delta();
        let totals = view.totals;
        // The run-on sentence is gone: every figure is a cell in the grid
        // below, so there is nothing to join here.
        let rules = view.rule_counts();
        let rules_line = if rules.is_empty() {
            None
        } else {
            let unnamed = lang.tr("audit.ruleUnnamed");
            Some(
                rules
                    .iter()
                    .map(|(rule, count)| {
                        format!("{} x{}", rule.as_deref().unwrap_or(unnamed.as_str()), count)
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        };
        let cell = move |label: String, value: String, ink: u32| {
            div()
                .min_w(px(audit_text_w(Self::STAT_CELL_MIN_W, delta)))
                .flex_grow(1.0)
                .flex()
                .flex_col()
                .gap(px(1.0))
                .child(
                    txt(value, 17.0 + delta, ink)
                        .font_weight(FontWeight::SEMIBOLD)
                        .line_height(px(Self::STAT_VALUE_H + delta)),
                )
                .child(
                    div()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(
                            txt(label, 11.0 + delta, theme::faint()).line_height(px(14.0 + delta)),
                        ),
                )
        };
        let mut grid = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(8.0))
            .child(cell(
                lang.tr("audit.stat.turns"),
                totals.turns.to_string(),
                theme::text(),
            ))
            .child(cell(
                lang.tr("audit.stat.calls"),
                totals.calls.to_string(),
                theme::text(),
            ))
            .child(cell(
                lang.tr("audit.stat.reads"),
                totals.files_read.to_string(),
                theme::text(),
            ))
            .child(cell(
                lang.tr("audit.stat.writes"),
                totals.files_written.to_string(),
                theme::text(),
            ))
            .child(cell(
                lang.tr("audit.stat.commands"),
                totals.commands.to_string(),
                theme::text(),
            ))
            .child(cell(
                lang.tr("audit.stat.duration"),
                audit::duration_text(totals.duration_ms),
                theme::text(),
            ))
            // A refusal and a failure are the two figures that mean something is
            // wrong, so they carry ink only when they are non-zero.
            .child(cell(
                lang.tr("audit.stat.refusals"),
                totals.refusals.to_string(),
                if totals.refusals > 0 {
                    theme::error()
                } else {
                    theme::faint()
                },
            ))
            .child(cell(
                lang.tr("audit.stat.failed"),
                totals.failed.to_string(),
                if totals.failed > 0 {
                    theme::error()
                } else {
                    theme::faint()
                },
            ));
        if let Some(listed) = rules_line {
            grid = grid.child(
                div()
                    .min_w(px(audit_text_w(Self::STAT_CELL_MIN_W, delta)))
                    .flex_grow(1.0)
                    .flex()
                    .flex_col()
                    .gap(px(1.0))
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(
                                txt(listed, 13.0 + delta, theme::text())
                                    .font_weight(FontWeight::MEDIUM)
                                    .line_height(px(Self::STAT_VALUE_H + delta)),
                            ),
                    )
                    .child(
                        txt(lang.tr("audit.stat.rules"), 11.0 + delta, theme::faint())
                            .line_height(px(14.0 + delta)),
                    ),
            );
        }
        div()
            .debug_selector(|| "audit-summary".to_string())
            .flex()
            .flex_row()
            .flex_none()
            .border_b_1()
            .border_color(rgb(theme::border_soft()))
            .bg(rgb(theme::page()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px(px(12.0))
                    .py(px(10.0))
                    .child(grid),
            )
    }

    /// The policy that was applied and the results it counted.
    fn audit_policy_strip(&self, view: &AuditView) -> Div {
        let lang = self.state.lang;
        let delta = self.audit_delta();
        let policy = &view.policy;
        let allows = tr_args(
            lang,
            "audit.policy.allowsLine",
            &[
                ("reads", policy.allows.reads.to_string()),
                ("writes", policy.allows.writes.to_string()),
                ("egress", policy.allows.egress.to_string()),
                ("spawns", policy.allows.spawns.to_string()),
                ("capabilities", policy.allows.capabilities.to_string()),
            ],
        );
        let shown = tr_args(
            lang,
            "audit.policy.shown",
            &[
                ("shown", view.totals.refusals.to_string()),
                ("denied", policy.denials_total.to_string()),
            ],
        );
        let applied = tr_args(
            lang,
            "audit.policy.appliedLine",
            &[
                ("preset", policy.preset_cell(lang)),
                ("read", policy.read_scope.to_string()),
                ("write", policy.write_scope.to_string()),
                ("deny", policy.deny_roots.to_string()),
                ("egress", policy.egress_allowlist.to_string()),
                (
                    "egressMode",
                    lang.tr(if policy.egress_restricted {
                        "audit.policy.egressRestricted"
                    } else {
                        "audit.policy.egressOpen"
                    }),
                ),
            ],
        );
        let exec = tr_args(
            lang,
            "audit.policy.execLine",
            &[
                ("ok", view.totals.succeeded.to_string()),
                ("failed", view.totals.failed.to_string()),
                ("pending", view.totals.pending.to_string()),
                ("denied", view.totals.refusals.to_string()),
            ],
        );
        let chip = move |label: String, ink: u32, bg: u32| {
            div()
                .h(px(20.0 + delta * 1.2))
                .px(px(7.0))
                .flex()
                .items_center()
                .flex_none()
                .rounded(px(5.0))
                .bg(rgb(bg))
                .child(
                    txt(label, 11.0 + delta, ink)
                        .font_weight(FontWeight::MEDIUM)
                        .line_height(px(15.0 + delta)),
                )
        };
        let denied_ink = if policy.denials_total > 0 {
            theme::error()
        } else {
            theme::faint()
        };
        let verdict = if policy.denials_total == 0 {
            lang.tr("audit.policy.clean")
        } else {
            lang.tr("audit.policy.deniedSome")
        };
        let verdict_ink = if policy.denials_total == 0 {
            theme::success()
        } else {
            theme::error()
        };
        let row =
            move |id: &'static str, label: String, value: String| {
                div()
                    .debug_selector(move || id.to_string())
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .min_w_0()
                    .child(
                        txt(label, 11.0 + delta, theme::faint())
                            .w(px(audit_text_w(64.0, delta)))
                            .flex_none()
                            .line_height(px(17.0 + delta)),
                    )
                    .child(div().flex_1().min_w_0().child(
                        txt(value, 11.0 + delta, theme::text()).line_height(px(17.0 + delta)),
                    ))
            };
        div()
            .debug_selector(|| "audit-policy".to_string())
            .flex_none()
            .px(px(12.0))
            .pt(px(8.0))
            .flex()
            .flex_col()
            .child(
                super::hairline_all(div())
                    .rounded(px(Self::CARD_RADIUS))
                    .bg(rgb(theme::new_session_fill()))
                    .border_color(rgb(theme::border_soft()))
                    .p(px(Self::CARD_PAD))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .flex_wrap()
                            .child(
                                div()
                                    .debug_selector(|| "audit-policy-badge".to_string())
                                    .h(px(20.0 + delta * 1.2))
                                    .px(px(7.0))
                                    .flex()
                                    .items_center()
                                    .flex_none()
                                    .rounded(px(5.0))
                                    .bg(rgb(theme::hover()))
                                    .child(
                                        txt(
                                            lang.tr("audit.policy.title"),
                                            11.0 + delta,
                                            theme::accent(),
                                        )
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .line_height(px(15.0 + delta)),
                                    ),
                            )
                            .child(chip(
                                policy.evaluator.clone(),
                                theme::muted(),
                                theme::hover(),
                            ))
                            .child(chip(
                                tr_args(
                                    lang,
                                    "audit.policy.chipPermission",
                                    &[("permission", policy.permission.clone())],
                                ),
                                theme::accent(),
                                theme::hover(),
                            ))
                            .child(chip(
                                tr_args(
                                    lang,
                                    "audit.policy.chipChecks",
                                    &[("count", policy.checks().to_string())],
                                ),
                                theme::muted(),
                                theme::hover(),
                            ))
                            .child(chip(
                                tr_args(
                                    lang,
                                    "audit.policy.chipAllowed",
                                    &[("count", policy.allows.total.to_string())],
                                ),
                                theme::success(),
                                theme::hover(),
                            ))
                            .child(chip(
                                tr_args(
                                    lang,
                                    "audit.policy.chipDenied",
                                    &[("count", policy.denials_total.to_string())],
                                ),
                                denied_ink,
                                theme::hover(),
                            ))
                            .child(div().flex_1())
                            .child(
                                txt(verdict, 11.0 + delta, verdict_ink)
                                    .font_weight(FontWeight::MEDIUM)
                                    .line_height(px(16.0 + delta)),
                            )
                            .when_some(policy.error.clone(), |row, error| {
                                row.child(
                                    txt(
                                        tr_args(lang, "audit.policy.error", &[("error", error)]),
                                        11.0 + delta,
                                        theme::error(),
                                    )
                                    .line_height(px(16.0 + delta)),
                                )
                            }),
                    )
                    .child(row(
                        "audit-policy-applied",
                        lang.tr("audit.policy.applied"),
                        applied,
                    ))
                    .child(row("audit-policy-exec", lang.tr("audit.policy.exec"), exec))
                    .child(row(
                        "audit-policy-allows",
                        lang.tr("audit.policy.allowsTitle"),
                        allows,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .flex_wrap()
                            .child(
                                txt(shown, 11.0 + delta, theme::faint())
                                    .line_height(px(16.0 + delta)),
                            )
                            .child(
                                txt(
                                    lang.tr("audit.policy.counted"),
                                    11.0 + delta,
                                    theme::faint(),
                                )
                                .line_height(px(16.0 + delta)),
                            ),
                    ),
            )
    }

    /// The category tag the call rows carry.
    fn audit_category_tag(&self, category: audit::AuditCategory) -> Div {
        let delta = self.audit_delta();
        let ink = match category {
            audit::AuditCategory::FileRead => theme::success(),
            audit::AuditCategory::FileWrite => theme::warn(),
            audit::AuditCategory::Shell => theme::text(),
            audit::AuditCategory::Network => theme::accent(),
            // The browser owns the right pane, so it reads as a workspace
            // surface rather than as plain egress.
            audit::AuditCategory::Browser => theme::accent(),
            audit::AuditCategory::Mcp => theme::accent(),
            audit::AuditCategory::Subagent => theme::warn(),
            audit::AuditCategory::Other => theme::muted(),
        };
        div()
            .w(px(audit_text_w(64.0, delta)))
            .flex_none()
            .flex()
            .justify_end()
            .child(
                div()
                    .h(px(18.0 + delta * 1.2))
                    .px(px(5.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.0))
                    .bg(rgb(theme::hover()))
                    .child(
                        txt(self.state.lang.tr(category.key()), 10.0 + delta, ink)
                            .font_weight(FontWeight::BOLD)
                            .line_height(px(15.0 + delta)),
                    ),
            )
    }

    /// One turn: expandable, with its call count, refusals and measure.
    fn audit_turn_row(
        &self,
        view: &AuditView,
        turn: &AuditTurn,
        max_weight: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        #[cfg(test)]
        AUDIT_ROWS_BUILT.with(|built| built.set(built.get() + 1));
        let lang = self.state.lang;
        let delta = self.audit_delta();
        let open = self.audit_turn_open.contains(&turn.index);
        // The measure's ceiling is the frame's, passed in: asking the view per
        // row re-scanned every turn, which is quadratic over the page.
        let share = if max_weight <= 0.0 {
            0.0
        } else {
            (view.weight(turn, self.audit_mode) / max_weight).clamp(0.0, 1.0)
        };
        let calls = tr_args(
            lang,
            "audit.turnCalls",
            &[("count", turn.calls.len().to_string())],
        );
        let refusals = tr_args(
            lang,
            "audit.turnRefusals",
            &[("count", turn.refusals.len().to_string())],
        );
        let index = turn.index;
        let label = lang
            .tr("chat.railTurn")
            .replace("{turn}", &index.to_string());
        let stamp = turn
            .started_at
            .map(|at| crate::state::stamp(at / 1_000))
            .unwrap_or_default();
        let duration = audit::duration_text(turn.duration_ms);
        let row = div()
            .debug_selector(|| format!("audit-turn-{index}"))
            .id(SharedString::from(format!("audit-turn-{index}")))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .h(px(self.audit_turn_row_h()))
            .px(px(10.0))
            .flex_none()
            .rounded(px(8.0))
            .cursor_pointer()
            .hover(|row| row.bg(rgb(theme::hover())))
            .when(open, |row| row.bg(rgb(theme::selected_row())))
            .child(icon(
                if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
                11.0,
                theme::faint(),
            ))
            .child(
                txt(label, 12.0 + delta, theme::text())
                    .font_weight(FontWeight::MEDIUM)
                    .line_height(px(18.0 + delta)),
            )
            .when(!stamp.is_empty(), |row| {
                row.child(txt(stamp, 11.0 + delta, theme::faint()))
            })
            .child(txt(duration, 11.0 + delta, theme::muted()))
            .child(div().flex_1())
            .child(txt(calls, 11.0 + delta, theme::muted()))
            .when(!turn.refusals.is_empty(), |row| {
                row.child(txt(refusals, 11.0 + delta, theme::error()))
            })
            .child(
                div()
                    .w(px(Self::MEASURE_W))
                    .h(px(Self::MEASURE_H))
                    .flex_none()
                    .rounded(px(Self::MEASURE_H / 2.0))
                    .bg(rgb(theme::border_soft()))
                    .child(
                        div()
                            .debug_selector(|| format!("audit-measure-{index}"))
                            .h(px(Self::MEASURE_H))
                            .w(px(if share > 0.0 {
                                (share * Self::MEASURE_W).max(2.0)
                            } else {
                                0.0
                            }))
                            .rounded(px(Self::MEASURE_H / 2.0))
                            .bg(rgb(theme::accent())),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| format!("audit-jump-{index}"))
                    .id(SharedString::from(format!("audit-jump-{index}")))
                    .h(px(20.0 + delta * 1.2))
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(3.0))
                    .flex_none()
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(|cell| cell.bg(rgb(theme::selected_row())))
                    .child(icon(IconName::MessageSquare, 10.0, theme::muted()))
                    .child(txt(lang.tr("audit.jump"), 10.0 + delta, theme::muted()))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        cx.stop_propagation();
                        this.jump_to_audit_turn(index, cx);
                    })),
            )
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.toggle_audit_turn(index, cx);
            }));
        super::hairline_bottom(row)
            .border_color(rgb(theme::border_soft()))
            .into_any_element()
    }

    /// One call, with its preview and full text below when opened.
    fn audit_call_row(
        &self,
        turn: usize,
        index: usize,
        call: &AuditCall,
        policy: &AuditPolicy,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let delta = self.audit_delta();
        let open = self.audit_open.contains(&(turn, index));
        let full = self.audit_full.contains(&(turn, index));
        let ink = match call.outcome {
            AuditOutcome::Ok => theme::success(),
            AuditOutcome::Failed => theme::error(),
            AuditOutcome::Pending => theme::warn(),
        };
        let head = div()
            .debug_selector(|| format!("audit-call-{turn}-{index}"))
            .id(SharedString::from(format!("audit-call-{turn}-{index}")))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .h(px(30.0 + delta * 1.6))
            .ml(px(18.0))
            .pl(px(8.0))
            .pr(px(8.0))
            .flex_none()
            .cursor_pointer()
            .hover(|row| row.bg(rgb(theme::hover())))
            .when(open, |row| row.bg(rgb(theme::selected_row())))
            .child(icon(
                if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                },
                10.0,
                theme::faint(),
            ))
            .child(self.audit_category_tag(call.category))
            .child(
                div()
                    .w(px(audit_text_w(110.0, delta)))
                    .flex_none()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .font_family(theme::code_font())
                    .child(
                        txt(call.tool.clone(), 12.0 + delta, theme::text())
                            .line_height(px(18.0 + delta)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .font_family(theme::code_font())
                    .child(
                        txt(call.target.clone(), 12.0 + delta, theme::muted())
                            .line_height(px(18.0 + delta)),
                    ),
            )
            .when_some(self.audit_confinement_chip(call), |row, chip| {
                row.child(
                    div()
                        .flex_none()
                        .h(px(16.0 + delta * 1.2))
                        .px(px(5.0))
                        .flex()
                        .items_center()
                        .rounded(px(4.0))
                        .bg(rgb(theme::hover()))
                        .child(
                            txt(chip, 10.0 + delta, theme::faint())
                                .font_family(theme::code_font())
                                .line_height(px(14.0 + delta)),
                        ),
                )
            })
            .child(
                div()
                    .w(px(audit_text_w(56.0, delta)))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child(txt(
                        self.state.lang.tr(call.outcome.key()),
                        11.0 + delta,
                        ink,
                    )),
            )
            .child(
                div()
                    .w(px(audit_text_w(52.0, delta)))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child(txt(
                        call.ms.map(|ms| format!("{ms} ms")).unwrap_or_default(),
                        11.0 + delta,
                        theme::faint(),
                    )),
            )
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.toggle_audit_call(turn, index, cx);
            }));
        let head = super::hairline_bottom(head).border_color(rgb(theme::border_soft()));
        let mut column = div().flex().flex_col();
        column = column.child(head);
        if open {
            let full_open = full;
            let detail = div()
                .debug_selector(|| format!("audit-preview-{turn}-{index}"))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .ml(px(94.0))
                .mr(px(8.0))
                .py(px(6.0))
                .child({
                    let lang = self.state.lang;
                    let permission = tr_args(
                        lang,
                        "audit.policy.permissionField",
                        &[("permission", policy.permission.clone())],
                    );
                    let applied = tr_args(
                        lang,
                        "audit.policy.appliedField",
                        &[
                            ("evaluator", policy.evaluator.clone()),
                            ("preset", policy.preset_cell(lang)),
                        ],
                    );
                    let exec = tr_args(
                        lang,
                        "audit.policy.execField",
                        &[
                            ("outcome", lang.tr(call.outcome.key())),
                            (
                                "ms",
                                call.ms
                                    .map(|ms| format!("{ms} ms"))
                                    .unwrap_or_else(|| "\u{2014}".to_string()),
                            ),
                        ],
                    );
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(1.0))
                        .child(
                            div()
                                .debug_selector(|| format!("audit-call-permission-{turn}-{index}"))
                                .child(txt(permission, 11.0 + delta, theme::muted())),
                        )
                        .child(
                            div()
                                .debug_selector(|| format!("audit-call-policy-{turn}-{index}"))
                                .child(txt(applied, 11.0 + delta, theme::faint())),
                        )
                        .child(
                            div()
                                .debug_selector(|| format!("audit-call-exec-{turn}-{index}"))
                                .child(txt(exec, 11.0 + delta, ink)),
                        )
                        .when_some(self.audit_confinement(call), |column, line| {
                            column.child(
                                div()
                                    .debug_selector(|| {
                                        format!("audit-call-confinement-{turn}-{index}")
                                    })
                                    .child(txt(line, 11.0 + delta, theme::faint())),
                            )
                        })
                        .when_some(self.audit_diagnostic(call), |column, line| {
                            column.child(
                                div()
                                    .debug_selector(|| {
                                        format!("audit-call-diagnostic-{turn}-{index}")
                                    })
                                    .child(txt(line, 11.0 + delta, theme::warn())),
                            )
                        })
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(6.0))
                        .child(txt(
                            self.state.lang.tr("audit.preview"),
                            10.0 + delta,
                            theme::faint(),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_family(theme::code_font())
                                .child(
                                    txt(call.preview.clone(), 11.0 + delta, theme::text())
                                        .line_height(px(16.0 + delta)),
                                ),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| format!("audit-show-full-{turn}-{index}"))
                        .id(SharedString::from(format!(
                            "audit-show-full-{turn}-{index}"
                        )))
                        .cursor_pointer()
                        .child(txt(
                            self.state.lang.tr(if full_open {
                                "audit.hideFull"
                            } else {
                                "audit.showFull"
                            }),
                            11.0 + delta,
                            theme::accent(),
                        ))
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.toggle_audit_full(turn, index, cx);
                        })),
                );
            let detail = if full_open {
                let body = self
                    .state
                    .active_session()
                    .map(|session| audit::full_text(session, call))
                    .unwrap_or_default();
                detail.child(
                    div()
                        .debug_selector(|| format!("audit-full-{turn}-{index}"))
                        .id(SharedString::from(format!("audit-full-{turn}-{index}")))
                        .max_h(px(240.0))
                        .overflow_y_scroll()
                        .p(px(6.0))
                        .rounded(px(6.0))
                        .bg(rgb(theme::new_session_fill()))
                        .font_family(theme::code_font())
                        .child(
                            txt(body, 11.0 + delta, theme::text()).line_height(px(16.0 + delta)),
                        ),
                )
            } else {
                detail
            };
            column = column.child(detail);
        }
        column.into_any_element()
    }

    /// One refused operation, stating that it did NOT happen.
    fn audit_refusal_row(
        &self,
        turn: &AuditTurn,
        index: usize,
        refusal: &AuditRefusal,
    ) -> AnyElement {
        let lang = self.state.lang;
        let delta = self.audit_delta();
        let rule = refusal
            .rule
            .as_deref()
            .map(|rule| tr_args(lang, "audit.rule", &[("rule", rule.to_string())]))
            .unwrap_or_else(|| lang.tr("audit.ruleUnnamed"));
        let permission = tr_args(
            lang,
            "audit.permission",
            &[("permission", refusal.permission.clone())],
        );
        let action = tr_args(
            lang,
            "audit.action.label",
            &[("action", lang.tr(audit::action_key(&refusal.action)))],
        );
        let row = div()
            .debug_selector(|| format!("audit-refusal-{}-{index}", turn.index))
            .id(SharedString::from(format!(
                "audit-refusal-{}-{index}",
                turn.index
            )))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .ml(px(18.0))
            .px(px(8.0))
            .py(px(5.0))
            .flex_none()
            .bg(rgb(theme::page()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .h(px(18.0 + delta * 1.2))
                            .px(px(5.0))
                            .flex()
                            .items_center()
                            .rounded(px(4.0))
                            .bg(rgb(theme::hover()))
                            .child(
                                txt(lang.tr("audit.refused"), 10.0 + delta, theme::error())
                                    .font_weight(FontWeight::BOLD)
                                    .line_height(px(15.0 + delta)),
                            ),
                    )
                    .child(div().flex_none().font_family(theme::code_font()).child(txt(
                        rule,
                        11.0 + delta,
                        theme::error(),
                    )))
                    .child(txt(action, 10.0 + delta, theme::faint()))
                    .child(div().flex_none().font_family(theme::code_font()).child(txt(
                        refusal.tool.clone(),
                        11.0 + delta,
                        theme::text(),
                    )))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .font_family(theme::code_font())
                            .child(txt(refusal.target.clone(), 11.0 + delta, theme::muted())),
                    )
                    .child(txt(permission, 10.0 + delta, theme::faint())),
            )
            .child(
                txt(lang.tr("audit.refusedNote"), 11.0 + delta, theme::error())
                    .line_height(px(15.0 + delta)),
            )
            .when_some(refusal.reason.clone(), |row, reason| {
                row.child(txt(reason, 11.0 + delta, theme::faint()).line_height(px(15.0 + delta)))
            });
        super::hairline_bottom(row)
            .border_color(rgb(theme::border_soft()))
            .into_any_element()
    }

    /// What confinement the call's own result reported, as one line.
    pub(crate) fn audit_confinement(&self, call: &AuditCall) -> Option<String> {
        let lang = self.state.lang;
        let mut sandbox = match call.sandbox.as_deref() {
            Some(sandbox) => tr_args(
                lang,
                "audit.call.sandboxField",
                &[("sandbox", sandbox.to_string())],
            ),
            None => lang.tr("audit.call.noSandbox"),
        };
        if let Some(reason) = call.sandbox_reason.as_deref() {
            let reason = match call.sandbox_reason_key() {
                Some(key) => lang.tr(key),
                None => reason.to_string(),
            };
            sandbox = format!("{sandbox} ({reason})");
        }
        match call.network.as_deref() {
            Some(network) => {
                let network = match call.network_key() {
                    Some(key) => lang.tr(key),
                    None => network.to_string(),
                };
                let network = tr_args(lang, "audit.call.networkField", &[("network", network)]);
                Some(format!("{sandbox} \u{00b7} {network}"))
            }
            None => Some(sandbox),
        }
    }

    /// The reader-facing explanation for a failure the SANDBOX's networking
    /// caused, or none when the record carried no diagnostic this build knows.
    pub(crate) fn audit_diagnostic(&self, call: &AuditCall) -> Option<String> {
        call.diagnostic_key().map(|key| self.state.lang.tr(key))
    }

    /// The row's compact confinement chip, or none when the record carries
    /// neither fact.
    pub(crate) fn audit_confinement_chip(&self, call: &AuditCall) -> Option<String> {
        match (call.sandbox.as_deref(), call.network.as_deref()) {
            (Some(sandbox), Some(network)) => Some(format!("{sandbox} \u{00b7} {network}")),
            (Some(sandbox), None) => Some(sandbox.to_string()),
            (None, Some(network)) => Some(network.to_string()),
            (None, None) => None,
        }
    }

    /// The whole tab.
    pub(crate) fn render_audit(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.audit_table {
            return self.render_audit_table(cx);
        }
        let delta = self.audit_delta();
        let Some(_session) = self.state.active_session() else {
            return div()
                .debug_selector(|| "audit".to_string())
                .id("audit")
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .child(txt(
                    self.state.lang.tr("empty.none"),
                    theme::body_size_at(self.state.draft().global.general.content_font_size),
                    theme::muted(),
                ))
                .into_any_element();
        };
        let view = self.audit_view_cached(cx);
        let query = self.audit_query.clone();
        let category = self.audit_category;
        let filtering = !query.trim().is_empty();
        // One measure ceiling for the frame: a row's share is relative to the
        // largest turn, and asking the view per row re-scanned every turn.
        let max_weight = view.max_weight(self.audit_mode);
        let collapsed = !filtering && self.audit_turn_open.is_empty() && self.audit_open.is_empty();
        let mut rows: Vec<AnyElement> = if collapsed {
            self.audit_window(&view, category, max_weight, cx)
        } else {
            self.audit_rows(&view, &query, filtering, category, max_weight, cx)
        };
        if rows.is_empty() {
            rows.push(
                div()
                    .flex_1()
                    .min_h(px(120.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(txt(
                        self.state.lang.tr("audit.empty"),
                        12.0 + delta,
                        theme::muted(),
                    ))
                    .into_any_element(),
            );
        }
        div()
            .debug_selector(|| "audit".to_string())
            .id("audit")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(self.audit_toolbar(cx))
            .child(self.audit_summary(&view))
            .child(self.audit_policy_strip(&view))
            .child(
                div()
                    .debug_selector(|| "audit-list".to_string())
                    .id("audit-list")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.audit_scroll)
                    .py(px(4.0))
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .into_any_element()
    }

    /// The collapsed page's rows: the band around the viewport is built, and a
    /// spacer holding every other row's exact height stands in for it, so the
    /// list's total height - and its thumb - is the whole page's.
    fn audit_window(
        &self,
        view: &AuditView,
        category: Option<AuditCategory>,
        max_weight: f32,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let row_h = self.audit_turn_row_h();
        let turns: Vec<&AuditTurn> = view
            .turns
            .iter()
            .filter(|turn| {
                category
                    .is_none_or(|category| turn.calls.iter().any(|call| call.category == category))
            })
            .collect();
        let view_h = f32::from(self.audit_scroll.bounds().size.height);
        let view_h = if view_h > 0.0 {
            view_h
        } else {
            AUDIT_FIRST_VIEWPORT
        };
        let view_top = -f32::from(self.audit_scroll.offset().y);
        let (first, end, leading, trailing) = audit_band(turns.len(), row_h, view_top, view_h);
        let mut rows: Vec<AnyElement> = Vec::with_capacity(2 + end.saturating_sub(first));
        if leading > 0.0 {
            rows.push(audit_spacer(leading));
        }
        for turn in &turns[first..end] {
            rows.push(self.audit_turn_row(view, turn, max_weight, cx));
        }
        if trailing > 0.0 {
            rows.push(audit_spacer(trailing));
        }
        rows
    }

    /// The rows of the expanded or searched page, one element per turn and per
    /// call. These rows take their height from their content, so they are built
    /// in full; that is the mode the reader asked for, not the page they land on.
    fn audit_rows(
        &self,
        view: &AuditView,
        query: &str,
        filtering: bool,
        category: Option<AuditCategory>,
        max_weight: f32,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let delta = self.audit_delta();
        let mut rows: Vec<AnyElement> = Vec::new();
        let matching_turns: Vec<&AuditTurn> = view
            .turns
            .iter()
            .filter(|turn| {
                let category_has_calls = category
                    .is_none_or(|category| turn.calls.iter().any(|call| call.category == category));
                if !category_has_calls {
                    return false;
                }
                !filtering
                    || turn.calls.iter().any(|call| {
                        category.is_none_or(|category| call.category == category)
                            && audit::matches_call(call, query)
                    })
                    || (category.is_none()
                        && turn
                            .refusals
                            .iter()
                            .any(|refusal| audit::matches_refusal(refusal, query)))
            })
            .collect();
        let pages = matching_turns.len().div_ceil(AUDIT_TURNS_PER_PAGE).max(1);
        let page = self.audit_page.min(pages - 1);
        let first_turn = page * AUDIT_TURNS_PER_PAGE;
        for turn in matching_turns
            .iter()
            .skip(first_turn)
            .take(AUDIT_TURNS_PER_PAGE)
        {
            let matching_calls = turn
                .calls
                .iter()
                .enumerate()
                .filter(|(_, call)| category.is_none_or(|category| call.category == category))
                .filter(|(_, call)| audit::matches_call(call, query));
            let matching_count = matching_calls.clone().count();
            let limit = self
                .audit_call_limits
                .get(&turn.index)
                .copied()
                .unwrap_or(AUDIT_CALLS_PER_TURN);
            let calls: Vec<(usize, &AuditCall)> = matching_calls.take(limit).collect();
            let remaining = matching_count.saturating_sub(calls.len());
            // Category selection and search are applied before building rows,
            // so a filtered turn cannot still expand into unrelated calls.
            rows.push(self.audit_turn_row(view, turn, max_weight, cx));
            // A search shows the matching calls even in a collapsed turn, so a
            // hit is never hidden behind the turn's own fold.
            let expanded = filtering || self.audit_turn_open.contains(&turn.index);
            if !expanded {
                continue;
            }
            if turn.calls.is_empty() && turn.refusals.is_empty() {
                rows.push(
                    div()
                        .ml(px(94.0))
                        .py(px(4.0))
                        .child(txt(
                            self.state.lang.tr("audit.noCalls"),
                            11.0 + delta,
                            theme::faint(),
                        ))
                        .into_any_element(),
                );
            }
            for (index, call) in &calls {
                rows.push(self.audit_call_row(turn.index, *index, call, &view.policy, cx));
            }
            if remaining > 0 {
                let turn_index = turn.index;
                let label = crate::i18n::tr_args(
                    self.state.lang,
                    "audit.showMoreCalls",
                    &[("count", remaining.to_string())],
                );
                rows.push(
                    div()
                        .id(SharedString::from(format!(
                            "audit-more-calls-{}",
                            turn_index
                        )))
                        .ml(px(94.0))
                        .py(px(6.0))
                        .cursor_pointer()
                        .child(txt(label, 11.0 + delta, theme::accent()))
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            let shown = this
                                .audit_call_limits
                                .entry(turn_index)
                                .or_insert(AUDIT_CALLS_PER_TURN);
                            *shown = shown.saturating_add(AUDIT_CALLS_PER_TURN);
                            cx.notify();
                        }))
                        .into_any_element(),
                );
            }
            for (index, refusal) in
                turn.refusals.iter().enumerate().filter(|(_, refusal)| {
                    category.is_none() && audit::matches_refusal(refusal, query)
                })
            {
                rows.push(self.audit_refusal_row(turn, index, refusal));
            }
        }
        if pages > 1 {
            let page_label = crate::i18n::tr_args(
                self.state.lang,
                "audit.page",
                &[
                    ("page", (page + 1).to_string()),
                    ("pages", pages.to_string()),
                ],
            );
            let last_page = pages - 1;
            rows.push(
                div()
                    .id("audit-page-controls")
                    .mt(px(8.0))
                    .pb(px(8.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .id("audit-page-prev")
                            .cursor_pointer()
                            .child(txt("‹", 16.0 + delta, theme::accent()))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.audit_page = this.audit_page.saturating_sub(1);
                                this.audit_scroll.set_offset(gpui_kit::point(
                                    gpui_kit::px(0.0),
                                    gpui_kit::px(0.0),
                                ));
                                cx.notify();
                            })),
                    )
                    .child(txt(page_label, 11.0 + delta, theme::muted()))
                    .child(
                        div()
                            .id("audit-page-next")
                            .cursor_pointer()
                            .child(txt("›", 16.0 + delta, theme::accent()))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.audit_page = (this.audit_page + 1).min(last_page);
                                this.audit_scroll.set_offset(gpui_kit::point(
                                    gpui_kit::px(0.0),
                                    gpui_kit::px(0.0),
                                ));
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            );
        }
        rows
    }
}

/// The list's own vertical padding: the window's arithmetic and the list's
/// padding must be the same number.
const AUDIT_LIST_PAD_Y: f32 = 4.0;

/// A fixed text column's width at the current content font size: the base
/// width grows with the same additive delta as the text it holds.
fn audit_text_w(base: f32, delta: f32) -> f32 {
    base * (1.0 + delta / 12.0)
}
/// Rows this close to the viewport are built too, so a small scroll never
/// reveals an empty frame.
const AUDIT_OVERDRAW: f32 = 480.0;
/// What the first frame after the tab mounts assumes it can show, before the
/// scroller has reported its own height.
const AUDIT_FIRST_VIEWPORT: f32 = 800.0;
/// Expanded/search audit rendering stays bounded to a short turn page.
const AUDIT_TURNS_PER_PAGE: usize = 20;
/// Calls in each expanded turn are revealed in bounded increments.
const AUDIT_CALLS_PER_TURN: usize = 50;

/// The band of the collapsed page, and the exact height of the rows on either
/// side of it.
fn audit_band(rows: usize, row_h: f32, view_top: f32, view_h: f32) -> (usize, usize, f32, f32) {
    audit_band_from(rows, row_h, AUDIT_LIST_PAD_Y, view_top, view_h)
}

/// The same band over a list that starts at `pad_y` instead of the turn list's
/// own padding.
fn audit_band_from(
    rows: usize,
    row_h: f32,
    pad_y: f32,
    view_top: f32,
    view_h: f32,
) -> (usize, usize, f32, f32) {
    let band_top = view_top - AUDIT_OVERDRAW;
    let band_bottom = view_top + view_h + AUDIT_OVERDRAW;
    let mut top = pad_y;
    let mut first: Option<usize> = None;
    let mut end = 0usize;
    for index in 0..rows {
        if first.is_none() && top + row_h > band_top {
            first = Some(index);
        }
        if first.is_some() && top < band_bottom {
            end = index + 1;
        }
        top += row_h;
    }
    let first = first.unwrap_or(rows);
    let end = end.max(first);
    (
        first,
        end,
        first as f32 * row_h,
        (rows - end) as f32 * row_h,
    )
}

/// A row kept at its exact height without building its contents.
fn audit_spacer(height: f32) -> AnyElement {
    div()
        .flex_none()
        .flex_shrink_0()
        .w_full()
        .h(px(height.max(0.0)))
        .into_any_element()
}

// How many turn rows the last frame actually built, for the performance test.
#[cfg(test)]
thread_local! {
    static AUDIT_ROWS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The audit turn rows built so far on this thread.
#[cfg(test)]
pub(crate) fn audit_rows_built() -> usize {
    AUDIT_ROWS_BUILT.with(|built| built.get())
}

// How many flat table rows the last frame actually built, for the performance
// test: the table must window like the turn page, not paint the whole history.
#[cfg(test)]
thread_local! {
    static AUDIT_FLAT_ROWS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The flat table rows built so far on this thread.
#[cfg(test)]
pub(crate) fn audit_flat_rows_built() -> usize {
    AUDIT_FLAT_ROWS_BUILT.with(|built| built.get())
}

// How many times the flat table's filter scan ran on this thread, for the
// performance test: a repaint and a scroll must reuse the admitted indices.
#[cfg(test)]
thread_local! {
    static AUDIT_FILTER_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many times the flat filter scan ran.
#[cfg(test)]
pub(crate) fn audit_filter_builds() -> usize {
    AUDIT_FILTER_BUILDS.with(|builds| builds.get())
}

#[cfg(test)]
mod tests {
    // Named imports: a glob would pull in gpui's re-export of the test attribute
    // macro, which shadows the builtin one its own expansion emits.
    use crate::model::{ChatMessage, ToolEvent};
    use crate::state::{AppState, Tab};
    use crate::store::Store;
    use crate::ui::shell::Shell;
    use gpui_kit::{
        AppContext as _, Context as UiContext, Entity, IntoElement, Render, TestAppContext,
        VisualTestContext, Window,
    };

    /// The page's rows are all the same height, so the window's band and the two
    /// spacers must reproduce the whole page's height exactly.
    #[test]
    fn the_window_band_and_spacers_reproduce_the_whole_page() {
        let row = 38.0f32;
        for (view_top, view_h, first, end) in [
            (0.0f32, 300.0f32, 0usize, 21usize),
            (1900.0, 300.0, 37, 71),
            (3500.0, 300.0, 79, 100),
        ] {
            let (got_first, got_end, leading, trailing) =
                super::audit_band(100, row, view_top, view_h);
            assert_eq!(
                (got_first, got_end),
                (first, end),
                "the band for a view at {view_top}"
            );
            assert_eq!(leading, first as f32 * row);
            assert_eq!(trailing, (100 - end) as f32 * row);
            let built = (got_end - got_first) as f32 * row;
            assert_eq!(
                leading + built + trailing,
                3800.0,
                "the spacers keep the whole page's height"
            );
        }
        // A view past the end (or above the top) keeps the page's height with
        // one spacer and builds nothing.
        assert_eq!(
            super::audit_band(100, row, 10_000.0, 300.0),
            (100, 100, 3800.0, 0.0)
        );
        assert_eq!(
            super::audit_band(100, row, -10_000.0, 300.0),
            (0, 0, 0.0, 3800.0)
        );
        assert_eq!(super::audit_band(0, row, 0.0, 300.0), (0, 0, 0.0, 0.0));
    }

    /// Holds the shell so the window can render an entity the test also keeps.
    struct Harness {
        shell: Entity<Shell>,
    }

    impl Render for Harness {
        fn render(&mut self, _: &mut Window, _: &mut UiContext<Self>) -> impl IntoElement {
            self.shell.clone()
        }
    }

    /// Boot the kit and bind bsh's own keys, the way `ui::run` does.
    fn init_test_app(cx: &mut TestAppContext) {
        crate::raise_fd_limit();
        cx.update(gpui_kit::component::init);
        cx.update(crate::ui::bind_global_actions);
    }

    /// A store rooted in the build directory: a test never touches the home.
    fn scratch_store(label: &str) -> Store {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target")
            .join(format!("bsh-audit-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Store::open_at(dir)
    }

    /// A session of `turns` turns, each with one call whose result is the ~2 KB
    /// JSON the measurements used.
    fn long_session(label: &str, turns: usize) -> AppState {
        let mut state = AppState::with_store(scratch_store(label));
        let id = state.active_id.clone().expect("an active session");
        if let Some(session) = state.store.session_mut(&id) {
            for turn in 0..turns {
                session
                    .messages
                    .push(ChatMessage::user(format!("turn {turn}")));
                session.messages.push(ChatMessage::assistant());
                let call = ToolEvent {
                    name: "bash".to_string(),
                    args: r#"{"command":"cargo test -p bsh"}"#.to_string(),
                    output: Some(format!(
                        r#"{{"stdout":"{}","stderr":"","sandbox":"seatbelt","sandbox_reason":"workspace","network":"direct","network_diagnostic":"ok"}}"#,
                        "log line ".repeat(200)
                    )),
                    ms: Some(40),
                    at: Some(1_700_000_000_000 + turn as u64),
                };
                session
                    .messages
                    .last_mut()
                    .expect("the assistant row just pushed")
                    .tools
                    .push(call);
            }
        }
        state
    }

    /// Boot the Audit tab over a session of `turns` turns.
    fn boot<'a>(
        cx: &'a mut TestAppContext,
        label: &'static str,
        turns: usize,
    ) -> (Entity<Shell>, &'a mut VisualTestContext) {
        init_test_app(cx);
        let (harness, cx) = cx.add_window_view(move |window, cx| {
            let state = long_session(label, turns);
            let shell = cx.new(|cx| Shell::build_for_test(window, None, state, cx));
            Harness { shell }
        });
        let shell = cx.update(|_, cx| harness.read(cx).shell.clone());
        // The tab is set on the SHELL: `assemble` restores the session's own tab,
        // so a value set on the state handed to the builder is lost.
        cx.update(|_, cx| {
            shell.update(cx, |this, cx| {
                this.state.tab = Tab::Audit;
                cx.notify();
            })
        });
        (shell, cx)
    }

    /// Draw `count` frames and return their median milliseconds.
    fn median_frame(cx: &mut VisualTestContext, count: usize) -> f64 {
        let mut frames: Vec<f64> = Vec::new();
        for _ in 0..count {
            let started = std::time::Instant::now();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            frames.push(started.elapsed().as_secs_f64() * 1e3);
        }
        frames.sort_by(|a, b| a.partial_cmp(b).expect("finite frame times"));
        frames[frames.len() / 2]
    }

    /// A streamed event changes the audit key, but the page must not rebuild
    /// its model per event: that made opening Audit during a long turn cost
    /// the turn's length. The snapshot stays until the stream settles.
    #[gpui::test]
    fn a_streaming_turn_does_not_rebuild_the_audit_page(cx: &mut TestAppContext) {
        let (shell, cx) = boot(cx, "audit-streaming", 4);
        let _ = cx.update(|_, cx| shell.read(cx).audit_view().turns.len());
        let builds_before = crate::runtime::audit_view::audit_builds();
        cx.update(|_, cx| {
            shell.update(cx, |shell, _| {
                let id = shell.state.active_id.clone().expect("a session");
                let _ = shell.state.begin_turn_in(&id, "work");
                shell.state.apply_event(
                    &id,
                    crate::runner::AgentEvent::ToolCall {
                        name: "read_file".to_string(),
                        args: "{}".to_string(),
                    },
                );
            })
        });
        let _ = cx.update(|_, cx| shell.read(cx).audit_view().turns.len());
        assert_eq!(
            crate::runtime::audit_view::audit_builds(),
            builds_before,
            "a streamed event leaves the page alone"
        );
    }

    /// A page above the async threshold builds on the background executor:
    /// the first frame shows the loading state, and the model lands without
    /// another synchronous build on the UI thread.
    #[gpui::test]
    fn a_large_audit_page_builds_off_the_frame(cx: &mut TestAppContext) {
        let (shell, cx) = boot(cx, "audit-async", 900);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let builds_after_first = crate::runtime::audit_view::audit_builds();
        assert!(
            cx.debug_bounds("audit-turn-1").is_none(),
            "the first frame paints before the background build lands"
        );
        for _ in 0..80 {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            if cx.debug_bounds("audit-turn-1").is_some() {
                break;
            }
        }
        assert!(
            cx.debug_bounds("audit-turn-1").is_some(),
            "the background build installs the page"
        );
        assert_eq!(
            crate::runtime::audit_view::audit_builds(),
            builds_after_first + 1,
            "the large page built exactly once, off the frame"
        );
        let _ = shell;
    }

    /// A built page is persisted beside the session and read back without
    /// rebuilding, which is what removes the loading row on a later open.
    #[gpui::test]
    fn a_built_audit_page_is_read_from_disk(cx: &mut TestAppContext) {
        let (shell, cx) = boot(cx, "audit-disk", 900);
        for _ in 0..80 {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            if cx.debug_bounds("audit-turn-1").is_some() {
                break;
            }
        }
        assert!(cx.debug_bounds("audit-turn-1").is_some());
        let builds = crate::runtime::audit_view::audit_builds();
        cx.update(|_, cx| {
            shell.update(cx, |shell, _| {
                *shell.audit_cache.borrow_mut() = super::AuditCache::default();
            })
        });
        for _ in 0..40 {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            if cx.debug_bounds("audit-turn-1").is_some() {
                break;
            }
        }
        assert!(
            cx.debug_bounds("audit-turn-1").is_some(),
            "the persisted page installs"
        );
        assert_eq!(
            crate::runtime::audit_view::audit_builds(),
            builds,
            "reading the cache did not rebuild the model"
        );
    }

    /// The event table jumps a page at a time; the first and last controls
    /// reach either end in one click. The list itself stays windowed, so the
    /// page is a scroll jump, not another render mode.
    #[gpui::test]
    fn the_audit_table_pages_to_first_and_last(cx: &mut TestAppContext) {
        let (shell, cx) = boot(cx, "audit-pages", 400);
        cx.update(|_, cx| {
            shell.update(cx, |this, cx| {
                this.audit_table = true;
                this.state.tab = Tab::Audit;
                cx.notify();
            })
        });
        for _ in 0..6 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        let first = cx
            .debug_bounds("audit-first")
            .expect("the table has a first-page control");
        let last = cx
            .debug_bounds("audit-last")
            .expect("the table has a last-page control");
        let before = cx.update(|_, cx| shell.read(cx).audit_scroll.offset().y);
        cx.simulate_click(last.center(), gpui_kit::Modifiers::default());
        for _ in 0..3 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        let after = cx.update(|_, cx| shell.read(cx).audit_scroll.offset().y);
        assert!(
            after < before,
            "the last page scrolled down: {after:?} vs {before:?}"
        );
        cx.simulate_click(first.center(), gpui_kit::Modifiers::default());
        for _ in 0..3 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        let back = cx.update(|_, cx| shell.read(cx).audit_scroll.offset().y);
        assert_eq!(back, gpui_kit::px(0.0), "the first page returns to the top");
    }

    /// A live turn moves chat and trajectory; the audit page follows on its
    /// refresh clock instead of staying frozen until the turn settles.
    #[gpui::test]
    fn a_live_turn_refreshes_the_audit_page(cx: &mut TestAppContext) {
        let (shell, cx) = boot(cx, "audit-live", 4);
        cx.update(|_, cx| {
            shell.update(cx, |this, cx| {
                this.audit_table = true;
                this.state.tab = Tab::Audit;
                cx.notify();
            })
        });
        for _ in 0..4 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        let id = cx.update(|_, cx| shell.read(cx).state.active_id.clone().expect("a session"));
        let before = cx.update(|_, cx| shell.read(cx).audit_cache.borrow().flat.len());
        cx.update(|_, cx| {
            shell.update(cx, |this, _| {
                let _ = this.state.begin_turn_in(&id, "work");
                this.state.apply_event(
                    &id,
                    crate::runner::AgentEvent::ToolCall {
                        name: "read_file".to_string(),
                        args: "{}".to_string(),
                    },
                );
                this.state.apply_event(
                    &id,
                    crate::runner::AgentEvent::ToolResult {
                        name: "read_file".to_string(),
                        output: "ok".to_string(),
                        ms: 1,
                    },
                );
            })
        });
        for _ in 0..60 {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let now = cx.update(|_, cx| shell.read(cx).audit_cache.borrow().flat.len());
            if now > before {
                break;
            }
        }
        let after = cx.update(|_, cx| shell.read(cx).audit_cache.borrow().flat.len());
        assert!(
            after > before,
            "the live page caught up: {before} -> {after}"
        );
    }

    /// A long audit page paints a window, and its view model survives a repaint.
    #[gpui::test]
    fn a_long_audit_page_paints_a_bounded_window(cx: &mut TestAppContext) {
        let (_, cx) = boot(cx, "window-small", 4);
        for _ in 0..4 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        let small_ms = median_frame(cx, 12);

        let (shell, cx) = boot(cx, "window-long", 400);
        for _ in 0..4 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        let builds_before = crate::runtime::audit_view::audit_builds();
        let rows_before = super::audit_rows_built();
        let long_ms = median_frame(cx, 12);
        let built = (super::audit_rows_built() - rows_before) as f64 / 12.0;
        eprintln!("AUDIT WINDOW small={small_ms:.2}ms long={long_ms:.2}ms built={built:.1}/frame");
        assert!(
            built < 80.0,
            "a 400-turn page built {built:.0} rows a frame: the window is not bounded"
        );
        assert_eq!(
            crate::runtime::audit_view::audit_builds(),
            builds_before,
            "a repaint that changes nothing must reuse the view model"
        );
        assert!(
            long_ms <= small_ms * 3.0 + 20.0,
            "a 400-turn page painted {long_ms:.2}ms a frame against {small_ms:.2}ms for four"
        );

        // The rows keep the exact stride the spacers stand in at.
        let row_h = cx.update(|_, cx| shell.read(cx).audit_turn_row_h());
        let second = cx
            .debug_bounds("audit-turn-2")
            .expect("the second row is built");
        let first = cx
            .debug_bounds("audit-turn-1")
            .expect("the first row is built");
        let stride = f32::from(second.origin.y) - f32::from(first.origin.y);
        assert!(
            (stride - row_h).abs() < 0.5,
            "the rows keep their {row_h}px stride: {stride:.1}px"
        );

        // The tail is reachable, and the top of the page is a spacer there.
        let turns = cx.update(|_, cx| shell.read(cx).audit_view().turns.len());
        let last_offset = super::AUDIT_LIST_PAD_Y + (turns - 1) as f32 * row_h;
        cx.update(|_, cx| {
            shell.update(cx, |this, _| {
                this.audit_scroll.set_offset(gpui_kit::point(
                    gpui_kit::px(0.0),
                    gpui_kit::px(-last_offset),
                ));
            })
        });
        for _ in 0..3 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        let last: &'static str = Box::leak(format!("audit-turn-{turns}").into_boxed_str());
        assert!(
            cx.debug_bounds(last).is_some(),
            "the last turn is built at the tail"
        );
        assert!(
            cx.debug_bounds("audit-turn-1").is_none(),
            "the top of the page is a spacer while the reader is at the tail"
        );
        assert_eq!(
            crate::runtime::audit_view::audit_builds(),
            builds_before,
            "scrolling must not rebuild the view model"
        );
    }

    /// The flat event table windows like the turn page: a long session builds
    /// the viewport's rows and reuses the flat model, instead of cloning every
    /// call and rebuilding one element per recorded event on every repaint.
    #[gpui::test]
    fn a_long_flat_table_paints_a_bounded_window(cx: &mut TestAppContext) {
        /// 400 turns, each with one call: the table holds 800 events.
        const EVENTS: usize = 800;

        let (shell, cx) = boot(cx, "flat-small", 4);
        cx.update(|_, cx| {
            shell.update(cx, |this, cx| {
                this.audit_table = true;
                this.audit_event = None;
                cx.notify();
            })
        });
        for _ in 0..4 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        let small_ms = median_frame(cx, 12);

        let (shell, cx) = boot(cx, "flat-long", 400);
        cx.update(|_, cx| {
            shell.update(cx, |this, cx| {
                this.audit_table = true;
                this.audit_event = None;
                cx.notify();
            })
        });
        for _ in 0..4 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        // `audit_builds` counts the view-model build, and the flat rows are
        // built in the same pass: a repaint that leaves it alone rebuilt neither.
        let builds_before = crate::runtime::audit_view::audit_builds();
        let rows_before = super::audit_flat_rows_built();
        let long_ms = median_frame(cx, 12);
        let built = (super::audit_flat_rows_built() - rows_before) as f64 / 12.0;
        eprintln!("AUDIT FLAT small={small_ms:.2}ms long={long_ms:.2}ms built={built:.1}/frame");
        assert!(
            built < 80.0,
            "an {EVENTS}-event table built {built:.0} rows a frame: the table is not windowed"
        );
        assert_eq!(
            crate::runtime::audit_view::audit_builds(),
            builds_before,
            "a repaint that changes nothing must reuse the flat model"
        );
        assert!(
            long_ms <= small_ms * 3.0 + 20.0,
            "an {EVENTS}-event table painted {long_ms:.2}ms a frame against {small_ms:.2}ms for eight"
        );

        // The scroller's thumb still spans the whole table: the newest row is at
        // the top and the oldest is 799 rows down at the exact row height.
        let row_h = cx.update(|_, cx| shell.read(cx).audit_flat_row_h());
        let full = EVENTS as f32 * row_h;
        assert!(
            cx.debug_bounds("audit-event-0").is_some(),
            "the newest event is built at the top"
        );
        let oldest: &'static str =
            Box::leak(format!("audit-event-{}", EVENTS - 1).into_boxed_str());
        assert!(
            cx.debug_bounds(oldest).is_none(),
            "the oldest event is far below the viewport"
        );
        cx.update(|_, cx| {
            shell.update(cx, |this, _| {
                this.audit_scroll
                    .set_offset(gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(-full)));
            })
        });
        for _ in 0..3 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        assert!(
            cx.debug_bounds(oldest).is_some(),
            "the oldest event is built at the tail"
        );
        assert!(
            cx.debug_bounds("audit-event-0").is_none(),
            "the top of the table is a spacer while the reader is at the tail"
        );
        assert_eq!(
            crate::runtime::audit_view::audit_builds(),
            builds_before,
            "scrolling must not rebuild the flat model"
        );

        // An active search reuses its admitted rows: one query change rebuilds
        // the scan once, and repainting or scrolling does not.
        let filters_before = super::audit_filter_builds();
        cx.update(|_, cx| {
            shell.update(cx, |this, cx| {
                this.audit_query = "bash".to_string();
                cx.notify();
            })
        });
        for _ in 0..4 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        assert_eq!(
            super::audit_filter_builds(),
            filters_before + 1,
            "one query change rescanned the filter more than once"
        );
        cx.update(|_, cx| {
            shell.update(cx, |this, _| {
                this.audit_scroll
                    .set_offset(gpui_kit::point(gpui_kit::px(0.0), gpui_kit::px(0.0)));
            })
        });
        for _ in 0..4 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        assert_eq!(
            super::audit_filter_builds(),
            filters_before + 1,
            "a repaint or a scroll rescanned the filter"
        );
    }
}
