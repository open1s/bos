//! The quick pick and input box card extensions ask the workbench to show.
//!
//! A VS Code extension calls `window.showQuickPick`, `showInputBox`,
//! `createQuickPick` or `createInputBox`; the Ferris runtime answers
//! `MainThreadQuickOpen` and hands the interaction over as a
//! [`QuickInputPrompt`]. The shell draws it over the window and sends back what
//! the reader did, which is what resolves the extension's promise.

use std::collections::VecDeque;

use ferris_sdk::host_runtime::quick_input::{
    QuickInputAction, QuickInputPrompt, QuickInputUpdate, QuickInputViewKind, QuickPickItem,
};
use gpui_kit::component::input::Input;
use gpui_kit::*;

use super::shell::Shell;
use super::{DivExt, txt};
use crate::theme;

/// The rows one picker card draws before the list stops growing.
const PICK_MAX_ROWS: usize = 12;
/// Width of the card, matching the reference workbench's quick input.
const CARD_W: f32 = 600.0;
/// How far below the top edge the card sits.
const CARD_TOP: f32 = 56.0;
/// The gap the card keeps from each edge of the conversation column.
const CARD_GUTTER: f32 = 16.0;

/// One interaction the shell draws.
pub(crate) struct ShownQuickInput {
    /// The interaction and the way back to the runtime that owns it.
    pub(crate) prompt: QuickInputPrompt,
    /// The text in the field, as the shell and the runtime last agreed on it.
    pub(crate) value: String,
    /// The active row's handle.
    pub(crate) active: Option<u32>,
    /// The picked rows' handles.
    pub(crate) selected: Vec<u32>,
}

impl ShownQuickInput {
    /// What to draw.
    pub(crate) fn view(&self) -> &QuickInputViewKind {
        &self.prompt.view
    }
}

/// The extension quick inputs the shell has received, oldest first; the front
/// is the one drawn.
#[derive(Default)]
pub(crate) struct QuickInputOverlay {
    /// Interactions waiting to be answered, in arrival order.
    pub(crate) queue: VecDeque<ShownQuickInput>,
    /// The interaction the text field was last focused for.
    pub(crate) focused: Option<u64>,
}

impl QuickInputOverlay {
    /// Whether a quick input owns the keyboard.
    pub(crate) fn is_open(&self) -> bool {
        !self.queue.is_empty()
    }
}

impl Shell {
    /// Apply the quick-input changes extensions asked the workbench for.
    pub(crate) fn drain_extension_quick_inputs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let updates = crate::extension::take_quick_inputs();
        if updates.is_empty() {
            return;
        }
        for update in updates {
            match update {
                QuickInputUpdate::Show(prompt) => {
                    let (value, active, selected) = match &prompt.view {
                        QuickInputViewKind::Pick(pick) => {
                            (pick.value.clone(), pick.active, pick.selected.clone())
                        }
                        QuickInputViewKind::Input(input) => (input.value.clone(), None, Vec::new()),
                    };
                    if let Some(shown) = self
                        .quick
                        .queue
                        .iter_mut()
                        .find(|shown| shown.prompt.id == prompt.id)
                    {
                        // The runtime echoes the text the shell sent back, so a
                        // value it changed is the extension's own.
                        if shown.value != value {
                            shown.value = value;
                        }
                        shown.active = active;
                        shown.selected = selected;
                        shown.prompt = prompt;
                    } else {
                        self.quick.queue.push_back(ShownQuickInput {
                            prompt,
                            value,
                            active,
                            selected,
                        });
                    }
                }
                QuickInputUpdate::Hide { id } => {
                    self.quick.queue.retain(|shown| shown.prompt.id != id);
                }
            }
        }
        self.sync_quick_input_field(window, cx);
        cx.notify();
    }

    /// Point the text field at the interaction in front, or hand the keyboard
    /// back to the composer when none is left.
    fn sync_quick_input_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(front) = self.quick.queue.front() else {
            if self.quick.focused.take().is_some() {
                let handle = self.composer.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            }
            return;
        };
        let id = front.prompt.id;
        let (placeholder, password, value) = match front.view() {
            QuickInputViewKind::Pick(pick) => {
                (pick.placeholder.clone(), false, front.value.clone())
            }
            QuickInputViewKind::Input(input) => (
                input.placeholder.clone(),
                input.password,
                front.value.clone(),
            ),
        };
        let field = self.quick_input.clone();
        field.update(cx, |state, cx| {
            state.set_placeholder(placeholder, window, cx);
            state.set_masked(password, window, cx);
            if state.value().as_ref() != value.as_str() {
                state.set_value(value, window, cx);
            }
        });
        if self.quick.focused != Some(id) {
            self.quick.focused = Some(id);
            let handle = self.quick_input.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
    }

    /// The reader typed in the quick input's field.
    pub(crate) fn quick_input_edited(&mut self, cx: &mut Context<Self>) {
        let text = self.quick_input.read(cx).value().to_string();
        let Some(shown) = self.quick.queue.front_mut() else {
            return;
        };
        if shown.value == text {
            return;
        }
        shown.value = text.clone();
        shown.prompt.answer(QuickInputAction::Edit { value: text });
    }

    /// The reader pressed Up or Down in a picker.
    pub(crate) fn quick_input_move(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(shown) = self.quick.queue.front_mut() else {
            return;
        };
        let QuickInputViewKind::Pick(pick) = shown.view().clone() else {
            return;
        };
        if pick.items.is_empty() {
            return;
        }
        let current = shown
            .active
            .and_then(|handle| pick.items.iter().position(|item| item.handle == handle))
            .unwrap_or(0);
        let next = (current as isize + delta).clamp(0, pick.items.len() as isize - 1) as usize;
        let handle = pick.items[next].handle;
        if shown.active == Some(handle) {
            return;
        }
        shown.active = Some(handle);
        shown.prompt.answer(QuickInputAction::Active { handle });
        cx.notify();
    }

    /// The reader accepted the interaction: Enter, or a click on one row of a
    /// single-select picker.
    pub(crate) fn quick_input_accept(&mut self, cx: &mut Context<Self>) {
        let value = self.quick_input.read(cx).value().to_string();
        let Some(shown) = self.quick.queue.front_mut() else {
            return;
        };
        shown.value = value.clone();
        let action = QuickInputAction::Accept {
            value,
            active: shown.active,
            selected: shown.selected.clone(),
        };
        shown.prompt.answer(action);
        cx.notify();
    }

    /// The reader clicked a row: a multi-select pick toggles it, a
    /// single-select pick chooses it.
    pub(crate) fn quick_input_click(&mut self, handle: u32, cx: &mut Context<Self>) {
        let Some(shown) = self.quick.queue.front_mut() else {
            return;
        };
        let QuickInputViewKind::Pick(pick) = shown.view().clone() else {
            return;
        };
        shown.active = Some(handle);
        shown.prompt.answer(QuickInputAction::Active { handle });
        if pick.can_pick_many {
            let picked = !shown.selected.contains(&handle);
            if picked {
                shown.selected.push(handle);
            } else {
                shown.selected.retain(|selected| *selected != handle);
            }
            shown
                .prompt
                .answer(QuickInputAction::Toggle { handle, picked });
        } else {
            let action = QuickInputAction::Accept {
                value: shown.value.clone(),
                active: Some(handle),
                selected: Vec::new(),
            };
            shown.prompt.answer(action);
        }
        cx.notify();
    }

    /// The reader dismissed the interaction with Escape.
    pub(crate) fn quick_input_cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(shown) = self.quick.queue.pop_front() else {
            return;
        };
        shown.prompt.answer(QuickInputAction::Cancel);
        self.sync_quick_input_field(window, cx);
        cx.notify();
    }

    /// The quick input card, drawn at the top of the conversation column while
    /// one is open.
    ///
    /// The column, not the window, is what the card centres over: a picker from
    /// the VisualJJ panel sits above the conversation and never covers the
    /// panel's own header and toolbar.
    pub(crate) fn render_quick_input(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let shown = self.quick.queue.front()?;
        let sidebar = if self.sidebar_folded() {
            0.0
        } else {
            self.sidebar_w()
        };
        let panel = if self.right.open {
            self.right_panel_w()
        } else {
            0.0
        };
        let column = (self.viewport_w - sidebar - panel).max(0.0);
        let width = CARD_W.min((column - 2.0 * CARD_GUTTER).max(240.0));
        let mut card = div()
            .debug_selector(|| String::from("extension-quick-input"))
            .w(px(width))
            .flex()
            .flex_col()
            .rounded(px(12.0))
            .border_1()
            .border_color(rgb(theme::border_strong()))
            .bg(rgb(theme::page()))
            .shadow_lg()
            .occlude()
            .overflow_hidden();
        match shown.view() {
            QuickInputViewKind::Pick(pick) => {
                if !pick.title.is_empty() {
                    card = card.child(
                        div()
                            .px(px(12.0))
                            .pt(px(10.0))
                            .text_size(px(12.0))
                            .text_color(rgb(theme::muted()))
                            .child(pick.title.clone()),
                    );
                }
                card = card.child(
                    div().px(px(10.0)).py(px(8.0)).child(
                        Input::new(&self.quick_input)
                            .appearance(false)
                            .disabled(!pick.enabled)
                            .h(px(30.0)),
                    ),
                );
                if !pick.prompt.is_empty() {
                    card = card.child(
                        div()
                            .px(px(12.0))
                            .pb(px(6.0))
                            .text_size(px(11.0))
                            .text_color(rgb(theme::faint()))
                            .child(pick.prompt.clone()),
                    );
                }
                card = card.child(self.render_quick_pick_rows(pick, cx));
            }
            QuickInputViewKind::Input(input) => {
                if !input.title.is_empty() {
                    card = card.child(
                        div()
                            .px(px(12.0))
                            .pt(px(10.0))
                            .text_size(px(12.0))
                            .text_color(rgb(theme::muted()))
                            .child(input.title.clone()),
                    );
                }
                if !input.prompt.is_empty() {
                    card = card.child(
                        div()
                            .px(px(12.0))
                            .pt(px(8.0))
                            .text_size(px(12.0))
                            .text_color(rgb(theme::text()))
                            .child(input.prompt.clone()),
                    );
                }
                card = card.child(
                    div().px(px(10.0)).py(px(8.0)).child(
                        Input::new(&self.quick_input)
                            .appearance(false)
                            .disabled(!input.enabled)
                            .h(px(30.0)),
                    ),
                );
                if let Some(message) = &input.message {
                    card = card.child(
                        div()
                            .px(px(12.0))
                            .pb(px(8.0))
                            .text_size(px(11.0))
                            .text_color(rgb(theme::error()))
                            .child(message.clone()),
                    );
                }
            }
        }
        Some(
            div()
                .absolute()
                .top(px(CARD_TOP))
                .left(px(sidebar))
                .w(px(column))
                .flex()
                .justify_center()
                .child(card)
                .into_any_element(),
        )
    }

    /// The rows of a picker card, each one a click target.
    fn render_quick_pick_rows(
        &self,
        pick: &ferris_sdk::host_runtime::quick_input::QuickPickView,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let shown = self.quick.queue.front();
        let active = shown.and_then(|shown| shown.active);
        let selected = shown.map_or(&[][..], |shown| shown.selected.as_slice());
        let mut list = div()
            .flex()
            .flex_col()
            .p(px(4.0))
            .max_h(px(PICK_MAX_ROWS as f32 * 30.0))
            .overflow_hidden();
        for (index, item) in pick.items.iter().take(PICK_MAX_ROWS).enumerate() {
            let handle = item.handle;
            let is_active = active == Some(handle);
            let row = div()
                .id(("extension-quick-row", index))
                .flex()
                .items_center()
                .gap(px(6.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(px(12.0))
                .text_color(rgb(theme::text()))
                .when(is_active, |row| row.bg(rgb(theme::selected_row())))
                .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                    this.quick_input_click(handle, cx);
                }))
                .child(self.render_quick_row_text(item, pick.can_pick_many, selected));
            list = list.child(row);
        }
        list.into_any_element()
    }

    /// One row's text: the label, then its detail, with a mark when the pick
    /// is multi-select.
    fn render_quick_row_text(
        &self,
        item: &QuickPickItem,
        can_pick_many: bool,
        selected: &[u32],
    ) -> AnyElement {
        let mut row = div().flex().items_baseline().gap(px(6.0)).min_w(px(0.0));
        if can_pick_many {
            let picked = selected.contains(&item.handle);
            row = row.child(txt(
                if picked { "☑" } else { "☐" },
                12.0,
                if picked {
                    theme::accent()
                } else {
                    theme::faint()
                },
            ));
        }
        row = row.child(
            div()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(item.label.clone()),
        );
        if !item.description.is_empty() {
            row = row.child(txt(item.description.clone(), 11.0, theme::muted()));
        }
        if !item.detail.is_empty() {
            row = row.child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(11.0))
                    .text_color(rgb(theme::faint()))
                    .child(item.detail.clone()),
            );
        }
        row.into_any_element()
    }
}
