//! The palette and layout metrics.
use gpui_kit::component::{
    ActiveTheme as _,
    theme::{Theme, ThemeColor, ThemeConfig, ThemeMode, ThemeRegistry},
};
use gpui_kit::*;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

/// The 16 colour tokens the views read.
#[derive(Clone, Copy)]
struct Palette {
    page: u32,
    sidebar_bg: u32,
    selected_row: u32,
    new_session_fill: u32,
    hover: u32,
    text: u32,
    muted: u32,
    faint: u32,
    border_soft: u32,
    border: u32,
    border_strong: u32,
    accent: u32,
    error: u32,
    success: u32,
    warn: u32,
    user_bubble: u32,
}

impl Palette {
    /// The shipped light palette, which is also a thread's initial value.
    const SHIPPED: Self = Self {
        page: 0xFFFFFF,
        sidebar_bg: 0xE8E9EB,
        selected_row: 0xDDDEE1,
        new_session_fill: 0xF2F3F5,
        hover: 0xE1E3E7,
        text: 0x0F1115,
        muted: 0x373A41,
        faint: 0x4B4E54,
        border_soft: 0xC4C8D2,
        border: 0xD8DBE2,
        border_strong: 0xB3B8C4,
        accent: 0x21489F,
        error: 0x922323,
        success: 0x1A5837,
        warn: 0x644906,
        user_bubble: 0xF2F3F5,
    };
}

thread_local! {
    /// The palette most recently synced ON THIS THREAD.
    static PALETTE: Cell<Palette> = const { Cell::new(Palette::SHIPPED) };

    /// Colour tokens an extension theme overrides on top of the kit palette.
    static EXTENSION_TOKENS: RefCell<Vec<(String, u32)>> = const { RefCell::new(Vec::new()) };
}

/// Install extension theme tokens over the active kit palette.
pub(crate) fn set_extension_tokens(colors: &BTreeMap<String, String>) {
    let tokens = colors
        .iter()
        .filter_map(|(token, raw)| {
            let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
            if hex.len() < 6 {
                return None;
            }
            u32::from_str_radix(&hex[..6], 16)
                .ok()
                .map(|color| (token.clone(), color))
        })
        .collect();
    EXTENSION_TOKENS.with(|cell| *cell.borrow_mut() = tokens);
}

/// Remove an extension theme override.
pub(crate) fn clear_extension_tokens() {
    EXTENSION_TOKENS.with(|cell| cell.borrow_mut().clear());
}

/// Apply the override tokens to a palette value.
fn apply_extension_tokens(palette: &mut Palette) {
    EXTENSION_TOKENS.with(|cell| {
        for (token, color) in cell.borrow().iter() {
            match token.as_str() {
                "page" => palette.page = *color,
                "sidebar_bg" | "sidebar" => palette.sidebar_bg = *color,
                "selected_row" | "selected-row" => palette.selected_row = *color,
                "new_session_fill" | "new-session-fill" => palette.new_session_fill = *color,
                "hover" => palette.hover = *color,
                "text" => palette.text = *color,
                "muted" => palette.muted = *color,
                "faint" => palette.faint = *color,
                "border_soft" | "border-soft" => palette.border_soft = *color,
                "border" => palette.border = *color,
                "border_strong" | "border-strong" => palette.border_strong = *color,
                "accent" => palette.accent = *color,
                "error" => palette.error = *color,
                "success" => palette.success = *color,
                "warn" => palette.warn = *color,
                "user_bubble" => palette.user_bubble = *color,
                _ => {}
            }
        }
    });
}

/// Read one token from the current thread's palette.
macro_rules! palette_token {
    ($name:ident, $field:ident) => {
        /// The colour token, from the palette last synced on this thread.
        pub(crate) fn $name() -> u32 {
            PALETTE.with(|cell| cell.get().$field)
        }
    };
}

palette_token!(page, page);
palette_token!(sidebar_bg, sidebar_bg);
palette_token!(selected_row, selected_row);
palette_token!(new_session_fill, new_session_fill);
palette_token!(hover, hover);
palette_token!(text, text);
palette_token!(muted, muted);
palette_token!(faint, faint);
palette_token!(border_soft, border_soft);
palette_token!(border, border);
palette_token!(border_strong, border_strong);
palette_token!(accent, accent);
palette_token!(error, error);
palette_token!(success, success);
palette_token!(warn, warn);
palette_token!(user_bubble, user_bubble);

/// The reference's plan-chip fill, `--dsw-alias-state-business-tertiary`.
pub(crate) fn accent_soft() -> u32 {
    blend(accent(), page(), 0.88)
}

/// A state colour mixed 12% into the page, for a soft badge or icon tile.
pub(crate) fn soft(color: u32) -> u32 {
    blend(color, page(), 0.88)
}

/// A state colour mixed into `surface` at an explicit share.
pub(crate) fn blend_into(color: u32, surface: u32, share: f32) -> u32 {
    blend(color, surface, share)
}

/// Lift a colour towards white by `amount` (0..=1).
pub(crate) fn lift(color: u32, amount: f32) -> u32 {
    blend(color, 0xFFFFFF, amount)
}

/// Sink a colour towards black by `amount` (0..=1).
pub(crate) fn sink(color: u32, amount: f32) -> u32 {
    blend(color, 0x000000, amount)
}

/// How much wider the composer card is than the chat column.
pub(crate) const COMPOSER_WIDEN: f32 = 32.0;
/// The composer editor's own floor, measured: `.input{min-height:36px}`.
pub(crate) const COMPOSER_INPUT_MIN_H: f32 = 36.0;
/// The composer editor's ceiling, measured: `--dsh-composer-text-max-height`
/// is 336px and the wrapping `.scroll` clips and scrolls past it.
pub(crate) const COMPOSER_INPUT_MAX_H: f32 = 336.0;
/// The padding the kit's own multi-line field draws inside itself.
pub(crate) const FIELD_INTERIOR_PAD: f32 = 8.0;
/// The width the `.scroll` wrapper gives up on the right: `margin-right:4px`
/// over the input's own 8px right padding.
pub(crate) const COMPOSER_INPUT_MR: f32 = 4.0;
/// The editor's own padding, measured: `.input{padding:4px 8px 0 14px}`.
pub(crate) const COMPOSER_INPUT_PAD_L: f32 = 14.0;
pub(crate) const COMPOSER_INPUT_PAD_R: f32 = 8.0;
/// The row ceiling the editor's own state carries before the measured 336px
/// cap governs.
pub(crate) const COMPOSER_INPUT_MAX_ROWS: usize = 20;
/// The sidebar label size.
pub(crate) const SIDEBAR_SIZE: f32 = 15.0;
/// The transcript body size.
pub(crate) const BODY_SIZE: f32 = 15.0;
/// The chip and annotation size.
pub(crate) const CHIP_SIZE: f32 = 13.0;

/// The low end of the reference Font size stepper, in px.
pub(crate) const CONTENT_MIN: u32 = 10;
/// The high end of the reference Font size stepper, in px.
pub(crate) const CONTENT_MAX: u32 = 22;
/// Conversation base text at a given content size, which the reference Font
/// size setting moves directly, clamped to the range its stepper accepts.
pub(crate) fn body_size_at(px: u32) -> f32 {
    px.clamp(CONTENT_MIN, CONTENT_MAX) as f32
}

/// The reference's content size anchor in px: its `--dsh-content-font-delta`
/// is `content - 14px`, so every conversation size is additive.
pub(crate) const CONTENT_DEFAULT: u32 = 14;

/// The additive delta every measured conversation size is built from.
pub(crate) fn delta_at(px: u32) -> f32 {
    body_size_at(px) - CONTENT_DEFAULT as f32
}

/// Flow-row titles, summaries and table cells at a given content size.
pub(crate) fn small_size_at(px: u32) -> f32 {
    let size = body_size_at(px);
    (size - 1.0).min((size - 2.0).max(13.0))
}

/// The sidebar's own font-size setting: the shipped 15px label and its stepper
/// range. It is independent of the conversation Font size setting.
pub(crate) const SIDEBAR_FONT_DEFAULT: u32 = 15;
/// The low end of the sidebar font-size stepper, in px.
pub(crate) const SIDEBAR_FONT_MIN: u32 = 10;
/// The high end of the sidebar font-size stepper, in px.
pub(crate) const SIDEBAR_FONT_MAX: u32 = 22;

/// The configured sidebar font size resolved to px: `None` keeps the shipped
/// 15px step, and an out-of-range value clamps to the stepper's range.
pub(crate) fn sidebar_font_size(configured: Option<u32>) -> u32 {
    configured
        .unwrap_or(SIDEBAR_FONT_DEFAULT)
        .clamp(SIDEBAR_FONT_MIN, SIDEBAR_FONT_MAX)
}

/// The sidebar label size at a given sidebar font size.
pub(crate) fn sidebar_size_at(px: u32) -> f32 {
    px.clamp(SIDEBAR_FONT_MIN, SIDEBAR_FONT_MAX) as f32
}

/// The sidebar's secondary size at a given sidebar font size: two under the
/// label, which keeps the shipped 13px workspace, heading and timestamp text.
pub(crate) fn sidebar_chip_at(px: u32) -> f32 {
    (sidebar_size_at(px) - 2.0).max(9.0)
}

/// The new-session label's line height at a given sidebar font size: seven over
/// the label, which keeps the shipped 22px line.
pub(crate) fn sidebar_line_at(px: u32) -> f32 {
    sidebar_size_at(px) + 7.0
}

/// A markdown heading's size: the reference's h1 21px, h2 19px, h3 18px and
/// h4 the body size, each plus the delta (`--dsw-font-markdown-h*`). The
/// reference defines no h5/h6, so those keep the h4 size.
pub(crate) fn heading_size_at(px: u32, level: u8) -> f32 {
    let base = match level {
        1 => 21.0,
        2 => 19.0,
        3 => 18.0,
        _ => CONTENT_DEFAULT as f32,
    };
    base + delta_at(px)
}

/// The conversation body line height: the reference's 24px plus the delta.
pub(crate) fn body_line_at(px: u32) -> f32 {
    24.0 + delta_at(px)
}

/// A message bubble's line height: the reference's 22px plus the delta.
pub(crate) fn bubble_line_at(px: u32) -> f32 {
    22.0 + delta_at(px)
}

/// A table cell's line height: the reference's 22px plus the secondary delta
/// (`--dsh-content-font-delta-secondary`).
pub(crate) fn table_line_at(px: u32) -> f32 {
    22.0 + (small_size_at(px) - 13.0)
}
/// The shared disclosure row height: the reference's 24px plus the delta.
pub(crate) fn disclosure_row_at(px: u32) -> f32 {
    24.0 + delta_at(px)
}

/// A disclosure summary's line height: 20px plus the secondary delta
/// (`ReasoningRow .summary`, a different value from a table cell's 22).
pub(crate) fn summary_line_at(px: u32) -> f32 {
    20.0 + (small_size_at(px) - 13.0)
}

/// The disclosure leading box: `16px + delta` (the delta is added at the call
/// site, since the box and its glyph move together).
pub(crate) const DISCLOSURE_LEADING: f32 = 16.0;
/// The glyph inside a disclosure leading box: 14px.
pub(crate) const DISCLOSURE_GLYPH: f32 = 14.0;

/// The `--dsw-radius-lg` token, measured from the reference's base sheet.
pub(crate) const RADIUS_LG: f32 = 16.0;

/// The `--dsw-radius-sm` token from the same sheet: the meter trigger's corner.
pub(crate) const RADIUS_SM: f32 = 8.0;

/// The `--dsw-radius-xl` token (`20px`), the composer attachment tile's corner.
pub(crate) const RADIUS_XL: f32 = 20.0;

/// The turn rail's geometry, from `TurnNavigator`: a 10px mark pitch
/// A 6px inset at each end, a right-aligned 52px frame parked 12px off the
/// transcript's right edge, and a height capped at 420px.
pub(crate) const TURN_PITCH: f32 = 10.0;
pub(crate) const TURN_RAIL_INSET: f32 = 6.0;
pub(crate) const TURN_RAIL_W: f32 = 52.0;
pub(crate) const TURN_RAIL_RIGHT: f32 = 12.0;
pub(crate) const TURN_RAIL_MAX_H: f32 = 420.0;
/// The container width under which the rail hides
/// (`@container (width <= 900px) { .frame { display: none } }`).
pub(crate) const TURN_RAIL_MIN_CONTAINER: f32 = 900.0;
pub(crate) const TURN_PREVIEW_H: f32 = 200.0;
pub(crate) const TURN_PREVIEW_W: f32 = 600.0;
pub(crate) const TURN_PREVIEW_GAP: f32 = 10.0;
pub(crate) const TURN_PREVIEW_PROMPT: usize = 100;
pub(crate) const TURN_PREVIEW_RESPONSE: usize = 240;

/// The stat pills under the composer, from `StatsPills.module.css`: a 12px row
/// gap, a 1/8 padded pill at a 999px radius, a 14px glyph and a 6px inner gap.
pub(crate) const STAT_GAP: f32 = 12.0;
pub(crate) const STAT_PILL_PAD_X: f32 = 8.0;
pub(crate) const STAT_PILL_PAD_Y: f32 = 1.0;
pub(crate) const STAT_PILL_ICON: f32 = 14.0;
pub(crate) const STAT_PILL_GAP: f32 = 6.0;
/// The pill's inner `·` separator (`.sep`, `margin: 0 6px`).
pub(crate) const STAT_SEP_MARGIN: f32 = 6.0;
/// The gap between the stat pills and the notice line under them.
pub(crate) const STAT_NOTICE_GAP: f32 = 6.0;
/// The stat dialog panel, from `stat-dialog.module.css`: `max-content` between
/// a 300px floor and a 440px ceiling over 16px of padding at radius 16, opening
/// 8px above its trigger (the reference also keeps a 12px viewport margin, which
/// a fixed panel inside the centred column never needs), on the prominent
/// elevation (drawn as a `.5px` `border-l1` hairline).
pub(crate) const STAT_PANEL_MIN_W: f32 = 300.0;
pub(crate) const STAT_PANEL_MAX_W: f32 = 440.0;
pub(crate) const STAT_PANEL_PAD: f32 = 16.0;
pub(crate) const STAT_PANEL_RADIUS: f32 = 16.0;
pub(crate) const STAT_PANEL_GAP: f32 = 8.0;
/// The panel's title row: a 14px glyph, a 16px gap and 8px under the row, with
/// its own rule 10px under that.
pub(crate) const STAT_TITLE_ICON: f32 = 14.0;
pub(crate) const STAT_TITLE_GAP: f32 = 16.0;
pub(crate) const STAT_TITLE_MB: f32 = 8.0;
pub(crate) const STAT_RULE_MB: f32 = 10.0;
/// The panel's own type: 12px over 18px, fixed rather than derived.
pub(crate) const STAT_PANEL_SIZE: f32 = 12.0;
pub(crate) const STAT_PANEL_LINE: f32 = 18.0;
/// The panel's detail grid: `minmax(76px, auto) minmax(0, 1fr)` over a
/// `6px 16px` gap.
pub(crate) const STAT_GRID_LABEL_MIN: f32 = 76.0;
pub(crate) const STAT_GRID_GAP_X: f32 = 16.0;
pub(crate) const STAT_GRID_GAP_Y: f32 = 6.0;

/// The composer's context meter, from `ContextMeter.module.css`: a 14px ring
/// (a 5.5px radius and a 2px stroke) beside the percentage in a 1/8 padded
/// trigger, opening a `min(264px, 100vw - 24px)` panel 8px above it over 12px
/// of padding at radius 16, with a 4px stacked bar (a 10px top and 12px bottom
/// margin, 1px between segments, each at least 2px wide) and a legend whose
/// 8x8 swatch sits 6px before its label.
pub(crate) const METER_RING: f32 = 14.0;
pub(crate) const METER_RING_RADIUS: f32 = 5.5;
pub(crate) const METER_STROKE: f32 = 2.0;
pub(crate) const METER_PAD_X: f32 = 8.0;
pub(crate) const METER_PAD_Y: f32 = 1.0;
pub(crate) const METER_GAP: f32 = 6.0;
pub(crate) const METER_PANEL_W: f32 = 264.0;
pub(crate) const METER_PANEL_PAD: f32 = 12.0;
pub(crate) const METER_PANEL_GAP: f32 = 8.0;
pub(crate) const METER_PANEL_SIZE: f32 = 12.0;
pub(crate) const METER_PANEL_LINE: f32 = 20.0;
pub(crate) const METER_HEADER_GAP: f32 = 6.0;
pub(crate) const METER_BAR_H: f32 = 4.0;
pub(crate) const METER_BAR_TOP: f32 = 10.0;
pub(crate) const METER_BAR_BOTTOM: f32 = 12.0;
pub(crate) const METER_SEG_GAP: f32 = 1.0;
pub(crate) const METER_SEG_MIN_W: f32 = 2.0;
pub(crate) const METER_ROWS_TOP: f32 = 6.0;
pub(crate) const METER_ROW_PAD_Y: f32 = 2.0;
pub(crate) const METER_ROW_GAP: f32 = 12.0;
pub(crate) const METER_SWATCH: f32 = 8.0;
pub(crate) const METER_SWATCH_GAP: f32 = 6.0;

/// The hero root's side padding.
pub(crate) const HERO_PAD_X: f32 = 24.0;
/// The gap under the headline's stack (the reference's empty body).
pub(crate) const HERO_STACK_GAP: f32 = 12.0;
/// The headline's size.
pub(crate) const HERO_HEADLINE_SIZE: f32 = 26.0;
/// The headline's line height.
pub(crate) const HERO_HEADLINE_LINE: f32 = 32.0;
/// The headline row's gap.
pub(crate) const HERO_HEADLINE_GAP: f32 = 10.0;
/// The title group's gap.
pub(crate) const HERO_TITLE_GAP: f32 = 7.0;
/// The status-dot column every session row leads with.
pub(crate) const TREE_ROW_LEAD: f32 = 6.0;

/// The gap the workspace tree keeps below its last row.
pub(crate) const TREE_BOTTOM_INSET: f32 = 32.0;

/// The brand mark's BOX: the row height the reference measures (32).
pub(crate) const HERO_MARK: f32 = 32.0;

/// The size the emblem itself is drawn at inside [`HERO_MARK`].
pub(crate) const HERO_MARK_DRAWN: f32 = 40.0;
/// The preview badge's size.
pub(crate) const HERO_BADGE_SIZE: f32 = 12.0;
/// The preview badge's line height.
pub(crate) const HERO_BADGE_LINE: f32 = 18.0;
/// The preview badge's side padding.
pub(crate) const HERO_BADGE_PAD_X: f32 = 7.0;
/// The preview badge's top padding.
pub(crate) const HERO_BADGE_PAD_Y: f32 = 1.0;
/// The preview badge's top margin.
pub(crate) const HERO_BADGE_TOP: f32 = 2.0;
/// The clearance the hero stack adds around the composer card.
pub(crate) const HERO_CLEARANCE: f32 = 16.0;
/// The composer stack's gap in the hero phase.
pub(crate) const HERO_GROUP_GAP: f32 = 8.0;
/// The composer stack's bottom padding in the hero phase.
pub(crate) const HERO_GROUP_PB: f32 = 32.0;
/// The workspace row's gap.
pub(crate) const HERO_WS_ROW_GAP: f32 = 2.0;
/// The workspace row's top margin.
pub(crate) const HERO_WS_ROW_TOP: f32 = 4.0;
/// The workspace row's left padding.
pub(crate) const HERO_WS_ROW_PAD_L: f32 = 20.0;
/// The workspace row's right padding.
pub(crate) const HERO_WS_ROW_PAD_R: f32 = 16.0;
/// The workspace chip's minimum height.
pub(crate) const HERO_WS_MIN_H: f32 = 28.0;
/// The workspace chip's side padding.
pub(crate) const HERO_WS_PAD_X: f32 = 8.0;
/// The workspace chip's gap.
pub(crate) const HERO_WS_GAP: f32 = 4.0;
/// The workspace chip's label size.
pub(crate) const HERO_WS_SIZE: f32 = 13.0;
/// The workspace chip's label line height.
pub(crate) const HERO_WS_LINE: f32 = 20.0;
/// The workspace chip's maximum width.
pub(crate) const HERO_WS_MAX_W: f32 = 360.0;
/// The workspace chip's folder glyph.
pub(crate) const HERO_WS_ICON: f32 = 16.0;
/// The workspace chip's chevron.
pub(crate) const HERO_WS_CHEVRON: f32 = 12.0;

/// The meter's three composition tints. The reference draws these from its
/// `static` palette, which no theme step moves, so they are fixed here too.
pub(crate) const METER_SYSTEM: u32 = 0xADB2B8;
pub(crate) const METER_TOOLS: u32 = 0xA78BFA;
pub(crate) const METER_MESSAGES: u32 = 0x4D93F8;

/// The to-do panel's inner side inset.
pub(crate) const TODO_SIDE_INSET: f32 = 32.0;
/// The panel's corner radius (`radius-lg`).
pub(crate) const TODO_RADIUS: f32 = 16.0;
/// The panel body's padding and column gap.
pub(crate) const TODO_PAD_X: f32 = 12.0;
pub(crate) const TODO_PAD_Y: f32 = 6.0;
pub(crate) const TODO_GAP: f32 = 8.0;
/// The header's icon-to-label gap, and the item row's glyph gap.
pub(crate) const TODO_HEAD_GAP: f32 = 10.0;
/// The title's size and line box (13/24 at weight 500).
pub(crate) const TODO_TITLE: f32 = 13.0;
pub(crate) const TODO_TITLE_LINE: f32 = 24.0;
/// The progress summary's and the item rows' line box (13/20).
pub(crate) const TODO_LINE: f32 = 20.0;
/// The item row's glyph slot, the dot it may paint, and its core.
pub(crate) const TODO_GLYPH: f32 = 16.0;
pub(crate) const TODO_DOT: f32 = 10.0;
pub(crate) const TODO_DOT_CORE: f32 = 6.0;
/// The running step's spinner diameter.
pub(crate) const TODO_SPINNER: f32 = 14.0;
/// The spinner's stroke and radius, scaled from the reference's 24-unit
/// viewBox: a 9.5 radius with a 2-wide stroke, drawn at 14px.
pub(crate) const TODO_SPINNER_STROKE: f32 = 1.17;
pub(crate) const TODO_SPINNER_RADIUS: f32 = 5.54;
/// The header chevron.
pub(crate) const TODO_CHEVRON: f32 = 14.0;
/// The expanded list's cap before it scrolls.
pub(crate) const TODO_LIST_MAX_H: f32 = 180.0;
/// The gap between the composer stack's children (`--dsh-composer-stack-gap`).
pub(crate) const COMPOSER_STACK_GAP: f32 = 6.0;

/// The queue dock's own metrics, measured from QueueDock.module.css.
pub(crate) const QUEUE_SIDE_INSET: f32 = 32.0;
pub(crate) const QUEUE_RADIUS: f32 = 16.0;
/// The panel's own vertical padding (2px 0).
pub(crate) const QUEUE_PAD_Y: f32 = 2.0;
/// The count header: a 36-tall button padded 4/12 at gap 10.
pub(crate) const QUEUE_HEAD_H: f32 = 36.0;
pub(crate) const QUEUE_HEAD_PAD_X: f32 = 12.0;
pub(crate) const QUEUE_HEAD_PAD_Y: f32 = 4.0;
pub(crate) const QUEUE_HEAD_GAP: f32 = 10.0;
/// The count's 13/24 line at weight 500, and the header chevron.
pub(crate) const QUEUE_COUNT: f32 = 13.0;
pub(crate) const QUEUE_COUNT_LINE: f32 = 24.0;
pub(crate) const QUEUE_CHEVRON: f32 = 14.0;
/// The header's and a lone row's leading queue glyph.
pub(crate) const QUEUE_GLYPH: f32 = 16.0;
/// A row: 36 minimum, radius 12, padded 4/5/4/12 at gap 10.
pub(crate) const QUEUE_ROW_MIN_H: f32 = 36.0;
pub(crate) const QUEUE_ROW_RADIUS: f32 = 12.0;
pub(crate) const QUEUE_ROW_GAP: f32 = 10.0;
pub(crate) const QUEUE_ROW_PAD_L: f32 = 12.0;
pub(crate) const QUEUE_ROW_PAD_R: f32 = 5.0;
pub(crate) const QUEUE_ROW_PAD_Y: f32 = 4.0;
/// The list's cap before it scrolls, and the preview's character budget.
pub(crate) const QUEUE_LIST_MAX_H: f32 = 180.0;
pub(crate) const QUEUE_PREVIEW_CHARS: usize = 200;
/// A row action: a 28px round hit box at gap 10 holding a 14px glyph.
pub(crate) const QUEUE_ACTION: f32 = 28.0;
pub(crate) const QUEUE_ACTION_GAP: f32 = 10.0;
pub(crate) const QUEUE_ACTION_GLYPH: f32 = 14.0;
/// The Send now control: the requested 20x20 box, smaller than the edit/remove
/// pair so it cannot grow a row or push the preview.
pub(crate) const QUEUE_STEER: f32 = 20.0;
/// Its glyph: the send button's own arrow, at the row actions' 14px size.
pub(crate) const QUEUE_STEER_GLYPH: f32 = 14.0;
/// The row editor's own box: min-height 28, radius 6, padded 3/8.
pub(crate) const QUEUE_EDITOR_MIN_H: f32 = 28.0;
/// The queue editor's ceiling, measured: `.editor{max-height:127px}`, with the
/// wrapper scrolling past it like the composer's own.
pub(crate) const QUEUE_EDITOR_MAX_H: f32 = 127.0;
/// How many lines the queue editor draws before that 127px ceiling governs.
pub(crate) const QUEUE_EDITOR_MAX_ROWS: usize = 5;
pub(crate) const QUEUE_EDITOR_RADIUS: f32 = 6.0;
pub(crate) const QUEUE_EDITOR_PAD_X: f32 = 8.0;
/// How far the dock tucks its bottom edge under the composer card.
pub(crate) const QUEUE_OVERLAP: f32 = 3.0;
/// The dock's bottom margin: the reference's `calc(0 - stack-gap - 3px)`, which
/// pulls the card up over the panel's square bottom corners.
pub(crate) const QUEUE_BOTTOM_MARGIN: f32 = -(QUEUE_OVERLAP + COMPOSER_STACK_GAP);

/// A completed step's dot.
pub(crate) const TODO_DONE: u32 = 0x22C55E;

/// A pending step's dot.
pub(crate) fn todo_idle() -> u32 {
    if is_dark() { 0x545557 } else { 0xD4D4D4 }
}

/// The hero preview badge's fill.
pub(crate) fn hero_badge_bg() -> u32 {
    if is_dark() { 0x34415B } else { 0xE4EDFD }
}

/// The hero preview badge's text.
pub(crate) fn hero_badge_fg() -> u32 {
    if is_dark() { 0xF9FAFB } else { 0x0E3074 }
}

/// The hero preview badge's `.5px` ring.
pub(crate) fn hero_badge_border() -> u32 {
    blend(hero_badge_fg(), hero_badge_bg(), 0.94)
}

/// A caption glyph's colour.
pub(crate) fn caption() -> u32 {
    if is_dark() { 0x81858C } else { 0xADB2B8 }
}

/// A stat pill's text size: the reference's `secondary - 1px`.
pub(crate) fn stat_size_at(px: u32) -> f32 {
    small_size_at(px) - 1.0
}

/// A stat pill's line height: the reference's `20px + secondary delta`.
pub(crate) fn stat_line_at(px: u32) -> f32 {
    20.0 + (small_size_at(px) - 13.0)
}

/// A code block's text size at a given content size: one step under the
/// secondary size, so code follows the reader's font-size setting instead of
/// sitting at a fixed 11px.
pub(crate) fn code_size_at(px: u32) -> f32 {
    (small_size_at(px) - 1.0).max(10.0)
}

/// A code block's line height at a given content size.
pub(crate) fn code_line_at(px: u32) -> f32 {
    code_size_at(px) + 8.0
}

/// A tool step body's text size at a given content size.
pub(crate) fn step_size_at(px: u32) -> f32 {
    small_size_at(px)
}

/// A tool step body's line height at a given content size.
pub(crate) fn step_line_at(px: u32) -> f32 {
    stat_line_at(px)
}

/// Whether the applied palette is dark, read back from the page colour.
pub(crate) fn is_dark() -> bool {
    let page = page();
    let sum = ((page >> 16) & 0xFF) + ((page >> 8) & 0xFF) + (page & 0xFF);
    sum < 3 * 128
}
/// The reference's sidebar store default: AppFrame keeps layoutInfo.sidebar
/// and falls back to 280 when it holds none, so this is a default and not a
/// fixed width (a drag replaces it).
pub(crate) const SIDEBAR_W: f32 = 280.0;

/// The contract range of the reference's own setSidebar,
/// clampWidth(px, 264, 420), so a drag cannot leave the column outside it.
pub(crate) const SIDEBAR_MIN: f32 = 264.0;
pub(crate) const SIDEBAR_MAX: f32 = 420.0;

/// The reference's sidebar DragHandle: an 8px col-resize strip with
/// margin-left:-4px, so it straddles the seam.
pub(crate) const SIDEBAR_HANDLE_W: f32 = 8.0;

/// The sidebar root's own horizontal padding, measured `6px 12px`.
pub(crate) const SIDEBAR_PAD_X: f32 = 12.0;

/// Where the window parks its three buttons, in window coordinates.
pub(crate) const TRAFFIC_LIGHTS_ORIGIN: (f32, f32) = (14.0, 18.0);

/// One standard window button's diameter, measured in the same pass as the
/// origin above: three 12px buttons with two 8px gaps are the 52px span the
/// inset's right edge rounds up from.
pub(crate) const TRAFFIC_LIGHT_DIAMETER: f32 = 12.0;

/// The vertical centre line of the window buttons: their measured 18px top plus
/// half a button, i.e. y=24. This is what the corner column's tab row centres
/// on; the 52px strip's own centre (26) is two pixels lower.
pub(crate) const fn traffic_light_center_y() -> f32 {
    TRAFFIC_LIGHTS_ORIGIN.1 + TRAFFIC_LIGHT_DIAMETER / 2.0
}

/// The zone the window's traffic lights occupy at the top-left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TrafficLightInset {
    /// The zone's right edge, measured from the window's left edge.
    pub(crate) right: f32,
    /// The zone's bottom edge, measured from the window's top edge.
    pub(crate) bottom: f32,
}

/// The one measurement of the traffic-light zone; see [TrafficLightInset].
pub(crate) const fn traffic_light_inset() -> TrafficLightInset {
    TrafficLightInset {
        right: 76.0,
        bottom: 52.0,
    }
}

/// The reference's SIDEBAR_AUTO_COLLAPSE: below this viewport width the
/// sidebar folds to its collapsed width unless the reader expanded it over
/// the squeezed centre. The comparison is strict, so exactly 1024 is not narrow.
pub(crate) const SIDEBAR_AUTO_COLLAPSE: f32 = 1024.0;

/// Whether the sidebar is folded, exactly as the reference resolves it:
/// narrow ? !narrowExpanded : storedCollapsed. The stored flag is the
/// layoutInfo.sidebar === 0 sentinel and the narrow flag is runtime only, so a
/// window that widens again falls back to what the reader stored.
pub(crate) fn sidebar_folded(viewport: f32, stored_collapsed: bool, narrow_expanded: bool) -> bool {
    if viewport < SIDEBAR_AUTO_COLLAPSE {
        !narrow_expanded
    } else {
        stored_collapsed
    }
}

/// The sidebar column width: the dragged preference, or the reference's 280
/// default, clamped and rounded exactly as clampWidth does. The reference's 0
/// sentinel means collapsed and is not a width, so bsh keeps collapse in
/// AppState::sidebar_collapsed instead.
pub(crate) fn resolve_sidebar_width(stored: Option<f32>) -> f32 {
    stored
        .unwrap_or(SIDEBAR_W)
        .round()
        .clamp(SIDEBAR_MIN, SIDEBAR_MAX)
}

/// The right panel's store default width.
pub(crate) const RIGHT_PANEL_W: f32 = 480.0;

/// The contract range a right-panel drag cannot leave.
pub(crate) const RIGHT_PANEL_MIN: f32 = 320.0;
pub(crate) const RIGHT_PANEL_MAX: f32 = 760.0;

/// The panel's own width: the dragged preference, or the default, clamped and
/// rounded the way the sidebar's is.
pub(crate) fn resolve_right_panel_width(stored: Option<f32>) -> f32 {
    stored
        .unwrap_or(RIGHT_PANEL_W)
        .round()
        .clamp(RIGHT_PANEL_MIN, RIGHT_PANEL_MAX)
}

/// The share of the viewport the panel is allowed to eat, so a maximised
/// panel still leaves the transcript readable beside it.
pub(crate) const RIGHT_PANEL_MAX_SHARE: f32 = 0.5;

/// The resolved panel width for a viewport: the stored width, or the larger
/// of the panel default and half the viewport when the reader asked for the
/// panel to fill what it can.
pub(crate) fn right_panel_width_at(available: f32, stored: Option<f32>) -> f32 {
    resolve_right_panel_width(stored).min((available * RIGHT_PANEL_MAX_SHARE).max(RIGHT_PANEL_MIN))
}

/// The right panel's row height, matching the sidebar's own rows so a
/// switching reader never re-measures the list.
pub(crate) const RIGHT_ROW_H: f32 = 28.0;

/// The panel's header and tab-bar height.
pub(crate) const RIGHT_BAR_H: f32 = 40.0;

/// The right panel's tab row height: the measured 28px chip.
pub(crate) const RIGHT_TAB_H: f32 = 28.0;

/// The open bar's top pad: (40 - 28) / 2, which centres the tab row and is the
/// 6px the open-sidebar test pins.
pub(crate) const RIGHT_BAR_TOP_PAD: f32 = (RIGHT_BAR_H - RIGHT_TAB_H) / 2.0;

/// The band's top pad: the row centres on the WINDOW BUTTONS, not on the 52px
/// strip. The buttons centre on y=24 (see [`traffic_light_center_y`]), so a
/// 28px row starts at y=10. The strip's own centre is 26, and a screenshot
/// showed that centring on it alone left the tabs sitting high against the
/// lights.
pub(crate) const RIGHT_BAR_BAND_PAD: f32 = traffic_light_center_y() - RIGHT_TAB_H / 2.0;

/// The padding the panel draws around its own body.
pub(crate) const RIGHT_PAD: f32 = 12.0;

/// The mono size the Start cards draw their shortcut hint at, matching the
/// reference's own 11px description and hint figures.
pub(crate) const RIGHT_HINT_SIZE: f32 = 11.0;

/// The 38px header height the reference's own FilesBody measures.
pub(crate) const FILES_HEADER_H: f32 = 38.0;

/// The floor of the reference's chat column, centred in the main area.
pub(crate) const WINDOWS_KEPT: usize = 4;

/// How close to the transcript's top a reader gets before the window above it
/// is paged in. A screen's worth of distance, so the rows are there before the
/// eye arrives.
pub(crate) const PAGE_TRIGGER: f32 = 400.0;

/// How far a step row sits in from the message it belongs to.
pub(crate) const TOOL_INDENT: f32 = 18.0;
/// The ceiling on an expanded step body, so one long output cannot own the
/// transcript.
pub(crate) const TOOL_BODY_MAX: f32 = 220.0;

/// The reference's 680px floor, and the width an unmeasured frame draws.
pub(crate) const CHAT_W: f32 = 680.0;
/// The empty band the column keeps on each side of the transcript.
pub(crate) const CHAT_GUTTER: f32 = 32.0;
/// The conversation column's share of the chat width.
pub(crate) const CHAT_SHARE: f32 = 0.9;

/// How much of the left band the transcript keeps, measured against the band
/// the right side still holds.
pub(crate) const CHAT_LEFT_SHARE: f32 = 0.4;

/// The left inset the transcript keeps for a column and a chat width.
pub(crate) fn chat_left_inset(column: f32, chat: f32) -> f32 {
    // Rounded to a whole pixel: the handle parks 24 outside this edge, and a
    // fractional inset painted as a snapped pad put the strip 1.2px off it.
    (((column - chat) / 2.0).max(0.0) * CHAT_LEFT_SHARE).round()
}

/// The chat column for a measured conversation column: the reference's clamp,
/// fitted to the room the column actually has (`fit_chat_width`).
pub(crate) fn chat_width_at(conversation_w: f32) -> f32 {
    // The share fills the column; the gutter is the only ceiling, so a wide
    // window cannot leave the bands the reference clamp leaves.
    let ceiling = (conversation_w - 2.0 * CHAT_GUTTER).max(CHAT_W);
    let ideal = (conversation_w * CHAT_SHARE).clamp(CHAT_W, ceiling);
    fit_chat_width(conversation_w, ideal)
}

/// The reference's `--dsh-composer-side-clearance`: the 16px the composer seat
/// gives up on each side of the card. The hero stack keeps the same clearance.
pub(crate) const COMPOSER_CLEARANCE: f32 = HERO_CLEARANCE;

/// The narrowest a fitted chat column settles at.
pub(crate) const CHAT_MIN_FIT: f32 = 240.0;

/// One rule for every consumer of the chat content width: the width that fits
/// the room the column has left after its own horizontal chrome.
pub(crate) fn fit_chat_width(column: f32, resolved: f32) -> f32 {
    if column <= 0.0 {
        return resolved;
    }
    let room = (column - COMPOSER_WIDEN - 2.0 * COMPOSER_CLEARANCE).max(0.0);
    // The minimum still has to fit: a column narrower than it gives up every
    // pixel it has rather than letting the floor overflow again.
    let floor = room.min(CHAT_MIN_FIT);
    resolved.min(room).max(floor)
}

/// The composer card for a chat column: the chat width plus its measured 32,
/// capped to the seat the column actually has.
pub(crate) fn composer_width_at(column: f32, chat: f32) -> f32 {
    let ideal = chat + COMPOSER_WIDEN;
    if column <= 0.0 {
        return ideal;
    }
    ideal.min((column - 2.0 * COMPOSER_CLEARANCE).max(0.0))
}

/// The hero stack for a chat column: the card plus its clearance a side, capped
/// at the column - the reference's `min(card + 2 * clearance, 100%)`.
pub(crate) fn hero_width_at(column: f32, card: f32) -> f32 {
    let ideal = card + 2.0 * COMPOSER_CLEARANCE;
    if column <= 0.0 {
        return ideal;
    }
    ideal.min(column)
}

/// The composer field's own text width: the card less the reference's editor
/// padding (`4px 8px 0 14px`), its `.scroll` margin-right of 4, and the kit's
/// interior padding is already part of that 14/8 because the wrapper carries
/// the difference.
pub(crate) fn composer_field_width(card: f32) -> f32 {
    (card - COMPOSER_INPUT_PAD_L - COMPOSER_INPUT_PAD_R - COMPOSER_INPUT_MR).max(0.0)
}

/// The floor a DRAGGED content width takes, measured 640. The clamp's own floor
/// is 680, so a drag may pull the column 40px narrower than the default.
pub(crate) const CONTENT_MIN_DRAG: f32 = 640.0;
/// The width handle's own box, measured min(10px, (column - content) / 2 - 48).
pub(crate) const HANDLE_STRIP_W: f32 = 10.0;
/// The measured clearance between the content column's edge and its handle.
pub(crate) const HANDLE_OFFSET: f32 = 24.0;

/// The reference's own resolveContentWidth(columnWidth, preference):
/// const max = Math.max(CONTENT_MIN, columnWidth - CONTENT_EDGE_BUDGET); if
/// (preference !== null) return Math.min(Math.max(preference, CONTENT_MIN), max);
/// return Math.max(680, Math.min(columnWidth * .64, 920)) - a stored
/// preference wins over the clamp, and with none the column is
/// [chat_width_at].
pub(crate) fn resolve_content_width(column: f32, preference: Option<f32>) -> f32 {
    let max = (column - 2.0 * CHAT_GUTTER).max(CONTENT_MIN_DRAG);
    match preference {
        Some(preference) => fit_chat_width(column, preference.clamp(CONTENT_MIN_DRAG, max)),
        None => chat_width_at(column),
    }
}

/// The width a master-detail pane gives one of its own side columns.
pub(crate) fn pane_side(pane: f32, designed: f32, share: f32, floor: f32) -> f32 {
    if pane <= 0.0 {
        return designed;
    }
    let floor = floor.min(designed);
    (pane * share).clamp(floor, designed)
}

/// The narrowest a pane's body keeps when a side column is parked beside it.
pub(crate) const PANE_BODY_MIN: f32 = 220.0;

/// The measured handle strip: min(10px, calc((100% - content) / 2 - 24px -
/// 24px)) - the gutter it sits in, capped at ten.
pub(crate) fn handle_width_at(column: f32, content: f32) -> f32 {
    ((column - content) / 2.0 - 2.0 * HANDLE_OFFSET).clamp(0.0, HANDLE_STRIP_W)
}

/// The width handle's bar colour: the reference paints it
/// --dsw-alias-scrollbar-bg-l1, measured as --dsw-static-neutral-200
/// (#e5e5e5) in light and --dsw-static-neutral-700 (#3c3c3d) in dark. RGBA,
/// since the fades need the same colour at zero alpha.
pub(crate) fn scrollbar_bar() -> u32 {
    if is_dark() { 0x3C3C3DFF } else { 0xE5E5E5FF }
}

/// The wash behind an added line of a step's patch.
fn tint(base: u32, accent: u32, t: f32) -> u32 {
    let channel = |shift: u32| {
        let b = ((base >> shift) & 0xFF) as f32;
        let a = ((accent >> shift) & 0xFF) as f32;
        // A CHANNEL is 0..255, so it clamps there: clamping to 0..1 saturated
        // every channel to white, which is how the wash came out blank.
        (b + (a - b) * t).clamp(0.0, 255.0).round() as u32
    };
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

/// The wash behind an added line of a patch.
pub(crate) fn diff_add() -> u32 {
    tint(page(), success(), 0.14)
}

/// The wash behind a removed line of a patch.
pub(crate) fn diff_del() -> u32 {
    tint(page(), error(), 0.14)
}
/// The changed-files card's header fill.
pub(crate) fn changes_fill() -> u32 {
    if is_dark() { 0x2A2A2B } else { 0xFAFAFA }
}

/// The header's fill under the pointer: `--changes-hover`, measured as
/// `--dsw-static-neutral-100` (light) / `-800` (dark).
pub(crate) fn changes_hover() -> u32 {
    if is_dark() { 0x333334 } else { 0xF5F5F5 }
}

/// The 40x40 file tile's fill: the reference mixes the static neutral-00 -
/// pure white in BOTH themes - half into the header, and 5% of it in dark.
pub(crate) fn changes_tile() -> u32 {
    if is_dark() {
        tint(changes_fill(), 0xFFFFFF, 0.05)
    } else {
        tint(changes_fill(), 0xFFFFFF, 0.5)
    }
}

/// The measured metrics of the changed-files card and its rows.
pub(crate) const CHANGES_HEADER_H: f32 = 60.0;
pub(crate) const CHANGES_TILE: f32 = 40.0;
pub(crate) const CHANGES_TILE_RADIUS: f32 = 10.0;
pub(crate) const CHANGES_TITLE_SIZE: f32 = 13.0;
pub(crate) const CHANGES_TITLE_LINE: f32 = 20.0;
pub(crate) const CHANGES_STAT_SIZE: f32 = 10.0;
pub(crate) const CHANGES_STAT_LINE: f32 = 16.0;
pub(crate) const CHANGES_ROW_PAD_L: f32 = 14.0;
pub(crate) const CHANGES_ROW_PAD_R: f32 = 18.0;
pub(crate) const CHANGES_ROW_PAD_Y: f32 = 7.0;
pub(crate) const CHANGES_ROW_LINE: f32 = 18.0;
pub(crate) const CHANGES_ROW_SIZE: f32 = 11.0;
pub(crate) const CHANGES_PATH_SIZE: f32 = 12.0;
/// The rows the card shows before it folds, measured as the reference's
/// `COLLAPSED_ROWS` - "the design's summary height for a closing message".
pub(crate) const CHANGES_COLLAPSED_ROWS: usize = 4;

/// The measured bar: a 2px column, 72 tall, whose solid 16px band sits
/// between two 28px fades - the reference's transparent calc(y - 36px) ->
/// scrollbar-bg-l1 calc(y - 8px) -> scrollbar-bg-l1 calc(y + 8px) ->
/// transparent calc(y + 36px).
pub(crate) const HANDLE_BAR_W: f32 = 2.0;
pub(crate) const HANDLE_BAR_H: f32 = 72.0;
pub(crate) const HANDLE_BAR_FADE: f32 = 28.0;
pub(crate) const HANDLE_BAR_BAND: f32 = 16.0;
/// The session row height.
pub(crate) const ROW_H: f32 = 44.0;
/// The transcript side inset.
pub(crate) const INSET: f32 = 64.0;

/// The kit's platform-default monospace family, mirrored here for the places
/// that draw code through a per-element family rather than the kit theme.
pub(crate) fn default_code_font() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else if cfg!(target_os = "windows") {
        "Consolas"
    } else {
        "DejaVu Sans Mono"
    }
}

/// The virtual UI family GPUI resolves on every platform.
const SYSTEM_UI_FONT: &str = ".SystemUIFont";

/// The families the reader asked for; empty means the platform default.
#[derive(Clone, Default)]
struct FontPrefs {
    ui: String,
    code: String,
}

thread_local! {
    static FONT_PREFS: RefCell<FontPrefs> = RefCell::new(FontPrefs::default());
    /// The kit's own resolved families before any reader preference; restoring
    /// an empty field returns to these rather than guessing a family name.
    static FONT_BASELINE: RefCell<Option<(SharedString, SharedString)>> = const { RefCell::new(None) };
    static UI_FAMILY: RefCell<SharedString> = RefCell::new(SharedString::from(SYSTEM_UI_FONT));
    static CODE_FAMILY: RefCell<SharedString> =
        RefCell::new(SharedString::from(default_code_font()));
}

/// Record the reader's chosen UI and code font families. Call [`sync`] after to
/// validate and apply them.
pub(crate) fn set_font_families(ui: &str, code: &str) {
    FONT_PREFS.with(|cell| {
        let mut prefs = cell.borrow_mut();
        prefs.ui = ui.trim().to_string();
        prefs.code = code.trim().to_string();
    });
}

/// The code face every code surface draws with.
pub(crate) fn code_font() -> SharedString {
    CODE_FAMILY.with(|cell| cell.borrow().clone())
}

/// The installed font families the font-family pickers offer, sorted
/// case-insensitively and de-duplicated; hidden system faces are left out.
pub(crate) fn installed_font_families(cx: &App) -> Vec<String> {
    static CACHE: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| sorted_font_families(platform_font_families(cx)))
        .clone()
}

/// Enumerate the installed font families natively on macOS. GPUI's
/// `all_font_names` asserts on descriptors whose family attribute is not a
/// `CFString`; AppKit's own manager answers the same list without that panic.
#[cfg(target_os = "macos")]
fn platform_font_families(_cx: &App) -> Vec<String> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSFontManager;
    let Some(mtm) = MainThreadMarker::new() else {
        return Vec::new();
    };
    let manager = NSFontManager::sharedFontManager(mtm);
    manager
        .availableFontFamilies()
        .iter()
        .map(|name| name.to_string())
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn platform_font_families(cx: &App) -> Vec<String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        cx.text_system().all_font_names()
    }))
    .unwrap_or_default()
}

/// Sort and de-duplicate a font-family list for the pickers: hidden system
/// faces (leading `.`) and blanks are left out.
fn sorted_font_families(names: Vec<String>) -> Vec<String> {
    let mut names: Vec<String> = names
        .into_iter()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty() && !name.starts_with('.'))
        .collect();
    names.sort_by_key(|name| name.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    names
}

/// Whether `family` is empty (the default) or installed on this machine.
#[allow(dead_code)]
pub(crate) fn font_available(cx: &App, family: &str) -> bool {
    let family = family.trim();
    if family.is_empty() {
        return true;
    }
    cx.text_system()
        .all_font_names()
        .iter()
        .any(|name| name.eq_ignore_ascii_case(family))
}

/// Apply the reader's font families to the kit theme and to the code face.
/// Unknown families fall back to the shipped default so a typo never reaches
/// GPUI's panicking family lookup.
fn sync_fonts(cx: &mut App) {
    let prefs = FONT_PREFS.with(|cell| cell.borrow().clone());
    let baseline = FONT_BASELINE.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.is_none() {
            *cell = Some((
                cx.theme().font_family.clone(),
                cx.theme().mono_font_family.clone(),
            ));
        }
        cell.as_ref().expect("just populated").clone()
    });
    let installed = if prefs.ui.trim().is_empty() && prefs.code.trim().is_empty() {
        None
    } else {
        Some(cx.text_system().all_font_names())
    };
    let resolve = |requested: &str, fallback: &SharedString| -> SharedString {
        let requested = requested.trim();
        if requested.is_empty() {
            return fallback.clone();
        }
        match installed.as_deref() {
            Some(names) => names
                .iter()
                .find(|name| name.eq_ignore_ascii_case(requested))
                .map(|name| SharedString::from(name.clone()))
                .unwrap_or_else(|| fallback.clone()),
            None => fallback.clone(),
        }
    };
    let ui = resolve(&prefs.ui, &baseline.0);
    let code = resolve(&prefs.code, &baseline.1);
    UI_FAMILY.with(|cell| *cell.borrow_mut() = ui.clone());
    CODE_FAMILY.with(|cell| *cell.borrow_mut() = code.clone());
    if cx.theme().font_family != ui || cx.theme().mono_font_family != code {
        Theme::update(cx, |theme| {
            theme.font_family = ui;
            theme.mono_font_family = code;
        });
    }
}
/// Copy the active kit theme into this thread's token block.
///
/// An extension theme is layered onto the kit theme here, not only onto the
/// views' own tokens: the kit's components (diffs, inputs, popovers, code
/// blocks) read the kit theme, and leaving them on the kit's light or dark
/// palette was what kept a white code block and diff behind a dark theme.
pub(crate) fn sync(cx: &mut App) {
    if let Some(config) = extension_config(cx) {
        Theme::update(cx, |theme| theme.apply_config(&config));
    }
    sync_fonts(cx);
    let palette = palette_of(cx.theme());
    PALETTE.with(|cell| {
        let mut palette = palette;
        apply_extension_tokens(&mut palette);
        cell.set(palette);
        publish_webview_theme(palette);
    });
}

/// The 16 view tokens a kit [`ThemeColor`] resolves to, before extension
/// overrides.
fn palette_of(t: &ThemeColor) -> Palette {
    let fg = t.foreground;
    let bg = t.background;
    Palette {
        page: hx(bg),
        sidebar_bg: hx(t.sidebar),
        selected_row: hx_over(t.sidebar_accent, t.sidebar),
        new_session_fill: hx(t.secondary),
        hover: hx(t.secondary_hover),
        text: hx(fg),
        muted: hx(t.muted_foreground),
        faint: blend(hx(t.muted_foreground), hx(bg), 0.10),
        border_soft: hx_over(t.border, bg),
        border: mix(fg, bg, 0.16),
        border_strong: mix(fg, bg, 0.32),
        accent: hx(t.primary),
        error: hx(t.danger),
        success: hx(t.success),
        warn: hx(t.warning),
        user_bubble: hx(t.secondary),
    }
}

/// The light or dark mode a token map asks for, from its `page` colour.
pub(crate) fn palette_mode(colors: &BTreeMap<String, String>) -> Option<&'static str> {
    let raw = colors.get("page")?.trim();
    let hex = raw.strip_prefix('#').unwrap_or(raw);
    if hex.len() < 6 {
        return None;
    }
    let color = u32::from_str_radix(&hex[..6], 16).ok()?;
    Some(if is_light(color) { "light" } else { "dark" })
}

/// The light or dark mode an installed extension palette asks for, from its
/// page colour.
fn extension_mode() -> Option<&'static str> {
    EXTENSION_TOKENS.with(|cell| {
        cell.borrow()
            .iter()
            .find(|(token, _)| token == "page")
            .map(|(_, color)| if is_light(*color) { "light" } else { "dark" })
    })
}

/// The kit theme config for the active extension palette: the BSH config of
/// the mode the palette asks for, with every colour token replaced by the
/// extension's own, so the kit's components follow the extension theme too.
fn extension_config(cx: &App) -> Option<Rc<ThemeConfig>> {
    if EXTENSION_TOKENS.with(|cell| cell.borrow().is_empty()) {
        return None;
    }
    let mode = extension_mode().unwrap_or_else(|| {
        if cx.theme().mode.is_dark() {
            "dark"
        } else {
            "light"
        }
    });
    let name: SharedString = if mode == "dark" {
        "BSH Dark"
    } else {
        "BSH Light"
    }
    .into();
    let base = ThemeRegistry::global(cx).themes().get(&name).cloned()?;
    let mut probe = Theme::default();
    probe.apply_config(&base);
    let mut palette = palette_of(&probe.colors);
    apply_extension_tokens(&mut palette);
    let mut value = serde_json::to_value(&*base).ok()?;
    let colors = value.get_mut("colors")?.as_object_mut()?;
    for (key, color) in kit_colors(palette) {
        colors.insert(key.to_string(), serde_json::Value::String(color));
    }
    let mut config: ThemeConfig = serde_json::from_value(value).ok()?;
    config.name = "Extension".into();
    Some(Rc::new(config))
}

/// The kit's colour tokens for a palette, keyed by [`ThemeConfig`]'s colour
/// names. Derived from the 16 view tokens so no kit surface has a colour the
/// extension theme did not choose.
fn kit_colors(p: Palette) -> Vec<(&'static str, String)> {
    let hex = |color: u32| format!("#{color:06x}");
    let alpha = |color: u32, a: u32| format!("#{color:06x}{a:02x}");
    let on = |color: u32| {
        if contrast_ratio(color, p.page) > contrast_ratio(color, 0xFFFFFF) {
            p.page
        } else {
            0xFFFFFF
        }
    };
    let hover_accent = blend(p.accent, p.text, 0.15);
    // Pressed states move further toward the ink, so contrast rises instead of
    // washing out against the surface's page colour.
    let active_accent = blend(p.accent, p.text, 0.28);
    let error_hover = blend(p.error, p.text, 0.12);
    let error_active = blend(p.error, p.text, 0.28);
    let success_hover = blend(p.success, p.text, 0.12);
    let success_active = blend(p.success, p.text, 0.28);
    let warn_hover = blend(p.warn, p.text, 0.12);
    let warn_active = blend(p.warn, p.text, 0.28);
    let info_hover = blend(p.accent, p.text, 0.12);
    let info_active = blend(p.accent, p.text, 0.28);
    let cyan = blend(p.success, p.accent, 0.55);
    let magenta = blend(p.error, p.accent, 0.50);
    vec![
        ("background", hex(p.page)),
        ("foreground", hex(p.text)),
        ("border", hex(p.border)),
        ("input.border", hex(p.border)),
        ("window.border", hex(p.border)),
        ("ring", hex(p.accent)),
        ("caret", hex(p.accent)),
        ("overlay", alpha(0x000000, 0x80)),
        ("sidebar.background", hex(p.sidebar_bg)),
        ("sidebar.foreground", hex(p.text)),
        ("sidebar.border", hex(p.border)),
        ("sidebar.accent.background", hex(p.selected_row)),
        ("sidebar.accent.foreground", hex(p.text)),
        ("sidebar.primary.background", hex(p.accent)),
        ("sidebar.primary.foreground", hex(on(p.accent))),
        ("primary.background", hex(p.accent)),
        ("primary.foreground", hex(on(p.accent))),
        ("primary.hover.background", hex(hover_accent)),
        ("primary.active.background", hex(active_accent)),
        ("accent.background", hex(p.hover)),
        ("accent.foreground", hex(p.text)),
        ("secondary.background", hex(p.new_session_fill)),
        ("secondary.foreground", hex(p.text)),
        ("secondary.hover.background", hex(p.hover)),
        ("secondary.active.background", hex(p.selected_row)),
        ("muted.background", hex(p.new_session_fill)),
        ("muted.foreground", hex(p.muted)),
        ("popover.background", hex(p.new_session_fill)),
        ("popover.foreground", hex(p.text)),
        ("group_box.background", hex(p.new_session_fill)),
        ("group_box.foreground", hex(p.text)),
        ("group_box.title.foreground", hex(p.text)),
        ("accordion.background", hex(p.page)),
        ("button.background", hex(p.new_session_fill)),
        ("button.foreground", hex(p.text)),
        ("button.hover.background", hex(p.hover)),
        ("button.active.background", hex(p.selected_row)),
        ("button.primary.background", hex(p.accent)),
        ("button.primary.foreground", hex(on(p.accent))),
        ("button.primary.hover.background", hex(hover_accent)),
        ("button.primary.active.background", hex(active_accent)),
        ("button.secondary.background", hex(p.new_session_fill)),
        ("button.secondary.foreground", hex(p.text)),
        ("button.secondary.hover.background", hex(p.hover)),
        ("button.secondary.active.background", hex(p.selected_row)),
        ("button.danger.background", hex(p.error)),
        ("button.danger.foreground", hex(on(p.error))),
        ("button.danger.hover.background", hex(error_hover)),
        ("button.danger.active.background", hex(error_active)),
        ("button.success.background", hex(p.success)),
        ("button.success.foreground", hex(on(p.success))),
        ("button.success.hover.background", hex(success_hover)),
        ("button.success.active.background", hex(success_active)),
        ("button.warning.background", hex(p.warn)),
        ("button.warning.foreground", hex(on(p.warn))),
        ("button.warning.hover.background", hex(warn_hover)),
        ("button.warning.active.background", hex(warn_active)),
        ("button.info.background", hex(p.accent)),
        ("button.info.foreground", hex(on(p.accent))),
        ("button.info.hover.background", hex(info_hover)),
        ("button.info.active.background", hex(info_active)),
        ("danger.background", hex(p.error)),
        ("danger.foreground", hex(on(p.error))),
        ("danger.hover.background", hex(error_hover)),
        ("danger.active.background", hex(error_active)),
        ("success.background", hex(p.success)),
        ("success.foreground", hex(on(p.success))),
        ("success.hover.background", hex(success_hover)),
        ("success.active.background", hex(success_active)),
        ("warning.background", hex(p.warn)),
        ("warning.foreground", hex(on(p.warn))),
        ("warning.hover.background", hex(warn_hover)),
        ("warning.active.background", hex(warn_active)),
        ("info.background", hex(p.accent)),
        ("info.foreground", hex(on(p.accent))),
        ("info.hover.background", hex(info_hover)),
        ("info.active.background", hex(info_active)),
        ("list.background", hex(p.new_session_fill)),
        ("list.hover.background", hex(p.hover)),
        ("list.active.background", hex(p.selected_row)),
        ("list.active.border", hex(p.accent)),
        ("list.even.background", hex(p.new_session_fill)),
        ("list.head.background", hex(p.new_session_fill)),
        ("table.background", hex(p.page)),
        ("table.head.background", hex(p.new_session_fill)),
        ("table.head.foreground", hex(p.muted)),
        ("table.foot.background", hex(p.new_session_fill)),
        ("table.foot.foreground", hex(p.muted)),
        ("table.even.background", hex(p.new_session_fill)),
        ("table.hover.background", hex(p.hover)),
        ("table.active.background", hex(p.selected_row)),
        ("table.active.border", hex(p.accent)),
        ("table.row.border", hex(p.border_soft)),
        ("tab.background", "#00000000".to_string()),
        ("tab.active.background", hex(p.new_session_fill)),
        ("tab.foreground", hex(p.muted)),
        ("tab.active.foreground", hex(p.text)),
        ("tab_bar.background", hex(p.page)),
        ("tab_bar.segmented.background", hex(p.new_session_fill)),
        ("title_bar.background", hex(p.page)),
        ("title_bar.border", hex(p.border)),
        ("status_bar.background", hex(p.page)),
        ("status_bar.border", hex(p.border)),
        ("description_list.label.background", hex(p.new_session_fill)),
        ("description_list.label.foreground", hex(p.text)),
        ("skeleton.background", hex(p.new_session_fill)),
        ("switch.background", hex(p.selected_row)),
        ("switch.thumb.background", hex(p.text)),
        ("slider.background", hex(p.accent)),
        ("slider.thumb.background", hex(p.text)),
        ("progress.bar.background", hex(p.accent)),
        ("selection.background", alpha(p.accent, 0x3D)),
        ("drop_target.background", alpha(p.accent, 0x24)),
        ("drag.border", hex(p.accent)),
        ("scrollbar.background", "#00000000".to_string()),
        ("scrollbar.thumb.background", alpha(p.text, 0x26)),
        ("scrollbar.thumb.hover.background", alpha(p.text, 0x40)),
        ("link", hex(p.accent)),
        ("link.hover", hex(blend(p.accent, p.text, 0.20))),
        ("link.active", hex(active_accent)),
        ("chart.1", hex(p.accent)),
        ("chart.2", hex(p.success)),
        ("chart.3", hex(p.warn)),
        ("chart.4", hex(p.error)),
        ("chart.5", hex(magenta)),
        ("chart.bullish", hex(p.success)),
        ("chart.bearish", hex(p.error)),
        ("chart.grid", hex(p.border_soft)),
        ("base.blue", hex(p.accent)),
        ("base.blue.light", hex(blend(p.accent, p.text, 0.20))),
        ("base.cyan", hex(cyan)),
        ("base.cyan.light", hex(blend(cyan, p.text, 0.20))),
        ("base.green", hex(p.success)),
        ("base.green.light", hex(blend(p.success, p.text, 0.20))),
        ("base.magenta", hex(magenta)),
        ("base.magenta.light", hex(blend(magenta, p.text, 0.20))),
        ("base.red", hex(p.error)),
        ("base.red.light", hex(blend(p.error, p.text, 0.20))),
        ("base.yellow", hex(p.warn)),
        ("base.yellow.light", hex(blend(p.warn, p.text, 0.20))),
    ]
}

/// Publish the palette as the `--vscode-*` custom properties and theme kind
/// extension webviews style themselves from.
///
/// A VS Code webview is handed the active theme this way, so an extension
/// page written for VS Code (VisualJJ's views among them) reads its colours
/// from `var(--vscode-*)` and branches on the `vscode-light`/`vscode-dark`
/// class its body carries.
fn publish_webview_theme(palette: Palette) {
    let dark = !is_light(palette.page);
    let hex = |color: u32| format!("#{color:06x}");
    let rgba = |color: u32, alpha: f32| {
        format!(
            "rgba({}, {}, {}, {alpha:.2})",
            (color >> 16) & 0xff,
            (color >> 8) & 0xff,
            color & 0xff
        )
    };
    let widget = palette.new_session_fill;
    let on_accent = if contrast_ratio(palette.accent, palette.page)
        > contrast_ratio(palette.accent, 0xFFFFFF)
    {
        palette.page
    } else {
        0xFFFFFF
    };
    let accent_hover = {
        let sunk = sink(palette.accent, 0.12);
        let lifted = lift(palette.accent, 0.12);
        if contrast_ratio(sunk, on_accent) > contrast_ratio(lifted, on_accent) {
            sunk
        } else {
            lifted
        }
    };
    let variables: Vec<(String, String)> = [
        ("foreground", hex(palette.text)),
        ("disabledForeground", hex(palette.faint)),
        ("descriptionForeground", hex(palette.muted)),
        ("errorForeground", hex(palette.error)),
        ("focusBorder", hex(palette.accent)),
        ("contrastBorder", hex(palette.border_strong)),
        (
            "widget-shadow",
            rgba(0x000000, if dark { 0.36 } else { 0.16 }),
        ),
        ("editor-background", hex(palette.page)),
        ("editor-foreground", hex(palette.text)),
        ("editorWidget-background", hex(widget)),
        ("editorWidget-border", hex(palette.border)),
        ("editorHoverWidget-background", hex(widget)),
        ("editorHoverWidget-foreground", hex(palette.text)),
        ("editorHoverWidget-border", hex(palette.border)),
        ("sideBar-background", hex(palette.sidebar_bg)),
        ("sideBar-foreground", hex(palette.text)),
        ("panel-background", hex(palette.page)),
        ("panel-border", hex(palette.border)),
        ("panelTitle-activeForeground", hex(palette.text)),
        ("panelTitle-inactiveForeground", hex(palette.muted)),
        ("panelTitle-activeBorder", hex(palette.accent)),
        ("button-background", hex(palette.accent)),
        ("button-foreground", hex(on_accent)),
        ("button-hoverBackground", hex(accent_hover)),
        ("button-border", "transparent".to_string()),
        ("button-secondaryBackground", hex(palette.hover)),
        ("button-secondaryForeground", hex(palette.text)),
        ("button-secondaryHoverBackground", hex(palette.selected_row)),
        ("badge-background", hex(palette.accent)),
        ("badge-foreground", hex(on_accent)),
        ("checkbox-background", hex(palette.page)),
        ("checkbox-foreground", hex(palette.text)),
        ("checkbox-border", hex(palette.border_strong)),
        ("dropdown-background", hex(palette.page)),
        ("dropdown-foreground", hex(palette.text)),
        ("dropdown-border", hex(palette.border)),
        ("input-background", hex(palette.page)),
        ("input-foreground", hex(palette.text)),
        ("input-placeholderForeground", hex(palette.faint)),
        ("list-hoverBackground", hex(palette.hover)),
        ("list-activeSelectionBackground", hex(palette.selected_row)),
        ("list-activeSelectionForeground", hex(palette.text)),
        ("tab-activeForeground", hex(palette.text)),
        ("tab-unfocusedHoverBackground", hex(palette.hover)),
        ("textLink-foreground", hex(palette.accent)),
        ("textLink-activeForeground", hex(palette.accent)),
        ("textPreformat-foreground", hex(palette.text)),
        ("textBlockQuote-background", hex(widget)),
        ("textBlockQuote-border", hex(palette.border)),
        ("progressBar-background", hex(palette.accent)),
        ("scrollbar-shadow", "transparent".to_string()),
        ("scrollbarSlider-background", rgba(palette.text, 0.20)),
        ("scrollbarSlider-hoverBackground", rgba(palette.text, 0.30)),
        ("scrollbarSlider-activeBackground", rgba(palette.text, 0.40)),
        ("charts-red", hex(palette.error)),
        ("charts-blue", hex(palette.accent)),
        ("charts-green", hex(palette.success)),
        ("charts-yellow", hex(palette.warn)),
        (
            "charts-purple",
            hex(blend(palette.accent, palette.error, 0.5)),
        ),
        // A webview context menu is painted inside the page, so it needs the
        // menu colours a native VS Code menu would take from the theme.
        ("menu-background", hex(palette.new_session_fill)),
        ("menu-foreground", hex(palette.text)),
        ("menu-border", hex(palette.border_strong)),
        ("menu-selectionBackground", hex(palette.accent)),
        ("menu-selectionForeground", hex(on_accent)),
        ("menu-separatorBackground", hex(palette.border)),
        (
            "menu-shadow",
            rgba(0x000000, if dark { 0.36 } else { 0.16 }),
        ),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value))
    .collect();
    ferris_sdk::host_runtime::webview::set_host_theme(
        ferris_sdk::host_runtime::webview::WebviewTheme {
            kind: if dark { "vscode-dark" } else { "vscode-light" }.to_string(),
            name: if dark { "BSH Dark" } else { "BSH Light" }.to_string(),
            variables,
        },
    );
}
/// Turn the window's vibrancy material on for dark and off for light.
#[cfg(target_os = "macos")]
fn set_vibrancy(window: &mut Window, dark: bool) {
    window.set_background_appearance(if dark {
        WindowBackgroundAppearance::Blurred
    } else {
        WindowBackgroundAppearance::Opaque
    });
}

/// Switch between the kit's light and dark palettes.
pub(crate) fn toggle(window: &mut Window, cx: &mut App) {
    let next = if cx.theme().mode.is_dark() {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    Theme::change(next, Some(window), cx);
    sync(cx);
    #[cfg(target_os = "macos")]
    set_vibrancy(window, cx.theme().mode.is_dark());
}
/// Resolve a saved mode name to "light" or "dark".
fn resolve(name: &str, window: Option<&mut Window>, cx: &mut App) -> String {
    if name != "system" {
        return name.to_string();
    }
    Theme::sync_system_appearance(window, cx);
    cx.theme().mode.name().to_string()
}

/// The colour mode a saved name names.
fn theme_mode(name: &str) -> ThemeMode {
    if name == "dark" {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    }
}
/// Apply a saved mode name ("light" or "dark") and refresh the tokens.
pub(crate) fn apply(name: &str, window: &mut Window, cx: &mut App) {
    let resolved = resolve(name, Some(&mut *window), cx);
    #[cfg(target_os = "macos")]
    set_vibrancy(window, resolved == "dark");
    Theme::change(theme_mode(&resolved), Some(&mut *window), cx);
    install(cx);
    Theme::change(theme_mode(&resolved), Some(&mut *window), cx);
    sync(cx);
    #[cfg(target_os = "macos")]
    set_vibrancy(window, cx.theme().mode.is_dark());
}
/// Apply a saved mode name when the caller has no window (the settings pane).
pub(crate) fn apply_here(name: &str, cx: &mut App) {
    let resolved = resolve(name, None, cx);
    Theme::change(theme_mode(&resolved), None, cx);
    install(cx);
    Theme::change(theme_mode(&resolved), None, cx);
    sync(cx);
    #[cfg(target_os = "macos")]
    if let Some(handle) = cx.active_window() {
        let dark = cx.theme().mode.is_dark();
        let _ = handle.update(cx, |_, window, _| set_vibrancy(window, dark));
    }
}
/// The BSH theme set: the kit's palettes with BSH's colours layered on.
const THEME_SET: &str = include_str!("assets/bsh-theme.json");
/// Point the kit at the BSH light and dark palettes.
fn install(cx: &mut App) {
    let pair = {
        let registry = ThemeRegistry::global_mut(cx);
        if registry.load_themes_from_str(THEME_SET).is_err() {
            return;
        }
        let themes = registry.themes();
        match (
            themes.get(&SharedString::from("BSH Light")),
            themes.get(&SharedString::from("BSH Dark")),
        ) {
            (Some(light), Some(dark)) => Some((light.clone(), dark.clone())),
            _ => None,
        }
    };
    if let Some((light, dark)) = pair {
        Theme::update(cx, |theme| {
            theme.light_theme = light;
            theme.dark_theme = dark;
        });
    }
}

/// The active mode name: "light" or "dark".
pub(crate) fn mode(cx: &App) -> &'static str {
    cx.theme().mode.name()
}

fn hx(color: Hsla) -> u32 {
    let c = Rgba::from(color);
    let ch = |v: f32| ((v.clamp(0.0, 1.0)) * 255.0).round() as u32;
    (ch(c.r) << 16) | (ch(c.g) << 8) | ch(c.b)
}

/// Flatten a translucent token onto the surface it is drawn over.
fn hx_over(color: Hsla, backdrop: Hsla) -> u32 {
    let c = Rgba::from(color);
    let b = Rgba::from(backdrop);
    let a = c.a.clamp(0.0, 1.0);
    let ch = |x: f32, y: f32| (((x * a) + (y * (1.0 - a))).clamp(0.0, 1.0) * 255.0).round() as u32;
    (ch(c.r, b.r) << 16) | (ch(c.g, b.g) << 8) | ch(c.b, b.b)
}

/// Blend two packed colours in RGB space; `t` is the share of `b`.
fn blend(a: u32, b: u32, t: f32) -> u32 {
    mix(rgb(a).into(), rgb(b).into(), t)
}

/// Mix two colours in RGB space; `t` is the share of `b`.
fn mix(a: Hsla, b: Hsla, t: f32) -> u32 {
    let a = Rgba::from(a);
    let b = Rgba::from(b);
    let ch = |x: f32, y: f32| (((x + (y - x) * t).clamp(0.0, 1.0)) * 255.0).round() as u32;
    (ch(a.r, b.r) << 16) | (ch(a.g, b.g) << 8) | ch(a.b, b.b)
}

/// Whether a packed colour is light, by its relative luminance.
fn is_light(color: u32) -> bool {
    let ch = |shift: u32| ((color >> shift) & 0xff) as f32 / 255.0;
    0.2126 * ch(16) + 0.7152 * ch(8) + 0.0722 * ch(0) > 0.5
}

/// WCAG relative luminance of a packed `0xRRGGBB` colour.
fn luminance(color: u32) -> f32 {
    let channel = |shift: u32| {
        let v = ((color >> shift) & 0xff) as f32 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}

/// WCAG contrast ratio between two packed colours.
fn contrast_ratio(a: u32, b: u32) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The ink a solid fill carries: whichever of `fill`'s page colour and white
/// contrasts better. The dark theme's accent is a pastel blue that white
/// washes out on, so its labels take the page's graphite instead.
pub(crate) fn ink_on(fill: u32) -> u32 {
    let page = page();
    if contrast_ratio(fill, page) > contrast_ratio(fill, 0xFFFFFF) {
        page
    } else {
        0xFFFFFF
    }
}

/// The ink a solid accent fill carries; see [`ink_on`].
pub(crate) fn accent_ink() -> u32 {
    ink_on(accent())
}

/// The fill a solid emphasis control (primary button, chosen segment, badge)
/// carries. The light theme inverts its ink colour into the fill; the dark
/// theme's ink is near-white, which would paint a white chip on a dark page,
/// so it takes the accent instead.
pub(crate) fn solid_fill() -> u32 {
    if is_dark() { accent() } else { text() }
}

/// The ink [`solid_fill`] reads on.
pub(crate) fn solid_ink() -> u32 {
    if is_dark() { accent_ink() } else { page() }
}

/// The terminal's text size for a content size setting.
pub(crate) fn terminal_font_size(content_font_size: u32) -> f32 {
    (body_size_at(content_font_size) - 1.0).max(6.0)
}

/// The sixteen ANSI colours the terminal pane hands libghostty.
pub(crate) fn terminal_palette() -> [u32; 16] {
    let page = page();
    let fg = text();
    let light = is_light(page);
    let black = if light { fg } else { blend(fg, page, 0.85) };
    let white = if light { blend(fg, page, 0.92) } else { fg };
    let magenta = blend(error(), accent(), 0.5);
    let cyan = blend(success(), accent(), 0.5);
    let bright = |color: u32| blend(color, page, 0.25);
    [
        black,
        error(),
        success(),
        warn(),
        accent(),
        magenta,
        cyan,
        blend(fg, page, 0.45),
        blend(black, page, 0.35),
        bright(error()),
        bright(success()),
        bright(warn()),
        bright(accent()),
        bright(magenta),
        bright(cyan),
        white,
    ]
}

#[cfg(test)]
mod tests {
    use super::terminal_font_size;
    use super::{
        Palette, apply_extension_tokens, clear_extension_tokens, hx_over, set_extension_tokens,
    };
    use gpui_kit::hsla;
    use std::collections::BTreeMap;

    /// A token carrying alpha must composite, not lose it. Losing it turned
    /// the 7%-white selected-row fill into pure white in dark mode.
    #[test]
    fn a_translucent_token_composites_over_its_surface() {
        let over = hx_over(hsla(0.0, 0.0, 1.0, 0.07), hsla(0.0, 0.0, 0.125, 1.0));
        assert!(
            over < 0x606060,
            "7% white over graphite stays graphite, got {over:06x}"
        );
    }

    #[test]
    fn extension_theme_tokens_override_only_the_named_fields() {
        let mut colors = BTreeMap::new();
        colors.insert("page".to_string(), "#010203".to_string());
        colors.insert("accent".to_string(), "#a1b2c3".to_string());
        set_extension_tokens(&colors);
        let mut palette = Palette::SHIPPED;
        apply_extension_tokens(&mut palette);
        assert_eq!(palette.page, 0x010203);
        assert_eq!(palette.accent, 0xA1B2C3);
        assert_eq!(palette.text, Palette::SHIPPED.text);
        clear_extension_tokens();
        let mut fresh = Palette::SHIPPED;
        apply_extension_tokens(&mut fresh);
        assert_eq!(fresh.page, Palette::SHIPPED.page);
    }

    /// A palette names the appearance mode it belongs to through its page
    /// colour, so picking it can move the Appearance control with it.
    #[test]
    fn a_palette_names_its_mode_from_the_page_colour() {
        let mut colors = BTreeMap::new();
        assert_eq!(super::palette_mode(&colors), None, "no page means no mode");
        colors.insert("page".to_string(), "#ffffff".to_string());
        assert_eq!(super::palette_mode(&colors), Some("light"));
        colors.insert("page".to_string(), "#101014".to_string());
        assert_eq!(super::palette_mode(&colors), Some("dark"));
    }

    /// The kit's default button is a neutral surface, never the accent: BSH
    /// builds its row and list controls as plain `Button::new`, so an accent
    /// `button.background` painted whole extension panels blue.
    #[test]
    fn the_kit_default_button_is_a_surface_not_the_accent() {
        let palette = Palette::SHIPPED;
        let colors = super::kit_colors(palette);
        let color = |key: &str| {
            colors
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            color("button.background"),
            Some(format!("#{:06x}", palette.new_session_fill)),
            "a default button is the neutral fill"
        );
        assert_eq!(
            color("button.primary.background"),
            Some(format!("#{:06x}", palette.accent)),
            "only the primary button takes the accent"
        );
    }

    /// The terminal sits one point under the body, at every step of the Font
    /// size setting, so scaling the app scales the terminal with it.
    #[test]
    fn the_terminal_font_size_tracks_the_content_setting() {
        assert_eq!(terminal_font_size(14), 13.0);
        assert_eq!(terminal_font_size(20), 19.0);
        assert_eq!(terminal_font_size(10), 9.0);
    }

    use super::THEME_SET;
    use gpui_kit::component::theme::ThemeSet;

    /// The diff washes must stay the hue they name. They used to pack an alpha
    /// byte into a `rgb()` value, and `rgb()` reads only the low 24 bits, so a
    /// green wash rendered AMBER: a reader saw a solid brown diff.
    #[test]
    fn the_diff_washes_stay_the_hue_they_name() {
        let channels = |hex: u32| {
            (
                ((hex >> 16) & 0xFF) as i32,
                ((hex >> 8) & 0xFF) as i32,
                (hex & 0xFF) as i32,
            )
        };
        // The blend is what had the bug, so the blend is what this pins: a
        // green accent over white, and a red one, at the wash's own strength.
        let (r, g, _b) = channels(super::tint(0xFFFFFF, 0x22C55E, 0.14));
        assert!(g > r, "an addition wash is green, got r={r} g={g}");
        let (r, g, _b) = channels(super::tint(0xFFFFFF, 0xEF4444, 0.14));
        assert!(r > g, "a removal wash is red, got r={r} g={g}");
        // And it is a WASH, not the accent itself.
        let (r, _g, _b) = channels(super::tint(0xFFFFFF, 0xEF4444, 0.14));
        assert!(r > 200, "the wash stays near the page, got r={r}");
    }

    #[test]
    fn the_content_size_moves_the_conversation_text() {
        assert_eq!(super::body_size_at(18), 18.0, "the body follows the step");
        assert_eq!(
            super::small_size_at(18),
            16.0,
            "flow rows sit under the body"
        );
        assert_eq!(
            super::body_size_at(99),
            22.0,
            "the reference range tops out at 22"
        );
        assert_eq!(super::body_size_at(1), 10.0, "and starts at 10");
        assert_eq!(super::body_size_at(14), 14.0, "the reference default step");
    }

    #[test]
    fn the_measured_type_scale_is_additive() {
        // --dsh-content-font-delta is content - 14px.
        assert_eq!(super::delta_at(14), 0.0, "the default step has no delta");
        assert_eq!(super::delta_at(22), 8.0, "a step moves every size by it");
        // --dsh-content-font-size-secondary = min(size - 1, max(13, size - 2)).
        assert_eq!(super::small_size_at(14), 13.0, "13px at the default");
        assert_eq!(super::small_size_at(22), 20.0, "two under past 15px");
        assert_eq!(super::small_size_at(10), 9.0, "one under below 14px");
        // --dsw-font-markdown-h1..h4 and the body line height.
        assert_eq!(
            super::heading_size_at(14, 1),
            21.0,
            "h1 21px at the default"
        );
        assert_eq!(super::heading_size_at(14, 2), 19.0, "h2 19px");
        assert_eq!(super::heading_size_at(14, 3), 18.0, "h3 18px");
        assert_eq!(super::heading_size_at(14, 4), 14.0, "h4 is the body size");
        assert_eq!(
            super::heading_size_at(22, 1),
            29.0,
            "headings move by delta"
        );
        assert_eq!(super::body_line_at(14), 24.0, "the body line height");
        assert_eq!(super::body_line_at(22), 32.0, "and it moves with the delta");
        assert_eq!(super::table_line_at(22), 29.0, "22px + the secondary delta");
        assert_eq!(
            super::sidebar_size_at(super::SIDEBAR_FONT_DEFAULT),
            super::SIDEBAR_SIZE,
            "the sidebar label sits at the shipped 15px"
        );
        assert_eq!(super::sidebar_size_at(20), 20.0, "and is its own px size");
        assert_eq!(
            super::sidebar_size_at(99),
            super::SIDEBAR_FONT_MAX as f32,
            "clamped at the stepper's top"
        );
        assert_eq!(
            super::sidebar_chip_at(super::SIDEBAR_FONT_DEFAULT),
            super::CHIP_SIZE,
            "the sidebar's secondary text sits two under the label"
        );
        assert_eq!(super::sidebar_chip_at(20), 18.0, "and moves with it");
        assert_eq!(
            super::sidebar_line_at(super::SIDEBAR_FONT_DEFAULT),
            22.0,
            "the new-session line"
        );
        assert_eq!(super::sidebar_line_at(20), 27.0, "moves with the label");
    }

    /// The font pickers offer the installed families sorted and de-duplicated,
    /// with hidden system faces and blanks left out.
    #[test]
    fn the_font_pickers_offer_sorted_de_duplicated_installed_families() {
        let names = super::sorted_font_families(vec![
            "Zeta".to_string(),
            "alpha".to_string(),
            ".Hidden".to_string(),
            "Alpha".to_string(),
            String::new(),
            " beta ".to_string(),
        ]);
        assert_eq!(
            names,
            vec!["alpha".to_string(), "beta".to_string(), "Zeta".to_string()]
        );
    }

    /// A palette synced on one thread cannot repaint another.
    #[test]
    fn the_palette_is_per_thread() {
        let shipped = super::Palette::SHIPPED.page;
        super::PALETTE.with(|cell| {
            let mut palette = super::Palette::SHIPPED;
            palette.page = 0x010203;
            cell.set(palette);
        });
        let other = std::thread::spawn(super::page).join().expect("the thread");
        assert_eq!(super::page(), 0x010203, "this thread keeps its own palette");
        assert_eq!(other, shipped, "a new thread starts from the shipped one");
    }

    /// The dark set is the macOS system palette, not a dimmed copy of the
    /// light one: graphite surfaces, system blue, vibrancy-alpha hairlines.
    #[test]
    fn the_dark_theme_is_macos_graphite() {
        let set: serde_json::Value = serde_json::from_str(THEME_SET).expect("theme JSON");
        let dark = set["themes"]
            .as_array()
            .expect("themes")
            .iter()
            .find(|theme| theme["name"] == "BSH Dark")
            .expect("BSH Dark");
        let colors = &dark["colors"];
        assert_eq!(colors["background"], "#202024", "the soft graphite page");
        assert_eq!(
            colors["sidebar.background"], "#26262B",
            "a graphite sidebar"
        );
        assert_eq!(
            colors["foreground"], "#E6E6EC",
            "label primary, not pure white"
        );
        assert_eq!(colors["primary.background"], "#9AC3FF", "soft system blue");
        assert_eq!(colors["border"], "#FFFFFF1A", "a 10% vibrancy hairline");
        assert_eq!(colors["success.background"], "#7AD39F");
        assert_eq!(colors["danger.background"], "#F1B1AC");
    }

    #[test]
    fn the_theme_set_parses_and_carries_both_modes() {
        let set: ThemeSet = serde_json::from_str(THEME_SET).expect("theme set parses");
        let names: Vec<String> = set.themes.iter().map(|t| t.name.to_string()).collect();
        assert!(names.contains(&"BSH Light".to_string()), "{names:?}");
        assert!(names.contains(&"BSH Dark".to_string()), "{names:?}");
    }

    /// Extension webviews are handed the active palette as `--vscode-*`
    /// custom properties and a theme-kind class, the way VS Code hands one to
    /// its own webviews; VisualJJ's views read their colours from both.
    #[test]
    fn the_palette_publishes_as_vscode_webview_theme() {
        let mut palette = Palette::SHIPPED;
        palette.page = 0x101014;
        palette.text = 0xE6E6EC;
        palette.accent = 0x6BA6FF;
        super::publish_webview_theme(palette);
        let theme = ferris_sdk::host_runtime::webview::host_theme();
        assert_eq!(theme.kind, "vscode-dark");
        assert_eq!(theme.name, "BSH Dark");
        let value = |name: &str| {
            theme
                .variables
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(value("editor-background").as_deref(), Some("#101014"));
        assert_eq!(value("foreground").as_deref(), Some("#e6e6ec"));
        assert_eq!(value("focusBorder").as_deref(), Some("#6ba6ff"));
        assert!(value("scrollbarSlider-background").is_some_and(|v| v.starts_with("rgba(")));

        palette.page = Palette::SHIPPED.page;
        super::publish_webview_theme(palette);
        let light = ferris_sdk::host_runtime::webview::host_theme();
        assert_eq!(light.kind, "vscode-light");
        assert_eq!(light.name, "BSH Light");
    }

    /// Every built-in extension theme keeps its muted, faint and semantic
    /// colours at 6:1 or better on every surface they sit on.
    #[test]
    fn builtin_extension_palettes_meet_text_contrast() {
        let parse =
            |hex: &str| u32::from_str_radix(hex.trim_start_matches('#'), 16).expect("hex colour");
        for source in [
            include_str!("assets/moonlight-theme.json"),
            include_str!("assets/tomorrow-night-blue-theme.json"),
            include_str!("assets/visual-studio-dark-theme.json"),
            include_str!("assets/visual-studio-light-theme.json"),
        ] {
            let theme: serde_json::Value = serde_json::from_str(source).expect("theme JSON");
            let colors = &theme["colors"];
            let color = |key: &str| parse(colors[key].as_str().expect("colour string"));
            let surfaces = [
                "page",
                "sidebar_bg",
                "selected_row",
                "new_session_fill",
                "hover",
                "user_bubble",
            ]
            .map(color);
            for key in [
                "text", "muted", "faint", "accent", "error", "success", "warn",
            ] {
                let foreground = color(key);
                for surface in surfaces {
                    let ratio = super::contrast_ratio(foreground, surface);
                    assert!(
                        ratio >= 6.0,
                        "{}: {key} contrast {ratio:.2} on a surface",
                        theme["name"]
                    );
                }
            }
        }
    }

    /// The shipped BSH themes keep their palette colours at 6:1 or better on
    /// every surface they sit on, including the translucent selected row and
    /// the faint text derived from the muted token.
    #[test]
    fn builtin_bsh_palettes_meet_text_contrast() {
        let parse = |hex: &str| -> (u32, f32) {
            let raw = u32::from_str_radix(hex.trim_start_matches('#'), 16).expect("hex colour");
            if hex.len() == 7 {
                (raw, 1.0)
            } else {
                ((raw >> 8) & 0xFFFFFF, (raw & 0xFF) as f32 / 255.0)
            }
        };
        let over = |fg: (u32, f32), bg: u32| -> u32 {
            let (color, alpha) = fg;
            let channel = |shift: u32| {
                let f = ((color >> shift) & 0xFF) as f32;
                let b = ((bg >> shift) & 0xFF) as f32;
                ((f * alpha) + (b * (1.0 - alpha))).round() as u32
            };
            (channel(16) << 16) | (channel(8) << 8) | channel(0)
        };
        let themes: serde_json::Value =
            serde_json::from_str(include_str!("assets/bsh-theme.json")).expect("BSH theme JSON");
        for theme in themes["themes"].as_array().expect("themes") {
            let colors = &theme["colors"];
            let color = |key: &str| parse(colors[key].as_str().expect("colour string"));
            let page = color("background").0;
            let sidebar = color("sidebar.background").0;
            let fill = color("secondary.background").0;
            let surfaces = [
                ("page", page),
                ("sidebar", sidebar),
                (
                    "selected_row",
                    over(color("sidebar.accent.background"), sidebar),
                ),
                ("new_session_fill", fill),
                ("hover", color("secondary.hover.background").0),
                ("user_bubble", fill),
            ];
            let muted = color("muted.foreground").0;
            let foregrounds = [
                ("text", color("foreground").0),
                ("muted", muted),
                ("faint", super::blend(muted, page, 0.10)),
                ("accent", color("primary.background").0),
                ("error", color("danger.background").0),
                ("success", color("success.background").0),
                ("warn", color("warning.background").0),
            ];
            for (key, foreground) in foregrounds {
                for (surface_name, surface) in surfaces {
                    let ratio = super::contrast_ratio(foreground, surface);
                    assert!(
                        ratio >= 6.0,
                        "{}: {key} contrast {ratio:.2} on {surface_name}",
                        theme["name"]
                    );
                }
            }
        }
    }
}
