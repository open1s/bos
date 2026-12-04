//! The inspector column: the design's third card.
//!
//! The adjusted workspace concept leads the column with the run the reader is
//! watching: its verdict, the plan's progress, the files the turn patched, the
//! phases it spent time on, and the model it resolved. Every field is already a
//! fact this client holds - the open projection and the host's status - so this
//! module paints state the app gathered rather than keeping a store of its own.
//!
//! It is a plain data structure in and rows out, so the layout can be checked
//! without a terminal: lines() answers exactly the rows a frame of a given
//! width and height would paint.

use super::app::{cells, truncate};
use super::skin::Tone;

/// The narrowest frame that carries the inspector.
///
/// Below it the design drops the column rather than squeezing three panes onto
/// a terminal too narrow to read them.
pub(crate) const MIN_FRAME: usize = 128;

/// The inspector's outer width on a frame frame cells wide, or None when
/// the frame is too narrow to carry one.
///
/// The design's column is a little over a fifth of its canvas; the bound keeps
/// it wide enough for the agent-mode line it carries at the top.
pub(crate) fn width(frame: usize) -> Option<usize> {
    (frame >= MIN_FRAME).then(|| (frame * 23 / 100).clamp(26, 38))
}

/// One row of runs: a piece of text and the ink it is painted in.
pub(crate) type Row = Vec<(String, Tone)>;

/// One step of the plan the model last wrote.
pub(crate) struct Step {
    /// Where the step stands.
    pub(crate) state: StepState,
}

/// Where one plan step stands: the agent's own three-state vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepState {
    /// Not started yet.
    Pending,
    /// The step the model is working on now.
    Active,
    /// Finished.
    Done,
}

/// One phase the turn spent time on.
pub(crate) struct Phase {
    /// The phase's name.
    pub(crate) name: String,
    /// How long it took, already formatted.
    pub(crate) span: String,
    /// Whether the phase finished or is the one running now.
    pub(crate) state: PhaseState,
}

/// The Activity row's mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PhaseState {
    /// Finished.
    Done,
    /// Running now.
    Active,
    /// Not reached yet.
    Pending,
}

/// The run the panel leads with.
pub(crate) struct Task {
    /// Completed, Running, Failed, Interrupted or Idle.
    pub(crate) state: String,
    /// The ink that state earns.
    pub(crate) tone: Tone,
    /// The observed span, already formatted.
    pub(crate) elapsed: String,
    /// The files the turn patched: path, added rows, removed rows.
    pub(crate) files: Vec<(String, usize, usize)>,
    /// What the turn spent its time on, oldest first.
    pub(crate) phases: Vec<Phase>,
}

/// The model and totals the run resolved.
pub(crate) struct Runtime {
    /// The model the session names, or the machine default's name.
    pub(crate) model: String,
    /// The agent preset the session runs.
    pub(crate) preset: String,
    /// The permission mode the session's turns run under.
    pub(crate) permission: String,
    /// Billed tokens summed from the turns that reported a figure.
    pub(crate) tokens: Option<String>,
    /// Share of the prompt the provider served from its cache.
    pub(crate) cache_hit: Option<String>,
    /// Prompt tokens sent uncached.
    pub(crate) input: Option<String>,
    /// Prompt tokens served from the cache.
    pub(crate) cache_read: Option<String>,
    /// Completion tokens billed.
    pub(crate) output: Option<String>,
    /// The last turn's wall-clock duration.
    pub(crate) duration: String,
}

/// Everything the inspector paints, gathered by the app.
pub(crate) struct Board {
    /// The plan the model is working through, in the model's own order.
    pub(crate) plan: Vec<Step>,
    /// The open session's last turn, when it has one.
    pub(crate) task: Option<Task>,
    /// The model and totals the run resolved.
    pub(crate) runtime: Runtime,
}

/// The rows the inspector paints on a column width cells wide and rows
/// tall.
///
/// Exactly rows rows come back - a short board is padded with blanks - because
/// the frame composes columns row by row and a ragged column would shift the
/// speaker on the row above it.
pub(crate) fn lines(board: &Board, width: usize, rows: usize) -> Vec<Row> {
    let width = width.max(8);
    let mut painted: Vec<Row> = Vec::new();

    // The panel's title, then the run it describes.
    painted.push(pad(vec![(" Run Context".to_string(), Tone::Cyan)], width));
    painted.push(rule(width));
    painted.push(pad(vec![(" Task Status".to_string(), Tone::Strong)], width));
    // With no execution the plan itself is the state: a step in flight means
    // the work is running, an all-finished plan means it completed, and an
    // empty plan means nothing is under way.
    let planned = if board
        .plan
        .iter()
        .any(|step| step.state == StepState::Active)
    {
        Some(("Running", Tone::Accent))
    } else if !board.plan.is_empty() && board.plan.iter().all(|step| step.state == StepState::Done)
    {
        Some(("Completed", Tone::Ok))
    } else {
        None
    };
    let (state, tone, elapsed) = match &board.task {
        Some(task) => (task.state.as_str(), task.tone, task.elapsed.as_str()),
        None => match planned {
            Some((word, tone)) => (word, tone, "-"),
            None => ("Idle", Tone::Muted, "-"),
        },
    };
    painted.push(pad(
        vec![(" ●".to_string(), tone), (format!(" {state}"), tone)],
        width,
    ));

    // The plan's progress: finished steps against the ones the model wrote.
    // With no plan the verdict is the progress: a completed run is 100%, a
    // failed or idle one is 0%, a running one is drawn empty until it lands.
    let (done, total) = if board.plan.is_empty() {
        (usize::from(state == "Completed"), 1)
    } else {
        (
            board
                .plan
                .iter()
                .filter(|step| step.state == StepState::Done)
                .count(),
            board.plan.len(),
        )
    };
    painted.push(progress(done, total, width));
    // The span the run took, under the bar it earned. One figure, not two:
    // the inspector's Duration row already carries the same span, and a row
    // that printed it twice read as a fraction that was never one.
    painted.push(pad(vec![(format!(" {elapsed}"), Tone::Muted)], width));
    painted.push(blank());

    // The files the turn patched, each with its own added and removed counts.
    painted.push(rule(width));
    painted.push(pad(
        vec![
            (" Changed Files".to_string(), Tone::Cyan),
            (
                format!(
                    " ({})",
                    board.task.as_ref().map_or(0, |task| task.files.len())
                ),
                Tone::Muted,
            ),
        ],
        width,
    ));
    match board.task.as_ref().filter(|task| !task.files.is_empty()) {
        Some(task) => {
            for (path, added, removed) in &task.files {
                painted.push(file_row(path, *added, *removed, width));
            }
        }
        None => painted.push(pad(
            vec![(" No files changed".to_string(), Tone::Muted)],
            width,
        )),
    }
    painted.push(blank());

    // What the turn spent its time on.
    painted.push(rule(width));
    painted.push(pad(vec![(" Activity".to_string(), Tone::Cyan)], width));
    match board.task.as_ref().filter(|task| !task.phases.is_empty()) {
        Some(task) => {
            for (index, phase) in task.phases.iter().enumerate() {
                painted.push(phase_row(phase, width));
                // The design threads a line between the phase marks. A
                // terminal has no inter-row air, so the line takes a row of
                // its own when the panel is tall enough to afford it.
                if index + 1 < task.phases.len() && rows >= 30 {
                    painted.push(pad(vec![(" │".to_string(), Tone::Border)], width));
                }
            }
        }
        None => painted.push(pad(
            vec![(" No activity yet".to_string(), Tone::Muted)],
            width,
        )),
    }
    painted.push(blank());

    // The model and totals the last run resolved.
    painted.push(rule(width));
    painted.push(pad(vec![(" Runtime Info".to_string(), Tone::Cyan)], width));
    painted.push(field("Model", &board.runtime.model, width));
    painted.push(field("Preset", &board.runtime.preset, width));
    painted.push(field("Permission", &board.runtime.permission, width));
    if let Some(tokens) = &board.runtime.tokens {
        painted.push(field("Tokens", tokens, width));
    }
    if let Some(hit) = &board.runtime.cache_hit {
        painted.push(field("Cache hit", hit, width));
    }
    if let Some(input) = &board.runtime.input {
        painted.push(field("Input", input, width));
    }
    if let Some(cache) = &board.runtime.cache_read {
        painted.push(field("Cache read", cache, width));
    }
    if let Some(output) = &board.runtime.output {
        painted.push(field("Output", output, width));
    }
    painted.push(field("Duration", &board.runtime.duration, width));

    painted.resize(rows, Vec::new());
    painted.truncate(rows);
    painted
}

/// A section rule, painted in the card's own border ink.
fn rule(width: usize) -> Row {
    pad(vec![("─".repeat(width), Tone::Border)], width)
}

/// A blank row, painted to the column's width so the rule keeps its place.
fn blank() -> Row {
    Vec::new()
}

/// One labelled runtime fact, with the label in the muted ink and the value in
/// the body ink, aligned the way the design sets its definition list.
fn field(label: &str, value: &str, width: usize) -> Row {
    let label_width = 12.min(width.saturating_sub(1));
    let value_width = width.saturating_sub(label_width + 1);
    let mut row: Row = Vec::new();
    let label = format!(" {}", truncate(label, label_width.saturating_sub(2)));
    row.push((pad_to(&label, label_width), Tone::Muted));
    row.push((truncate(value, value_width), Tone::Body));
    pad(row, width)
}

/// One changed file: the plus the design leads with, the path, and the two
/// line counts held against the right edge.
fn file_row(path: &str, added: usize, removed: usize, width: usize) -> Row {
    let stats = format!(" +{added} -{removed}");
    let stats_width = cells(&stats);
    let path_width = width.saturating_sub(2 + stats_width);
    let path = truncate(path, path_width);
    let row: Row = vec![
        (" +".to_string(), Tone::Add),
        (path.clone(), Tone::Body),
        (
            " ".repeat(path_width.saturating_sub(cells(&path))),
            Tone::Body,
        ),
        (format!(" +{added}"), Tone::Add),
        (format!(" -{removed}"), Tone::Remove),
    ];
    pad(row, width)
}

/// One Activity row: the phase's mark, its name and the time it took.
fn phase_row(phase: &Phase, width: usize) -> Row {
    let (glyph, tone) = match phase.state {
        PhaseState::Done => ("✔", Tone::Ok),
        PhaseState::Active => ("●", Tone::Accent),
        PhaseState::Pending => ("○", Tone::Muted),
    };
    let span_width = cells(&phase.span);
    let name_width = width.saturating_sub(span_width + 5);
    let name = truncate(&phase.name, name_width);
    let row: Row = vec![
        (" ".to_string(), Tone::Body),
        (glyph.to_string(), tone),
        (format!(" {name}"), Tone::Body),
        (
            " ".repeat(name_width.saturating_sub(cells(&name))),
            Tone::Body,
        ),
        (format!(" {} ", phase.span), Tone::Muted),
    ];
    pad(row, width)
}

/// A progress bar: the finished share in the accent, the rest in the border
/// ink, and the percentage against the right edge as the design draws it.
fn progress(done: usize, total: usize, width: usize) -> Row {
    let percent = done * 100 / total.max(1);
    let label = format!("{percent:>4}%");
    let bar_width = width.saturating_sub(cells(&label) + 1).max(4);
    let filled = (bar_width * done / total.max(1)).min(bar_width);
    let row: Row = vec![
        (" ".to_string(), Tone::Body),
        ("━".repeat(filled), Tone::Accent),
        ("─".repeat(bar_width - filled), Tone::Border),
        (label, Tone::Body),
    ];
    pad(row, width)
}

/// text filled to width cells, in the given tone.
fn pad(mut row: Row, width: usize) -> Row {
    let used: usize = row.iter().map(|(text, _)| cells(text)).sum();
    if used < width {
        row.push((" ".repeat(width - used), Tone::Body));
    }
    row
}

/// text filled to exactly width cells with spaces.
fn pad_to(text: &str, width: usize) -> String {
    let text = truncate(text, width);
    let mut padded = text;
    let used = cells(&padded);
    if used < width {
        padded.push_str(&" ".repeat(width - used));
    }
    padded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board() -> Board {
        Board {
            plan: vec![
                Step {
                    state: StepState::Done,
                },
                Step {
                    state: StepState::Done,
                },
                Step {
                    state: StepState::Done,
                },
            ],
            task: Some(Task {
                state: "Completed".to_string(),
                tone: Tone::Ok,
                elapsed: "42.8s".to_string(),
                files: vec![
                    ("crates/tui/src/app.rs".to_string(), 45, 12),
                    ("crates/tui/src/ui/mod.rs".to_string(), 31, 8),
                ],
                phases: vec![
                    Phase {
                        name: "Planning".to_string(),
                        span: "2.4s".to_string(),
                        state: PhaseState::Done,
                    },
                    Phase {
                        name: "Tool Calls".to_string(),
                        span: "28.7s".to_string(),
                        state: PhaseState::Done,
                    },
                ],
            }),
            runtime: Runtime {
                model: "deepseek-v4.1-flash".to_string(),
                preset: "default".to_string(),
                permission: "workspace-write".to_string(),
                tokens: Some("7.2K".to_string()),
                cache_hit: Some("6%".to_string()),
                input: Some("6.8K".to_string()),
                cache_read: Some("0.4K".to_string()),
                output: Some("0.2K".to_string()),
                duration: "42.8s".to_string(),
            },
        }
    }

    fn text(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|runs| {
                runs.iter()
                    .map(|(text, _)| text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn the_column_appears_only_when_the_frame_has_room() {
        assert!(width(MIN_FRAME - 1).is_none());
        assert!(width(MIN_FRAME).is_some());
        assert!(width(170).unwrap() >= 26);
    }

    #[test]
    fn the_run_context_names_the_state_progress_files_activity_and_runtime() {
        let painted = text(&lines(&board(), 34, 24));
        assert!(painted.iter().any(|row| row.contains("Run Context")));
        assert!(painted.iter().any(|row| row.contains("Task Status")));
        assert!(painted.iter().any(|row| row.contains("Completed")));
        assert!(painted.iter().any(|row| row.contains("100%")));
        // The span is painted once, not as a fraction of itself.
        assert!(painted.iter().any(|row| row.contains("42.8s")));
        assert!(
            !painted.iter().any(|row| row.contains("42.8s / 42.8s")),
            "the elapsed row is one figure: {painted:#?}"
        );
        assert!(painted.iter().any(|row| row.contains("Changed Files (2)")));
        assert!(
            painted
                .iter()
                .any(|row| row.contains("crates/tui/src/app.rs"))
        );
        assert!(painted.iter().any(|row| row.contains("Activity")));
        assert!(painted.iter().any(|row| row.contains("Runtime Info")));
        assert!(
            painted
                .iter()
                .any(|row| row.contains("deepseek-v4.1-flash"))
        );
        assert!(painted.iter().any(|row| row.contains("Preset")));
        assert!(
            painted
                .iter()
                .any(|row| row.contains("Permission") && row.contains("workspace-write"))
        );
    }

    #[test]
    fn runtime_info_names_the_usage_breakdown() {
        let mut board = board();
        board.plan.clear();
        board.task = None;
        let painted = text(&lines(&board, 34, 40));
        for label in ["Tokens", "Cache hit", "Input", "Cache read", "Output"] {
            assert!(
                painted.iter().any(|row| row.contains(label)),
                "the runtime section shows {label}: {painted:#?}"
            );
        }
        assert!(
            painted
                .iter()
                .any(|row| row.contains("Permission") && row.contains("workspace-write")),
            "the permission label keeps a gap before its value: {painted:#?}"
        );
    }

    #[test]
    fn an_idle_session_still_draws_every_section() {
        let mut board = board();
        board.plan.clear();
        board.task = None;
        let painted = text(&lines(&board, 34, 24));
        assert!(painted.iter().any(|row| row.contains("Idle")));
        assert!(painted.iter().any(|row| row.contains("0%")));
        assert!(painted.iter().any(|row| row.contains("No files changed")));
    }

    #[test]
    fn a_plan_without_an_execution_is_its_own_state_and_progress() {
        let mut board = board();
        board.task = None;
        board.plan = vec![
            Step {
                state: StepState::Done,
            },
            Step {
                state: StepState::Done,
            },
            Step {
                state: StepState::Done,
            },
            Step {
                state: StepState::Done,
            },
            Step {
                state: StepState::Active,
            },
        ];
        let painted = text(&lines(&board, 34, 24));
        assert!(painted.iter().any(|row| row.contains("Running")));
        assert!(painted.iter().any(|row| row.contains("80%")));
    }

    #[test]
    fn every_row_stays_inside_the_column() {
        for width in [20usize, 26, 34, 38] {
            for rows in [6usize, 14, 24, 48] {
                let painted = lines(&board(), width, rows);
                assert_eq!(painted.len(), rows);
                for row in &painted {
                    let used: usize = row.iter().map(|(text, _)| cells(text)).sum();
                    assert!(used <= width, "row over {width} cells: {row:?}");
                }
            }
        }
    }

    #[test]
    fn a_short_frame_still_paints_exactly_its_rows() {
        let painted = lines(&board(), 34, 8);
        assert_eq!(painted.len(), 8);
        assert!(text(&painted).iter().any(|row| row.contains("Run Context")));
    }
}
