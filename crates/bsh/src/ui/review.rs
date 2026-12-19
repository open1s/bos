//! The Review tab: exact changes, structural nodes and deterministic findings.

use gpui_kit::base::Disableable;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::*;

use super::shell::Shell;
use super::{DivExt, IconName, icon, txt};
use crate::i18n::{tr, tr_args};
use crate::review::domain::{
    CaptureMode, Change, ChangeKind, ChangeSet, Decision, FileDiff, ReviewSnapshot, ReviewStatus,
    RiskLevel, Severity,
};
use crate::theme;

/// The width a diff needs before the change list starts giving its own width
/// back. A diff is a row of gutter, mark and code, so it is the column that has
/// to stay legible; the list can shorten its paths instead.
const REVIEW_DIFF_MIN: f32 = 360.0;
/// The pane's own horizontal chrome around the two columns: 18 a side plus the
/// 12 between them.
const REVIEW_PANE_CHROME: f32 = 48.0;
/// The narrowest the change list goes before the diff takes the squeeze.
const REVIEW_LIST_MIN: f32 = 210.0;
/// A plain change row's exact height at the default content size, which the
/// tests use as their anchor: a 15px path line, a 13px chip line, their 2px
/// gap, the row's own 7px top pad and 7px of slack.
#[cfg(test)]
pub(crate) const REVIEW_ROW_H: f32 = 44.0;
/// The path line height in a change row at the default content size.
const REVIEW_ROW_PATH_LINE: f32 = 15.0;
/// A chip line height in a change row at the default content size.
const REVIEW_ROW_CHIP_LINE: f32 = 13.0;
/// The row's top pad.
const REVIEW_ROW_PAD_TOP: f32 = 7.0;
/// The gap between a row's lines.
const REVIEW_ROW_GAP: f32 = 2.0;
/// The spare height under a plain row's content at the default size.
const REVIEW_ROW_SLACK: f32 = 7.0;
/// The spare height under a renamed row's content at the default size.
const REVIEW_ROW_RENAMED_SLACK: f32 = 4.0;
/// Rows this close to the viewport are built too.
const REVIEW_OVERDRAW: f32 = 320.0;
/// What the first frame assumes the list can show, before it is measured.
const REVIEW_FIRST_VIEWPORT: f32 = 600.0;

/// A change row's height at a content size delta: exact by construction,
/// which is what lets the list place a row it does not build.
fn review_row_height(change: &Change, delta: f32) -> f32 {
    review_row_height_for(matches!(change.kind, ChangeKind::Renamed { .. }), delta)
}

/// The height of a change row whose lines are base sizes plus `delta`.
fn review_row_height_for(renamed: bool, delta: f32) -> f32 {
    let path_line = REVIEW_ROW_PATH_LINE + delta;
    let chip_line = REVIEW_ROW_CHIP_LINE + delta;
    let head = REVIEW_ROW_PAD_TOP + path_line + REVIEW_ROW_GAP + chip_line;
    if renamed {
        head + REVIEW_ROW_GAP + chip_line + REVIEW_ROW_RENAMED_SLACK
    } else {
        head + REVIEW_ROW_SLACK
    }
}

/// The rows the list builds, and the exact height of the rows on either side.
fn review_band(heights: &[f32], view_top: f32, view_h: f32) -> (usize, usize, f32, f32) {
    let band_top = view_top - REVIEW_OVERDRAW;
    let band_bottom = view_top + view_h + REVIEW_OVERDRAW;
    let mut top = 0.0f32;
    let mut first: Option<usize> = None;
    let mut end = 0usize;
    for (position, height) in heights.iter().enumerate() {
        if first.is_none() && top + height > band_top {
            first = Some(position);
        }
        if first.is_some() && top < band_bottom {
            end = position + 1;
        }
        top += height;
    }
    let first = first.unwrap_or(heights.len());
    let end = end.max(first);
    (
        first,
        end,
        heights[..first].iter().sum(),
        heights[end..].iter().sum(),
    )
}

/// A row kept at its exact height without building its contents.
fn review_spacer(height: f32) -> AnyElement {
    div()
        .flex_none()
        .flex_shrink_0()
        .w_full()
        .h(px(height.max(0.0)))
        .into_any_element()
}

// How many change rows the last frame actually built, for the performance test.
#[cfg(test)]
thread_local! {
    static REVIEW_ROWS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The change rows built so far on this thread.
#[cfg(test)]
pub(crate) fn review_rows_built() -> usize {
    REVIEW_ROWS_BUILT.with(|built| built.get())
}

/// The Review tab's cache key.
#[derive(Clone, PartialEq, Eq)]
struct ReviewKey {
    session: String,
    requested: Option<String>,
    epoch: u64,
}

/// The latest snapshot, kept until the session or review epoch changes.
#[derive(Default)]
pub(crate) struct ReviewCache {
    key: Option<ReviewKey>,
    snapshot: Option<std::rc::Rc<ReviewSnapshot>>,
}

impl Shell {
    /// The active session's newest review, read on a cache miss only.
    pub(crate) fn review_view(&self) -> Option<std::rc::Rc<ReviewSnapshot>> {
        let session = self.state.active_id.clone()?;
        let key = ReviewKey {
            session: session.clone(),
            requested: self.review_requested.clone(),
            epoch: self.state.review_epoch,
        };
        let stale = {
            let cache = self.review_cache.borrow();
            cache.key.as_ref() != Some(&key)
        };
        if stale {
            let snapshot = match self.review_requested.as_deref() {
                Some(change_set) => self.state.review_snapshot_for(change_set),
                None => self.state.review_snapshot(&session),
            };
            let mut cache = self.review_cache.borrow_mut();
            cache.snapshot = snapshot.map(std::rc::Rc::new);
            cache.key = Some(key);
        }
        self.review_cache.borrow().snapshot.clone()
    }

    /// Render the Review tab.
    pub(crate) fn render_review(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.state.lang;
        let Some(snapshot) = self.review_view() else {
            return self.review_empty(
                if self.state.active_id.is_some() {
                    "review.empty.title"
                } else {
                    "review.noSession"
                },
                if self.state.active_id.is_some() {
                    Some("review.empty.hint")
                } else {
                    None
                },
                cx,
            );
        };
        let changeset = &snapshot.changeset;
        let review = &snapshot.review;
        let selected_index = self
            .review_selected
            .as_ref()
            .and_then(|id| changeset.changes.iter().position(|change| &change.id == id));
        let selected = selected_index.map(|index| changeset.changes[index].id.clone());
        let diff = selected.as_ref().and_then(|id| {
            let guard = self.review_diff.borrow();
            guard
                .as_ref()
                .filter(|(cached, _)| cached == id)
                .map(|(_, diff)| std::rc::Rc::clone(diff))
        });
        let counts = tr_args(
            lang,
            "review.counts",
            &[
                ("files", changeset.changes.len().to_string()),
                ("changes", changeset.revision_count().to_string()),
            ],
        );
        let stale = review.status == ReviewStatus::Stale;
        let delta = theme::delta_at(self.state.draft().global.general.content_font_size);

        let actions = div()
            .debug_selector(|| "review-actions".to_string())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                Button::new("review-open-audit")
                    .ghost()
                    .h(px(30.0 + delta))
                    .px(px(12.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(theme::border()))
                    .child(txt(
                        tr(lang, "review.openAudit"),
                        11.5 + delta,
                        theme::text(),
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.tab = crate::state::Tab::Audit;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("review-request-changes")
                    .ghost()
                    .h(px(30.0 + delta))
                    .px(px(12.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(theme::border()))
                    .disabled(stale)
                    .child(txt(
                        tr(lang, "review.requestChanges"),
                        11.5 + delta,
                        theme::text(),
                    ))
                    .on_click(cx.listener({
                        let change_set = changeset.id.clone();
                        move |this, _, _, cx| {
                            this.decide_review(&change_set, Decision::RequestChanges, cx);
                        }
                    })),
            )
            .child(
                Button::new("review-approve")
                    .h(px(30.0 + delta))
                    .px(px(12.0))
                    .rounded(px(8.0))
                    .bg(rgb(theme::accent()))
                    .disabled(stale)
                    .child(txt(
                        tr(lang, "review.approve"),
                        11.5 + delta,
                        theme::accent_ink(),
                    ))
                    .on_click(cx.listener({
                        let change_set = changeset.id.clone();
                        move |this, _, _, cx| {
                            this.decide_review(&change_set, Decision::Approve, cx);
                        }
                    })),
            );

        let header = div()
            .flex()
            .flex_row()
            // A narrowed pane drops the decision buttons under the title rather
            // than letting them paint past the right edge.
            .flex_wrap()
            .items_start()
            .justify_between()
            .gap(px(16.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(txt(tr(lang, "review.changes"), 16.0 + delta, theme::text()))
                    .child(txt(counts, 11.5 + delta, theme::faint()))
                    .when_some(scope_line(changeset, lang), |column, scope| {
                        column.child(txt(scope, 10.5 + delta, theme::faint()))
                    })
                    .child(
                        div()
                            .flex()
                            // The chips and the digest wrap before they run off
                            // the pane; the digest is the last thing to give.
                            .flex_wrap()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(status_chip(lang, review.status, delta))
                            .child(risk_chip(lang, review.risk.level, delta))
                            .child(capture_chip(lang, changeset.capture, delta))
                            .when(stale, |row| {
                                row.child(status_chip(lang, ReviewStatus::Stale, delta))
                            })
                            .child(txt(
                                format!(
                                    "{} {}",
                                    tr(lang, "review.digest"),
                                    short_digest(changeset.digest.as_deref())
                                ),
                                10.5 + delta,
                                theme::faint(),
                            )),
                    ),
            )
            .child(actions);

        let changes_w = if self.conversation_w > px(0.0) {
            let pane = self.conversation_w.as_f32();
            (pane - REVIEW_DIFF_MIN - REVIEW_PANE_CHROME).clamp(REVIEW_LIST_MIN, 330.0)
        } else {
            330.0
        };
        let heights: Vec<f32> = changeset
            .changes
            .iter()
            .map(|change| review_row_height(change, delta))
            .collect();
        let view_h = f32::from(self.review_scroll.bounds().size.height);
        let view_h = if view_h > 0.0 {
            view_h
        } else {
            REVIEW_FIRST_VIEWPORT
        };
        let view_top = -f32::from(self.review_scroll.offset().y);
        let (first, end, leading, trailing) = review_band(&heights, view_top, view_h);
        let mut changes = div()
            .debug_selector(|| "review-change-list".to_string())
            .id("review-change-list")
            .w(px(changes_w))
            .min_w_0()
            .flex_none()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .track_scroll(&self.review_scroll)
            .border_r_1()
            .border_color(rgb(theme::border_soft()))
            .pr(px(10.0));
        if leading > 0.0 {
            changes = changes.child(review_spacer(leading));
        }
        for (row_index, change) in changeset
            .changes
            .iter()
            .enumerate()
            .skip(first)
            .take(end - first)
        {
            #[cfg(test)]
            REVIEW_ROWS_BUILT.with(|built| built.set(built.get() + 1));
            let active = selected_index == Some(row_index);
            let snapshot_for_row = std::rc::Rc::clone(&snapshot);
            let mut tools: Vec<&str> = Vec::new();
            for revision in &change.revisions {
                if let Some(tool) = &revision.tool
                    && !tools.contains(&tool.name.as_str())
                {
                    tools.push(tool.name.as_str());
                }
            }
            let tool_label = tools.first().map(|tool| {
                if tools.len() > 1 {
                    format!("{tool} +{}", tools.len() - 1)
                } else {
                    (*tool).to_string()
                }
            });
            changes = changes.child(
                div()
                    .id(format!("review-change-{}", change.id))
                    // The row index is the test address: the change id is
                    // opaque, and windowing means only some rows exist.
                    .debug_selector(move || format!("review-change-row-{row_index}"))
                    .flex_none()
                    .h(px(review_row_height(change, delta)))
                    .flex()
                    .flex_col()
                    .gap(px(REVIEW_ROW_GAP))
                    .px(px(8.0))
                    .pt(px(REVIEW_ROW_PAD_TOP))
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .when(active, |row| row.bg(rgb(theme::selected_row())))
                    .hover(|row| row.bg(rgb(theme::hover())))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let Some(change) = snapshot_for_row.changeset.changes.get(row_index) else {
                            return;
                        };
                        let diff = std::rc::Rc::new(this.state.review_diff(change));
                        this.review_selected = Some(change.id.clone());
                        *this.review_diff.borrow_mut() = Some((change.id.clone(), diff));
                        cx.notify();
                    }))
                    .child(
                        txt(
                            change.path.workspace_relative.clone(),
                            11.5 + delta,
                            theme::text(),
                        )
                        .line_height(px(REVIEW_ROW_PATH_LINE + delta))
                        .whitespace_nowrap()
                        .text_ellipsis(),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .child(
                                txt(
                                    change_kind(lang, &change.kind),
                                    10.0 + delta,
                                    theme::faint(),
                                )
                                .line_height(px(REVIEW_ROW_CHIP_LINE + delta)),
                            )
                            .when_some(tool_label, |row, tool| {
                                row.child(
                                    txt(tool, 10.0 + delta, theme::faint())
                                        .line_height(px(REVIEW_ROW_CHIP_LINE + delta))
                                        .min_w_0()
                                        .text_ellipsis(),
                                )
                            })
                            .child(
                                txt(
                                    format!("{} rev", change.revisions.len()),
                                    10.0 + delta,
                                    theme::faint(),
                                )
                                .line_height(px(REVIEW_ROW_CHIP_LINE + delta)),
                            ),
                    )
                    .when(matches!(&change.kind, ChangeKind::Renamed { .. }), |row| {
                        let from = match &change.kind {
                            ChangeKind::Renamed { from } => from.workspace_relative.clone(),
                            _ => String::new(),
                        };
                        row.child(
                            txt(
                                format!("{from} → {}", change.path.workspace_relative),
                                10.0 + delta,
                                theme::faint(),
                            )
                            .line_height(px(REVIEW_ROW_CHIP_LINE + delta)),
                        )
                    }),
            );
        }
        if trailing > 0.0 {
            changes = changes.child(review_spacer(trailing));
        }

        let findings = findings_section(&snapshot, lang, delta, cx);
        let detail = self.review_detail(&snapshot, selected_index, diff.as_deref(), lang, cx);
        let body = div()
            .flex()
            .flex_row()
            .gap(px(12.0))
            .flex_1()
            .min_h_0()
            .child(changes)
            .child(
                div()
                    .debug_selector(|| "review-detail".to_string())
                    .id("review-detail")
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .overflow_y_scroll()
                    .child(verifications_section(&snapshot, lang, delta))
                    .child(findings)
                    .child(detail),
            );

        div()
            .debug_selector(|| "review".to_string())
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .h_full()
            .p(px(18.0))
            .gap(px(14.0))
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn decide_review(&mut self, change_set: &str, decision: Decision, cx: &mut Context<Self>) {
        let lang = self.state.lang;
        match self
            .state
            .decide_review(change_set, decision, String::new())
        {
            Ok(_) => {
                self.review_cache.borrow_mut().key = None;
                cx.notify();
            }
            Err(error) => {
                let text = tr_args(lang, "review.decisionFailed", &[("error", error)]);
                self.state.notice(text);
                cx.notify();
            }
        }
    }

    fn review_detail(
        &self,
        snapshot: &std::rc::Rc<ReviewSnapshot>,
        selected: Option<usize>,
        diff: Option<&FileDiff>,
        lang: crate::i18n::Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let delta = theme::delta_at(self.state.draft().global.general.content_font_size);
        let Some(diff) = diff else {
            return div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .py(px(40.0))
                .child(txt(
                    tr(lang, "review.selectHint"),
                    12.0 + delta,
                    theme::faint(),
                ))
                .into_any_element();
        };
        let show_open = selected.is_some() && !diff.binary && !diff.lines.is_empty();
        let snapshot_for_diff = std::rc::Rc::clone(snapshot);
        let mut detail = div().flex().flex_col().gap(px(8.0));
        detail = detail.child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(txt(diff.path.clone(), 13.0 + delta, theme::text()))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(txt(
                            tr_args(
                                lang,
                                "review.diffStats",
                                &[
                                    ("added", diff.added.to_string()),
                                    ("removed", diff.removed.to_string()),
                                ],
                            ),
                            10.5 + delta,
                            theme::faint(),
                        ))
                        .when(diff.binary, |row| {
                            row.child(txt(tr(lang, "review.binary"), 10.5 + delta, theme::warn()))
                        })
                        .when(show_open, |row| {
                            row.child(
                                div()
                                    .debug_selector(|| "review-open-diff".to_string())
                                    .id("review-open-diff")
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(theme::border()))
                                    .cursor_pointer()
                                    .hover(|button| button.bg(rgb(theme::hover())))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let Some(change) = selected.and_then(|index| {
                                            snapshot_for_diff.changeset.changes.get(index)
                                        }) else {
                                            return;
                                        };
                                        match this.state.review_patch(change) {
                                            Some(patch) => this.open_diff_text(
                                                &change.path.workspace_relative,
                                                &patch,
                                                cx,
                                            ),
                                            None => {
                                                this.state
                                                    .notice(tr(lang, "review.diffUnavailable"));
                                                cx.notify();
                                            }
                                        }
                                    }))
                                    .child(txt(
                                        tr(lang, "review.openDiff"),
                                        10.0 + delta,
                                        theme::text(),
                                    )),
                            )
                        }),
                ),
        );
        if let Some(note) = &diff.note {
            detail = detail.child(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .bg(rgb(theme::hover()))
                    .child(txt(note.clone(), 11.0 + delta, theme::muted())),
            );
        }
        if !diff.structural.is_empty() {
            let parents: std::collections::HashMap<&str, &str> = diff
                .structural
                .iter()
                .filter_map(|node| {
                    node.parent
                        .as_deref()
                        .map(|parent| (node.id.as_str(), parent))
                })
                .collect();
            let mut structure = div().flex().flex_col().gap(px(3.0));
            structure = structure.child(txt(
                tr(lang, "review.structure"),
                12.0 + delta,
                theme::muted(),
            ));
            for node in diff.structural.iter().take(200) {
                let mut depth = 0usize;
                let mut cursor = node.parent.as_deref();
                while let Some(parent) = cursor {
                    depth += 1;
                    if depth >= 4 {
                        break;
                    }
                    cursor = parents.get(parent).copied();
                }
                let color = match node.change.as_str() {
                    "added" => theme::success(),
                    "removed" => theme::error(),
                    "modified" => theme::warn(),
                    _ => theme::text(),
                };
                structure = structure.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .pl(px(8.0 + 8.0 * depth as f32))
                        .pr(px(8.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .bg(rgb(theme::page()))
                        .child(
                            txt(node.kind.clone(), 10.0 + delta, theme::faint())
                                .font_family(theme::code_font()),
                        )
                        .child(
                            txt(node.qualified_name.clone(), 11.5 + delta, color)
                                .font_family(theme::code_font()),
                        )
                        .child(txt(node.change.clone(), 10.0 + delta, theme::faint())),
                );
            }
            detail = detail.child(structure);
        } else if !diff.binary {
            detail = detail.child(txt(
                tr(lang, "review.noStructure"),
                10.5 + delta,
                theme::faint(),
            ));
        }
        if !diff.lines.is_empty() {
            let mut lines = div()
                .id("review-diff-lines")
                .flex()
                .flex_col()
                .rounded(px(8.0))
                .border_1()
                .border_color(rgb(theme::border_soft()))
                .overflow_hidden();
            for line in diff.lines.iter().take(1_200) {
                let color = match line.mark.as_str() {
                    "+" => theme::success(),
                    "-" => theme::error(),
                    _ => theme::muted(),
                };
                let number = line
                    .new_line
                    .or(line.old_line)
                    .map(|number| number.to_string())
                    .unwrap_or_default();
                lines = lines.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .px(px(8.0))
                        .py(px(1.0))
                        .bg(rgb(if line.mark == " " {
                            theme::page()
                        } else {
                            theme::hover()
                        }))
                        .child(
                            txt(number, 10.0 + delta, theme::faint())
                                .font_family(theme::code_font()),
                        )
                        .child(
                            txt(line.mark.clone(), 10.0 + delta, color)
                                .font_family(theme::code_font()),
                        )
                        .child(
                            txt(line.text.clone(), 11.0 + delta, color)
                                .font_family(theme::code_font())
                                .whitespace_nowrap(),
                        ),
                );
            }
            if diff.lines.len() > 1_200 {
                lines = lines.child(div().px(px(8.0)).py(px(4.0)).child(txt(
                    tr_args(
                        lang,
                        "review.moreLines",
                        &[("count", (diff.lines.len() - 1_200).to_string())],
                    ),
                    10.5 + delta,
                    theme::faint(),
                )));
            }
            detail = detail.child(lines);
        }
        detail.into_any_element()
    }

    fn review_empty(
        &self,
        title: &'static str,
        hint: Option<&'static str>,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let delta = theme::delta_at(self.state.draft().global.general.content_font_size);
        let mut body = div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .h_full()
            .gap(px(8.0))
            .child(icon(IconName::GitCompareArrows, 28.0, theme::faint()))
            .child(txt(tr(lang, title), 14.0 + delta, theme::text()));
        if let Some(hint) = hint {
            body = body.child(txt(tr(lang, hint), 11.5 + delta, theme::faint()));
        }
        body.into_any_element()
    }
}

fn verifications_section(
    snapshot: &ReviewSnapshot,
    lang: crate::i18n::Lang,
    delta: f32,
) -> AnyElement {
    let count = snapshot.review.verifications.len();
    let title = if count == 0 {
        tr(lang, "review.verificationsTitle")
    } else {
        tr_args(
            lang,
            "review.verifications",
            &[("count", count.to_string())],
        )
    };
    let mut section = div()
        .debug_selector(|| "review-verifications".to_string())
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(txt(title, 12.0 + delta, theme::muted()));
    if count == 0 {
        return section
            .child(txt(
                tr(lang, "review.noVerifications"),
                11.0 + delta,
                theme::faint(),
            ))
            .into_any_element();
    }
    for verification in snapshot.review.verifications.iter().take(20) {
        let status = verification.status.to_ascii_lowercase();
        let color =
            if status.contains("pass") || status.contains("ok") || status.contains("success") {
                theme::success()
            } else if status.contains("fail") || status.contains("error") {
                theme::error()
            } else {
                theme::warn()
            };
        let mut row = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .px(px(9.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .bg(rgb(theme::page()))
            .border_1()
            .border_color(rgb(theme::border_soft()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(txt(verification.kind.clone(), 10.0 + delta, theme::faint()))
                    .child(txt(verification.status.clone(), 10.0 + delta, color))
                    .when_some(verification.exit_code, |line, code| {
                        line.child(txt(
                            tr_args(
                                lang,
                                "review.verification.exit",
                                &[("code", code.to_string())],
                            ),
                            10.0 + delta,
                            theme::faint(),
                        ))
                    }),
            )
            .child(txt(
                verification.summary.clone(),
                10.5 + delta,
                theme::muted(),
            ));
        if let Some(command) = &verification.command {
            row = row.child(
                txt(command.clone(), 10.0 + delta, theme::faint())
                    .font_family(theme::code_font())
                    .whitespace_nowrap()
                    .text_ellipsis(),
            );
        }
        section = section.child(row);
    }
    section.into_any_element()
}

fn findings_section(
    snapshot: &std::rc::Rc<ReviewSnapshot>,
    lang: crate::i18n::Lang,
    delta: f32,
    cx: &mut Context<Shell>,
) -> AnyElement {
    let mut section = div()
        .debug_selector(|| "review-findings".to_string())
        .flex()
        .flex_col()
        .gap(px(4.0));
    section = section.child(txt(
        tr(lang, "review.findings"),
        12.0 + delta,
        theme::muted(),
    ));
    if snapshot.review.findings.is_empty() {
        section = section.child(txt(
            tr(lang, "review.noFindings"),
            11.0 + delta,
            theme::faint(),
        ));
        return section.into_any_element();
    }
    for (index, finding) in snapshot.review.findings.iter().enumerate() {
        let color = severity_color(finding.severity);
        let target = finding.change_id.as_ref().and_then(|id| {
            snapshot
                .changeset
                .changes
                .iter()
                .position(|change| &change.id == id)
        });
        let row = div()
            .id(format!("review-finding-{index}"))
            .debug_selector(|| "review-finding-row".to_string())
            .flex()
            .flex_col()
            .gap(px(2.0))
            .px(px(9.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .bg(rgb(theme::page()))
            .border_1()
            .border_color(rgb(theme::border_soft()))
            .when(target.is_some(), |row| {
                let snapshot = std::rc::Rc::clone(snapshot);
                row.cursor_pointer()
                    .hover(|row| row.bg(rgb(theme::hover())))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let Some(change) =
                            target.and_then(|index| snapshot.changeset.changes.get(index))
                        else {
                            return;
                        };
                        let diff = std::rc::Rc::new(this.state.review_diff(change));
                        this.review_selected = Some(change.id.clone());
                        *this.review_diff.borrow_mut() = Some((change.id.clone(), diff));
                        cx.notify();
                    }))
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(txt(
                        severity_label(lang, finding.severity),
                        9.5 + delta,
                        color,
                    ))
                    .child(txt(finding.title.clone(), 11.5 + delta, theme::text())),
            )
            .child(txt(finding.detail.clone(), 10.5 + delta, theme::muted()));
        let row = if finding.evidence.is_empty() {
            row
        } else {
            row.child(div().flex().flex_row().flex_wrap().gap(px(6.0)).children(
                finding.evidence.iter().take(4).map(|evidence| {
                    txt(evidence.label.clone(), 9.5 + delta, theme::faint())
                        .font_family(theme::code_font())
                }),
            ))
        };
        section = section.child(row);
    }
    section.into_any_element()
}

fn status_chip(lang: crate::i18n::Lang, status: ReviewStatus, delta: f32) -> Div {
    let color = match status {
        ReviewStatus::Approved => theme::success(),
        ReviewStatus::Stale | ReviewStatus::Rejected => theme::error(),
        ReviewStatus::ChangesRequested => theme::warn(),
        _ => theme::accent(),
    };
    chip(tr(lang, status_key(status)), color, delta)
}

fn risk_chip(lang: crate::i18n::Lang, risk: RiskLevel, delta: f32) -> Div {
    let color = match risk {
        RiskLevel::Low => theme::success(),
        RiskLevel::Medium => theme::warn(),
        RiskLevel::High | RiskLevel::Critical => theme::error(),
    };
    chip(
        tr(
            lang,
            match risk {
                RiskLevel::Low => "review.risk.low",
                RiskLevel::Medium => "review.risk.medium",
                RiskLevel::High => "review.risk.high",
                RiskLevel::Critical => "review.risk.critical",
            },
        ),
        color,
        delta,
    )
}

fn capture_chip(lang: crate::i18n::Lang, capture: CaptureMode, delta: f32) -> Div {
    chip(
        tr(
            lang,
            match capture {
                CaptureMode::Exact => "review.capture.exact",
                CaptureMode::Observed => "review.capture.observed",
                CaptureMode::Mixed => "review.capture.mixed",
                CaptureMode::Legacy => "review.capture.legacy",
            },
        ),
        theme::faint(),
        delta,
    )
}

fn chip(label: String, color: u32, delta: f32) -> Div {
    div()
        .px(px(8.0))
        .py(px(3.0 + delta * 0.5))
        .rounded(px(999.0))
        .bg(rgb(theme::hover()))
        .child(txt(label, 10.0 + delta, color))
}

fn status_key(status: ReviewStatus) -> &'static str {
    match status {
        ReviewStatus::Draft => "review.status.draft",
        ReviewStatus::InReview => "review.status.inReview",
        ReviewStatus::ChangesRequested => "review.status.changesRequested",
        ReviewStatus::Approved => "review.status.approved",
        ReviewStatus::Rejected => "review.status.rejected",
        ReviewStatus::Stale => "review.status.stale",
    }
}

fn severity_label(lang: crate::i18n::Lang, severity: Severity) -> String {
    tr(
        lang,
        match severity {
            Severity::Info => "review.severity.info",
            Severity::Low => "review.severity.low",
            Severity::Medium => "review.severity.medium",
            Severity::High => "review.severity.high",
            Severity::Critical => "review.severity.critical",
        },
    )
}

fn severity_color(severity: Severity) -> u32 {
    match severity {
        Severity::Info | Severity::Low => theme::faint(),
        Severity::Medium => theme::warn(),
        Severity::High | Severity::Critical => theme::error(),
    }
}

fn change_kind(lang: crate::i18n::Lang, kind: &crate::review::domain::ChangeKind) -> String {
    tr(
        lang,
        match kind {
            crate::review::domain::ChangeKind::Created => "review.change.created",
            crate::review::domain::ChangeKind::Modified => "review.change.modified",
            crate::review::domain::ChangeKind::Deleted => "review.change.deleted",
            crate::review::domain::ChangeKind::Renamed { .. } => "review.change.renamed",
            crate::review::domain::ChangeKind::ModeChanged { .. } => "review.change.mode",
            crate::review::domain::ChangeKind::Unchanged => "review.change.unchanged",
        },
    )
}

fn scope_line(changeset: &ChangeSet, lang: crate::i18n::Lang) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(turn) = changeset.turn.as_deref() {
        parts.push(tr_args(lang, "review.turn", &[("id", short_id(turn))]));
    }
    if let Some(task) = changeset.task.as_deref() {
        parts.push(tr_args(lang, "review.task", &[("id", short_id(task))]));
    }
    if let Some(attempt) = changeset.attempt.as_deref() {
        parts.push(tr_args(
            lang,
            "review.attempt",
            &[("id", short_id(attempt))],
        ));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

fn short_digest(digest: Option<&str>) -> String {
    let Some(digest) = digest else {
        return "-".to_string();
    };
    digest.chars().take(19).collect()
}

#[cfg(test)]
mod tests {
    use super::{REVIEW_ROW_H, review_band, review_row_height_for};

    /// The list's rows are exact heights, so the built band and the two spacers
    /// must reproduce the whole list's height.
    #[test]
    fn the_change_list_band_spans_the_whole_list() {
        let heights = vec![review_row_height_for(false, 0.0); 100];
        for (view_top, view_h, first, end) in [
            (0.0f32, 300.0f32, 0usize, 15usize),
            (2_000.0, 300.0, 38, 60),
            (4_000.0, 300.0, 83, 100),
        ] {
            let (got_first, got_end, leading, trailing) = review_band(&heights, view_top, view_h);
            assert_eq!(
                (got_first, got_end),
                (first, end),
                "the band for a view at {view_top}"
            );
            assert_eq!(leading, first as f32 * REVIEW_ROW_H);
            assert_eq!(trailing, (100 - end) as f32 * REVIEW_ROW_H);
            let built = (got_end - got_first) as f32 * REVIEW_ROW_H;
            assert_eq!(
                leading + built + trailing,
                4_400.0,
                "the spacers keep the whole list's height"
            );
        }
        // A view past the end keeps the list's height in one leading spacer.
        assert_eq!(
            review_band(&heights, 10_000.0, 300.0),
            (100, 100, 4_400.0, 0.0)
        );
        // A view above the top builds nothing and leaves one trailing spacer.
        assert_eq!(
            review_band(&heights, -10_000.0, 300.0),
            (0, 0, 0.0, 4_400.0)
        );
        assert_eq!(review_band(&[], 0.0, 300.0), (0, 0, 0.0, 0.0));
        assert_eq!(review_row_height_for(false, 0.0), REVIEW_ROW_H);
    }

    #[test]
    fn change_rows_grow_with_the_content_font_delta() {
        let plain = review_row_height_for(false, 0.0);
        let renamed = review_row_height_for(true, 0.0);
        assert_eq!(plain, 44.0);
        assert_eq!(renamed, 56.0);
        assert_eq!(review_row_height_for(false, 4.0), plain + 8.0);
        assert_eq!(review_row_height_for(true, 4.0), renamed + 12.0);
        assert_eq!(review_row_height_for(false, -4.0), plain - 8.0);
        assert_eq!(review_row_height_for(true, -4.0), renamed - 12.0);
    }
}
