//! The message composer: input, capability chips, and send/stop.

use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::input::Textarea;
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

use std::sync::Arc;

use super::shell::Shell;
use super::todo_panel::spinner;
use super::{DivExt, IconName, hairline_all, icon, txt};
use crate::theme;

/// The glyph colour on the filled primary control.
const ON_ACCENT: u32 = 0xffffff;

/// The reference's select-slot chip, measured from `PermissionSelect.module.css`
/// (`wXeviG_*`), `ModelSelect.module.css` (`cl2Rlq_*`) and the permission JSX:
/// `.trigger{height:28px;border-radius:var(--dsw-radius-sm);gap:4px;
/// padding:0 4px 0 8px;font-size:13px;line-height:20px}` around an ellipsised
/// label and a chevron in `label-caption`.
const CHIP_H: f32 = 28.0;
const CHIP_PAD_L: f32 = 8.0;
const CHIP_PAD_R: f32 = 4.0;
const CHIP_GAP: f32 = 4.0;
const CHIP_RADIUS: f32 = 8.0;
/// `PermissionSelect` caps its trigger at 220px; `ModelSelect` at
/// `min(360px,45cqw)`, which at bsh's card is the 360 side.
const CHIP_CAP: f32 = 220.0;
const MODEL_CHIP_CAP: f32 = 360.0;
/// The modules size their own icon box at 14px (`triggerIcon svg`); the chevron
/// comes from the same icon primitives, so it takes the same box.
const CHIP_CHEVRON: f32 = 14.0;

/// The reference's draft-attachment tiles, measured from
/// `AttachmentRail.module.css` and `ComposerAttachments.module.css`: a 64px
/// square at radius-xl inside a rail whose items are 10px apart, inset 10px a
/// side with a 2px top pad and pulled 6px into the editor's gap.
const ATTACHMENT_TILE: f32 = 64.0;
const ATTACHMENT_GAP: f32 = 10.0;
const ATTACHMENT_PAD: f32 = 10.0;
const ATTACHMENT_TOP: f32 = 2.0;
const ATTACHMENT_PULL: f32 = -6.0;
/// `.remove{width:18px;height:18px}` at `top:4px;right:4px`.
const ATTACHMENT_REMOVE: f32 = 18.0;
const ATTACHMENT_REMOVE_INSET: f32 = 4.0;

/// What the model chip needs to name the model and fill its menu: the label it
/// shows, the effort suffix the trigger appends, the active id, the catalog rows
/// the menu offers, and whether a turn is running (its mark swaps for the dot).
struct ModelChipData {
    label: String,
    effort: Option<String>,
    /// The level the Effort row shows, or `Default` when the model decides.
    effort_level: Option<String>,
    /// The active (provider, model) pair the menu's check marks compare against.
    current: Option<crate::settings::global::ModelRef>,
    groups: Vec<(String, Vec<String>)>,
    streaming: bool,
}

/// The effort levels the model menu offers, in the reference's own shape: a
/// "default" that hands the decision back to the model, then Off, then rising
/// levels. `None` is that default; `off` is a level of its own, because the
/// reference separates "Off turns reasoning off" from "the model decides".
pub(crate) const EFFORT_LEVELS: [Option<&str>; 5] =
    [None, Some("off"), Some("low"), Some("medium"), Some("high")];

/// The permission modes the chip's menu offers, in the reference's own order.
pub(crate) fn permission_modes() -> [(&'static str, &'static str); 3] {
    super::permission::MODES.map(|mode| (mode.value(), mode.label_key()))
}

/// The rule for the primary control: it stops only while a turn runs AND the
/// draft is empty. With text in the draft it sends, which is the queue path the
/// dock already shows. A child on screen streams as its own turn, so the same
/// control stops that child.
pub(crate) fn primary_stops(streaming: bool, can_send: bool) -> bool {
    streaming && !can_send
}

/// The measured rule for the primary control's enabled look.
pub(crate) fn can_send(draft: &str, attachments: usize) -> bool {
    !draft.trim().is_empty() || attachments > 0
}

/// The composer's placeholder, fitted to the field's own content width.
pub(crate) fn fit_placeholder(window: &Window, size: f32, text: &str, width: f32) -> String {
    if width <= 0.0 || text.is_empty() {
        return text.to_string();
    }
    let measure = |line: &str| -> f32 {
        if line.is_empty() {
            return 0.0;
        }
        let run = window.text_style().to_run(line.len());
        f32::from(
            window
                .text_system()
                .shape_line(line.to_string().into(), px(size), &[run], None)
                .width(),
        )
    };
    if measure(text) <= width {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect::<String>() + "\u{2026}";
        if measure(&candidate) <= width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut fitted: String = chars[..lo].iter().collect();
    fitted.push('\u{2026}');
    fitted
}

/// The measured trigger chrome the permission and model chips share.
fn trigger_chrome<E: Styled>(element: E, cap: f32) -> E {
    element
        .h(px(CHIP_H))
        .pl(px(CHIP_PAD_L))
        .pr(px(CHIP_PAD_R))
        .rounded(px(CHIP_RADIUS))
        .gap(px(CHIP_GAP))
        .max_w(px(cap))
}

/// The measured `.triggerLabel`: `text-overflow:ellipsis;white-space:nowrap;
/// min-width:0;overflow:hidden`, so a long mode or model name truncates before
/// it can push the chevron out of the chip.
fn chip_label(label: impl Into<SharedString>, weight: FontWeight) -> Div {
    txt(label, 13.0, theme::muted())
        .font_weight(weight)
        .line_height(px(20.0))
        .min_w_0()
        .overflow_hidden()
        .text_ellipsis()
        .whitespace_nowrap()
}

/// One row in the new menus: a 30px rounded row on the page, a check slot, and
/// the soft accent fill the rest of the shell uses for a selected option.
fn menu_row(label: impl Into<SharedString>, active: bool, disabled: bool) -> AnyElement {
    let label = label.into();
    div()
        .h(px(30.0))
        .px(px(8.0))
        .rounded(px(8.0))
        .flex()
        .items_center()
        .gap(px(8.0))
        .when(active, |row| row.bg(rgb(theme::soft(theme::accent()))))
        .when(!active && !disabled, |row| {
            row.hover(|style| style.bg(rgb(theme::hover())))
        })
        .when(disabled, |row| row.opacity(0.45))
        .child(
            div()
                .w(px(14.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .when(active, |slot| {
                    slot.child(icon(IconName::Check, 14.0, theme::accent()))
                }),
        )
        .child(
            txt(
                label,
                12.5,
                if disabled {
                    theme::faint()
                } else if active {
                    theme::accent()
                } else {
                    theme::text()
                },
            )
            .flex_1()
            .min_w_0()
            .truncate(),
        )
        .into_any_element()
}

/// The chip's text: the mode in force, in plain words.
pub(crate) fn permission_chip_text(
    lang: crate::i18n::Lang,
    permission: &crate::settings::resolve::PermissionResolution,
) -> String {
    super::permission::chip_text(lang, permission)
}

/// Whether one menu row carries the checkmark: the mode the tools obey.
#[cfg(test)]
pub(crate) fn permission_choice_checked(
    permission: &crate::settings::resolve::PermissionResolution,
    value: &str,
) -> bool {
    super::permission::Mode::from_permission(&permission.effective).value() == value
}

impl Shell {
    /// Write the permission mode the composer chip offers, and persist it now.
    pub(crate) fn set_permission(&mut self, permission: &str, cx: &mut Context<Self>) {
        let lang = self.state.lang;
        match self.state.commit_permission(permission) {
            Ok(()) => {
                self.rebake_after_permission(cx);
                let resolution = self.state.effective().permission;
                let mut message = None;
                if let Some(ceiling) = resolution.reduced_by.as_deref() {
                    message = Some(crate::i18n::tr_args(
                        lang,
                        "permission.ceilingNotice",
                        &[
                            ("requested", lang.tr(permission_label_key(permission))),
                            ("ceiling", lang.tr(permission_label_key(ceiling))),
                            (
                                "effective",
                                lang.tr(permission_label_key(&resolution.effective)),
                            ),
                        ],
                    ));
                }
                if let Some(id) = self.state.active_id.clone()
                    && self.state.is_streaming(&id)
                {
                    let next = crate::i18n::tr(lang, "permission.nextTurn").to_string();
                    message = Some(match message {
                        Some(existing) => format!("{existing} {next}"),
                        None => next,
                    });
                }
                if let Some(message) = message {
                    self.state.notice(message);
                }
            }
            Err(error) => {
                self.state.notice(format!(
                    "{} {error}",
                    crate::i18n::tr(lang, "permission.saveFailed")
                ));
            }
        }
        cx.notify();
    }

    /// Select a permission mode, opening the risk gate when the mode needs one.
    pub(crate) fn request_permission(&mut self, permission: &str, cx: &mut Context<Self>) {
        let committed = self.state.settings.workspace.agent.permission == permission;
        let drafted = self.state.draft().workspace.agent.permission == permission;
        if committed && drafted {
            return;
        }
        if permission == crate::caps::FULL_ACCESS && !committed {
            let ceiling = self.state.effective().permission.preset_ceiling;
            let widened = crate::settings::resolve::PermissionResolution::resolve(
                permission,
                ceiling.as_deref(),
            );
            if widened.reduced_by.is_some() {
                self.set_permission(permission, cx);
                return;
            }
            self.permission_confirm = Some(permission.to_string());
            cx.notify();
            return;
        }
        self.set_permission(permission, cx);
    }

    /// Rebuild the capability list and the cached policy from the committed
    /// settings, so the next turn and the panes read the mode just chosen.
    fn rebake_after_permission(&mut self, cx: &mut Context<Self>) {
        self.caps.clear();
        self.plugins.clear();
        let choice = self
            .state
            .active_id
            .as_deref()
            .map(|id| self.state.session_choice(id))
            .unwrap_or_default();
        let built = crate::caps::build_agent(
            &self.state.settings,
            &self.state.vault,
            &choice,
            &self.state.mcp,
        );
        self.state.set_tools_schema(built.tools_schema_chars);
        self.state.set_persona_complete(built.persona_complete);
        self.state.set_policy(built.policy.clone());
        self.refresh_extension_command_panel_projections(cx);
        cx.notify();
    }
}

/// The label the model chip names, with the reference's own fallback
/// (`trigger.fallback`) when no model is resolved.
pub(crate) fn model_label(model: &str, lang: crate::i18n::Lang) -> String {
    if model.trim().is_empty() {
        lang.tr("composer.selectModel")
    } else {
        model.to_string()
    }
}

/// The reference's `.triggerEffort` suffix: the reasoning effort the model
/// carries, only when it has one (a blank one is not a level).
pub(crate) fn effort_suffix(effort: Option<&str>) -> Option<String> {
    effort
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
        .map(str::to_string)
}

/// The preset chip's label.
pub(crate) fn preset_chip_label(
    lang: crate::i18n::Lang,
    effective: &str,
    presets_disabled: bool,
    sandbox_widens: bool,
) -> String {
    if presets_disabled {
        return lang.tr("input.noPreset").to_string();
    }
    if effective.trim().is_empty() {
        return lang.tr("input.defaultPreset").to_string();
    }
    if sandbox_widens {
        return format!(
            "{effective} · {}",
            lang.tr("settings.presetSandboxWidensAction")
        );
    }
    effective.to_string()
}

/// The Effort row's own label: "Effort" with the current level after it, so the
/// root menu answers "what is it set to" without opening the submenu.
pub(crate) fn effort_row_label(lang: crate::i18n::Lang, level: Option<&str>) -> String {
    format!(
        "{} · {}",
        lang.tr("composer.menuEffort"),
        effort_level_label(lang, level)
    )
}

/// One effort level's wording. `None` is the model's own decision, which the
/// reference separates from the explicit Off.
pub(crate) fn effort_level_label(lang: crate::i18n::Lang, level: Option<&str>) -> String {
    match level {
        None => lang.tr("composer.effortDefault"),
        Some("off") => lang.tr("composer.effortOff"),
        Some("low") => lang.tr("composer.effortLow"),
        Some("medium") => lang.tr("composer.effortMedium"),
        Some("high") => lang.tr("composer.effortHigh"),
        Some(other) => other.to_string(),
    }
}
/// The models the model chip's menu offers - the active provider's catalog, the
/// same list the Models pane draws - each marked when it is the active model.
pub(crate) fn model_choices(
    provider: &str,
    models: &[String],
    current: Option<&crate::settings::global::ModelRef>,
) -> Vec<(String, bool)> {
    models
        .iter()
        .map(|model| {
            let checked = current.is_some_and(|reference| {
                reference.provider == provider && reference.model == *model
            });
            (model.clone(), checked)
        })
        .collect()
}

/// The locale key for the permission mode the tools actually obey.
pub(crate) fn permission_label_key(permission: &str) -> &'static str {
    super::permission::Mode::from_permission(permission).label_key()
}

impl Shell {
    /// The composer card under the conversation.
    pub(crate) fn render_composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let lang = self.state.lang;
        let streaming = self.state.active_streaming();
        // A session can still run agents after its turn settled; those are the
        // session stop's work, so its button outlives the round stop.
        let busy = streaming
            || self
                .state
                .active_id
                .as_deref()
                .is_some_and(|id| self.state.running_agents(id) > 0);
        let sendable = can_send(&self.composer_value, self.state.attachments.len());
        let hero = self.state.hero_phase();
        let effective = self.state.effective();
        let permission_rows = super::permission::permission_rows(lang, &effective);
        let permission = effective.permission.clone();
        let label = effective.model_name;
        // The menu rows are nicknames, but the check is the whole reference:
        // the same nickname under two providers must mark only the chosen one.
        let current = effective.model_ref.clone();
        let effort = effort_suffix(effective.reasoning_effort.as_deref());
        let groups = self.state.draft().catalogs_by_provider(&effective.provider);
        let chip_gap = if self.composer_w() < 560.0 { 8.0 } else { 12.0 };
        // The inline note editor sits ABOVE the card, so the composer keeps its
        // shape while a goal or a feedback note is being written.
        div()
            .pb(px(4.0))
            .flex()
            .flex_col()
            .children(self.note_row(cx))
            .child({
                let card = div()
                    .debug_selector(|| "composer-card".to_string())
                    .relative()
                    .w_full()
                    .rounded(px(28.0))
                    .bg(if theme::is_dark() {
                        rgb(theme::new_session_fill())
                    } else {
                        rgb(theme::page())
                    })
                    .when(theme::is_dark(), |card| {
                        card.shadow(vec![
                            BoxShadow::new(px(0.0), px(24.0), hsla(0.0, 0.0, 0.0, 0.30))
                                .blur_radius(px(64.0)),
                            BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 0.0, 0.35))
                                .blur_radius(px(2.0)),
                            // The glass edge: one white line inside the top lip.
                            BoxShadow::new(px(0.0), px(1.0), hsla(0.0, 0.0, 1.0, 0.05))
                                .blur_radius(px(1.0))
                                .inset(),
                        ])
                    })
                    .when(!theme::is_dark(), |card| card.shadow_sm())
                    .pt(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .children(self.attachment_row(cx))
                    .child(
                        div()
                            .debug_selector(|| "composer-editor".to_string())
                            .id("composer-editor")
                            .mr(px(theme::COMPOSER_INPUT_MR))
                            .pl(px(theme::COMPOSER_INPUT_PAD_L - theme::FIELD_INTERIOR_PAD))
                            .pr(px(theme::COMPOSER_INPUT_PAD_R - theme::FIELD_INTERIOR_PAD))
                            .pt(px(0.0))
                            .min_h(px(theme::COMPOSER_INPUT_MIN_H))
                            .text_size(px(theme::body_size_at(
                                self.state.draft().global.general.content_font_size,
                            )))
                            .max_h(px(theme::COMPOSER_INPUT_MAX_H))
                            .overflow_y_scroll()
                            .child(
                                Textarea::new(&self.composer)
                                    .appearance(false)
                                    .token(|context, _window, _cx| {
                                        super::reference_chip::chip(context)
                                    })
                                    .on_token_click(cx.listener(|this, event, window, cx| {
                                        this.open_reference_chip(event, window, cx);
                                    }))
                                    .on_paste({
                                        let shell = cx.entity().downgrade();
                                        move |item, window, cx| {
                                            shell
                                                .update(cx, |this, cx| {
                                                    this.paste_clipboard(item, window, cx)
                                                })
                                                .unwrap_or(false)
                                        }
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(|| "composer-row".to_string())
                            .px(px(8.0))
                            .pt(px(2.0))
                            .pb(px(6.0))
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(chip_gap))
                            .child(
                                div()
                                    .debug_selector(|| "composer-row-tools".to_string())
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .min_w_0()
                                    .gap(px(chip_gap))
                                    .child(self.add_button(
                                        lang.tr("input.commands"),
                                        super::command_menu::toggle_action,
                                        cx,
                                    ))
                                    // The reference's plan slot sits beside the
                                    // mode chips, and only while the mode is on.
                                    .child(self.permission_chip(
                                        permission,
                                        permission_rows,
                                        lang,
                                        cx,
                                    ))
                                    .when_some(self.plan_chip(lang, cx), |row, chip| {
                                        row.child(chip)
                                    })
                                    .when_some(
                                        self.persona_complete_chip(lang, cx),
                                        |row, chip| row.child(chip),
                                    ),
                            )
                            .child(
                                div()
                                    .debug_selector(|| "composer-row-trailing".to_string())
                                    .ml_auto()
                                    .flex_none()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(chip_gap))
                                    .child(self.model_chip(
                                        ModelChipData {
                                            label: model_label(&label, lang),
                                            effort: effort.clone(),
                                            effort_level: effort,
                                            current,
                                            groups,
                                            streaming,
                                        },
                                        lang,
                                        cx,
                                    ))
                                    .child(self.send_button(streaming, sendable, busy, lang, cx)),
                            ),
                    )
                    .when_some(self.composer_overlay(cx), |card, menu| card.child(menu));
                let card = hairline_all(card).border_color(if theme::is_dark() {
                    rgba(0xFFFFFF1A)
                } else {
                    rgb(theme::border_soft())
                });
                let inset = if theme::is_dark() || hero { 2.0 } else { 1.0 };
                // macOS dark draws a fine system-blue focus edge around the
                // raised card; light keeps the measured accent-to-cyan ring.
                let halo = div()
                    .absolute()
                    .top(px(-inset))
                    .left(px(-inset))
                    .right(px(-inset))
                    .bottom(px(-inset))
                    .rounded(px(30.0));
                let halo = if theme::is_dark() {
                    halo.bg(rgba(0x6BA6FF40))
                } else {
                    halo.bg(linear_gradient(
                        135.0,
                        linear_color_stop(rgba((theme::accent() << 8) | 0xFF), 0.0),
                        linear_color_stop(rgba((0x22D3EE << 8) | 0xFF), 1.0),
                    ))
                };
                div()
                    .debug_selector(|| "composer-frame".to_string())
                    .relative()
                    .w_full()
                    .child(halo)
                    .child(card)
                    .into_any_element()
            })
    }

    /// The reference's `.add`: a fully round 28x28 `+` on the specific
    /// selector fill, its 14px glyph in label-primary, hovering to the
    /// interactive fill, tooltipped with the same measured label after 500ms.
    fn add_button(
        &self,
        label: impl Into<SharedString>,
        action: fn(&mut Shell, &mut Window, &mut Context<Shell>),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tooltip = label.into();
        div()
            .debug_selector(|| "composer-add".to_string())
            .id("composer-add")
            .w(px(28.0))
            .h(px(28.0))
            .flex_none()
            .rounded_full()
            .bg(rgb(theme::new_session_fill()))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::hover())))
            .tooltip_show_delay(std::time::Duration::from_millis(500))
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .child(icon(IconName::Plus, 14.0, theme::text()))
            .on_click(cx.listener(move |this, _event, window, cx| {
                action(this, window, cx);
            }))
    }

    /// The complete-persona badge.
    fn persona_complete_chip(
        &self,
        lang: crate::i18n::Lang,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.state.persona_complete {
            return None;
        }
        let label: SharedString = lang.tr("input.personaComplete").into();
        let hint: SharedString = lang.tr("input.personaCompleteHint").into();
        Some(
            div()
                .debug_selector(|| String::from("composer-persona-complete"))
                .id("composer-persona-complete")
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(8.0))
                .flex()
                .items_center()
                .gap(px(4.0))
                .bg(rgb(theme::soft(theme::warn())))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme::soft(theme::warn()))))
                .tooltip_show_delay(std::time::Duration::from_millis(500))
                .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
                .child(icon(IconName::Info, 14.0, theme::warn()))
                .child(txt(label, 13.0, theme::warn()))
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.restore_execution_contract(cx);
                }))
                .into_any_element(),
        )
    }

    /// Turn the complete-persona mode on or off for the persona in force.
    pub(crate) fn set_persona_complete(&mut self, on: bool, cx: &mut Context<Self>) {
        let eff = self.state.effective();
        if eff.llm_system_prompt().trim().is_empty() {
            let notice =
                crate::i18n::tr(self.state.lang, "settings.personaNeedsPrompt").to_string();
            self.state.notice(notice);
            cx.notify();
            return;
        }
        if eff.preset_system_prompt.is_some() && !eff.preset_id.is_empty() {
            let id = eff.preset_id.clone();
            let mut preset = self.state.settings.global.preset(&id).unwrap_or_default();
            if preset.system_prompt.is_some() {
                preset.complete = on;
                self.state.settings.global.presets.insert(id, preset);
            } else {
                self.state.settings.workspace.agent.complete = on;
            }
        } else {
            self.state.settings.workspace.agent.complete = on;
        }
        if let Err(error) = self.state.settings.save() {
            log::warn!("the complete-persona setting was not saved: {error}");
        }
        self.rebake_after_permission(cx);
        let notice = crate::i18n::tr(
            self.state.lang,
            if on {
                "settings.personaCompleteOn"
            } else {
                "settings.personaCompleteOff"
            },
        )
        .to_string();
        self.state.notice(notice);
        cx.notify();
    }
    /// The composer badge's reversal: the same switch, turned off.
    pub(crate) fn restore_execution_contract(&mut self, cx: &mut Context<Self>) {
        // The badge's click is the same operation as the Agent loop toggle: turn
        // the mode off for whoever owns the persona (workspace or preset).
        self.set_persona_complete(false, cx);
    }
    /// The reference's model trigger and the menu it opens.
    fn model_chip(
        &self,
        data: ModelChipData,
        lang: crate::i18n::Lang,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ModelChipData {
            label,
            effort,
            effort_level,
            current,
            groups,
            streaming,
        } = data;
        let shell = cx.entity();
        let mut chip = trigger_chrome(
            Button::new("composer-model")
                .ghost()
                .flex()
                .items_center()
                .cursor_pointer()
                .bg(rgb(theme::page()))
                .border_1()
                .border_color(rgb(theme::border_soft())),
            MODEL_CHIP_CAP,
        )
        .child(chip_label(label, FontWeight::NORMAL));
        if let Some(effort) = effort {
            // \`.triggerEffort\` is label-caption, ellipsised, and gives up its
            // space before the label does (\`flex-shrink:1000\`).
            chip = chip.child(
                div()
                    .min_w_0()
                    .flex_shrink(1000.0)
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(13.0))
                    .line_height(px(20.0))
                    .text_color(rgb(theme::caption()))
                    .child(effort),
            );
        }
        let chip = chip.child(if streaming {
            div()
                .debug_selector(|| "composer-model-busy".to_string())
                .child(spinner())
                .into_any_element()
        } else {
            icon(IconName::ChevronDown, CHIP_CHEVRON, theme::caption())
                .debug_selector(|| "composer-model-chevron".to_string())
                .into_any_element()
        });
        div()
            .debug_selector(|| "composer-model".to_string())
            .child(
                chip.dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, window, cx| {
                    // The kit's builder is \`Fn\`, so every capture is cloned into
                    // the submenu's own closure.
                    let groups = groups.clone();
                    let current = current.clone();
                    let shell = shell.clone();
                    // The Effort submenu is a second closure inside an `Fn`
                    // builder, so it needs its own copies of both captures.
                    let effort_shell = shell.clone();
                    let effort_row = effort_level.clone();
                    menu.submenu(
                        lang.tr("composer.menuModel"),
                        window,
                        cx,
                        move |submenu, _window, _cx| {
                            // The measured \`.menu\` box: \`min-width:min(240px,
                            // 100vw - 32px)\`, \`max-width:min(420px, 100vw - 32px)\`.
                            let submenu = submenu.min_w(px(240.0)).max_w(px(420.0));
                            if groups.is_empty() {
                                let text = lang.tr("composer.noModels");
                                return submenu.item(PopupMenuItem::element(
                                    move |_window, _cx| {
                                        // \`.empty\` is 12px/18px in label-tertiary
                                        // over an 8px pad.
                                        txt(text.clone(), 12.0, theme::faint())
                                            .px(px(8.0))
                                            .py(px(8.0))
                                            .into_any_element()
                                    },
                                ));
                            }
                            let mut submenu = submenu;
                            for (provider, models) in groups.iter() {
                                let heading = provider.clone();
                                submenu =
                                    submenu.item(PopupMenuItem::element(move |_window, _cx| {
                                        txt(heading.clone(), 11.0, theme::faint())
                                            .px(px(8.0))
                                            .py(px(6.0))
                                            .into_any_element()
                                    }));
                                for (model, active) in
                                    model_choices(provider, models, current.as_ref())
                                {
                                    let pick = shell.clone();
                                    let name = model.clone();
                                    let label = model.clone();
                                    let owner = provider.clone();
                                    submenu =
                                        submenu.item(
                                            PopupMenuItem::element(move |_window, _cx| {
                                                menu_row(label.clone(), active, false)
                                            })
                                            .on_click(move |_, _window, cx| {
                                                pick.update(cx, |this, cx| {
                                                    this.state.select_model_from(&owner, &name);
                                                    cx.notify();
                                                });
                                            }),
                                        );
                                }
                            }
                            submenu
                        },
                    )
                    .submenu(
                        effort_row_label(lang, effort_level.as_deref()),
                        window,
                        cx,
                        move |submenu, _window, _cx| {
                            let mut submenu = submenu.min_w(px(200.0));
                            for level in EFFORT_LEVELS {
                                let pick = effort_shell.clone();
                                let active = effort_row.as_deref() == level;
                                let label = effort_level_label(lang, level);
                                submenu = submenu.item(
                                    PopupMenuItem::element(move |_window, _cx| {
                                        menu_row(label.clone(), active, false)
                                    })
                                    .on_click(
                                        move |_, _window, cx| {
                                            pick.update(cx, |this, cx| {
                                                this.state.set_reasoning_effort(level);
                                                cx.notify();
                                            });
                                        },
                                    ),
                                );
                            }
                            submenu
                        },
                    )
                    .min_w(px(240.0))
                }),
            )
    }

    /// The reference's permission trigger: the same select chrome plus the
    /// `.chevron` in `label-caption` that opens the mode menu.
    pub(crate) fn agent_preset_chip(
        &self,
        lang: crate::i18n::Lang,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let explicit = self.state.active_session_preset();
        let resolved = self
            .state
            .active_id
            .as_deref()
            .map(|id| self.state.effective_in(id))
            .unwrap_or_else(|| self.state.effective());
        let effective = resolved.preset_id;
        let presets_disabled = resolved.presets_disabled;
        // A session that recorded a preset the sandbox guard now refuses must
        // say so at the chip, not only when the next send is rejected.
        let refused_effective =
            !effective.trim().is_empty() && self.state.preset_sandbox_widens(&effective);
        let label = preset_chip_label(lang, &effective, presets_disabled, refused_effective);
        let listed: Vec<(String, bool)> = self
            .state
            .settings
            .global
            .preset_ids()
            .into_iter()
            .map(|name| {
                let widens = self.state.preset_sandbox_widens(&name);
                (name, widens)
            })
            .collect();
        let refused_label = lang.tr("settings.presetSandboxWidensAction").to_string();
        let session = self.state.active_id.clone().unwrap_or_default();
        let shell = cx.entity();
        let chip = trigger_chrome(
            Button::new("hero-preset")
                .ghost()
                .flex()
                .items_center()
                .cursor_pointer()
                .bg(rgb(theme::page()))
                .border_1()
                .border_color(rgb(theme::border())),
            CHIP_CAP,
        )
        .child(icon(IconName::BrainCircuit, 14.0, theme::accent()))
        .child(chip_label(label, FontWeight::MEDIUM))
        .child(
            icon(IconName::ChevronDown, CHIP_CHEVRON, theme::caption())
                .debug_selector(|| "agent-preset-chevron".to_string()),
        );
        div()
            .debug_selector(|| "agent-preset".to_string())
            .child(
                chip.dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                    let mut menu = menu.min_w(px(220.0)).max_w(px(320.0));
                    let pick_default = shell.clone();
                    let session_default = session.clone();
                    let current = explicit.clone();
                    if presets_disabled {
                        let off = lang.tr("input.presetsOff");
                        menu = menu.item(
                            PopupMenuItem::element(move |_window, _cx| {
                                menu_row(off.clone(), false, true)
                            })
                            .disabled(true),
                        );
                    }
                    let default_label = lang.tr("input.defaultPreset");
                    let default_active = current.is_none();
                    menu = menu.item(
                        PopupMenuItem::element(move |_window, _cx| {
                            menu_row(default_label.clone(), default_active, presets_disabled)
                        })
                        .disabled(presets_disabled)
                        .on_click(move |_, _window, cx| {
                            pick_default.update(cx, |this, cx| {
                                this.state.select_session_preset(&session_default, "");
                                cx.notify();
                            });
                        }),
                    );
                    for (name, widens) in listed.iter() {
                        let pick = shell.clone();
                        let sid = session.clone();
                        let picked = name.clone();
                        let chosen = explicit.as_deref() == Some(name.as_str());
                        if presets_disabled {
                            let label = name.clone();
                            menu = menu.item(
                                PopupMenuItem::element(move |_window, _cx| {
                                    menu_row(label.clone(), chosen, true)
                                })
                                .disabled(true),
                            );
                        } else if *widens {
                            let label = format!("{name} · {refused_label}");
                            menu = menu.item(
                                PopupMenuItem::element(move |_window, _cx| {
                                    menu_row(label.clone(), chosen, true)
                                })
                                .disabled(true),
                            );
                        } else {
                            let label = name.clone();
                            menu = menu.item(
                                PopupMenuItem::element(move |_window, _cx| {
                                    menu_row(label.clone(), chosen, false)
                                })
                                .on_click(
                                    move |_, _window, cx| {
                                        pick.update(cx, |this, cx| {
                                            this.state.select_session_preset(&sid, &picked);
                                            cx.notify();
                                        });
                                    },
                                ),
                            );
                        }
                    }
                    menu
                }),
            )
    }

    /// The permission trigger and the three-row menu it opens.
    fn permission_chip(
        &self,
        permission: crate::settings::resolve::PermissionResolution,
        choices: Vec<super::permission::ModeChoice>,
        lang: crate::i18n::Lang,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let shell = cx.entity();
        // The text is computed once, outside the menu builder: the kit's
        // builder is `Fn`, so every capture is cloned into it anyway.
        let text = permission_chip_text(lang, &permission);
        let effective = permission.effective.clone();
        let persona_on = self.state.effective().persona_complete;
        let persona_ready = !self.state.effective().llm_system_prompt().trim().is_empty();
        let persona_label = lang.tr("input.completePersona").to_string();
        let chip = trigger_chrome(
            Button::new("composer-permission")
                .ghost()
                .flex()
                .items_center()
                .cursor_pointer(),
            CHIP_CAP,
        )
        .child(
            chip_label(text, FontWeight::MEDIUM)
                .debug_selector(move || format!("permission-chip-{effective}")),
        )
        .child(
            icon(IconName::ChevronDown, CHIP_CHEVRON, theme::caption())
                .debug_selector(|| "composer-permission-chevron".to_string()),
        );
        div()
            .debug_selector(|| "composer-permission".to_string())
            .child(
                chip.dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                    let mut menu = menu.min_w(px(330.0));
                    for choice in choices.clone() {
                        let item = PopupMenuItem::new(choice.text).checked(choice.checked);
                        if !choice.enabled {
                            menu = menu.item(item.disabled(true));
                            continue;
                        }
                        let pick = shell.clone();
                        let value = choice.mode.value();
                        menu = menu.item(item.on_click(move |_, _window, cx| {
                            pick.update(cx, |this, cx| this.request_permission(value, cx));
                        }));
                    }
                    let label = persona_label.clone();
                    let desc = if persona_ready {
                        lang.tr("input.completePersonaDesc").to_string()
                    } else {
                        lang.tr("input.completePersonaNeedsPrompt").to_string()
                    };
                    let pick = shell.clone();
                    // A full-width rule first: the persona is a different kind of
                    // choice from the sandbox mode, and the menu must say so.
                    menu = menu.item(
                        PopupMenuItem::element(|_window, _cx| {
                            div()
                                .h(px(9.0))
                                .flex()
                                .items_center()
                                .child(div().h(px(1.0)).w_full().bg(rgb(theme::border_soft())))
                        })
                        .disabled(true),
                    );
                    menu = menu.item(
                        PopupMenuItem::element(move |_window, _cx| {
                            div()
                                .debug_selector(|| "menu-persona-complete".to_string())
                                .h(px(40.0))
                                .px(px(8.0))
                                .rounded(px(8.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(10.0))
                                .when(persona_ready, |row| {
                                    row.hover(|style| style.bg(rgb(theme::hover())))
                                })
                                .when(!persona_ready, |row| row.opacity(0.45))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .flex_1()
                                        .min_w_0()
                                        .gap(px(1.0))
                                        .child(
                                            txt(
                                                label.clone(),
                                                12.5,
                                                if persona_on {
                                                    theme::accent()
                                                } else {
                                                    theme::text()
                                                },
                                            )
                                            .font_weight(FontWeight::MEDIUM),
                                        )
                                        .child(txt(desc.clone(), 10.5, theme::faint()).truncate()),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .w(px(34.0))
                                        .h(px(20.0))
                                        .p(px(2.0))
                                        .rounded_full()
                                        .bg(rgb(if persona_on {
                                            theme::accent()
                                        } else {
                                            theme::border_strong()
                                        }))
                                        .flex()
                                        .items_center()
                                        .when(persona_on, |track| track.justify_end())
                                        .child(
                                            div()
                                                .w(px(16.0))
                                                .h(px(16.0))
                                                .rounded_full()
                                                .bg(rgb(theme::page())),
                                        ),
                                )
                        })
                        .on_click(move |_, _window, cx| {
                            pick.update(cx, |this, cx| {
                                this.set_persona_complete(!persona_on, cx);
                            });
                        }),
                    );
                    menu
                }),
            )
    }

    /// The reference's draft-attachment rail: one 64px tile per image, under
    /// the card's own 2px top pad and a 10px side inset, pulled 6px into the
    /// editor's gap.
    fn attachment_row(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.state.attachments.is_empty() {
            return None;
        }
        let tiles = self
            .state
            .attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| {
                let group = SharedString::from(format!("attachment-tile-{index}"));
                let remove = div()
                    .debug_selector(move || format!("attachment-remove-{index}"))
                    .id(SharedString::from(format!("attachment-remove-{index}")))
                    .absolute()
                    .top(px(ATTACHMENT_REMOVE_INSET))
                    .right(px(ATTACHMENT_REMOVE_INSET))
                    .w(px(ATTACHMENT_REMOVE))
                    .h(px(ATTACHMENT_REMOVE))
                    .rounded_full()
                    .bg(rgb(theme::text()))
                    .opacity(0.0)
                    .group_hover(group.clone(), |style| style.opacity(1.0))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(IconName::X, 12.0, theme::page()))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.remove_attachment(index);
                        cx.notify();
                    }));
                let tile = div()
                    .debug_selector(move || format!("attachment-{index}"))
                    .id(SharedString::from(format!("attachment-{index}")))
                    .group(group)
                    .relative()
                    .flex_none()
                    .w(px(ATTACHMENT_TILE))
                    .h(px(ATTACHMENT_TILE))
                    .rounded(px(theme::RADIUS_XL))
                    .overflow_hidden()
                    .bg(rgb(theme::hover()))
                    .child(tile_image(attachment))
                    .child(remove);
                hairline_all(tile).border_color(rgb(theme::border_soft()))
            })
            .collect::<Vec<_>>();
        Some(
            div()
                .debug_selector(|| "attachments".to_string())
                .id("attachments")
                .flex()
                .flex_row()
                .items_center()
                .gap(px(ATTACHMENT_GAP))
                .pl(px(ATTACHMENT_PAD))
                .pr(px(ATTACHMENT_PAD))
                .pt(px(ATTACHMENT_TOP))
                .mb(px(ATTACHMENT_PULL))
                .overflow_x_scroll()
                .children(tiles),
        )
    }
    /// The caret of the primary group. Its first row is the round control's
    /// own stop - the turn on screen - and its second row is the session stop:
    /// everything the session still runs, the agents a settled turn left behind
    /// included.
    fn stop_menu(
        &self,
        streaming: bool,
        lang: crate::i18n::Lang,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let shell = cx.entity();
        let on_accent = if theme::is_dark() {
            theme::page()
        } else {
            ON_ACCENT
        };
        let turn: SharedString = lang.tr("input.stop").into();
        let session: SharedString = lang.tr("commands.stopSession").into();
        // The caret paints no fill: a text-sized quad cannot follow the pill's
        // 17px right cap (its corner radius clamps at half the box) and a fixed
        // overlay washes out on one of the two themes, leaving a ghost corner.
        // The hover only lifts the glyph, which is ghostless in every theme.
        let caret_group: SharedString = "composer-stop-caret".into();
        let caret = Button::new("composer-stop-menu")
            // A transparent foreground keeps the kit's rectangular focus line
            // off the pill's curve; the glyph below carries its own colour.
            .custom(ButtonCustomVariant::new(cx).foreground(rgba(0x00000000).into()))
            .w(px(20.0))
            .h(px(34.0))
            .p(px(0.0))
            .rounded_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .child(
                icon(IconName::ChevronDown, 12.0, on_accent)
                    .opacity(0.7)
                    .group_hover(caret_group.clone(), |style| style.opacity(1.0)),
            );
        div()
            .debug_selector(|| "composer-stop-menu".to_string())
            .group(caret_group)
            .w(px(20.0))
            .h(px(34.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(
                caret.dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                    let mut menu = menu.min_w(px(200.0));
                    if streaming {
                        let pick = shell.clone();
                        let label = turn.clone();
                        menu = menu.item(
                            PopupMenuItem::element(move |_window, _cx| {
                                div()
                                    .debug_selector(|| "menu-stop-turn".to_string())
                                    .child(menu_row(label.clone(), false, false))
                            })
                            .on_click(move |_, _window, cx| {
                                pick.update(cx, |this, cx| this.stop_active(cx));
                            }),
                        );
                    }
                    let pick = shell.clone();
                    let label = session.clone();
                    menu.item(
                        PopupMenuItem::element(move |_window, _cx| {
                            div()
                                .debug_selector(|| "menu-stop-session".to_string())
                                .child(menu_row(label.clone(), false, false))
                        })
                        .on_click(move |_, _window, cx| {
                            pick.update(cx, |this, cx| this.stop_session_active(cx));
                        }),
                    )
                }),
            )
    }

    /// The reference's `.primary`, a group while the session has work to stop:
    /// the 34x34 round control keeps its own job (stop the turn on screen, else
    /// send) and a caret beside it opens the menu that names the session stop.
    /// The fill sits on the group so both halves share one pill, lifted the
    /// measured 2px and dimmed to 40% when there is nothing to send or stop.
    fn send_button(
        &self,
        streaming: bool,
        can_send: bool,
        busy: bool,
        lang: crate::i18n::Lang,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let stops = primary_stops(streaming, can_send);
        let enabled = stops || can_send;
        let label: SharedString = lang
            .tr(if stops { "input.stop" } else { "input.send" })
            .into();
        // The dark accent is a soft pastel blue, so its glyph is the page's
        // graphite rather than white; light keeps the white-on-blue mark.
        let on_accent = if theme::is_dark() {
            theme::page()
        } else {
            ON_ACCENT
        };
        let glyph = if stops {
            div()
                .debug_selector(|| "composer-stop-mark".to_string())
                .w(px(10.0))
                .h(px(10.0))
                .rounded(px(3.0))
                .bg(rgb(on_accent))
        } else {
            icon(IconName::ArrowUp, 16.0, on_accent)
        };
        let control = div()
            .debug_selector(|| "composer-send".to_string())
            .id("composer-send")
            .w(px(34.0))
            .h(px(34.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .when(!enabled, |s| s.opacity(0.4))
            .cursor_pointer()
            .tooltip_show_delay(std::time::Duration::from_millis(500))
            .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
            .child(glyph)
            .on_click(cx.listener(move |this, _event, window, cx| {
                if stops {
                    this.stop_active(cx);
                } else {
                    this.send(window, cx);
                }
            }));
        let mut group = div()
            .debug_selector(|| "composer-primary".to_string())
            .h(px(34.0))
            .flex_none()
            .rounded_full()
            .flex()
            .items_center()
            .relative()
            .top(px(-2.0))
            .bg(if theme::is_dark() {
                linear_gradient(
                    135.0,
                    linear_color_stop(rgba((theme::accent() << 8) | 0xFF), 0.0),
                    linear_color_stop(rgba(0x8AB9FF), 1.0),
                )
            } else {
                linear_gradient(
                    135.0,
                    linear_color_stop(rgba((theme::accent() << 8) | 0xFF), 0.0),
                    linear_color_stop(rgba((0x7C5CFC << 8) | 0xFF), 1.0),
                )
            })
            .when(!enabled && !busy, |s| s.opacity(0.4))
            .child(control);
        if busy {
            group = group.child(
                div()
                    .w(px(1.0))
                    .h(px(14.0))
                    .flex_none()
                    .bg(rgba((on_accent << 8) | 0x47)),
            );
            group = group.child(self.stop_menu(streaming, lang, cx));
        }
        group
    }
}

/// One attachment's 64px picture, or its file name when the payload did not
/// decode as an image.
fn tile_image(attachment: &crate::state::Attachment) -> AnyElement {
    let Some(preview) = attachment.preview.clone() else {
        return div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .px(px(6.0))
            .child(txt(
                attachment.name.clone(),
                theme::CHIP_SIZE,
                theme::muted(),
            ))
            .into_any_element();
    };
    img(Arc::new(gpui_kit::Image::from_bytes(
        gpui_kit::ImageFormat::Png,
        preview.to_vec(),
    )))
    .w_full()
    .h_full()
    .object_fit(ObjectFit::Cover)
    .into_any_element()
}
