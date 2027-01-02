//! The sidebar: brand, New Session, global panels, the workspace tree, account.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

use super::shell::Shell;
use super::{DivExt, IconName, asset_icon, hairline_all, icon, txt};
use crate::i18n::tr;
use crate::state::age;
use crate::theme;
const SESSION_PULSE_PERIOD: std::time::Duration = std::time::Duration::from_millis(1400);
const SESSION_PULSE_FPS: f32 = 24.0;
const SESSION_RUNNING_MARKER_WIDTH: f32 = 3.5;
const SESSION_COMPLETED_MARKER_WIDTH: f32 = 3.5;
const SESSION_RUNNING_MARKER_DARK: (u32, u32, u32) = (0x67E8F9, 0xA78BFA, 0x22D3EE);
const SESSION_RUNNING_MARKER_LIGHT: (u32, u32, u32) = (0x0E7490, 0x6D28D9, 0x0E7490);

/// The scroll a navigation key asks for, or `None` when the key is not one.
pub(crate) fn tree_key_delta(key: &str, page: Pixels) -> Option<f32> {
    let page = f32::from(page) - theme::ROW_H;
    match key {
        "up" => Some(theme::ROW_H),
        "down" => Some(-theme::ROW_H),
        "pageup" => Some(page),
        "pagedown" => Some(-page),
        "home" => Some(f32::INFINITY),
        "end" => Some(f32::NEG_INFINITY),
        _ => None,
    }
}

/// The brand emblem's box in the sidebar row.
const BRAND_MARK: f32 = 24.0;

/// How many rows the sidebar's scroller actually paints.
struct TreeWindow {
    /// The top of the next row, in content coordinates.
    top: f32,
    /// The scroller's viewport in the same coordinates.
    view_top: f32,
    view_h: f32,
}

/// Rows this close to the viewport are built too.
const TREE_WINDOW_OVERDRAW: f32 = 300.0;
/// A tree header (workspace, archived section) is a 28px row.
const TREE_HEADER_H: f32 = 28.0;
/// The archived header adds its 10px separation above the 28px row.
const TREE_ARCHIVED_HEADER_H: f32 = TREE_HEADER_H + 10.0;

impl TreeWindow {
    fn new(scroll: &ScrollHandle, fallback_h: f32) -> Self {
        let height = f32::from(scroll.bounds().size.height);
        Self {
            top: 0.0,
            // Before the first layout the scroller has no height; the window's
            // own height is a safe over-estimate for that one frame.
            view_h: if height > 0.0 { height } else { fallback_h },
            view_top: -f32::from(scroll.offset().y),
        }
    }

    /// Advance past one row, returning whether it must be built.
    fn take(&mut self, height: f32) -> bool {
        let visible = self.top + height > self.view_top - TREE_WINDOW_OVERDRAW
            && self.top < self.view_top + self.view_h + TREE_WINDOW_OVERDRAW;
        self.top += height;
        visible
    }
}

/// A row kept at its known height without building its contents.
fn tree_spacer(height: f32) -> AnyElement {
    div().flex_none().w_full().h(px(height)).into_any_element()
}

/// One row action's box: a 12px glyph inside the 4px pad that forms its hover
/// pill.
const ROW_ACTION_BOX: f32 = 20.0;
/// The kit's compact icon button, which the row's menu hangs off.
const MENU_BUTTON: f32 = 32.0;
/// The menu button's box: the button plus a 4px pad a side.
const ROW_MENU_BOX: f32 = MENU_BUTTON + 8.0;
/// Between two action boxes.
const ROW_ACTION_GAP: f32 = 2.0;
/// The pinned row's rest marker, the reference's 16x20 non-interactive
/// `pinIndicator` that the hover actions replace.
pub(crate) const PIN_MARK_W: f32 = 16.0;

/// How wide a session row's action cluster is: the pin and archive boxes, the
/// menu button and - while the session still has work - the stop box.
fn session_actions_w(busy: bool) -> f32 {
    let icons = if busy { 3.0 } else { 2.0 };
    icons * (ROW_ACTION_BOX + ROW_ACTION_GAP) + ROW_MENU_BOX
}

fn session_running_marker(id: &str, animate: bool) -> AnyElement {
    let (top, bottom, glow) = if theme::is_dark() {
        SESSION_RUNNING_MARKER_DARK
    } else {
        SESSION_RUNNING_MARKER_LIGHT
    };
    let glow_color = rgb(glow);
    let rail = div()
        .w(px(SESSION_RUNNING_MARKER_WIDTH))
        .h(px(19.0))
        .flex_none()
        .rounded_full()
        .bg(linear_gradient(
            180.0,
            linear_color_stop(rgba((top << 8) | 0xFF), 0.0),
            linear_color_stop(rgba((bottom << 8) | 0xFF), 1.0),
        ));

    let rail: AnyElement = if animate {
        rail.with_animation(
            format!("session-running-{id}"),
            Animation::new(SESSION_PULSE_PERIOD)
                .repeat_synced()
                .with_max_fps(SESSION_PULSE_FPS),
            move |rail, phase| {
                let wave = 0.5 - 0.5 * (phase * std::f32::consts::TAU).cos();
                rail.h(px(16.0 + 5.0 * wave)).shadow(vec![
                    BoxShadow::new(
                        px(0.0),
                        px(0.0),
                        Hsla::from(glow_color).alpha(0.32 + 0.42 * wave),
                    )
                    .blur_radius(px(3.0 + 3.0 * wave))
                    .spread_radius(px(0.0)),
                ])
            },
        )
        .into_any_element()
    } else {
        rail.shadow(vec![
            BoxShadow::new(px(0.0), px(0.0), Hsla::from(glow_color).alpha(0.48))
                .blur_radius(px(4.0))
                .spread_radius(px(0.0)),
        ])
        .into_any_element()
    };
    let selector = format!("session-running-dot-{id}");

    div()
        .debug_selector(move || selector.clone())
        .w(px(theme::TREE_ROW_LEAD))
        .h(px(22.0))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .child(rail)
        .into_any_element()
}

fn lead_dot(
    busy: bool,
    completion_unread: bool,
    selected: bool,
    id: &str,
    animate: bool,
) -> AnyElement {
    if busy {
        return session_running_marker(id, animate);
    }
    if completion_unread {
        let selector = format!("session-completed-unread-{id}");
        return div()
            .debug_selector(move || selector.clone())
            .w(px(theme::TREE_ROW_LEAD))
            .h(px(22.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(SESSION_COMPLETED_MARKER_WIDTH))
                    .h(px(15.0))
                    .flex_none()
                    .rounded_full()
                    .bg(rgb(theme::success()))
                    .shadow(vec![
                        BoxShadow::new(
                            px(0.0),
                            px(0.0),
                            Hsla::from(rgb(theme::success())).alpha(0.36),
                        )
                        .blur_radius(px(3.0))
                        .spread_radius(px(0.0)),
                    ]),
            )
            .into_any_element();
    }

    div()
        .w(px(theme::TREE_ROW_LEAD))
        .h(px(6.0))
        .rounded_full()
        .bg(rgb(if selected {
            theme::accent()
        } else {
            theme::border_strong()
        }))
        .into_any_element()
}
/// How wide the workspace header's cluster is: its plus box and the bare menu
/// button (the header's menu has no pad of its own).
const WORKSPACE_ACTIONS_W: f32 = ROW_ACTION_BOX + MENU_BUTTON + ROW_ACTION_GAP;

/// A row's hover controls, in the row's flow instead of on top of its title.
fn hover_actions(
    id: SharedString,
    group: SharedString,
    width: f32,
    build: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
) -> AnyElement {
    build(
        div()
            .id(id)
            .flex_none()
            .w(px(0.0))
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(ROW_ACTION_GAP))
            .group_hover(group, move |s| s.w(px(width))),
    )
    .into_any_element()
}

/// The reference's workspace folder, expanded: a back shell, a front panel
/// tinted to 16 percent, and that panel's 1px outline in a 16px viewBox.
const WORKSPACE_FOLDER_OPEN: &[u8] = include_bytes!("../assets/workspace-folder-open.svg");
/// The reference's workspace folder while the row is folded.
const WORKSPACE_FOLDER_CLOSED: &[u8] = include_bytes!("../assets/workspace-folder-closed.svg");
/// The reference's filled disclosure triangle (`IconTriangleRightFillRegular`):
/// a 16px viewBox drawn at 14px and turned 90 degrees while the row is open.
const WORKSPACE_CARET: &[u8] = include_bytes!("../assets/workspace-caret.svg");

/// The folder a workspace row shows at rest, and the ink it takes.
fn workspace_folder(folded: bool, active: bool) -> (&'static [u8], u32) {
    let folder = if folded {
        WORKSPACE_FOLDER_CLOSED
    } else {
        WORKSPACE_FOLDER_OPEN
    };
    let ink = if active {
        theme::accent()
    } else {
        theme::faint()
    };
    (folder, ink)
}

impl Shell {
    /// The reference's own DragHandle for the sidebar: an 8px col-resize strip
    /// straddling the seam (margin-left:-4px) at left: cols.sidebar, drawn only
    /// while the column is expanded and working from the pointer's start x.
    pub(crate) fn render_sidebar_handle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("sidebar-handle")
            .debug_selector(|| String::from("sidebar-handle"))
            .occlude()
            .absolute()
            .top(px(0.0))
            .bottom(px(0.0))
            .left(px(self.sidebar_w() - crate::theme::SIDEBAR_HANDLE_W / 2.0))
            .w(px(crate::theme::SIDEBAR_HANDLE_W))
            .cursor(CursorStyle::ResizeLeftRight)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                    this.begin_sidebar_drag(event.position.x.as_f32(), cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, _window, cx| {
                    this.commit_sidebar_width(event.position.x.as_f32(), cx);
                }),
            )
    }

    /// The left column.
    pub(crate) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let dark = theme::is_dark();
        let (top, bottom, alpha) = if dark {
            (
                theme::lift(theme::sidebar_bg(), 0.025),
                theme::sink(theme::sidebar_bg(), 0.08),
                0xE8,
            )
        } else {
            (
                theme::blend_into(theme::accent(), theme::page(), 0.98),
                theme::blend_into(theme::accent(), theme::page(), 0.82),
                0xFF,
            )
        };
        let wave = (!dark).then(|| crate::assets::sidebar_wave(false));
        div()
            .debug_selector(|| String::from("sidebar"))
            .relative()
            .overflow_hidden()
            .w(px(self.sidebar_w()))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .pt(px(6.0))
            .px(px(theme::SIDEBAR_PAD_X))
            .bg(linear_gradient(
                180.0,
                linear_color_stop(rgba((top << 8) | alpha), 0.0),
                linear_color_stop(rgba((bottom << 8) | alpha), 1.0),
            ))
            .when(dark, |sidebar| {
                sidebar.child(
                    div()
                        .absolute()
                        .bottom(px(0.0))
                        .left(px(-theme::SIDEBAR_PAD_X))
                        .right(px(-theme::SIDEBAR_PAD_X))
                        .h(px(380.0))
                        .bg(linear_gradient(
                            180.0,
                            linear_color_stop(rgba(0x0A84FF00), 0.0),
                            linear_color_stop(rgba(0x6BA6FF0C), 1.0),
                        )),
                )
            })
            .when_some(wave, |sidebar, wave| {
                sidebar.child(
                    div()
                        .absolute()
                        .top(px(-6.0))
                        .bottom(px(0.0))
                        .left(px(-theme::SIDEBAR_PAD_X))
                        .right(px(-theme::SIDEBAR_PAD_X))
                        .child(img(wave).w_full().h_full().object_fit(ObjectFit::Fill)),
                )
            })
            .child(self.titlebar_row(cx))
            .child(self.brand_row())
            .child(self.new_session_button(cx))
            .when_some(self.left_extension_panels.clone(), |sidebar, view| {
                sidebar.child(
                    div()
                        .debug_selector(|| "extension-left-dock".to_string())
                        .w_full()
                        .h(px(180.0))
                        .pb(px(8.0))
                        .child(view),
                )
            })
            .child(self.workspace_tree(cx))
            .child(self.account_row(cx))
    }

    /// The strip the traffic lights sit in, with the sidebar's own fold control.
    fn titlebar_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mark = if self.sidebar_folded() {
            IconName::PanelLeftOpen
        } else {
            IconName::PanelLeftClose
        };
        let zone = crate::theme::traffic_light_inset();
        div()
            .h(px(zone.bottom))
            .flex_none()
            .pl(px(zone.right - theme::SIDEBAR_PAD_X))
            .pb(px(2.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .child(super::window_chrome::drag_grip(
                div()
                    .id("side-titlebar-grip")
                    .debug_selector(|| String::from("side-titlebar-grip"))
                    .h_full()
                    .flex_1(),
            ))
            .child(
                div()
                    .id("side-fold")
                    .debug_selector(|| String::from("side-fold"))
                    .w(px(28.0))
                    .h(px(28.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::hover())))
                    .child(icon(mark, 14.0, theme::muted()))
                    .on_click(cx.listener(|this, _event, window, cx| {
                        this.toggle_sidebar_at(window.viewport_size().width.as_f32(), cx);
                    })),
            )
    }

    /// The brand row, directly under the traffic-light strip.
    fn brand_row(&self) -> impl IntoElement {
        div()
            .debug_selector(|| String::from("side-brand"))
            .h(px(60.0))
            .mt(px(-12.0))
            .mb(px(4.0))
            .py(px(8.0))
            .pl(px(4.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                img(crate::assets::mark())
                    .w(px(BRAND_MARK))
                    .h(px(BRAND_MARK))
                    .flex_shrink_0(),
            )
            .child(
                txt("BOS", 18.0, theme::text())
                    .line_height(px(24.0))
                    .font_weight(FontWeight::SEMIBOLD),
            )
            .child(
                div()
                    .px(px(7.0))
                    .py(px(2.0))
                    .rounded(px(6.0))
                    .bg(rgb(theme::solid_fill()))
                    .child(txt("HARNESS", 10.0, theme::solid_ink())),
            )
    }

    /// New Session, directly under the brand.
    fn new_session_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let size = theme::sidebar_font_size(self.state.draft().global.general.sidebar_font_size);
        hairline_all(div())
            .id("side-new-session")
            .debug_selector(|| String::from("side-new-session"))
            .mb(px(12.0))
            .mx(px(2.0))
            .h(px(38.0))
            .px(px(12.0))
            .rounded(px(12.0))
            .border_color(rgb(theme::border_soft()))
            .bg(if theme::is_dark() {
                rgb(theme::new_session_fill())
            } else {
                rgb(theme::page())
            })
            .shadow_sm()
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .hover(|s| s.bg(rgb(theme::soft(theme::accent()))))
            .child(icon(IconName::Plus, 15.0, theme::text()))
            .child(
                txt(
                    self.state.lang.tr("side.newSession"),
                    theme::sidebar_size_at(size),
                    theme::text(),
                )
                .line_height(px(theme::sidebar_line_at(size)))
                .font_weight(FontWeight::MEDIUM),
            )
            .on_click(cx.listener(|this, _event, window, cx| {
                this.new_chat(window, cx);
            }))
    }

    /// The workspace tree.
    /// The session-name filter, shown while the header's search control is on.
    fn search_row(&self) -> impl IntoElement {
        div()
            .mx(px(6.0))
            .mb(px(6.0))
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .bg(rgb(theme::new_session_fill()))
            .border_1()
            .border_color(rgb(theme::border_soft()))
            .child(Input::new(&self.search).appearance(false))
    }

    /// Scroll the workspace tree by `delta` pixels.
    pub(crate) fn scroll_tree_by(&mut self, delta: f32, cx: &mut Context<Self>) {
        let max = f32::from(self.side_scroll.max_offset().y);
        if max <= 0.0 {
            return;
        }
        let current = f32::from(self.side_scroll.offset().y);
        let next = (current + delta).clamp(-max, 0.0);
        if (next - current).abs() < f32::EPSILON {
            return;
        }
        self.side_scroll.set_offset(point(px(0.0), px(next)));
        cx.notify();
    }

    fn workspace_tree(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let lang = self.state.lang;
        let size = theme::sidebar_font_size(self.state.draft().global.general.sidebar_font_size);
        let mut tree = div()
            .id("side-tree")
            .debug_selector(|| String::from("side-tree"))
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            // The handle the wheel, the keys and the tests all address. Without
            // it the scroller has an offset nobody can read or move from code.
            .track_scroll(&self.side_scroll)
            // A focused list scrolls with the keys; a click anywhere in the tree
            // takes that focus, so the reader does not have to hunt for it.
            .track_focus(&self.side_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                let page = this.side_scroll.bounds().size.height;
                let Some(delta) = tree_key_delta(event.keystroke.key.as_str(), page) else {
                    return;
                };
                this.scroll_tree_by(delta, cx);
                cx.stop_propagation();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _event, window, cx| {
                    window.focus(&this.side_focus, cx);
                }),
            )
            .flex()
            .flex_col();
        let mut window = TreeWindow::new(&self.side_scroll, self.viewport_h);
        let current_workspace = self
            .state
            .active_session()
            .map(|session| session.workspace.clone());

        for workspace in &self.state.settings.global.workspaces {
            let folded = self.state.collapsed.contains(&workspace.id);
            let name = workspace.name.clone();
            let ws_id = workspace.id.clone();
            let row_group = SharedString::from(format!("ws-row-{}", ws_id));
            let click_id = ws_id.clone();
            let add_id = ws_id.clone();
            let more_id = ws_id.clone();
            let menu_items_id = ws_id.clone();
            let row_shell = cx.entity();
            let ws_lang = self.state.lang;
            let renaming = self.renaming_workspace.as_deref() == Some(ws_id.as_str());
            // The reference tints the folder only while the row is open: a
            // folded row hides the session that proves the workspace current.
            let active = !folded && current_workspace.as_deref() == Some(ws_id.as_str());
            let (folder, folder_ink) = workspace_folder(folded, active);
            // A row being renamed keeps its field: it is on screen by definition.
            let show = window.take(TREE_HEADER_H) || renaming;
            if !show {
                tree = tree.child(tree_spacer(TREE_HEADER_H));
            } else {
                tree = tree.child(
                    div()
                        .id(SharedString::from(format!("ws-{}", ws_id)))
                        .debug_selector(|| format!("ws-{}", ws_id))
                        .group(row_group.clone())
                        .h(px(28.0))
                        .flex_shrink_0()
                        .px(px(12.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme::hover())))
                        .child(
                            div()
                                .relative()
                                .flex_none()
                                .w(px(16.0))
                                .h(px(20.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .group_hover(row_group.clone(), |s| s.opacity(0.0))
                                        .child(asset_icon(folder, 16.0, folder_ink, 0.0)),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .top(px(0.0))
                                        .left(px(0.0))
                                        .w_full()
                                        .h_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .opacity(0.0)
                                        .group_hover(row_group.clone(), |s| s.opacity(1.0))
                                        .child(asset_icon(
                                            WORKSPACE_CARET,
                                            14.0,
                                            theme::faint(),
                                            if folded { 0.0 } else { 1.0 },
                                        )),
                                ),
                        )
                        .child(if renaming {
                            div()
                                .id("workspace-rename")
                                .debug_selector(|| String::from("workspace-rename"))
                                .flex_1()
                                .min_w_0()
                                .on_click(|_event, _window, cx| {
                                    cx.stop_propagation();
                                })
                                .child(
                                    Input::new(&self.workspace_rename)
                                        .id("workspace-rename-field")
                                        .appearance(false)
                                        .h(px(22.0)),
                                )
                                .into_any_element()
                        } else {
                            // Primary ink: the muted token sits in the luminance
                            // band where macOS font smoothing thickens and
                            // softens 13px glyphs, so the names read blurry.
                            txt(name, theme::sidebar_chip_at(size), theme::text())
                                .debug_selector(|| format!("ws-title-{}", ws_id))
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate()
                                .flex_1()
                                .into_any_element()
                        })
                        .child(hover_actions(
                            SharedString::from(format!("ws-actions-{}", ws_id)),
                            row_group.clone(),
                            WORKSPACE_ACTIONS_W,
                            |slot| {
                                slot.child(
                                    div()
                                        .id(SharedString::from(format!("ws-new-{}", add_id)))
                                        .debug_selector(|| format!("ws-new-{}", add_id))
                                        .flex_none()
                                        .w(px(ROW_ACTION_BOX))
                                        .h(px(ROW_ACTION_BOX))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(4.0))
                                        .cursor_pointer()
                                        .opacity(0.0)
                                        .group_hover(row_group.clone(), |s| s.opacity(1.0))
                                        .hover(|s| s.bg(rgb(theme::hover())))
                                        .child(icon(IconName::CirclePlus, 14.0, theme::faint()))
                                        .on_click({
                                            let action_shell = row_shell.clone();
                                            move |_event, _window, cx| {
                                                cx.stop_propagation();
                                                action_shell.update(cx, |this, cx| {
                                                    this.new_session_in_workspace(&add_id, cx);
                                                });
                                            }
                                        }),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("ws-more-{}", more_id)))
                                        .debug_selector(|| format!("ws-more-{}", more_id))
                                        .flex_none()
                                        .w(px(MENU_BUTTON))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .opacity(0.0)
                                        .group_hover(row_group, |s| s.opacity(1.0))
                                        .on_click(|_event, _window, cx| {
                                            cx.stop_propagation();
                                        })
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "workspace-menu-{}",
                                                more_id
                                            )))
                                            .ghost()
                                            .compact()
                                            .icon(IconName::Ellipsis)
                                            .dropdown_menu_with_anchor(
                                                Anchor::TopLeft,
                                                move |menu, _, _| {
                                                    let mut menu = menu;
                                                    for item in
                                                        crate::ui::workspace_menu::workspace_items(
                                                            &menu_items_id,
                                                            ws_lang,
                                                            &row_shell,
                                                        )
                                                    {
                                                        menu = menu.item(item);
                                                    }
                                                    menu
                                                },
                                            ),
                                        ),
                                )
                            },
                        ))
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.state.toggle_collapse(&click_id);
                            cx.notify();
                        })),
                );
            }

            if folded {
                continue;
            }
            let mut rows: Vec<_> = self
                .state
                .store
                .in_workspace(&workspace.id)
                .into_iter()
                .filter(|s| crate::state::matches(&self.state.search_query, &s.title))
                .collect();
            crate::store::sort_rows(&mut rows, self.state.sort);
            if rows.is_empty() && !self.state.search_query.trim().is_empty() {
                continue;
            }
            for session in rows {
                let id = session.id.clone();
                // A control the reader is working (an inline rename) is never
                // culled; a list row far outside the tree is.
                let show = window.take(theme::ROW_H)
                    || self.renaming_session.as_deref() == Some(id.as_str());
                if !show {
                    tree = tree.child(tree_spacer(theme::ROW_H));
                    continue;
                }
                let selected = self.state.active_id.as_deref() == Some(id.as_str());
                let streaming = self.state.is_streaming(&id);
                // The row's mark and stop cover every kind of ongoing work: a
                // live turn, a compaction, background jobs, subagents, and
                // tasks this shell drives for the session.
                let busy = self.session_ongoing(&id);
                let completion_unread = !busy && self.state.has_unread_completion(&id);
                let animate_activity = !cx.reduce_motion();
                let title = session.title.clone();
                let when = age(session.updated_at);
                let pinned = session.pinned;
                let archived = session.archived_at.is_some();
                let row_lang = self.state.lang;
                let row_status = if completion_unread {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(3.0))
                        .child(icon(IconName::Check, 11.0, theme::success()))
                        .child(
                            txt(
                                row_lang.tr("row.unreadResult"),
                                theme::sidebar_chip_at(size),
                                theme::success(),
                            )
                            .font_weight(FontWeight::SEMIBOLD),
                        )
                        .into_any_element()
                } else {
                    txt(when, theme::sidebar_chip_at(size), theme::faint()).into_any_element()
                };
                let click_id = id.clone();
                let pin_id = id.clone();
                let archive_id = id.clone();
                let stop_id = id.clone();
                let row_shell = cx.entity();
                let row_id = SharedString::from(format!("session-{}", id));
                let row_group = row_id.clone();
                tree = tree.child(
                    div()
                        .debug_selector(|| row_id.to_string())
                        .id(row_id)
                        .group(row_group.clone())
                        .h(px(theme::ROW_H))
                        .flex_shrink_0()
                        .mx(px(4.0))
                        .px(px(10.0))
                        .rounded(px(10.0))
                        .relative()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .when(selected, |row| {
                            // macOS selection is a lifted graphite row, not a
                            // hole punched through the sidebar.
                            row.bg(rgb(if theme::is_dark() {
                                theme::lift(theme::sidebar_bg(), 0.06)
                            } else {
                                theme::page()
                            }))
                            .shadow_sm()
                        })
                        .when(busy && !selected, |row| {
                            row.bg(rgb(if theme::is_dark() {
                                0x0E7490
                            } else {
                                0xCFFAFE
                            }).alpha(if theme::is_dark() { 0.13 } else { 0.48 }))
                        })
                        .when(completion_unread && !selected, |row| {
                            row.bg(rgb(if theme::is_dark() {
                                0x14532D
                            } else {
                                0xDCFCE7
                            }).alpha(if theme::is_dark() { 0.22 } else { 0.68 }))
                        })
                        .when(!selected, |row| row.hover(|s| s.bg(rgb(theme::hover()))))
                        .child(lead_dot(busy, completion_unread, selected, &id, animate_activity))
                        .child(icon(
                            IconName::MessageSquare,
                            13.0,
                            if busy {
                                if theme::is_dark() { 0x67E8F9 } else { 0x0E7490 }
                            } else if completion_unread {
                                theme::success()
                            } else if selected {
                                theme::accent()
                            } else {
                                theme::muted()
                            },
                        ))
                        .child(if self.renaming_session.as_deref() == Some(id.as_str()) {
                            div()
                                .id("session-rename")
                                .debug_selector(|| String::from("session-rename"))
                                .flex_1()
                                .min_w_0()
                                .on_click(|_event, _window, cx| {
                                    cx.stop_propagation();
                                })
                                .child(
                                    Input::new(&self.session_rename)
                                        .id("session-rename-field")
                                        .appearance(false)
                                        .h(px(22.0)),
                                )
                                .into_any_element()
                        } else {
                            txt(title, theme::sidebar_size_at(size), theme::text())
                                .debug_selector(|| format!("session-title-{}", id))
                                .truncate()
                                .flex_1()
                                .when(busy || completion_unread, |title| {
                                    title.font_weight(FontWeight::SEMIBOLD)
                                })
                                .into_any_element()
                        })
                        .child(
                            div()
                                .flex_none()
                                .flex()
                                .flex_row()
                                .items_center()
                                .child(hover_actions(
                                    SharedString::from(format!("row-actions-{}", id)),
                                    row_group.clone(),
                                    session_actions_w(busy),
                                    |slot| {
                                        slot.child(
                                            div()
                                                .id(SharedString::from(format!("pin-{}", pin_id)))
                                                .debug_selector(|| format!("pin-{}", pin_id))
                                                .flex_none()
                                                .w(px(ROW_ACTION_BOX))
                                                .h(px(ROW_ACTION_BOX))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .rounded(px(4.0))
                                                .cursor_pointer()
                                                .opacity(if pinned { 1.0 } else { 0.0 })
                                                .group_hover(row_group.clone(), |s| s.opacity(1.0))
                                                .hover(|s| s.bg(rgb(theme::hover())))
                                                .child(icon(
                                                    if pinned {
                                                        IconName::StarFill
                                                    } else {
                                                        IconName::Star
                                                    },
                                                    12.0,
                                                    if pinned {
                                                        theme::warn()
                                                    } else {
                                                        theme::faint()
                                                    },
                                                ))
                                                .on_click({
                                                    let action_shell = row_shell.clone();
                                                    move |_event, _window, cx| {
                                                        cx.stop_propagation();
                                                        action_shell.update(cx, |this, cx| {
                                                            this.state.toggle_pin(&pin_id);
                                                            cx.notify();
                                                        });
                                                    }
                                                }),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "archive-{}",
                                                    archive_id
                                                )))
                                                .debug_selector(|| {
                                                    format!("archive-{}", archive_id)
                                                })
                                                .flex_none()
                                                .w(px(ROW_ACTION_BOX))
                                                .h(px(ROW_ACTION_BOX))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .rounded(px(4.0))
                                                .cursor_pointer()
                                                .opacity(0.0)
                                                .group_hover(row_group.clone(), |s| s.opacity(1.0))
                                                .hover(|s| s.bg(rgb(theme::hover())))
                                                .child(icon(IconName::Archive, 12.0, theme::faint()))
                                                .on_click({
                                                    let action_shell = row_shell.clone();
                                                    move |_event, _window, cx| {
                                                        cx.stop_propagation();
                                                        action_shell.update(cx, |this, cx| {
                                                            this.state.archive_session(&archive_id);
                                                            cx.notify();
                                                        });
                                                    }
                                                }),
                                        )
                                        .when(busy, |row| {
                                            row.child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "stop-{}",
                                                        stop_id
                                                    )))
                                                    .debug_selector(|| format!("stop-{}", stop_id))
                                                    .flex_none()
                                                    .w(px(ROW_ACTION_BOX))
                                                    .h(px(ROW_ACTION_BOX))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(px(4.0))
                                                    .cursor_pointer()
                                                    .opacity(0.0)
                                                    .group_hover(row_group.clone(), |s| {
                                                        s.opacity(1.0)
                                                    })
                                                    .hover(|s| s.bg(rgb(theme::hover())))
                                                    .tooltip_show_delay(
                                                        std::time::Duration::from_millis(500),
                                                    )
                                                    .tooltip(move |window, cx| {
                                                        Tooltip::new(tr(
                                                            row_lang,
                                                            "menu.stopSession",
                                                        ))
                                                        .build(window, cx)
                                                    })
                                                    .child(icon(
                                                        IconName::Square,
                                                        12.0,
                                                        theme::error(),
                                                    ))
                                                    .on_click({
                                                        let action_shell = row_shell.clone();
                                                        move |_event, _window, cx| {
                                                            cx.stop_propagation();
                                                            action_shell.update(cx, |this, cx| {
                                                                this.stop_session(&stop_id, cx);
                                                            });
                                                        }
                                                    }),
                                            )
                                        })
                                        .child({
                                            let more_id = id.clone();
                                            let items_id = id.clone();
                                            let menu_shell = row_shell.clone();
                                            let menu_group = row_group.clone();
                                            div()
                                                .id(SharedString::from(format!(
                                                    "more-{}",
                                                    more_id
                                                )))
                                                .debug_selector(|| format!("more-{}", more_id))
                                                .flex_none()
                                                .w(px(ROW_MENU_BOX))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .rounded(px(4.0))
                                                .opacity(0.0)
                                                .group_hover(menu_group, |s| s.opacity(1.0))
                                                .on_click(move |_event, _window, cx| {
                                                    cx.stop_propagation();
                                                })
                                                .child(
                                                    Button::new(SharedString::from(format!(
                                                        "session-menu-{}",
                                                        more_id
                                                    )))
                                                    .ghost()
                                                    .compact()
                                                    .icon(IconName::Ellipsis)
                                                    .dropdown_menu_with_anchor(
                                                        Anchor::TopLeft,
                                                        move |menu, _, _| {
                                                            let mut menu = menu;
                                                            for item in
                                                                crate::ui::session_menu::session_items(
                                                                    &items_id,
                                                                    pinned,
                                                                    archived,
                                                                    streaming,
                                                                    busy,
                                                                    row_lang,
                                                                    &menu_shell,
                                                                )
                                                            {
                                                                menu = menu.item(item);
                                                            }
                                                            menu
                                                        },
                                                    ),
                                                )
                                        })
                                    },
                                ))
                                .when(pinned, |wrapper| {
                                    wrapper.child(
                                        div()
                                            .id(SharedString::from(format!("row-pin-{}", id)))
                                            .debug_selector(|| format!("row-pin-{}", id))
                                            .flex_none()
                                            .w(px(PIN_MARK_W))
                                            .h(px(ROW_ACTION_BOX))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .group_hover(row_group.clone(), |s| {
                                                s.w(px(0.0)).overflow_hidden().opacity(0.0)
                                            })
                                            .child(icon(IconName::StarFill, 12.0, theme::faint())),
                                    )
                                })
                                .child(
                                    div()
                                        .when(!completion_unread, |status| {
                                            status.group_hover(row_group.clone(), |s| {
                                                s.w(px(0.0)).overflow_hidden().opacity(0.0)
                                            })
                                        })
                                        .child(row_status),
                                ),
                        )
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.open_session(&click_id, window, cx);
                        })),
                );
            }
        }

        let archived: Vec<_> = self
            .state
            .store
            .archived()
            .into_iter()
            .map(|session| {
                (
                    session.id.clone(),
                    session.title.clone(),
                    age(session.updated_at),
                )
            })
            .collect();
        if !archived.is_empty() {
            let folded = self.state.collapsed.contains("archived");
            if !window.take(TREE_ARCHIVED_HEADER_H) {
                tree = tree.child(tree_spacer(TREE_ARCHIVED_HEADER_H));
            } else {
                tree = tree.child(
                    div()
                        .id("ws-archived")
                        .debug_selector(|| String::from("ws-archived"))
                        .mt(px(10.0))
                        .h(px(28.0))
                        .flex_shrink_0()
                        .px(px(12.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme::hover())))
                        .child(icon(
                            if folded {
                                IconName::ChevronRight
                            } else {
                                IconName::ChevronDown
                            },
                            13.0,
                            theme::muted(),
                        ))
                        .child(
                            txt(
                                lang.tr("side.archived"),
                                theme::sidebar_chip_at(size),
                                theme::muted(),
                            )
                            .font_weight(FontWeight::SEMIBOLD)
                            .flex_1(),
                        )
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.state.toggle_collapse("archived");
                            cx.notify();
                        })),
                );
            }
            if !folded {
                for (id, title, when) in archived {
                    if !window.take(theme::ROW_H) {
                        tree = tree.child(tree_spacer(theme::ROW_H));
                        continue;
                    }
                    let restore_id = id.clone();
                    let menu_id = id.clone();
                    let items_id = id.clone();
                    let more_shell = cx.entity();
                    let more_lang = self.state.lang;
                    let row_group = SharedString::from(format!("archived-row-{}", id));
                    tree = tree.child(
                        div()
                            .id(SharedString::from(format!("archived-{}", id)))
                            .debug_selector(|| format!("archived-{}", id))
                            .group(row_group.clone())
                            .h(px(theme::ROW_H))
                            .flex_shrink_0()
                            .mx(px(4.0))
                            .px(px(10.0))
                            .rounded(px(10.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .hover(|row| row.bg(rgb(theme::hover())))
                            .child(div().w(px(theme::TREE_ROW_LEAD)).h(px(6.0)).flex_none())
                            .child(icon(IconName::MessageSquare, 13.0, theme::faint()))
                            .child(
                                txt(title, theme::sidebar_size_at(size), theme::muted())
                                    .debug_selector(|| format!("archived-title-{}", id))
                                    .truncate()
                                    .flex_1(),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("restore-{}", restore_id)))
                                    .debug_selector(|| format!("restore-{}", restore_id))
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(theme::hover())))
                                    .child(icon(IconName::Undo, 12.0, theme::faint()))
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        this.state.unarchive_session(&restore_id);
                                        cx.notify();
                                    })),
                            )
                            .child(txt(when, theme::sidebar_chip_at(size), theme::faint()))
                            .child(
                                div()
                                    .id(SharedString::from(format!("more-{}", menu_id)))
                                    .debug_selector(|| format!("more-{}", menu_id))
                                    .opacity(0.0)
                                    .group_hover(row_group, |s| s.opacity(1.0))
                                    .on_click(|_event, _window, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "session-menu-{}",
                                            menu_id
                                        )))
                                        .ghost()
                                        .compact()
                                        .icon(IconName::Ellipsis)
                                        .dropdown_menu_with_anchor(
                                            Anchor::TopLeft,
                                            move |menu, _, _| {
                                                let mut menu = menu;
                                                for item in crate::ui::session_menu::session_items(
                                                    &items_id,
                                                    false,
                                                    true,
                                                    false,
                                                    false,
                                                    more_lang,
                                                    &more_shell,
                                                ) {
                                                    menu = menu.item(item);
                                                }
                                                menu
                                            },
                                        ),
                                    ),
                            ),
                    );
                }
            }
        }

        // The air below the last row: without it the content ends exactly on the
        // account row's divider and the last row reads as sliced by it.
        tree = tree.child(div().h(px(theme::TREE_BOTTOM_INSET)).flex_none());

        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .mt(px(12.0))
            .child(self.workspace_tree_header(cx))
            .when(self.state.search_open, |column| {
                column.child(self.search_row())
            })
            .child(tree)
    }

    /// The Workspaces heading and its three controls.
    fn workspace_tree_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let shell = cx.entity();
        let lang = self.state.lang;
        let size = theme::sidebar_font_size(self.state.draft().global.general.sidebar_font_size);
        div().child(
            div()
                .px(px(12.0))
                .pb(px(4.0))
                .flex()
                .flex_row()
                .items_center()
                .child(
                    txt(
                        lang.tr("side.workspaces"),
                        theme::sidebar_chip_at(size),
                        theme::muted(),
                    )
                    .flex_1(),
                )
                .child(
                    div()
                        .id("side-search")
                        .debug_selector(|| String::from("side-search"))
                        .mr(px(2.0))
                        .px(px(4.0))
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .when(self.state.search_open, |s| s.bg(rgb(theme::selected_row())))
                        .hover(|s| s.bg(rgb(theme::hover())))
                        .child(icon(
                            IconName::Search,
                            14.0,
                            if self.state.search_open {
                                theme::text()
                            } else {
                                theme::faint()
                            },
                        ))
                        .on_click(cx.listener(|this, _event, window, cx| {
                            this.state.search_open = !this.state.search_open;
                            if !this.state.search_open {
                                this.state.search_query.clear();
                                this.search.update(cx, |state, cx| {
                                    state.set_value(String::new(), window, cx);
                                });
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("side-sort")
                        .ghost()
                        .compact()
                        .mr(px(2.0))
                        .icon(IconName::ArrowUpDown)
                        .dropdown_menu_with_anchor(Anchor::TopLeft, {
                            let sort_shell = shell.clone();
                            let current = self.state.sort;
                            let sort_lang = self.state.lang;
                            move |menu, _, _| {
                                let mut menu = menu;
                                for option in [
                                    crate::store::SessionSort::Updated,
                                    crate::store::SessionSort::Created,
                                    crate::store::SessionSort::Name,
                                ] {
                                    let pick = sort_shell.clone();
                                    let checked = option.key() == current.key();
                                    menu =
                                        menu.item(
                                            PopupMenuItem::new(crate::i18n::tr(
                                                sort_lang,
                                                option.key(),
                                            ))
                                            .checked(checked)
                                            .on_click(move |_, _window, cx| {
                                                pick.update(cx, |this, cx| {
                                                    this.state.sort = option;
                                                    this.state
                                                        .settings
                                                        .global
                                                        .general
                                                        .session_sort =
                                                        option.persisted().to_string();
                                                    let _ = this.state.settings.save();
                                                    cx.notify();
                                                });
                                            }),
                                        );
                                }
                                menu
                            }
                        }),
                )
                .child(
                    div()
                        .id("side-add-workspace")
                        .debug_selector(|| String::from("side-add-workspace"))
                        .px(px(4.0))
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme::hover())))
                        .child(icon(IconName::Plus, 14.0, theme::faint()))
                        .on_click(cx.listener(|this, _event, window, cx| {
                            this.add_workspace(window, cx);
                        })),
                ),
        )
    }

    /// The bottom account row.
    fn account_row(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let lang = self.state.lang;
        let shell = cx.entity();
        div()
            .debug_selector(|| String::from("account-row"))
            // Pinned: the row is the sidebar's floor, so it keeps its height no
            // matter how long the tree above it grows.
            .flex_none()
            .h(px(44.0))
            .px(px(6.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .border_t_1()
            .border_color(rgb(theme::border()))
            .child(
                div()
                    .w(px(22.0))
                    .h(px(22.0))
                    .rounded_full()
                    .bg(rgb(theme::accent()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(txt("B", 12.0, theme::page()).font_weight(FontWeight::BOLD)),
            )
            .child(
                Button::new("account-menu")
                    .ghost()
                    .compact()
                    .label(lang.tr("side.local"))
                    .dropdown_menu_with_anchor(Anchor::TopLeft, {
                        let lang_shell = shell.clone();
                        let theme_shell = shell.clone();
                        let settings_shell = shell.clone();
                        let cli_shell = shell.clone();
                        let lang_label = crate::i18n::tr(lang, "settings.language");
                        let theme_label = crate::i18n::tr(lang, "settings.theme");
                        let settings_label = crate::i18n::tr(lang, "menu.settings");
                        let cli_label = crate::i18n::tr(lang, "menu.installCli");
                        move |menu, _, _| {
                            let toggle_shell = lang_shell.clone();
                            let look_shell = theme_shell.clone();
                            let open_shell = settings_shell.clone();
                            let install_shell = cli_shell.clone();
                            menu.item(PopupMenuItem::new(lang_label.clone()).on_click(
                                move |_, _window, cx| {
                                    toggle_shell.update(cx, |this, cx| {
                                        this.state.lang.toggle();
                                        this.state.settings.global.general.lang =
                                            this.state.lang.locale().to_string();
                                        let _ = this.state.settings.save();
                                        cx.notify();
                                    });
                                },
                            ))
                            .item(PopupMenuItem::new(theme_label.clone()).on_click(
                                move |_, window, cx| {
                                    look_shell.update(cx, |this, cx| {
                                        // An extension palette pins its own mode;
                                        // the toggle belongs to the kit theme.
                                        this.state.settings.global.general.extension_theme = None;
                                        crate::theme::clear_extension_tokens();
                                        crate::theme::toggle(window, cx);
                                        this.state.settings.global.general.theme_mode =
                                            crate::theme::mode(cx).to_string();
                                        let _ = this.state.settings.save();
                                        cx.notify();
                                    });
                                },
                            ))
                            .item(PopupMenuItem::separator())
                            .item(PopupMenuItem::new(settings_label.clone()).on_click(
                                move |_, window, cx| {
                                    open_shell.update(cx, |this, cx| {
                                        this.open_settings(window, cx);
                                    });
                                },
                            ))
                            .item(
                                PopupMenuItem::new(cli_label.clone()).on_click(
                                    move |_, _window, cx| {
                                        install_shell.update(cx, |this, cx| {
                                            this.install_cli(cx);
                                        });
                                    },
                                ),
                            )
                        }
                    }),
            )
            .child(div().flex_1())
            .child(self.sidebar_icon_button(
                "side-settings",
                icon(IconName::Settings, 15.0, theme::muted()),
                cx,
            ))
            // The bin: the last thing in the row, which is where a reader looks for
            // "the things I deleted" rather than among the app's preferences.
            .child(
                div()
                    .debug_selector(|| String::from("side-trash"))
                    .id("side-trash")
                    .w(px(28.0))
                    .h(px(28.0))
                    .rounded(px(8.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::hover())))
                    .child(icon(IconName::Trash, 15.0, theme::muted()))
                    .on_click(cx.listener(|this, _event, _window, cx| this.open_trash(cx))),
            )
    }

    /// A small square icon button in the account row.
    fn sidebar_icon_button(
        &self,
        id: &'static str,
        mark: impl IntoElement,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .debug_selector(|| id.to_string())
            .id(id)
            .w(px(28.0))
            .h(px(28.0))
            .rounded(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::hover())))
            .child(mark)
            .on_click(cx.listener(move |this, _event, window, cx| this.open_settings(window, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        SESSION_COMPLETED_MARKER_WIDTH, SESSION_RUNNING_MARKER_WIDTH, WORKSPACE_FOLDER_CLOSED,
        WORKSPACE_FOLDER_OPEN, workspace_folder,
    };
    use crate::theme;

    /// The measured reference pair: expanded rows carry the open folder,
    /// folded rows the closed one. A single always-open glyph would read as
    /// "every workspace is open" and lose the fold state.
    #[test]
    fn the_workspace_folder_states_whether_the_row_is_open() {
        assert_eq!(workspace_folder(false, false).0, WORKSPACE_FOLDER_OPEN);
        assert_eq!(workspace_folder(true, false).0, WORKSPACE_FOLDER_CLOSED);
    }

    /// The folder of the workspace on screen is the business primary, as the
    /// reference's `.folderActive` is; every other folder stays tertiary.
    #[test]
    fn the_workspace_on_screen_takes_the_accent() {
        assert_eq!(workspace_folder(false, false).1, theme::faint());
        assert_eq!(workspace_folder(false, true).1, theme::accent());
    }

    #[test]
    fn the_running_marker_fits_the_fixed_status_column() {
        const { assert!(SESSION_RUNNING_MARKER_WIDTH <= theme::TREE_ROW_LEAD) };
        const { assert!(SESSION_COMPLETED_MARKER_WIDTH <= theme::TREE_ROW_LEAD) };
    }
}
