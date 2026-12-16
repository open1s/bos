//! The GPUI renderer for declarative extension panels.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};

use gpui_kit::component::IndexPath;
use gpui_kit::component::button::Button;
use gpui_kit::component::combobox::{Combobox, ComboboxEvent, ComboboxState};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::searchable_list::{SearchableListItem, SearchableVec};
use gpui_kit::*;

use crate::extension::host::{PanelSurface, WebviewSpec};
use crate::i18n::{Lang, tr, tr_args};
use crate::theme;
use ferris_sdk::host_runtime::CallContext;
use ferris_sdk::types::ExtensionError;
use ferris_sdk::ui::{
    BadgeStyle, ButtonStyle, NotificationLevel, PanelLocation, ThemePalette, Tone, UiBadge,
    UiDocument, UiNode,
};

use super::{IconName, hairline_bottom, icon, txt};

/// The host palette with a panel's theme tokens layered over it.
struct Palette {
    page: u32,
    text: u32,
    muted: u32,
    faint: u32,
    border: u32,
    border_soft: u32,
    accent: u32,
    error: u32,
    success: u32,
    warn: u32,
    new_session_fill: u32,
    hover: u32,
}

impl Palette {
    fn new(theme: Option<&ThemePalette>) -> Self {
        let mut palette = Self {
            page: theme::page(),
            text: theme::text(),
            muted: theme::muted(),
            faint: theme::faint(),
            border: theme::border(),
            border_soft: theme::border_soft(),
            accent: theme::accent(),
            error: theme::error(),
            success: theme::success(),
            warn: theme::warn(),
            new_session_fill: theme::new_session_fill(),
            hover: theme::hover(),
        };
        if let Some(theme) = theme {
            for (token, slot) in [
                ("page", &mut palette.page),
                ("text", &mut palette.text),
                ("muted", &mut palette.muted),
                ("faint", &mut palette.faint),
                ("border", &mut palette.border),
                ("border-soft", &mut palette.border_soft),
                ("accent", &mut palette.accent),
                ("error", &mut palette.error),
                ("success", &mut palette.success),
                ("warn", &mut palette.warn),
                ("new-session-fill", &mut palette.new_session_fill),
                ("hover", &mut palette.hover),
            ] {
                if let Some(color) = theme.color(token) {
                    *slot = color;
                }
            }
        }
        palette
    }
}

/// One row of the installed-panel picker.
#[derive(Clone, Debug)]
struct PanelItem {
    /// Index into the view's `panels`, not into the filtered list.
    index: usize,
    label: String,
}

impl SearchableListItem for PanelItem {
    type Value = usize;

    fn title(&self) -> SharedString {
        SharedString::from(self.label.clone())
    }

    fn value(&self) -> &usize {
        &self.index
    }
}

/// Looks up a panel's surface in the current host generation.
type SurfaceResolver = Arc<dyn Fn(&str) -> Option<PanelSurface> + Send + Sync>;

/// Where a panel's rendered document and revision come from.
trait SurfaceStore: Send + Sync {
    /// The document and revision to draw.
    fn view(&self, panel_id: &str) -> Option<(UiDocument, u64)>;
    /// Apply a live card as the next frame.
    fn apply(&self, panel_id: &str, document: &UiDocument) -> Result<(UiDocument, u64), String>;
    /// Refuse an action stamped with a revision the surface moved past.
    fn accept(&self, panel_id: &str, revision: u64) -> Result<(), String>;
    /// The binding a control names, when the panel ships a binding table.
    fn binding(&self, panel_id: &str, key: &str) -> Option<ferris_sdk::surface::ActionBinding>;
    /// Replace the provider generation after a runtime rebind.
    fn renew(&self, panel_id: &str) -> Result<(), String>;
}

/// The production store, backed by the open extension host.
struct HostSurfaceStore;

impl SurfaceStore for HostSurfaceStore {
    fn view(&self, panel_id: &str) -> Option<(UiDocument, u64)> {
        crate::extension::host::surface_view(panel_id)
    }

    fn apply(&self, panel_id: &str, document: &UiDocument) -> Result<(UiDocument, u64), String> {
        crate::extension::host::surface_apply(panel_id, document)
    }

    fn accept(&self, panel_id: &str, revision: u64) -> Result<(), String> {
        crate::extension::host::surface_accept(panel_id, revision)
    }

    fn binding(&self, panel_id: &str, key: &str) -> Option<ferris_sdk::surface::ActionBinding> {
        crate::extension::host::surface_binding(panel_id, key)
    }

    fn renew(&self, panel_id: &str) -> Result<(), String> {
        crate::extension::host::surface_renew(panel_id)
    }
}

/// One extension panel surface in the settings dialog.
pub(crate) struct ExtensionPanelView {
    panels: Vec<PanelSurface>,
    selected: usize,
    /// The revision of the document on screen.
    revision: u64,
    /// Whether the document came from the surface host or a local fallback.
    host_backed: bool,
    /// Where the document and its revision come from.
    store: Arc<dyn SurfaceStore>,
    document: Option<UiDocument>,
    /// The last raw card the runtime served, kept so the periodic refresh can
    /// tell an unchanged card from a moved one without paying for a store
    /// round-trip (the store may normalize the document, so its copy does not
    /// compare equal to the raw one).
    raw_document: Option<UiDocument>,
    loading: bool,
    error: Option<String>,
    message: Option<String>,
    palette: Palette,
    /// Selected index per tabs path, so switching a tab is host state.
    tabs: std::collections::BTreeMap<String, usize>,
    /// The selected panel's package root, for `asset/…` images and icons.
    panel_root: Option<std::path::PathBuf>,
    /// The revision the controls currently on screen were rendered from.
    render_revision: u64,
    /// The language the picker's own labels are written in.
    lang: Lang,
    /// The installed-panel picker.
    picker: Option<Entity<ComboboxState<SearchableVec<PanelItem>>>>,
    /// Dropping this unsubscribes the picker, and a chosen row would then stop
    /// switching panels, so the view holds it for its whole life.
    picker_subscription: Option<Subscription>,
    /// Whether the chooser row above the document is drawn.
    show_picker: bool,
    /// Whether the runtime's live card has been requested for this selection.
    attempted: bool,
    /// Whether the card on screen is a drill-down served by a non-refresh
    /// action (a file diff, say). The auto-refresh must not clobber it: the
    /// reader stays on the diff until Back or Refresh returns to the live card.
    drilled: bool,
    /// Editable input state, keyed by node path.
    inputs: RefCell<BTreeMap<String, (String, Entity<InputState>)>>,
    /// Section open state, keyed by node path.
    sections: RefCell<BTreeMap<String, bool>>,
    /// Tree folder open state, keyed by node path; the document's default is
    /// recorded on first draw and the reader's toggle wins afterwards.
    trees: RefCell<BTreeMap<String, bool>>,
    /// Select dropdown open state, keyed by node path.
    selects: RefCell<BTreeMap<String, bool>>,
    /// The panel's own light palette, when the package named a theme.
    panel_theme: Option<ThemePalette>,
    /// The panel's own dark palette, when the package named one.
    panel_theme_dark: Option<ThemePalette>,
    /// How often the live card should be re-read, when the package asks.
    refresh_ms: Option<u64>,
    /// Whether a refresh timer is already scheduled for this view.
    refresh_pending: bool,
    /// How the view finds a panel's surface in the current host generation.
    surface_resolver: SurfaceResolver,
    /// The native webview rendering a VS Code view panel, once built.
    webview: Option<Entity<gpui_webview::WebView>>,
    /// The panel id the webview fields below belong to.
    webview_panel: Option<String>,
    /// The extension-host handle of the open page, for disposal.
    webview_handle: Option<String>,
    /// The runtime that owns the open page, for disposal on switch.
    webview_runtime: Option<Arc<dyn ferris_sdk::host_runtime::Runtime>>,
    /// The loopback URL the page is served at.
    webview_url: Option<String>,
    /// Whether the extension host is resolving the view.
    webview_loading: bool,
    /// Why the webview could not open, if it failed.
    webview_error: Option<String>,
    /// Whether a native webview build is queued for the next frame.
    webview_pending: bool,
    /// Whether the open page was created by the extension rather than resolved
    /// by the host. An extension page outlives the tab that shows it: the
    /// extension disposes it, so leaving the panel only detaches the view.
    webview_page_owned: bool,
}

impl ExtensionPanelView {
    /// Build a view over the panels the host currently offers.
    pub(crate) fn new(panels: Vec<PanelSurface>, lang: Lang) -> Self {
        let selected = panels
            .iter()
            .position(|panel| matches!(panel.visibility, ferris_sdk::ui::PanelVisibility::Visible))
            .unwrap_or(0);
        let panel_theme = panels.get(selected).and_then(|panel| panel.theme.clone());
        let panel_theme_dark = panels
            .get(selected)
            .and_then(|panel| panel.theme_dark.clone());
        let palette = Palette::new(panel_palette(&panel_theme, &panel_theme_dark));
        let panel_root = panels.get(selected).map(|panel| panel.root.clone());
        let refresh_ms = panels.get(selected).and_then(|panel| panel.refresh_ms);
        let mut view = Self {
            panels,
            selected,
            revision: 0,
            host_backed: false,
            store: Arc::new(HostSurfaceStore),
            document: None,
            raw_document: None,
            loading: false,
            error: None,
            message: None,
            palette,
            tabs: std::collections::BTreeMap::new(),
            panel_root,
            render_revision: 0,
            lang,
            picker: None,
            picker_subscription: None,
            show_picker: true,
            attempted: false,
            drilled: false,
            inputs: RefCell::new(BTreeMap::new()),
            sections: RefCell::new(BTreeMap::new()),
            trees: RefCell::new(BTreeMap::new()),
            selects: RefCell::new(BTreeMap::new()),
            panel_theme,
            panel_theme_dark,
            refresh_ms,
            refresh_pending: false,
            surface_resolver: Arc::new(crate::extension::live_panel),
            webview: None,
            webview_panel: None,
            webview_handle: None,
            webview_runtime: None,
            webview_url: None,
            webview_loading: false,
            webview_error: None,
            webview_pending: false,
            webview_page_owned: false,
        };
        if let Some(panel) = view.panels.get(selected).cloned()
            && let Some(document) = panel.initial.clone()
        {
            view.seed(&panel, &document);
        }
        view
    }

    #[cfg(test)]
    pub(crate) fn with_surface_resolver(mut self, resolver: SurfaceResolver) -> Self {
        self.surface_resolver = resolver;
        self
    }

    /// Hide the panel chooser: a dedicated tab shows its one panel directly.
    pub(crate) fn without_picker(mut self) -> Self {
        self.show_picker = false;
        self
    }

    /// The cached surface for one panel id, when this view holds it.
    pub(crate) fn panel_surface(&self, panel_id: &str) -> Option<PanelSurface> {
        self.panels
            .iter()
            .find(|panel| panel.panel_id == panel_id)
            .cloned()
    }

    /// The panels this view offers, as (qualified id, title) pairs the Start
    /// launcher draws one tile per panel. Read from the cached view so the
    /// launcher never pays for a host scan on a render.
    pub(crate) fn panel_tiles(&self) -> Vec<(String, String)> {
        self.panels
            .iter()
            .map(|panel| (panel.panel_id.clone(), panel.title.clone()))
            .collect()
    }

    /// Open one panel by its qualified id: select it, or refresh it when it is
    /// already the selected one.
    #[allow(dead_code)]
    pub(crate) fn select_panel_by_id(&mut self, panel_id: &str, cx: &mut Context<Self>) {
        let Some(index) = self
            .panels
            .iter()
            .position(|panel| panel.panel_id == panel_id)
        else {
            return;
        };
        if index == self.selected {
            self.refresh(cx);
        } else {
            self.select(index, cx);
        }
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.panels.len() || index == self.selected {
            return;
        }
        self.clear_webview();
        self.selected = index;
        self.revision = 0;
        self.host_backed = false;
        self.document = None;
        self.raw_document = None;
        self.error = None;
        self.message = None;
        self.loading = false;
        self.attempted = false;
        self.refresh_ms = self.panels[index].refresh_ms;
        self.panel_root = Some(self.panels[index].root.clone());
        self.panel_theme = self.panels[index].theme.clone();
        self.panel_theme_dark = self.panels[index].theme_dark.clone();
        self.palette = Palette::new(panel_palette(&self.panel_theme, &self.panel_theme_dark));
        let panel = self.panels[index].clone();
        if let Some(document) = panel.initial.clone() {
            self.seed(&panel, &document);
        } else {
            self.load(cx);
        }
        cx.notify();
    }

    /// The picker's rows, in the order the view holds the panels.
    fn picker_items(panels: &[PanelSurface]) -> Vec<PanelItem> {
        panels
            .iter()
            .enumerate()
            .map(|(index, panel)| PanelItem {
                index,
                label: format!("{} · {}", panel.title, location_label(panel.location)),
            })
            .collect()
    }

    /// Build the picker on the first frame.
    fn ensure_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.is_some() || self.panels.is_empty() {
            return;
        }
        let items = SearchableVec::new(Self::picker_items(&self.panels));
        let selected = vec![IndexPath::default().row(self.selected)];
        let picker = cx.new(|cx| {
            ComboboxState::new(items, selected, window, cx)
                .searchable(true)
                .multiple(false)
        });
        // The row carries the panel's own index, so a filtered list's row
        // number can never be mistaken for a panel one.
        let subscription = cx.subscribe(
            &picker,
            |this, _picker, event: &ComboboxEvent<SearchableVec<PanelItem>>, cx| {
                let values = match event {
                    ComboboxEvent::Change(values) | ComboboxEvent::Confirm(values) => values,
                };
                if let Some(index) = values.first().copied() {
                    this.select(index, cx);
                }
            },
        );
        self.picker = Some(picker);
        self.picker_subscription = Some(subscription);
    }

    fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if self.should_fetch() {
            self.load(cx);
        }
    }

    /// Whether this frame should request the runtime's card.
    fn should_fetch(&self) -> bool {
        !self.attempted
            && !self.loading
            && !self
                .panels
                .get(self.selected)
                .is_some_and(|panel| panel.webview.is_some())
    }

    /// Fetch the runtime's live card again.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self
            .panels
            .get(self.selected)
            .is_some_and(|panel| panel.webview.is_some())
        {
            // A webview panel reopens from the extension host rather than
            // serving a declarative card.
            self.clear_webview();
            cx.notify();
            return;
        }
        self.drilled = false;
        self.error = None;
        self.message = None;
        if self.loading {
            return;
        }
        self.attempted = false;
        self.load(cx);
    }

    /// The periodic re-read: keep the live card fresh without pulling the
    /// reader off a drill-down. Unlike the manual refresh, it leaves the
    /// drilled flag set, so a file diff stays on screen across ticks.
    fn tick_refresh(&mut self, cx: &mut Context<Self>) {
        if self
            .panels
            .get(self.selected)
            .is_some_and(|panel| panel.webview.is_some())
        {
            return;
        }
        if !self.loading {
            self.attempted = false;
            self.load_with(cx, true);
        }
    }

    /// Arm the next live re-read, when the package declared an interval.
    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        let Some(ms) = self.refresh_ms else {
            return;
        };
        if self.refresh_pending {
            return;
        }
        self.refresh_pending = true;
        let interval = std::time::Duration::from_millis(ms.clamp(250, 60_000));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(interval).await;
            let _ = this.update(cx, |this, cx| {
                this.refresh_pending = false;
                this.tick_refresh(cx);
            });
        })
        .detach();
    }

    /// The editable state for one input node.
    fn input_for(
        &self,
        path: &str,
        value: &str,
        placeholder: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let existing = self.inputs.borrow().get(path).cloned();
        if let Some((declared, entity)) = existing {
            if declared != value {
                let focused = entity.read(cx).focus_handle(cx).is_focused(window);
                if focused {
                    return entity;
                }
                entity.update(cx, |state, cx| state.set_value(value, window, cx));
                self.inputs
                    .borrow_mut()
                    .insert(path.to_string(), (value.to_string(), entity.clone()));
            }
            return entity;
        }
        let entity = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder.to_string()));
        if !value.is_empty() {
            entity.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        self.inputs
            .borrow_mut()
            .insert(path.to_string(), (value.to_string(), entity.clone()));
        entity
    }

    /// The text a panel input currently holds.
    fn input_value(&self, path: &str, cx: &Context<Self>) -> String {
        self.inputs
            .borrow()
            .get(path)
            .map(|(_, entity)| entity.read(cx).value().to_string())
            .unwrap_or_default()
    }

    /// A semantic tone from the active panel palette.
    fn tone_color(&self, tone: Tone) -> u32 {
        match tone {
            Tone::Neutral => self.palette.text,
            Tone::Muted => self.palette.muted,
            Tone::Faint => self.palette.faint,
            Tone::Accent => self.palette.accent,
            Tone::Success => self.palette.success,
            Tone::Warning => self.palette.warn,
            Tone::Error => self.palette.error,
        }
    }

    /// Report a failed live fetch.
    fn live_failure(&mut self, error: String) {
        if self.document.is_some() {
            self.message = Some(tr_args(
                self.lang,
                "right.extensions.liveFailed",
                &[("error", error)],
            ));
            self.error = None;
        } else {
            self.error = Some(error);
        }
    }

    /// Seed the view from the surface host, or from the declared view when no
    /// host is open.
    fn seed(&mut self, panel: &PanelSurface, document: &UiDocument) {
        self.revision = 0;
        self.host_backed = false;
        self.drilled = false;
        self.raw_document = None;
        if let Some((document, revision)) = self.store.view(&panel.panel_id) {
            self.document = Some(document);
            self.revision = revision;
            self.host_backed = true;
            self.error = None;
            return;
        }
        let report = document.validate(&panel.owner);
        if report.is_valid() {
            self.document = Some(document.clone());
            self.revision = 1;
            self.error = None;
        } else {
            self.error = Some(
                report
                    .errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; "),
            );
        }
    }

    /// Apply a live card through the surface host, falling back to a local
    /// validation when the host is not open.
    /// Apply a periodic-refresh card, skipping an identical one. Replacing an
    /// unchanged document rebuilds the tree and resets scroll and focus (the
    /// jitter the reader sees on every tick), so a card that did not move is
    /// left alone. Actions still go through apply_live directly.
    fn apply_refresh(&mut self, panel: &PanelSurface, document: UiDocument) {
        if self.raw_document.as_ref() == Some(&document) {
            return;
        }
        self.apply_live(panel, document);
    }

    fn apply_live(&mut self, panel: &PanelSurface, document: UiDocument) {
        self.raw_document = Some(document.clone());
        match self.store.apply(&panel.panel_id, &document) {
            Ok((document, revision)) => {
                self.document = Some(document);
                self.revision = revision;
                self.host_backed = true;
                self.error = None;
                self.message = None;
            }
            Err(error) => {
                if !self.host_backed {
                    let report = document.validate(&panel.owner);
                    if report.is_valid() {
                        self.document = Some(document);
                        self.revision += 1;
                        self.error = None;
                        self.message = None;
                        return;
                    }
                }
                self.live_failure(error);
            }
        }
    }

    /// Replace the current immutable surface projection without throwing away
    /// the user's selected panel, drill state or per-panel interaction state.
    pub(crate) fn replace_surfaces(&mut self, panels: Vec<PanelSurface>, cx: &mut Context<Self>) {
        let selected_id = self
            .panels
            .get(self.selected)
            .map(|panel| panel.panel_id.clone());
        // A page the extension just created opens the way VS Code reveals one:
        // the newest page takes the selection, while pages already listed leave
        // the reader on the panel they chose.
        let opened = panels
            .iter()
            .filter(|panel| matches!(panel.webview, Some(WebviewSpec::Page { .. })))
            .map(|panel| panel.panel_id.clone())
            .filter(|id| !self.panels.iter().any(|panel| panel.panel_id == *id))
            .next_back();
        self.panels = panels;
        self.selected = opened
            .and_then(|id| self.panels.iter().position(|panel| panel.panel_id == id))
            .or_else(|| {
                selected_id.and_then(|id| {
                    self.panels.iter().position(|panel| panel.panel_id == id)
                })
            })
            .unwrap_or_else(|| self.selected.min(self.panels.len().saturating_sub(1)));
        if let Some(panel) = self.panels.get(self.selected).cloned() {
            self.rebind(&panel);
            if panel.webview.is_some() {
                let same_page = self.webview_panel.as_deref() == Some(panel.panel_id.as_str())
                    && self
                        .webview_runtime
                        .as_ref()
                        .is_none_or(|runtime| Arc::ptr_eq(runtime, &panel.runtime));
                if !same_page {
                    self.clear_webview();
                }
            } else {
                self.clear_webview();
                self.load_with(cx, true);
            }
        } else {
            self.selected = 0;
            self.clear_webview();
            self.document = None;
            self.error = None;
            self.message = None;
            self.loading = false;
            self.attempted = false;
            self.drilled = false;
        }
        cx.notify();
    }

    /// Release the native view and close the extension page that owned it.
    fn clear_webview(&mut self) {
        if let (Some(runtime), Some(handle)) =
            (self.webview_runtime.take(), self.webview_handle.take())
        {
            // A host-resolved view belongs to the tab that opened it; a page
            // the extension created stays open until the extension disposes it.
            if !self.webview_page_owned {
                runtime.dispose_webview(&handle);
            }
        }
        self.webview = None;
        self.webview_panel = None;
        self.webview_handle = None;
        self.webview_url = None;
        self.webview_loading = false;
        self.webview_error = None;
        self.webview_pending = false;
        self.webview_page_owned = false;
    }

    /// Show or hide the native webview without dropping the loaded page. The
    /// native view is not part of GPUI's paint, so a view that leaves the
    /// render tree stays visible over the pane that replaced it until it is
    /// told to hide, and it has to be told to show again because a hidden
    /// webview skips its own prepaint.
    pub(crate) fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        let Some(webview) = self.webview.clone() else {
            return;
        };
        if webview.read(cx).visible() == visible {
            return;
        }
        webview.update(cx, |view, _| {
            let _ = view.set_visible(visible);
        });
    }

    /// Ask the extension host to resolve a view panel into a loopback page.
    fn start_webview(&mut self, panel: &PanelSurface, cx: &mut Context<Self>) {
        let Some(webview) = panel.webview.clone() else {
            return;
        };
        self.clear_webview();
        self.webview_panel = Some(panel.panel_id.clone());
        let stored = panel.clone();
        let resolve = Arc::clone(&self.surface_resolver);
        match webview {
            WebviewSpec::View { view_type } => {
                self.webview_loading = true;
                cx.spawn(async move |this, cx| {
                    // A tab opened before a host rebuild still holds the retired
                    // generation, which reports only that it is shut down; open
                    // the page on the live generation instead.
                    let Some(panel) = live_surface(&stored, &*resolve) else {
                        let _ = this.update(cx, |this, cx| {
                            this.webview_loading = false;
                            this.webview_error = Some("panel is no longer available".to_string());
                            cx.notify();
                        });
                        return;
                    };
                    let runtime = Arc::clone(&panel.runtime);
                    let title = panel.title.clone();
                    let panel_id = Some(panel.panel_id.clone());
                    let requested = Arc::clone(&runtime);
                    let result = crate::extension::run_on_tokio(async move {
                        requested.open_webview_view(&view_type, &title).await
                    })
                    .await;
                    let _ = this.update(cx, |this, cx| {
                        this.webview_loading = false;
                        match result {
                            Ok(surface) => {
                                this.rebind(&panel);
                                this.webview_panel = panel_id;
                                this.webview_runtime = Some(runtime);
                                this.webview_handle = Some(surface.handle);
                                this.webview_url = Some(surface.url);
                            }
                            Err(error) => {
                                this.webview_error = Some(error.to_string());
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            WebviewSpec::Page { handle, url } => {
                self.webview_runtime = Some(Arc::clone(&panel.runtime));
                self.webview_handle = Some(handle);
                self.webview_url = Some(url);
                self.webview_page_owned = true;
            }
        }
    }

    /// Queue the native view build for the next deferred frame.
    fn ensure_webview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if cfg!(test)
            || self.webview.is_some()
            || self.webview_pending
            || self.webview_url.is_none()
        {
            return;
        }
        self.webview_pending = true;
        let view = cx.entity();
        window.defer(cx, move |window, cx| {
            view.update(cx, |this, cx| this.build_webview(window, cx));
        });
    }

    /// Attach the native webview to the loopback URL of the open page.
    fn build_webview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.webview_pending = false;
        if self.webview.is_some() {
            return;
        }
        let Some(url) = self.webview_url.clone() else {
            return;
        };
        let user_agent = if cfg!(target_os = "macos") {
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Safari/605.1.15"
        } else if cfg!(target_os = "windows") {
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36"
        } else {
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36"
        };
        let builder = wry::WebViewBuilder::new().with_user_agent(user_agent);
        match gpui_webview::WebView::build(builder, window, cx) {
            Ok(view) => {
                let entity = cx.new(|_| view);
                entity.update(cx, |view, _| view.load_url(&url));
                self.webview = Some(entity);
            }
            Err(error) => {
                self.webview_error = Some(format!("the webview could not be created: {error}"));
            }
        }
        cx.notify();
    }

    /// Point the view's copy of a panel at the runtime that just answered.
    fn rebind(&mut self, surface: &PanelSurface) {
        if let Some(index) = self
            .panels
            .iter()
            .position(|panel| panel.panel_id == surface.panel_id)
        {
            self.panels[index] = surface.clone();
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.load_with(cx, false);
    }

    /// A quiet load is the periodic re-read: it must not flash the loading row
    /// or otherwise disturb the frame, so the reader sees a steady card even
    /// while the data underneath moves.
    fn load_with(&mut self, cx: &mut Context<Self>, quiet: bool) {
        let Some(panel) = self.panels.get(self.selected).cloned() else {
            return;
        };
        if panel.webview.is_some() {
            return;
        }
        if !quiet {
            self.loading = true;
        }
        self.attempted = true;
        self.error = None;
        self.message = None;
        let resolve = Arc::clone(&self.surface_resolver);
        cx.spawn(async move |this, cx| {
            // A rebuild can land between the view being built and the first
            // frame that needs the document, so resolve the generation here.
            let Some(panel) = live_surface(&panel, &*resolve) else {
                let _ = this.update(cx, |this, cx| {
                    this.loading = false;
                    this.live_failure("panel is no longer available".to_string());
                    cx.notify();
                });
                return;
            };
            let lease = match panel.acquire_request_lease() {
                Ok(lease) => lease,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        this.loading = false;
                        this.live_failure(format!("panel generation is no longer active: {error}"));
                        cx.notify();
                    });
                    return;
                }
            };
            let runtime = Arc::clone(&panel.runtime);
            let contribution = panel.contribution_id.clone();
            let outcome = crate::extension::run_on_tokio(async move {
                let _lease = lease;
                runtime.panel(&contribution).await
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                this.rebind(&panel);
                let _ = this.store.renew(&panel.panel_id);
                this.loading = false;
                if this.drilled {
                    cx.notify();
                    return;
                }
                match outcome {
                    Ok(value) => match serde_json::from_value::<UiDocument>(value) {
                        Ok(document) => this.apply_refresh(&panel, document),
                        Err(error) => {
                            this.live_failure(format!("panel document is not valid: {error}"))
                        }
                    },
                    Err(error) => this.live_failure(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn dispatch(&mut self, action: &str, payload: Value, cx: &mut Context<Self>) {
        let Some(mut panel) = self.panels.get(self.selected).cloned() else {
            return;
        };
        let mut action = action.to_string();
        while let Some((head, rest)) = action.split_once('\u{1f}') {
            let Some(next) = self
                .panels
                .iter()
                .find(|panel| panel.panel_id == head)
                .cloned()
            else {
                break;
            };
            panel = next;
            action = rest.to_string();
        }
        let accepted = if self.host_backed {
            self.store.accept(&panel.panel_id, self.render_revision)
        } else if self.render_revision == self.revision {
            Ok(())
        } else {
            Err(format!(
                "stale action at revision {}; the panel is at {}",
                self.render_revision, self.revision
            ))
        };
        if let Err(error) = accepted {
            self.error = Some(error);
            cx.notify();
            return;
        }
        let mut call_name = action.clone();
        let mut descriptor = panel
            .tools
            .iter()
            .find(|descriptor| descriptor.id.as_str() == action.as_str())
            .cloned();
        if descriptor.is_none()
            && let Some(binding) = self.store.binding(&panel.panel_id, &action)
        {
            let local = binding.capability.rsplit('/').next().unwrap_or_default();
            match panel
                .tools
                .iter()
                .find(|descriptor| {
                    descriptor.id.as_str() == local
                        || descriptor.id.as_str() == binding.capability
                        || descriptor.id.as_str().ends_with(&format!("__{local}"))
                })
                .cloned()
            {
                Some(found) => {
                    call_name = found.id.as_str().to_string();
                    descriptor = Some(found);
                }
                None => {
                    self.error = Some(format!(
                        "binding {action:?} names {}, which has no tool in this panel",
                        binding.capability
                    ));
                    cx.notify();
                    return;
                }
            }
        }
        if let Some(descriptor) = &descriptor {
            let scope = ferris_sdk::capability::call_scope(&payload, panel.workspace.as_deref());
            if let Err(error) = ferris_sdk::capability::authorize_each(
                &panel.policy,
                panel.owner.as_str(),
                panel.trust,
                &descriptor.capabilities,
                &scope,
            ) {
                self.error = Some(error.to_string());
                cx.notify();
                return;
            }
        }
        let revision = self.render_revision;
        // §9's UI row: the host announces that a panel action was routed.
        crate::extension::publish(
            crate::extension::topics::UI_ACTION,
            serde_json::json!({
                "extension": panel.owner.as_str(),
                "panel": panel.panel_id,
                "action": action.clone(),
                "revision": revision,
            }),
        );
        let resolve = Arc::clone(&self.surface_resolver);
        // A non-refresh action drills into a detail card; the auto-refresh
        // must leave it on screen until the reader returns.
        let drills = action != "refresh";
        self.message = Some("Running…".to_string());
        cx.spawn(async move |this, cx| {
            let action_for_call = call_name;
            // The card may have outlived the generation that served it; asking
            // the retired handle would only report that it is gone.
            let Some(surface) = live_surface(&panel, &*resolve) else {
                let _ = this.update(cx, |this, cx| {
                    this.message = None;
                    this.error = Some("panel is no longer available".to_string());
                    cx.notify();
                });
                return;
            };
            let lease = match surface.acquire_request_lease() {
                Ok(lease) => lease,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        this.message = None;
                        this.error = Some(format!("panel generation is no longer active: {error}"));
                        cx.notify();
                    });
                    return;
                }
            };
            let requires_tool = descriptor.is_some();
            let current_descriptor = surface
                .tools
                .iter()
                .find(|descriptor| descriptor.id.as_str() == action_for_call.as_str());
            if requires_tool && current_descriptor.is_none() {
                let _ = this.update(cx, |this, cx| {
                    this.message = None;
                    this.error =
                        Some("panel tool is no longer contributed by this generation".to_string());
                    cx.notify();
                });
                return;
            }
            if let Some(current) = current_descriptor {
                let scope =
                    ferris_sdk::capability::call_scope(&payload, surface.workspace.as_deref());
                if let Err(error) = ferris_sdk::capability::authorize_each(
                    &surface.policy,
                    surface.owner.as_str(),
                    surface.trust,
                    &current.capabilities,
                    &scope,
                ) {
                    let _ = this.update(cx, |this, cx| {
                        this.message = None;
                        this.error = Some(error.to_string());
                        cx.notify();
                    });
                    return;
                }
            }
            let fresh_surface = surface.clone();
            let context = CallContext::new(
                surface.owner.clone(),
                format!("panel:{}", surface.panel_id),
                surface.workspace.clone(),
                30_000,
            );
            let outcome = crate::extension::run_on_tokio(async move {
                let _lease = lease;
                let runtime = surface.runtime.clone();
                match runtime
                    .call_tool(&action_for_call, payload.clone(), &context)
                    .await
                {
                    Err(ExtensionError::NotFound { .. }) => {
                        runtime.command(&action_for_call, payload).await
                    }
                    other => other,
                }
            })
            .await;
            let _ = this.update(cx, |this, cx| {
                this.rebind(&fresh_surface);
                let _ = this.store.renew(&fresh_surface.panel_id);
                this.message = None;
                match outcome {
                    Ok(value) => {
                        if let Ok(document) = serde_json::from_value::<UiDocument>(value.clone()) {
                            this.drilled = drills;
                            this.apply_live(&panel, document);
                        } else {
                            this.message = Some(summarize(&value));
                        }
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// One inline mark: plain coloured text, an outlined chip, or a filled
    /// chip, with an optional leading catalog icon.
    fn render_badge(&self, badge: &UiBadge) -> AnyElement {
        let color = self.tone_color(badge.tone);
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(3.0))
            .flex_shrink_0();
        if let Some(name) = badge.icon.as_deref().and_then(catalog_icon) {
            row = row.child(icon(name, 12.0, color).into_any_element());
        }
        match badge.style {
            BadgeStyle::Plain => row
                .child(txt(badge.text.clone(), 11.5, color))
                .into_any_element(),
            BadgeStyle::Chip => row
                .h(px(20.0))
                .px(px(6.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(color))
                .child(txt(badge.text.clone(), 11.0, color))
                .into_any_element(),
            BadgeStyle::Filled => row
                .h(px(20.0))
                .px(px(6.0))
                .rounded(px(6.0))
                .bg(rgb(self.palette.new_session_fill))
                .child(txt(badge.text.clone(), 11.0, color))
                .into_any_element(),
        }
    }

    fn render_node(
        &self,
        node: &UiNode,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            UiNode::Container { children } | UiNode::Column { children } => {
                let mut column = div().flex().flex_col().gap(px(8.0)).w_full();
                for (index, child) in children.iter().enumerate() {
                    column = column.child(self.render_node(
                        child,
                        &format!("{path}-{index}"),
                        window,
                        cx,
                    ));
                }
                column.into_any_element()
            }
            UiNode::Row { children, pad_x } => {
                let mut row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .px(px(f32::from(*pad_x)));
                for (index, child) in children.iter().enumerate() {
                    row =
                        row.child(self.render_node(child, &format!("{path}-{index}"), window, cx));
                }
                row.into_any_element()
            }
            UiNode::Text { text, tone } => {
                txt(text.clone(), 13.0, self.tone_color(*tone)).into_any_element()
            }
            UiNode::Heading { text, level, tone } => {
                let size = match level {
                    1 => 21.0,
                    2 => 19.0,
                    3 => 18.0,
                    4 => 16.0,
                    _ => 14.0,
                };
                txt(text.clone(), size, self.tone_color(*tone))
                    .font_weight(FontWeight::SEMIBOLD)
                    .into_any_element()
            }
            UiNode::Markdown { text } => {
                txt(text.clone(), 13.0, self.palette.text).into_any_element()
            }
            UiNode::Button {
                label,
                action,
                style,
                icon: leading,
            } => {
                let (fill, ink) = match style {
                    ButtonStyle::Primary => (self.palette.accent, self.palette.page),
                    ButtonStyle::Danger => (self.palette.error, self.palette.page),
                    ButtonStyle::Ghost => (self.palette.page, self.palette.muted),
                    ButtonStyle::Secondary => (self.palette.new_session_fill, self.palette.text),
                };
                let action = action.clone();
                let mut content = div().flex().flex_row().items_center().gap(px(6.0));
                if let Some(name) = leading.as_deref().and_then(catalog_icon) {
                    content = content.child(icon(name, 14.0, ink).into_any_element());
                }
                content = content.child(txt(label.clone(), 13.0, ink));
                Button::new(format!("extension-action-{path}"))
                    .debug_selector(|| format!("extension-action-{path}"))
                    .accessibility_label(label.clone())
                    .px(px(12.0))
                    .h(px(30.0))
                    .rounded(px(8.0))
                    .bg(rgb(fill))
                    .border_1()
                    .border_color(rgb(self.palette.border_soft))
                    .child(content)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.dispatch(&action, json!({}), cx)
                    }))
                    .into_any_element()
            }
            UiNode::Input {
                label,
                value,
                placeholder,
                action,
                icon: trailing,
                submit_label,
                submit_icon,
            } => {
                let entity = self.input_for(path, value, placeholder, window, cx);
                let read_path = path.to_string();
                let mut field = div()
                    .debug_selector(|| format!("extension-input-{path}"))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .h(px(36.0))
                    .px(px(10.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(rgb(self.palette.border_soft))
                    .bg(rgb(self.palette.page))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&entity).appearance(false).w_full()),
                    );
                if let Some(name) = trailing.as_deref().and_then(catalog_icon) {
                    field = field.child(icon(name, 14.0, self.palette.muted).into_any_element());
                }
                let key_path = path.to_string();
                let key_action = action.clone();
                let enter_submits = submit_label.is_empty();
                field = field.on_key_down(cx.listener(
                    move |this, event: &KeyDownEvent, _window, cx| {
                        let keystroke = &event.keystroke;
                        if keystroke.key != "enter" || keystroke.modifiers.shift {
                            return;
                        }
                        if keystroke.modifiers.platform || enter_submits {
                            let text = this.input_value(&key_path, cx);
                            this.dispatch(&key_action, json!({ "value": text }), cx);
                            cx.stop_propagation();
                        }
                    },
                ));
                let mut column = div().flex().flex_col().gap(px(4.0)).w_full();
                if !label.is_empty() {
                    column = column.child(txt(label.clone(), 12.0, self.palette.muted));
                }
                let mut row = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .child(field);
                if !submit_label.is_empty() || submit_icon.is_some() {
                    let action = action.clone();
                    let mut face = div().flex().flex_row().items_center().gap(px(6.0));
                    if let Some(name) = submit_icon.as_deref().and_then(catalog_icon) {
                        face = face.child(icon(name, 14.0, self.palette.page).into_any_element());
                    }
                    if !submit_label.is_empty() {
                        face = face.child(txt(submit_label.clone(), 12.0, self.palette.page));
                    }
                    let a11y = if submit_label.is_empty() {
                        submit_icon.clone().unwrap_or_else(|| "Submit".to_string())
                    } else {
                        submit_label.clone()
                    };
                    row = row.child(
                        Button::new(format!("extension-apply-{path}"))
                            .debug_selector(|| format!("extension-apply-{path}"))
                            .accessibility_label(a11y)
                            .px(px(10.0))
                            .h(px(36.0))
                            .rounded(px(8.0))
                            .bg(rgb(self.palette.accent))
                            .child(face)
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                let text = this.input_value(&read_path, cx);
                                this.dispatch(&action, json!({ "value": text }), cx)
                            })),
                    );
                }
                column.child(row).into_any_element()
            }
            UiNode::Select {
                label,
                value,
                options,
                action,
            } => {
                let is_open = *self
                    .selects
                    .borrow_mut()
                    .entry(path.to_string())
                    .or_insert(false);
                let current = options
                    .iter()
                    .find(|option| option.value == *value)
                    .map(|option| option.label.clone())
                    .unwrap_or_else(|| {
                        if value.is_empty() {
                            label.clone()
                        } else {
                            value.clone()
                        }
                    });
                let toggle = path.to_string();
                let next = !is_open;
                let mut column = div().flex().flex_col().gap(px(4.0)).w_full();
                if !label.is_empty() {
                    column = column.child(txt(label.clone(), 12.0, self.palette.muted));
                }
                column = column.child(
                    Button::new(format!("extension-select-{path}"))
                        .debug_selector(|| format!("extension-select-{path}"))
                        .accessibility_label(current.clone())
                        .w_full()
                        .h(px(34.0))
                        .px(px(10.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(rgb(self.palette.border_soft))
                        .bg(rgb(self.palette.page))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().flex_1().min_w_0().child(txt(
                            current,
                            13.0,
                            self.palette.text,
                        )))
                        .child(
                            icon(IconName::ChevronDown, 14.0, self.palette.muted)
                                .into_any_element(),
                        )
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.selects.borrow_mut().insert(toggle.clone(), next);
                            cx.notify();
                        })),
                );
                if is_open {
                    let mut menu = div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .w_full()
                        .p(px(4.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(rgb(self.palette.border_soft))
                        .bg(rgb(self.palette.page));
                    for option in options {
                        let selected = option.value == *value;
                        let action = action.clone();
                        let option_value = option.value.clone();
                        let close_path = path.to_string();
                        let mut option_row =
                            Button::new(format!("extension-option-{path}-{}", option.value))
                                .debug_selector(|| {
                                    format!("extension-option-{path}-{}", option.value)
                                })
                                .accessibility_label(option.label.clone())
                                .w_full()
                                .h(px(28.0))
                                .px(px(8.0))
                                .rounded(px(6.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0));
                        if selected {
                            option_row = option_row.bg(rgb(self.palette.new_session_fill));
                        }
                        option_row = option_row.child(txt(
                            option.label.clone(),
                            12.0,
                            if selected {
                                self.palette.accent
                            } else {
                                self.palette.text
                            },
                        ));
                        if selected {
                            option_row = option_row.child(
                                icon(IconName::Check, 12.0, self.palette.accent).into_any_element(),
                            );
                        }
                        menu = menu.child(option_row.on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.selects.borrow_mut().insert(close_path.clone(), false);
                                this.dispatch(
                                    &action,
                                    json!({ "value": option_value.clone() }),
                                    cx,
                                );
                            },
                        )));
                    }
                    column = column.child(menu);
                }
                column.into_any_element()
            }
            UiNode::Checkbox {
                label,
                checked,
                action,
            } => {
                let action = action.clone();
                let next = !*checked;
                Button::new(format!("extension-check-{path}"))
                    .debug_selector(|| format!("extension-check-{path}"))
                    .accessibility_label(label.clone())
                    .h(px(26.0))
                    .px(px(6.0))
                    .rounded(px(6.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(if *checked {
                        icon(IconName::Check, 14.0, self.palette.accent).into_any_element()
                    } else {
                        div()
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(rgb(self.palette.border))
                            .into_any_element()
                    })
                    .child(txt(label.clone(), 13.0, self.palette.text))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.dispatch(&action, json!({ "checked": next }), cx)
                    }))
                    .into_any_element()
            }
            UiNode::List { items } => {
                let mut list = div().flex().flex_col().gap(px(2.0)).w_full();
                for (index, item) in items.iter().enumerate() {
                    let mut content = div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .w_full()
                        .min_w_0();
                    if let Some(name) = item.icon.as_deref().and_then(catalog_icon) {
                        content = content.child(
                            icon(
                                name,
                                14.0,
                                file_icon_color(
                                    item.icon.as_deref().unwrap_or(""),
                                    self.palette.muted,
                                ),
                            )
                            .into_any_element(),
                        );
                    }
                    content = content.child(txt(item.title.clone(), 13.0, self.palette.text));
                    content = content.child(div().flex_1().min_w_0().child(txt(
                        item.detail.clone(),
                        11.0,
                        self.palette.faint,
                    )));
                    for badge in &item.badges {
                        content = content.child(self.render_badge(badge));
                    }
                    if let Some(action) = &item.action {
                        let action = action.clone();
                        list = list.child(
                            Button::new(format!("extension-list-{path}-{index}"))
                                .debug_selector(|| format!("extension-list-{path}-{index}"))
                                .w_full()
                                .px(px(8.0))
                                .py(px(6.0))
                                .rounded(px(7.0))
                                .child(content)
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.dispatch(&action, json!({ "index": index }), cx)
                                })),
                        );
                    } else {
                        list = list.child(
                            div()
                                .id(SharedString::from(format!("extension-list-{path}-{index}")))
                                .w_full()
                                .px(px(8.0))
                                .py(px(6.0))
                                .rounded(px(7.0))
                                .child(content),
                        );
                    }
                }
                list.into_any_element()
            }
            UiNode::Section {
                title,
                open,
                children,
            } => {
                let is_open = {
                    let mut sections = self.sections.borrow_mut();
                    *sections.entry(path.to_string()).or_insert(*open)
                };
                let toggle = path.to_string();
                let next = !is_open;
                let mut section = div().flex().flex_col().gap(px(6.0)).w_full();
                section = section.child(
                    Button::new(format!("extension-section-{path}"))
                        .debug_selector(|| format!("extension-section-{path}"))
                        .accessibility_label(title.clone())
                        .w_full()
                        .px(px(2.0))
                        .h(px(28.0))
                        .bg(rgb(self.palette.page))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    icon(
                                        if is_open {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        },
                                        12.0,
                                        self.palette.muted,
                                    )
                                    .into_any_element(),
                                )
                                .child(txt(title.clone(), 13.0, self.palette.text)),
                        )
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.sections.borrow_mut().insert(toggle.clone(), next);
                            cx.notify();
                        })),
                );
                if is_open {
                    let mut body = div().flex().flex_col().gap(px(6.0)).w_full().pl(px(14.0));
                    for (index, child) in children.iter().enumerate() {
                        body = body.child(self.render_node(
                            child,
                            &format!("{path}-{index}"),
                            window,
                            cx,
                        ));
                    }
                    section = section.child(body);
                }
                section.into_any_element()
            }
            UiNode::Table {
                columns,
                rows,
                widths,
            } => {
                let mut table = div().flex().flex_col().w_full();
                let mut header = div().flex().flex_row().gap(px(8.0)).w_full().pb(px(3.0));
                for (index, column) in columns.iter().enumerate() {
                    let weight = widths.get(index).copied().unwrap_or(1.0).max(0.01);
                    header = header.child(
                        div()
                            .flex_grow(weight)
                            .flex_basis(px(0.0))
                            .min_w_0()
                            .child(txt(column.clone(), 11.0, self.palette.muted)),
                    );
                }
                table = table
                    .child(hairline_bottom(header).border_color(rgb(self.palette.border_soft)));
                for row in rows {
                    let mut line = div().flex().flex_row().gap(px(8.0)).w_full().py(px(3.0));
                    for (index, cell) in row.iter().enumerate() {
                        let weight = widths.get(index).copied().unwrap_or(1.0).max(0.01);
                        line = line.child(
                            div()
                                .flex_grow(weight)
                                .flex_basis(px(0.0))
                                .min_w_0()
                                .child(txt(cell.clone(), 12.0, self.palette.text)),
                        );
                    }
                    table = table
                        .child(hairline_bottom(line).border_color(rgb(self.palette.border_soft)));
                }
                table.into_any_element()
            }
            UiNode::Tree { nodes } => {
                let mut tree = div().flex().flex_col().gap(px(2.0)).w_full();
                for (index, node) in nodes.iter().enumerate() {
                    tree =
                        tree.child(self.render_tree(node, &format!("{path}-tree-{index}"), 0, cx));
                }
                tree.into_any_element()
            }
            UiNode::Badge {
                text,
                tone,
                icon,
                style,
            } => self.render_badge(&UiBadge {
                text: text.clone(),
                tone: *tone,
                icon: icon.clone(),
                style: *style,
            }),
            UiNode::Fill => div().flex_1().into_any_element(),
            UiNode::Timeline { items } => {
                let mut column = div().flex().flex_col().w_full();
                for (index, item) in items.iter().enumerate() {
                    let last = index + 1 == items.len();
                    let mut rail = div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .w(px(14.0))
                        .flex_shrink_0()
                        .child(
                            div()
                                .w(px(7.0))
                                .h(px(7.0))
                                .rounded(px(4.0))
                                .bg(rgb(self.palette.accent))
                                .mt(px(6.0)),
                        );
                    if !last {
                        rail =
                            rail.child(div().w(px(1.0)).flex_1().bg(rgb(self.palette.border_soft)));
                    }
                    let mut content = div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .pb(px(10.0))
                        .min_w_0()
                        .flex_1();
                    if !item.badges.is_empty() {
                        let mut chips = div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(4.0));
                        for badge in &item.badges {
                            chips = chips.child(self.render_badge(badge));
                        }
                        content = content.child(chips);
                    }
                    content = content.child(txt(item.title.clone(), 13.0, self.palette.text));
                    if !item.detail.is_empty() {
                        content = content.child(txt(item.detail.clone(), 11.0, self.palette.faint));
                    }
                    column = column.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .w_full()
                            .child(rail)
                            .child(content),
                    );
                }
                column.into_any_element()
            }
            UiNode::Tabs { tabs } => {
                let selected = self
                    .tabs
                    .get(path)
                    .copied()
                    .unwrap_or(0)
                    .min(tabs.len().saturating_sub(1));
                let mut body = div().flex().flex_col().gap(px(8.0)).w_full();
                let mut strip = div().flex().flex_row().gap(px(6.0));
                let tab_path = path.to_string();
                for (index, tab) in tabs.iter().enumerate() {
                    let active = index == selected;
                    let mut control = Button::new(format!("extension-tab-{path}-{index}"))
                        .debug_selector(|| format!("extension-tab-{path}-{index}"))
                        .accessibility_label(tab.label.clone())
                        .h(px(26.0))
                        .px(px(8.0))
                        .rounded(px(7.0));
                    if active {
                        control = control.bg(rgb(self.palette.new_session_fill));
                    }
                    strip = strip.child(
                        control
                            .child(txt(
                                tab.label.clone(),
                                12.0,
                                if active {
                                    self.palette.text
                                } else {
                                    self.palette.muted
                                },
                            ))
                            .on_click(cx.listener({
                                let tab_path = tab_path.clone();
                                move |this, _event, _window, cx| {
                                    this.tabs.insert(tab_path.clone(), index);
                                    cx.notify();
                                }
                            })),
                    );
                }
                body = body.child(strip);
                if let Some(tab) = tabs.get(selected) {
                    body = body.child(self.render_node(
                        &tab.content,
                        &format!("{path}-tab-{selected}"),
                        window,
                        cx,
                    ));
                }
                body.into_any_element()
            }
            UiNode::Progress { value, label } => {
                let fraction: f32 = (*value).clamp(0.0, 1.0);
                let width = (220.0 * fraction).max(0.0);
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(txt(label.clone(), 12.0, self.palette.muted))
                    .child(
                        div()
                            .w(px(220.0))
                            .h(px(6.0))
                            .rounded(px(3.0))
                            .bg(rgb(self.palette.new_session_fill))
                            .child(
                                div()
                                    .w(px(width))
                                    .h(px(6.0))
                                    .rounded(px(3.0))
                                    .bg(rgb(self.palette.accent)),
                            ),
                    )
                    .into_any_element()
            }
            UiNode::Code {
                language,
                value,
                tone,
            } => {
                let mut code = div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .p(px(8.0))
                    .rounded(px(7.0))
                    .bg(rgb(self.palette.new_session_fill));
                if !language.is_empty() {
                    code = code.child(txt(language.clone(), 11.0, self.palette.faint));
                }
                code.child(
                    txt(value.clone(), 11.5, self.tone_color(*tone))
                        .font_family(theme::CODE_FONT)
                        .line_height(px(16.0)),
                )
                .into_any_element()
            }
            UiNode::Image { src, alt } => {
                if let Some(asset) = src.strip_prefix("asset/")
                    && let Some(root) = &self.panel_root
                {
                    let path = root.join(asset);
                    if path.is_file() {
                        return img(path).max_w(relative(1.0)).into_any_element();
                    }
                }
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(txt(
                        if alt.is_empty() {
                            src.clone()
                        } else {
                            alt.clone()
                        },
                        12.0,
                        self.palette.muted,
                    ))
                    .child(txt(src.clone(), 11.0, self.palette.faint))
                    .into_any_element()
            }
            UiNode::Notification { level, text } => {
                let color = match level {
                    NotificationLevel::Info => self.palette.accent,
                    NotificationLevel::Warning => self.palette.warn,
                    NotificationLevel::Error => self.palette.error,
                    NotificationLevel::Success => self.palette.success,
                };
                txt(text.clone(), 12.0, color).into_any_element()
            }
            UiNode::Divider => div()
                .h(px(1.0))
                .w_full()
                .bg(rgb(self.palette.border_soft))
                .into_any_element(),
            UiNode::Spacer { size } => div().h(px(*size as f32)).into_any_element(),
        }
    }

    fn render_tree(
        &self,
        node: &ferris_sdk::ui::UiTreeNode,
        path: &str,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_children = !node.children.is_empty();
        // The document's default is recorded on first draw; afterwards the
        // reader's toggle wins, including across a live refresh.
        let is_open = if has_children {
            let mut trees = self.trees.borrow_mut();
            *trees.entry(path.to_string()).or_insert(node.open)
        } else {
            true
        };
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .w_full()
            .min_w_0()
            .pl(px(depth as f32 * 14.0));
        if has_children {
            row = row.child(
                icon(
                    if is_open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    },
                    12.0,
                    self.palette.muted,
                )
                .into_any_element(),
            );
        } else {
            row = row.child(div().w(px(12.0)).flex_shrink_0());
        }
        let icon_name = node.icon.as_deref().unwrap_or(if has_children {
            if is_open { "folder-open" } else { "folder" }
        } else {
            "file"
        });
        if let Some(name) = catalog_icon(icon_name) {
            row = row.child(
                icon(name, 14.0, file_icon_color(icon_name, self.palette.muted)).into_any_element(),
            );
        }
        row = row.child(txt(node.label.clone(), 13.0, self.palette.text));
        row = row.child(div().flex_1().min_w_0().child(txt(
            node.detail.clone(),
            11.0,
            self.palette.faint,
        )));
        for badge in &node.badges {
            row = row.child(self.render_badge(badge));
        }
        let element = if has_children {
            let toggle = path.to_string();
            let next = !is_open;
            Button::new(format!("extension-tree-{path}"))
                .debug_selector(|| format!("extension-tree-{path}"))
                .accessibility_label(node.label.clone())
                .w_full()
                .px(px(4.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .child(row)
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.trees.borrow_mut().insert(toggle.clone(), next);
                    cx.notify();
                }))
                .into_any_element()
        } else if let Some(action) = &node.action {
            let action = action.clone();
            let id = node.id.clone();
            Button::new(format!("extension-tree-{path}"))
                .debug_selector(|| format!("extension-tree-{path}"))
                .accessibility_label(node.label.clone())
                .w_full()
                .px(px(4.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .child(row)
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.dispatch(&action, json!({ "id": id.clone() }), cx)
                }))
                .into_any_element()
        } else {
            row.into_any_element()
        };
        let mut column = div().flex().flex_col().gap(px(2.0)).w_full().child(element);
        if has_children && is_open {
            for (index, child) in node.children.iter().enumerate() {
                column = column.child(self.render_tree(
                    child,
                    &format!("{path}-tree-{index}"),
                    depth + 1,
                    cx,
                ));
            }
        }
        column.into_any_element()
    }
}

/// Resolve a contract icon name to the host's Lucide catalog.
fn catalog_icon(name: &str) -> Option<IconName> {
    Some(match name {
        "folder" => IconName::Folder,
        "folder-open" => IconName::FolderOpen,
        "file" => IconName::File,
        "file-code" => IconName::FileCode,
        "file-text" => IconName::FileText,
        "file-image" => IconName::FileImage,
        "file-archive" => IconName::FileArchive,
        "file-cog" => IconName::FileCog,
        "file-diff" => IconName::FileDiff,
        "file-spreadsheet" => IconName::FileSpreadsheet,
        "git-branch" => IconName::GitBranch,
        "git-commit" => IconName::GitCommitHorizontal,
        "globe" => IconName::Globe,
        "check" => IconName::Check,
        "chevron-down" => IconName::ChevronDown,
        "chevron-right" => IconName::ChevronRight,
        "sparkles" => IconName::Sparkles,
        "refresh-cw" => IconName::RefreshCw,
        "terminal" => IconName::Terminal,
        "braces" => IconName::Braces,
        "hash" => IconName::Hash,
        "settings" => IconName::Settings,
        "database" => IconName::Database,
        "binary" => IconName::Binary,
        _ => return None,
    })
}

/// The decorative colour a file-class icon carries, as the reference's file
/// tree does: folders amber, code yellow, docs blue, config red. These are
/// file-class colours, not semantic tones, so they are constants rather than
/// palette roles.
fn file_icon_color(name: &str, muted: u32) -> u32 {
    match name {
        "folder" | "folder-open" => 0xE8A33D,
        "file-code" | "terminal" | "braces" | "binary" => 0xD9A514,
        "file-text" => 0x4176E6,
        "file-cog" | "settings" => 0xD64545,
        "file-image" => 0x3FA66A,
        "file-archive" => 0xB0813F,
        "file-spreadsheet" | "database" => 0x3FA66A,
        _ => muted,
    }
}

/// Where a panel mounts, as the picker spells it.
fn location_label(location: PanelLocation) -> &'static str {
    match location {
        PanelLocation::Right => "right",
        PanelLocation::Left => "left",
        PanelLocation::Bottom => "bottom",
        PanelLocation::Center => "center",
    }
}

/// The palette a panel should use in the current mode: the dark variant in
/// dark mode (falling back to the light one), the light palette otherwise.
fn panel_palette<'a>(
    light: &'a Option<ThemePalette>,
    dark: &'a Option<ThemePalette>,
) -> Option<&'a ThemePalette> {
    if theme::is_dark() {
        dark.as_ref().or(light.as_ref())
    } else {
        light.as_ref()
    }
}

/// The surface a call must use, when the stored one has been retired.
fn live_surface(
    stored: &PanelSurface,
    resolve: &dyn Fn(&str) -> Option<PanelSurface>,
) -> Option<PanelSurface> {
    // Agent-authored panels are host-owned and do not belong to the Ferris
    // publication root. Every extension panel, however, is resolved against
    // the current root so a mounted card follows generation replacement even
    // when the underlying runtime Arc is shared across generations.
    if stored.owner.as_str() == "bos.agent" && !stored.runtime.is_shutdown() {
        return Some(stored.clone());
    }
    resolve(&stored.panel_id).filter(|fresh| !fresh.runtime.is_shutdown())
}

fn summarize(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
    .chars()
    .take(4096)
    .collect()
}

impl Render for ExtensionPanelView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.palette = Palette::new(panel_palette(&self.panel_theme, &self.panel_theme_dark));
        self.ensure_loaded(cx);
        self.schedule_refresh(cx);
        if self.show_picker {
            self.ensure_picker(window, cx);
        }
        // Record what this frame draws from; a click later in the frame's life
        // is an action on this revision, not on whatever replaced it since.
        self.render_revision = self.revision;
        let mut root = div()
            .debug_selector(|| "extension-panel-view".to_string())
            .flex()
            .flex_col()
            .gap(px(12.0))
            .w_full()
            .h_full();
        if self.panels.is_empty() {
            return root.child(txt(
                tr(self.lang, "right.extensions.empty"),
                13.0,
                self.palette.muted,
            ));
        }
        let mut chooser = div().flex().flex_row().items_center().gap(px(8.0)).w_full();
        if self.show_picker {
            chooser = chooser
                .debug_selector(|| "extension-panel-chooser".to_string())
                .child(txt(
                    tr(self.lang, "right.extensions.picker"),
                    12.0,
                    self.palette.muted,
                ));
            if let Some(picker) = self.picker.clone() {
                chooser = chooser.child(
                    div()
                        .flex_1()
                        .h(px(30.0))
                        .debug_selector(|| "extension-panel-picker".to_string())
                        .child(
                            Combobox::new(&picker)
                                .placeholder(tr(self.lang, "right.extensions.picker"))
                                .search_placeholder(tr(self.lang, "right.extensions.search"))
                                .menu_width(px(320.0)),
                        ),
                );
            }
        } else {
            chooser = chooser.debug_selector(|| "extension-panel-toolbar".to_string());
        }
        chooser = chooser.child(
            Button::new("extension-panel-refresh")
                .debug_selector(|| "extension-panel-refresh".to_string())
                .accessibility_label(tr(self.lang, "right.extensions.refresh"))
                .px(px(10.0))
                .h(px(30.0))
                .rounded(px(8.0))
                .bg(rgb(self.palette.new_session_fill))
                .border_1()
                .border_color(rgb(self.palette.border_soft))
                .child(txt(
                    tr(self.lang, "right.extensions.refresh"),
                    12.0,
                    self.palette.text,
                ))
                .on_click(cx.listener(|this, _event, _window, cx| this.refresh(cx))),
        );
        root = root.child(chooser);
        if let Some(panel) = self
            .panels
            .get(self.selected)
            .filter(|panel| panel.webview.is_some())
            .cloned()
        {
            if self.webview_panel.as_deref() != Some(panel.panel_id.as_str()) {
                self.start_webview(&panel, cx);
            }
            self.ensure_webview(window, cx);
            if let Some(webview) = self.webview.clone() {
                return root.child(div().flex_1().min_h_0().w_full().child(webview));
            }
            if let Some(error) = self.webview_error.clone() {
                return root.child(txt(error, 12.0, self.palette.error));
            }
            // The page is resolving or the native view is queued for the next
            // frame; keep the frame's layout stable until it attaches.
            return root.child(txt(
                tr(self.lang, "right.extensions.loading"),
                12.0,
                self.palette.muted,
            ));
        }
        if self.loading {
            root = root.child(txt(
                tr(self.lang, "right.extensions.loading"),
                12.0,
                self.palette.muted,
            ));
        }
        if let Some(error) = &self.error {
            root = root.child(txt(
                tr_args(
                    self.lang,
                    "right.extensions.panelError",
                    &[("error", error.clone())],
                ),
                12.0,
                self.palette.error,
            ));
        }
        if let Some(message) = &self.message {
            root = root.child(txt(message.clone(), 12.0, self.palette.muted));
        }
        if let Some(document) = &self.document {
            let mut body = div()
                .id("extension-panel-body")
                .flex()
                .flex_col()
                .gap(px(8.0))
                .w_full()
                .overflow_y_scroll();
            body = body.child(self.render_node(&document.root, "root", window, cx));
            root = root.child(body);
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::{ExtensionPanelView, PanelItem, WebviewSpec, live_surface};
    use crate::extension::host::PanelSurface;
    use crate::i18n::Lang;
    use crate::theme;
    use async_trait::async_trait;
    use ferris_sdk::host_runtime::{CallContext, Runtime, ToolDescriptor};
    use ferris_sdk::types::{ExtensionError, ExtensionId, RuntimeKind};
    use ferris_sdk::ui::{PanelLocation, ThemePalette, UiDocument};
    use gpui_kit::component::searchable_list::SearchableListItem;
    use serde_json::Value;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct Noop;

    #[async_trait]
    impl Runtime for Noop {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Declarative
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
    }

    /// A runtime whose life-cycle state the test controls.
    struct Swappable {
        alive: AtomicBool,
    }

    impl Swappable {
        fn alive() -> Self {
            Self {
                alive: AtomicBool::new(true),
            }
        }

        fn retired() -> Self {
            Self {
                alive: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl Runtime for Swappable {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Declarative
        }

        fn is_shutdown(&self) -> bool {
            !self.alive.load(Ordering::Relaxed)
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

        async fn panel(&self, _id: &str) -> Result<Value, ExtensionError> {
            Ok(
                serde_json::json!({"schema_version": "1.0", "root": {"type": "text", "text": "live"}}),
            )
        }
    }

    fn surface_with(runtime: Arc<dyn Runtime>, initial: Option<UiDocument>) -> PanelSurface {
        PanelSurface {
            panel_id: "com.example.ui.greeting".to_string(),
            contribution_id: "greeting".to_string(),
            title: "Greeting".to_string(),
            icon: None,
            location: PanelLocation::Right,
            visibility: ferris_sdk::ui::PanelVisibility::Visible,
            runtime,
            owner: ExtensionId::parse("com.example.ui").expect("id"),
            theme: None,
            theme_dark: None,
            initial,
            surface: None,
            refresh_ms: None,
            policy: Arc::new(
                ferris_sdk::capability::PolicyEngine::open(
                    std::env::temp_dir().join(format!("bsh-panel-grants-{}", std::process::id())),
                    std::env::temp_dir().join(format!("bsh-panel-audit-{}", std::process::id())),
                    ferris_sdk::capability::PolicyMode::Advisory,
                )
                .expect("policy"),
            ),
            trust: ferris_sdk::types::TrustLevel::Local,
            tools: Arc::new(Vec::new()),
            workspace: None,
            root: std::path::PathBuf::from("/nonexistent-panel-root"),
            generation: None,
            webview: None,
        }
    }

    fn panel(document: UiDocument) -> PanelSurface {
        surface_with(Arc::new(Noop), Some(document))
    }

    #[test]
    fn an_initial_document_is_validated_before_it_is_shown() {
        let document: UiDocument = serde_json::from_value(serde_json::json!({
            "schema_version": "1.0",
            "revision": 1,
            "root": {
                "type": "column",
                "children": [
                    {"type": "heading", "text": "Hello", "level": 1},
                    {"type": "text", "text": "From an extension"}
                ]
            }
        }))
        .expect("document");
        let view = ExtensionPanelView::new(vec![panel(document)], Lang::En);
        assert!(view.document.is_some());
        assert!(view.revision >= 1);
        assert!(view.error.is_none());
        assert_eq!(view.panels.len(), 1);
    }

    #[test]
    fn a_panel_theme_overrides_the_host_palette() {
        let document: UiDocument = serde_json::from_value(serde_json::json!({
            "schema_version": "1.0",
            "revision": 1,
            "root": {"type": "text", "text": "Themed"}
        }))
        .expect("document");
        let mut surface = panel(document);
        let mut colors = std::collections::BTreeMap::new();
        colors.insert("page".to_string(), "#112233".to_string());
        colors.insert("accent".to_string(), "#445566".to_string());
        surface.theme = Some(ThemePalette {
            name: "Test theme".to_string(),
            colors,
        });
        let view = ExtensionPanelView::new(vec![surface], Lang::En);
        assert_eq!(view.palette.page, 0x112233);
        assert_eq!(view.palette.accent, 0x445566);
        assert_eq!(view.palette.text, theme::text());
    }

    /// Every installed panel is one row of the picker, and the row carries the
    /// panel's own index: the dropdown is searchable, so a row number in the
    /// filtered list is not a panel index and must never stand in for one.
    #[test]
    fn the_picker_lists_every_panel_with_its_mount() {
        let document: UiDocument = serde_json::from_value(serde_json::json!({
            "schema_version": "1.0",
            "revision": 1,
            "root": {"type": "text", "text": "x"}
        }))
        .expect("document");
        let mut right = panel(document.clone());
        right.title = "Greeting".to_string();
        right.location = PanelLocation::Right;
        let mut left = panel(document);
        left.title = "Second".to_string();
        left.location = PanelLocation::Left;

        let items = ExtensionPanelView::picker_items(&[right, left]);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].value(), &0);
        assert_eq!(items[0].title().to_string(), "Greeting · right");
        assert_eq!(items[1].value(), &1);
        assert_eq!(items[1].title().to_string(), "Second · left");
    }

    /// A declared view must not stop the runtime's live card from loading: it
    /// is the placeholder, not the answer. A package that ships both used to
    /// freeze on the static copy and never show the live one.
    #[test]
    fn a_declared_view_still_fetches_the_live_card() {
        let document: UiDocument = serde_json::from_value(serde_json::json!({
            "schema_version": "1.0",
            "revision": 1,
            "root": {"type": "text", "text": "declared"}
        }))
        .expect("document");
        let mut view = ExtensionPanelView::new(vec![panel(document)], Lang::En);
        assert!(
            view.document.is_some(),
            "the declared view is shown at once"
        );
        assert!(view.should_fetch(), "and the live card is fetched next");
        view.attempted = true;
        assert!(!view.should_fetch(), "one fetch per selection");
    }

    /// A live card that fails must not blank a declared view; the note says why
    /// while the declared content stays. A panel with nothing to show reports
    /// the error instead, because an empty pane would hide the failure.
    #[test]
    fn a_failed_live_card_keeps_a_declared_view_on_screen() {
        let document: UiDocument = serde_json::from_value(serde_json::json!({
            "schema_version": "1.0",
            "revision": 1,
            "root": {"type": "text", "text": "declared"}
        }))
        .expect("document");
        let mut view = ExtensionPanelView::new(vec![panel(document)], Lang::En);
        view.live_failure("boom".to_string());
        assert!(view.document.is_some());
        assert!(view.error.is_none());
        assert!(
            view.message
                .as_deref()
                .is_some_and(|message| message.contains("boom"))
        );

        let mut bare = ExtensionPanelView::new(vec![surface_with(Arc::new(Noop), None)], Lang::En);
        bare.live_failure("boom".to_string());
        assert!(
            bare.error
                .as_deref()
                .is_some_and(|error| error.contains("boom"))
        );
    }

    /// A pane that outlived a host rebuild must ask the new runtime, not the
    /// dead handle it was built with. This is the regression behind
    /// `Panel error: extension lazy runtime error: runtime is shut down`: the
    /// stored surface is retired, the host has a replacement, and the call is
    /// made against the replacement.
    #[test]
    fn a_retired_panel_moves_to_the_current_generations_runtime() {
        let stored = surface_with(Arc::new(Swappable::retired()), None);
        let fresh = surface_with(Arc::new(Swappable::alive()), None);
        let looked_up = AtomicUsize::new(0);
        let resolve = |id: &str| {
            looked_up.fetch_add(1, Ordering::Relaxed);
            (id == stored.panel_id.as_str()).then(|| fresh.clone())
        };
        let resolved = live_surface(&stored, &resolve).expect("the live generation");
        assert_eq!(resolved.panel_id, stored.panel_id);
        assert!(
            !resolved.runtime.is_shutdown(),
            "the replacement is the runtime the call uses"
        );
        assert!(!Arc::ptr_eq(&resolved.runtime, &stored.runtime));
        assert_eq!(looked_up.load(Ordering::Relaxed), 1, "one lookup");
    }

    /// A mounted extension panel resolves the current published generation
    /// even when the runtime Arc is shared with the previous generation.
    #[test]
    fn a_live_extension_panel_resolves_the_current_publication() {
        let stored = surface_with(Arc::new(Swappable::alive()), None);
        let fresh = surface_with(Arc::new(Swappable::alive()), None);
        let looked_up = AtomicUsize::new(0);
        let resolved = live_surface(&stored, &|id| {
            looked_up.fetch_add(1, Ordering::Relaxed);
            (id == stored.panel_id.as_str()).then(|| fresh.clone())
        })
        .expect("the current publication contains the panel");
        assert_eq!(resolved.panel_id, stored.panel_id);
        assert!(!Arc::ptr_eq(&resolved.runtime, &stored.runtime));
        assert_eq!(looked_up.load(Ordering::Relaxed), 1);
    }

    /// A retired surface with no replacement keeps its own error: guessing at a
    /// package that is gone would be worse than reporting the shutdown.
    #[test]
    fn a_retired_panel_without_a_replacement_stays_put() {
        let stored = surface_with(Arc::new(Swappable::retired()), None);
        assert!(live_surface(&stored, &|_| None).is_none());
    }

    /// The search field filters on the row text, case-insensitively, which is
    /// the whole point of replacing the pill strip with a dropdown.
    #[test]
    fn the_picker_search_matches_a_row_case_insensitively() {
        let item = PanelItem {
            index: 0,
            label: "Extension DevKit · right".to_string(),
        };
        assert!(item.matches("devkit"));
        assert!(item.matches("RIGHT"));
        assert!(!item.matches("federation"));
    }

    // Interaction tests: the high-fidelity controls, clicked for real.

    use gpui_kit::{
        AppContext as _, Context, Entity, Focusable, IntoElement, Modifiers, Render,
        TestAppContext, VisualTestContext, Window, px,
    };

    /// A runtime that records every tool call the panel dispatches.
    #[derive(Default)]
    struct Recorder {
        calls: Arc<std::sync::Mutex<Vec<(String, Value)>>>,
    }

    #[async_trait]
    impl Runtime for Recorder {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Declarative
        }
        async fn tools(&self) -> Result<Vec<ToolDescriptor>, ExtensionError> {
            Ok(Vec::new())
        }
        async fn call_tool(
            &self,
            name: &str,
            arguments: Value,
            _context: &CallContext,
        ) -> Result<Value, ExtensionError> {
            self.calls
                .lock()
                .expect("recorder")
                .push((name.to_string(), arguments));
            Ok(serde_json::json!({}))
        }
    }

    struct PanelHarness {
        view: Entity<ExtensionPanelView>,
    }

    impl Render for PanelHarness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            self.view.clone()
        }
    }

    fn document(root: Value) -> UiDocument {
        serde_json::from_value(serde_json::json!({
            "schema_version": "1.0",
            "root": root,
        }))
        .expect("document")
    }

    /// Boot a window showing one panel over a recording runtime. A macro,
    /// not a function: the visual context borrows the app context the test
    /// owns, so it cannot be returned from a helper.
    macro_rules! panel_window {
        ($cx:expr, $root:expr $(,)?) => {{
            $cx.update(gpui_kit::component::init);
            // The dispatch path runs on the extension's own tokio runtime,
            // a real background thread the deterministic scheduler forbids.
            $cx.dispatcher.allow_parking();
            let recorder = Recorder::default();
            let surface = surface_with(
                Arc::new(Recorder {
                    calls: Arc::clone(&recorder.calls),
                }),
                Some(document($root)),
            );
            let resolved = surface.clone();
            let resolver =
                Arc::new(move |id: &str| (id == resolved.panel_id).then(|| resolved.clone()));
            let view = $cx.new(|_| {
                ExtensionPanelView::new(vec![surface], Lang::En).with_surface_resolver(resolver)
            });
            let harness_view = view.clone();
            let (_harness, vcx) =
                $cx.add_window_view(move |_, _| PanelHarness { view: harness_view });
            vcx.update(|window, cx| window.draw(cx).clear(cx));
            (recorder, vcx, view)
        }};
    }

    /// Pump frames until the recorder saw a call, or fail naming the wait.
    fn wait_for_call(cx: &mut VisualTestContext, recorder: &Recorder) -> (String, Value) {
        for _ in 0..40 {
            if let Some(call) = recorder.calls.lock().expect("recorder").first().cloned() {
                return call;
            }
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the panel dispatched no tool call within 40 frames");
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} renders"));
        let spot = bounds.origin + (bounds.size / 2.0).into();
        cx.simulate_click(spot, Modifiers::default());
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    /// The branch dropdown opens on click and dispatches the chosen value.
    #[gpui::test]
    fn a_select_option_dispatches_the_chosen_value(cx: &mut TestAppContext) {
        let (recorder, cx, _view) = panel_window!(
            cx,
            serde_json::json!({
                "type": "select",
                "label": "",
                "value": "all",
                "options": [
                    {"value": "all", "label": "All branches"},
                    {"value": "main", "label": "main"}
                ],
                "action": "refresh"
            }),
        );
        assert!(
            cx.debug_bounds("extension-option-root-main").is_none(),
            "the menu starts closed"
        );
        click(cx, "extension-select-root");
        click(cx, "extension-option-root-main");
        let (name, args) = wait_for_call(cx, &recorder);
        assert_eq!(name, "refresh");
        assert_eq!(args["value"], "main");
    }

    /// A file-tree leaf dispatches its id, and a folder toggles its children.
    #[gpui::test]
    fn a_tree_leaf_dispatches_its_id_and_a_folder_toggles(cx: &mut TestAppContext) {
        let (recorder, cx, _view) = panel_window!(
            cx,
            serde_json::json!({
                "type": "tree",
                "nodes": [
                    {
                        "id": "src",
                        "label": "src",
                        "open": true,
                        "children": [
                            {"id": "src/a.txt", "label": "a.txt", "action": "file",
                             "badges": [{"text": "A", "tone": "success"}]}
                        ]
                    }
                ]
            }),
        );
        click(cx, "extension-tree-root-tree-0-tree-0");
        let (name, args) = wait_for_call(cx, &recorder);
        assert_eq!(name, "file");
        assert_eq!(args["id"], "src/a.txt");

        // The folder collapses its children, then opens them again.
        click(cx, "extension-tree-root-tree-0");
        assert!(
            cx.debug_bounds("extension-tree-root-tree-0-tree-0")
                .is_none(),
            "the folder collapsed"
        );
        click(cx, "extension-tree-root-tree-0");
        assert!(
            cx.debug_bounds("extension-tree-root-tree-0-tree-0")
                .is_some(),
            "the folder reopened"
        );
    }

    /// The message field submits on Cmd+Enter with what the reader typed.
    #[gpui::test]
    fn cmd_enter_submits_the_message_field(cx: &mut TestAppContext) {
        let (recorder, cx, view) = panel_window!(
            cx,
            serde_json::json!({
                "type": "input",
                "label": "",
                "value": "",
                "placeholder": "Message (Cmd+Enter to commit)",
                "action": "commit",
                "submit_label": ""
            }),
        );
        // Focus the field's own InputState: a click on the wrapper div focuses
        // the div, and printable keys would not reach the editor.
        let focus = cx
            .update(|_, cx| {
                view.read(cx)
                    .inputs
                    .borrow()
                    .get("root")
                    .map(|(_, entity)| entity.read(cx).focus_handle(cx))
            })
            .expect("the input state exists");
        cx.update(|window, cx| window.focus(&focus, cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("h");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("i");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("cmd-enter");
        let (name, args) = wait_for_call(cx, &recorder);
        assert_eq!(name, "commit");
        assert_eq!(args["value"], "hi");
    }

    /// An input that opts out of the text button but names a submit icon
    /// draws an icon-only check button, and clicking it submits the typed
    /// value - the commit affordance is never a blank box.
    #[gpui::test]
    fn an_input_with_a_submit_icon_draws_the_check_button(cx: &mut TestAppContext) {
        let (recorder, cx, view) = panel_window!(
            cx,
            serde_json::json!({
                "type": "input",
                "label": "",
                "value": "",
                "placeholder": "Message (Cmd+Enter to commit)",
                "action": "commit",
                "submit_label": "",
                "submit_icon": "check"
            }),
        );
        assert!(
            cx.debug_bounds("extension-apply-root").is_some(),
            "the check submit button renders"
        );
        let focus = cx
            .update(|_, cx| {
                view.read(cx)
                    .inputs
                    .borrow()
                    .get("root")
                    .map(|(_, entity)| entity.read(cx).focus_handle(cx))
            })
            .expect("the input state exists");
        cx.update(|window, cx| window.focus(&focus, cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("h");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("i");
        cx.update(|window, cx| window.draw(cx).clear(cx));
        click(cx, "extension-apply-root");
        let (name, args) = wait_for_call(cx, &recorder);
        assert_eq!(name, "commit");
        assert_eq!(args["value"], "hi");
    }

    /// The message field spans the panel instead of collapsing to a blank
    /// button-sized box: its placeholder is readable at the panel's width.
    #[gpui::test]
    fn the_message_field_spans_the_panel(cx: &mut TestAppContext) {
        let (_recorder, cx, _view) = panel_window!(
            cx,
            serde_json::json!({
                "type": "input",
                "label": "",
                "value": "",
                "placeholder": "Message (Cmd+Enter to commit)",
                "action": "commit",
                "submit_label": "",
                "submit_icon": "check"
            }),
        );
        let bounds = cx
            .debug_bounds("extension-input-root")
            .expect("the field renders");
        assert!(
            bounds.size.width > px(300.0),
            "the field spans the panel, not a blank box: {:?}",
            bounds.size
        );
    }

    /// A row may declare a horizontal inset so panel-level rows (the footer
    /// badge) align with section content instead of sitting flush at the edge.
    /// Pinned at the contract level: the gpui test thread's stack cannot
    /// render nested row documents (every existing panel click test uses a
    /// single-node document), so the gutter's `.px` application rides the kit
    /// primitive in the app's own window.
    #[test]
    fn a_row_declares_its_horizontal_gutter() {
        let doc = document(serde_json::json!({
            "type": "row",
            "pad_x": 14,
            "children": [ { "type": "text", "text": "@ change*" } ]
        }));
        let report = doc.validate(&ExtensionId::parse("com.example.ui").expect("id"));
        assert!(report.is_valid(), "{:?}", report.errors);
        let root = serde_json::to_value(&doc.root).expect("serializes");
        assert_eq!(root["type"], "row");
        assert_eq!(root["pad_x"], 14, "the gutter survives the contract");
    }

    /// A runtime whose panel call needs a tokio reactor, like Cordis's
    /// spawn_blocking bridge. Loading it must not panic on the GPUI executor.
    struct TokioPanel {
        called: Arc<AtomicBool>,
    }

    #[async_trait]
    impl Runtime for TokioPanel {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Cordis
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
        async fn panel(&self, _id: &str) -> Result<Value, ExtensionError> {
            let called = Arc::clone(&self.called);
            tokio::task::spawn_blocking(move || {
                called.store(true, Ordering::SeqCst);
                serde_json::json!({
                    "schema_version": "1.0",
                    "root": {"type": "text", "text": "tokio card"}
                })
            })
            .await
            .map_err(|error| ExtensionError::Runtime {
                extension: "com.example.ui".to_string(),
                message: error.to_string(),
            })
        }
    }

    /// The live-card load runs on the extension runtime, so a panel that
    /// needs a tokio reactor loads instead of aborting the app. This is the
    /// regression behind the launch crash: "there is no reactor running".
    #[gpui::test]
    fn a_panel_needing_tokio_loads_off_the_gpui_executor(cx: &mut TestAppContext) {
        cx.update(gpui_kit::component::init);
        cx.dispatcher.allow_parking();
        let called = Arc::new(AtomicBool::new(false));
        let surface = surface_with(
            Arc::new(TokioPanel {
                called: Arc::clone(&called),
            }),
            None,
        );
        let resolved = surface.clone();
        let resolver =
            Arc::new(move |id: &str| (id == resolved.panel_id).then(|| resolved.clone()));
        let view = cx.new(|_| {
            ExtensionPanelView::new(vec![surface], Lang::En).with_surface_resolver(resolver)
        });
        let harness_view = view.clone();
        let (_harness, vcx) = cx.add_window_view(move |_, _| PanelHarness { view: harness_view });
        let mut reached = false;
        for _ in 0..40 {
            vcx.run_until_parked();
            vcx.update(|window, cx| window.draw(cx).clear(cx));
            if called.load(Ordering::SeqCst) {
                reached = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(reached, "the tokio-backed panel call runs without aborting");
    }

    /// The periodic refresh returns an identical card when nothing changed; it
    /// must not replace the document (which rebuilds the tree and resets scroll
    /// and focus, the jitter the reader sees). A changed card still applies.
    #[test]
    fn an_unchanged_refresh_does_not_replace_the_card() {
        let surface = surface_with(Arc::new(Noop), None);
        let mut view = ExtensionPanelView::new(vec![surface.clone()], Lang::En);
        let stable = document(serde_json::json!({"type": "text", "text": "stable card"}));

        view.apply_refresh(&surface, stable.clone());
        let first_rev = view.revision;
        assert!(view.document.is_some(), "the first card lands");

        // An identical refresh keeps the revision: no rebuild, no jitter.
        view.apply_refresh(&surface, stable.clone());
        assert_eq!(
            view.revision, first_rev,
            "an identical refresh keeps the revision instead of rebuilding the card"
        );

        // A changed card still applies and advances the revision.
        let changed = document(serde_json::json!({"type": "text", "text": "moved card"}));
        view.apply_refresh(&surface, changed);
        assert!(view.revision > first_rev, "a changed card applies");
    }

    /// The launcher reads one (id, title) tile per panel from the cached view.
    #[test]
    fn panel_tiles_lists_id_and_title() {
        let mut a = surface_with(Arc::new(Noop), None);
        a.panel_id = "ext.a".to_string();
        a.title = "Panel A".to_string();
        let mut b = surface_with(Arc::new(Noop), None);
        b.panel_id = "ext.b".to_string();
        b.title = "Panel B".to_string();
        let view = ExtensionPanelView::new(vec![a, b], Lang::En);
        assert_eq!(
            view.panel_tiles(),
            vec![
                ("ext.a".to_string(), "Panel A".to_string()),
                ("ext.b".to_string(), "Panel B".to_string()),
            ]
        );
    }

    /// A launcher tile selects its panel by id; an unknown id is a no-op.
    #[gpui::test]
    fn select_panel_by_id_switches_the_selected_panel(cx: &mut TestAppContext) {
        cx.update(gpui_kit::component::init);
        cx.dispatcher.allow_parking();
        let mut a = surface_with(
            Arc::new(Noop),
            Some(document(
                serde_json::json!({"type": "text", "text": "panel-a-body"}),
            )),
        );
        a.panel_id = "ext.a".to_string();
        a.title = "A".to_string();
        let mut b = surface_with(
            Arc::new(Noop),
            Some(document(
                serde_json::json!({"type": "text", "text": "panel-b-body"}),
            )),
        );
        b.panel_id = "ext.b".to_string();
        b.title = "B".to_string();
        let view = cx.new(|_| ExtensionPanelView::new(vec![a, b], Lang::En));
        let harness_view = view.clone();
        let (_harness, vcx) = cx.add_window_view(move |_, _| PanelHarness { view: harness_view });
        vcx.update(|window, cx| window.draw(cx).clear(cx));

        vcx.update(|_, cx| view.update(cx, |view, cx| view.select_panel_by_id("ext.b", cx)));
        let doc = vcx.update(|_, cx| view.read(cx).document.clone());
        assert!(
            serde_json::to_string(&doc)
                .unwrap()
                .contains("panel-b-body"),
            "the tile selects panel B"
        );

        vcx.update(|_, cx| view.update(cx, |view, cx| view.select_panel_by_id("ext.missing", cx)));
        let doc = vcx.update(|_, cx| view.read(cx).document.clone());
        assert!(
            serde_json::to_string(&doc)
                .unwrap()
                .contains("panel-b-body"),
            "an unknown id leaves the selection alone"
        );
    }

    /// The manual Refresh returns to the live card; the periodic tick keeps a
    /// drill-down on screen. This is the regression behind the diff vanishing
    /// after one refresh interval: the timer used to call the manual refresh.
    #[gpui::test]
    fn the_periodic_tick_keeps_a_drill_down_but_manual_refresh_clears_it(cx: &mut TestAppContext) {
        cx.update(gpui_kit::component::init);
        cx.dispatcher.allow_parking();
        let doc = document(serde_json::json!({"type": "text", "text": "x"}));
        let surface = panel(doc);
        let view = cx.new(|_| ExtensionPanelView::new(vec![surface], Lang::En));
        let harness_view = view.clone();
        let (_harness, vcx) = cx.add_window_view(move |_, _| PanelHarness { view: harness_view });
        vcx.update(|window, cx| window.draw(cx).clear(cx));

        // A drill-down survives the periodic tick.
        vcx.update(|_, cx| view.update(cx, |view, _| view.drilled = true));
        vcx.update(|_, cx| view.update(cx, |view, cx| view.tick_refresh(cx)));
        let kept = vcx.update(|_, cx| view.read(cx).drilled);
        assert!(kept, "the periodic tick keeps the drill-down");

        // The manual Refresh returns to the live card (the tick's load has
        // settled by then, so refresh is not gated on loading).
        vcx.update(|_, cx| view.update(cx, |view, _| view.loading = false));
        vcx.update(|_, cx| view.update(cx, |view, cx| view.refresh(cx)));
        let cleared = vcx.update(|_, cx| view.read(cx).drilled);
        assert!(!cleared, "the manual refresh clears the drill-down");
    }

    /// Selecting another panel re-seeds the view and leaves any drill-down:
    /// the new panel starts on its own live card, not a stale diff.
    #[test]
    fn reseeding_a_panel_clears_the_drill_down() {
        let doc = document(serde_json::json!({"type": "text", "text": "x"}));
        let surface = panel(doc.clone());
        let mut view = ExtensionPanelView::new(vec![surface.clone()], Lang::En);
        view.drilled = true;
        view.seed(&surface, &doc);
        assert!(!view.drilled, "a re-seeded panel returns to its live card");
    }

    /// The timeline, badges and fill render without a host and validate.
    #[test]
    fn the_rail_and_chips_validate_within_the_ui_limits() {
        let doc = document(serde_json::json!({
            "type": "column",
            "children": [
                {"type": "row", "children": [
                    {"type": "text", "text": "Changes"},
                    {"type": "fill"},
                    {"type": "badge", "text": "8", "style": "filled"}
                ]},
                {"type": "timeline", "items": [
                    {"title": "feat: batch execution",
                     "badges": [
                        {"text": "HEAD", "tone": "accent", "icon": "check", "style": "chip"},
                        {"text": "main", "tone": "accent", "icon": "git-branch", "style": "chip"}
                     ]}
                ]}
            ]
        }));
        let report = doc.validate(&ExtensionId::parse("com.example.ui").expect("id"));
        assert!(report.is_valid(), "{:?}", report.errors);
        assert!(super::catalog_icon("git-branch").is_some());
        assert!(super::catalog_icon("no-such-icon").is_none());
    }

    /// A dedicated tab hides the chooser but keeps Refresh: the strip chip
    /// already names the panel, so a picker over one panel would be chrome
    /// without a choice.
    #[gpui::test]
    fn without_picker_hides_the_chooser_and_keeps_refresh(cx: &mut TestAppContext) {
        cx.update(gpui_kit::component::init);
        cx.dispatcher.allow_parking();
        let surface = panel(document(
            serde_json::json!({"type": "text", "text": "dedicated"}),
        ));
        let view = cx.new(|_| ExtensionPanelView::new(vec![surface], Lang::En).without_picker());
        let harness_view = view.clone();
        let (_harness, vcx) = cx.add_window_view(move |_, _| PanelHarness { view: harness_view });
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(
            vcx.debug_bounds("extension-panel-chooser").is_none(),
            "the dedicated tab draws no chooser row"
        );
        assert!(
            vcx.debug_bounds("extension-panel-picker").is_none(),
            "and no picker dropdown"
        );
        assert!(
            vcx.debug_bounds("extension-panel-toolbar").is_some(),
            "the minimal refresh row stays"
        );
        let has_doc = vcx.update(|_, cx| view.read(cx).document.is_some());
        assert!(has_doc, "the panel document is on screen behind the row");
        // The kept Refresh button still re-reads the live card: a manual
        // refresh clears a drill-down synchronously.
        vcx.update(|_, cx| view.update(cx, |view, _| view.drilled = true));
        click(vcx, "extension-panel-refresh");
        let drilled = vcx.update(|_, cx| view.read(cx).drilled);
        assert!(!drilled, "the kept Refresh button re-reads the live card");
    }

    /// The discrimination side of the dedicated tab: a view built the normal
    /// way still draws the picker, so the hidden-chooser test cannot pass by
    /// the picker never rendering at all.
    #[gpui::test]
    fn the_default_view_keeps_the_picker(cx: &mut TestAppContext) {
        cx.update(gpui_kit::component::init);
        cx.dispatcher.allow_parking();
        let surface = panel(document(
            serde_json::json!({"type": "text", "text": "picker"}),
        ));
        let view = cx.new(|_| ExtensionPanelView::new(vec![surface], Lang::En));
        let harness_view = view.clone();
        let (_harness, vcx) = cx.add_window_view(move |_, _| PanelHarness { view: harness_view });
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(
            vcx.debug_bounds("extension-panel-picker").is_some(),
            "the Extensions pane keeps its chooser"
        );
    }

    #[derive(Default)]
    struct WebviewRuntime {
        opened: std::sync::Mutex<Vec<(String, String)>>,
        disposed: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Runtime for WebviewRuntime {
        fn kind(&self) -> RuntimeKind {
            RuntimeKind::Declarative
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

        async fn open_webview_view(
            &self,
            view_type: &str,
            title: &str,
        ) -> Result<ferris_sdk::host_runtime::webview::WebviewSurface, ExtensionError> {
            self.opened
                .lock()
                .expect("opened")
                .push((view_type.to_string(), title.to_string()));
            Ok(ferris_sdk::host_runtime::webview::WebviewSurface {
                handle: "webview-1".to_string(),
                view_type: view_type.to_string(),
                title: title.to_string(),
                url: "http://127.0.0.1:4321/view/webview-1".to_string(),
                panel: false,
            })
        }

        fn dispose_webview(&self, handle: &str) {
            self.disposed
                .lock()
                .expect("disposed")
                .push(handle.to_string());
        }
    }

    /// A VS Code webview view panel resolves through the extension host and
    /// releases its page when the reader refreshes it.
    #[gpui::test]
    fn a_webview_panel_opens_its_extension_page_and_disposes_it_on_refresh(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::component::init);
        cx.dispatcher.allow_parking();
        let runtime = Arc::new(WebviewRuntime::default());
        let mut surface = surface_with(runtime.clone(), None);
        surface.panel_id = "com.example.visualjj.panel".to_string();
        surface.title = "VisualJJ".to_string();
        surface.webview = Some(WebviewSpec::View {
            view_type: "visualjj.panel".to_string(),
        });
        let resolved = surface.clone();
        let resolver =
            Arc::new(move |id: &str| (id == resolved.panel_id.as_str()).then(|| resolved.clone()));
        let view = cx.new(|_| {
            ExtensionPanelView::new(vec![surface], Lang::En).with_surface_resolver(resolver)
        });
        let harness_view = view.clone();
        let (_harness, vcx) = cx.add_window_view(move |_, _| PanelHarness { view: harness_view });
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        for _ in 0..40 {
            vcx.run_until_parked();
            if vcx.update(|_, cx| view.read(cx).webview_url.is_some()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (url, opened) = vcx.update(|_, cx| {
            (
                view.read(cx).webview_url.clone(),
                runtime.opened.lock().expect("opened").clone(),
            )
        });
        assert_eq!(
            opened,
            vec![("visualjj.panel".to_string(), "VisualJJ".to_string())]
        );
        assert_eq!(url.as_deref(), Some("http://127.0.0.1:4321/view/webview-1"));

        vcx.update(|_, cx| view.update(cx, |view, cx| view.refresh(cx)));
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            runtime.disposed.lock().expect("disposed").as_slice(),
            ["webview-1"]
        );
    }

    /// A webview tab that outlived a host rebuild must open its page on the
    /// current generation, not the retired one that only reports that it is
    /// shut down. This is the regression behind
    /// `extension visualjj.visualjj runtime error: runtime is shut down`.
    #[gpui::test]
    fn a_webview_panel_opens_on_the_live_generation(cx: &mut TestAppContext) {
        cx.update(gpui_kit::component::init);
        cx.dispatcher.allow_parking();
        let retired = Arc::new(WebviewRuntime::default());
        let live = Arc::new(WebviewRuntime::default());
        let mut stored = surface_with(retired.clone(), None);
        stored.panel_id = "visualjj.visualjj".to_string();
        stored.title = "VisualJJ".to_string();
        stored.webview = Some(WebviewSpec::View {
            view_type: "visualjj.panel".to_string(),
        });
        let mut fresh = surface_with(live.clone(), None);
        fresh.panel_id = stored.panel_id.clone();
        fresh.title = stored.title.clone();
        fresh.webview = stored.webview.clone();
        let resolver =
            Arc::new(move |id: &str| (id == fresh.panel_id.as_str()).then(|| fresh.clone()));
        let view = cx.new(|_| {
            ExtensionPanelView::new(vec![stored], Lang::En).with_surface_resolver(resolver)
        });
        let harness_view = view.clone();
        let (_harness, vcx) = cx.add_window_view(move |_, _| PanelHarness { view: harness_view });
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        for _ in 0..40 {
            vcx.run_until_parked();
            if vcx.update(|_, cx| view.read(cx).webview_url.is_some()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (url, error, opened, retired_calls) = vcx.update(|_, cx| {
            (
                view.read(cx).webview_url.clone(),
                view.read(cx).webview_error.clone(),
                live.opened.lock().expect("opened").clone(),
                retired.opened.lock().expect("opened").clone(),
            )
        });
        assert_eq!(error, None, "the live generation opens the page");
        assert_eq!(url.as_deref(), Some("http://127.0.0.1:4321/view/webview-1"));
        assert_eq!(
            opened,
            vec![("visualjj.panel".to_string(), "VisualJJ".to_string())]
        );
        assert!(
            retired_calls.is_empty(),
            "the retired generation is never called"
        );
    }
}
