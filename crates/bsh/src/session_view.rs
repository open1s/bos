//! Session derivations shared by the window and the terminal's Host.

use crate::i18n::Lang;
use crate::model::{ChatMessage, MessageTiming, Session};

/// What an event's row says it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    User,
    Assistant,
    Tool,
    /// Context the harness puts in front of a turn: the goal the agent is
    /// working to, which bsh stores per session.
    Context,
    /// A turn that failed. The reference marks a failed row and paints its rail
    /// red; bsh records the failure on the message, so it is a real line.
    Error,
    /// A call that started while another call was still running. The reference
    /// nests those under their parent as SUBTOOL. The nesting is derived from
    /// the recorded times rather than stored, so no schema carries a parent.
    Subtool,
    /// A compaction: the turn an older span was condensed into a checkpoint.
    Compaction,
}

/// One line of the log.
#[derive(Clone)]
pub(crate) struct Event {
    pub(crate) kind: Kind,
    /// The turn the event belongs to, 1-based, as the reference numbers it.
    pub(crate) turn: usize,
    /// The primary line: a tool's heading, or the text's first line.
    pub(crate) title: String,
    /// The outcome line: what the call returned.
    pub(crate) outcome: String,
    /// What a tool was given, and what it gave back, for the Raw tab.
    pub(crate) raw: String,
    /// Where the line came from: a tool row names the tool.
    pub(crate) source: String,
    /// How long the record took, when a clock measured it.
    ///
    /// A tool carries its own milliseconds; a message carries the turn it
    /// opened (the user row its wait for the first output, the assistant row
    /// its settled span). `None` is a record written before timing existed,
    /// which the view reports as unavailable rather than as a zero.
    pub(crate) ms: Option<u64>,
    /// True while the row is still producing data: a call whose result has
    /// not landed yet, or the model's own row while no call is in flight and
    /// its turn still streams. A settled row in a live turn is NOT live.
    pub(crate) live: bool,
    /// The message this line came from, and - for a tool line - its index among
    /// that message's tools. `usize::MAX` for anything that is not a tool line.
    pub(crate) message: usize,
    pub(crate) tool: usize,
    /// When the event started, epoch milliseconds, when the record carries it.
    pub(crate) at: Option<u64>,
    /// The path, host or command the policy was asked about.
    ///
    /// A tool row's `title` is a clipped DISPLAY string (`# read_file {"path":…}`),
    /// so the policy tab cannot read the target back out of it. This field
    /// carries the call's own argument, undipped, which is what the audit ring
    /// records and therefore what a verdict can be matched against.
    pub(crate) target: String,
}

pub(crate) fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// A duration as the detail panel shows it.
///
/// The reference's own rule: whole milliseconds below a second, seconds with a
/// varying precision above it. `None` is a record that carries no clock, and
/// the em dash says so rather than claiming a zero-length turn.
pub(crate) fn duration_label(ms: Option<u64>) -> String {
    match ms {
        None => "\u{2014}".to_string(),
        Some(ms) if ms < 1_000 => format!("{ms} ms"),
        Some(ms) => {
            let seconds = ms as f64 / 1_000.0;
            if ms < 10_000 {
                format!("{seconds:.2} s")
            } else {
                format!("{seconds:.1} s")
            }
        }
    }
}

pub(crate) fn clip(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let cut: String = flat.chars().take(max).collect();
    format!("{}...", cut.trim_end())
}

/// One message's recorded turn timing, when the record carries it.
fn timing_of(message: &ChatMessage) -> Option<&MessageTiming> {
    message.timing()
}

/// The span a user row owns: from its submission to the reply's first output.
///
/// The reply is the next message in the log. A turn that settled without ever
/// producing output (a refusal or an immediate stop) reports its whole span; a
/// record written before timing existed reports none.
fn user_wait(session: &Session, index: usize, message: &ChatMessage) -> Option<u64> {
    // Milliseconds, the unit `first_output` is stamped in; a row the earlier
    // runtime wrote in seconds is read through the same accessor so the
    // difference stays a duration instead of a 1970 offset.
    let start = timing_of(message)?.start_ms()?;
    // Only the assistant turn that answers this submission is its reply.
    let reply = session
        .messages
        .get(index + 1)
        .filter(|reply| reply.role == crate::model::Role::Assistant)
        .and_then(timing_of)?;
    match reply.first_output_ms() {
        Some(first) => Some(first.saturating_sub(start)),
        None => reply.ms,
    }
}

/// The event log for one session, oldest first.
///
/// `streaming` says whether this session's turn is in flight: a live row never
/// reports an invented elapsed time, which is the reference's own rule.
pub(crate) fn events_for(session: &Session, streaming: bool, lang: Lang) -> Vec<Event> {
    #[cfg(test)]
    TRAJ_FLATTENS.with(|flat| flat.set(flat.get() + 1));
    let mut out = Vec::new();
    let mut turn = 0;
    let mut carry: Option<u64> = None;
    let last = session.messages.len().saturating_sub(1);
    // Calls that may still contain a later one, as (start, end). Pruned to the
    // earliest start seen, so the list stays as short as the overlap does.
    let mut open_calls: Vec<(u64, u64)> = Vec::new();
    let mut earliest = u64::MAX;
    // The goal is context the agent is handed every turn; the reference draws
    // its injected context as CONTEXT lines, and this is the one such item bsh
    // actually keeps.
    if let Some(goal) = &session.goal {
        out.push(Event {
            kind: Kind::Context,
            turn: 1,
            title: clip(&goal.objective, 120),
            outcome: String::new(),
            raw: goal.objective.clone(),
            source: "Goal".to_string(),
            ms: None,
            live: false,
            message: usize::MAX,
            tool: usize::MAX,
            at: session
                .messages
                .iter()
                .find_map(|m| m.tools.iter().find_map(|t| t.at)),
            target: String::new(),
        });
    }
    // A compaction happens between turns, so its row sits where the boundary it
    // installed is: above the checkpoint the model was given in place of the
    // folded history. The marker names how much moved and what replaced it.
    let mut markers = session.compactions.iter().peekable();
    for (index, message) in session.messages.iter().enumerate() {
        // A steer is an occurrence INSIDE the running turn, not a new turn:
        // its row is numbered with the prompt it interjected into.
        if message.role == crate::model::Role::User && !message.steering {
            turn += 1;
        }
        let turn_now = turn.max(1);
        // `compacted` is a GLOBAL transcript index; the trajectory walks the
        // loaded window, so compare through `loaded_from`.
        if session.loaded_from + index == session.compacted
            && let Some(record) = markers.next()
        {
            out.push(Event {
                kind: Kind::Compaction,
                turn: turn_now,
                title: crate::i18n::tr_args(
                    lang,
                    "msg.compaction.completed",
                    &[
                        ("items", record.items.to_string()),
                        ("tokens", record.tokens.to_string()),
                    ],
                ),
                outcome: String::new(),
                raw: record.summary.clone(),
                source: "Compaction".to_string(),
                ms: None,
                live: false,
                message: usize::MAX,
                tool: usize::MAX,
                at: None,
                target: String::new(),
            });
        }
        // Only the LAST message of a streaming turn can own a live row, and
        // inside it only the row still producing data: a call with no result
        // yet, or the model itself while no call is in flight. A completed
        // call in the same message is done, not "running" until the turn ends.
        let message_live = streaming && index == last;
        let call_running = message
            .tools
            .iter()
            .any(|tool| tool.output.is_none() && tool.ms.is_none());
        let assistant_live = message_live && !call_running && message.error.is_none();
        // The message's own clock is the turn's recorded start. A record with
        // no timing falls back to its first call, then to the call before it,
        // so an old log still places its rows.
        let timing = timing_of(message);
        // Every clock the trajectory draws is milliseconds: the row's own
        // accessor, then a call's instant, then the clock carried from the row
        // before. A seconds-era row is read through the accessor so it does
        // not land in 1970 beside its neighbours.
        let anchor = timing
            .and_then(|timing| timing.start_ms())
            .or_else(|| message.tools.iter().find_map(|tool| tool.at))
            .or(carry);
        let message_ms = timing.and_then(|timing| timing.ms);
        if message.role == crate::model::Role::User {
            out.push(Event {
                kind: Kind::User,
                turn: turn_now,
                title: clip(&message.text, 120),
                outcome: String::new(),
                raw: message.text.clone(),
                source: "Message".to_string(),
                ms: user_wait(session, index, message),
                // A submitted prompt is never a row still in progress.
                live: false,
                message: index,
                tool: usize::MAX,
                at: anchor,
                target: String::new(),
            });
            continue;
        }
        if let Some(error) = &message.error {
            out.push(Event {
                kind: Kind::Error,
                turn: turn_now,
                title: clip(error, 120),
                outcome: String::new(),
                raw: error.clone(),
                source: "Turn".to_string(),
                ms: message_ms,
                // A failure is a settled fact, not work in flight.
                live: false,
                message: index,
                tool: usize::MAX,
                at: anchor,
                target: String::new(),
            });
        }
        if !message.text.trim().is_empty() {
            out.push(Event {
                kind: Kind::Assistant,
                turn: turn_now,
                title: clip(&message.text, 120),
                outcome: String::new(),
                raw: message.text.clone(),
                source: "Message".to_string(),
                ms: message_ms,
                live: assistant_live,
                message: index,
                tool: usize::MAX,
                at: anchor,
                target: String::new(),
            });
        } else if !message.tools.is_empty() {
            out.push(Event {
                kind: Kind::Assistant,
                turn: turn_now,
                title: lang.tr("traj.toolCallOnly"),
                outcome: String::new(),
                raw: String::new(),
                source: "Message".to_string(),
                ms: message_ms,
                live: assistant_live,
                message: index,
                tool: usize::MAX,
                at: anchor,
                target: String::new(),
            });
        }
        for (tool_index, tool) in message.tools.iter().enumerate() {
            let args = clip(&tool.args, 48);
            // Nested when its start falls inside a call already in flight. `at`
            // and `ms` are the two facts every record carries, so the depth is
            // derived on read and old logs need no migration. The calls still
            // open are kept in their own short list: scanning the events built so
            // far made this flatten quadratic in the number of calls, which a
            // long session paid on every streamed delta.
            let nested = tool.at.is_some_and(|at| {
                open_calls
                    .iter()
                    .any(|(start, end)| *start <= at && at < *end)
            });
            let outcome = match tool.output.as_deref().map(str::trim) {
                Some(output) if !output.is_empty() => {
                    // The envelope's summary is the outcome in one line; a
                    // projected row carries none, so the payload's own summary
                    // or the verdict word is used instead of the JSON head.
                    let line =
                        crate::tool_output::outcome(output).unwrap_or_else(|| first_line(output));
                    clip(line.as_str(), 72)
                }
                _ => lang.tr("traj.noOutput"),
            };
            out.push(Event {
                kind: if nested { Kind::Subtool } else { Kind::Tool },
                turn: turn_now,
                title: clip(&format!("# {} {}", tool.name, args), 120),
                outcome,
                // The pane shows the result the model saw, whole.
                raw: format!(
                    "{}\n\n{}",
                    tool.args,
                    tool.output.clone().unwrap_or_default()
                ),
                source: tool.name.clone(),
                ms: tool.ms,
                // A call whose result has landed is done, even while the rest
                // of the same message is still streaming.
                live: message_live && tool.output.is_none() && tool.ms.is_none(),
                message: index,
                tool: tool_index,
                at: tool.at,
                target: tool.args.clone(),
            });
            if tool.at.is_some() {
                carry = tool.at;
            }
            // A call that started outside every other call is a PARENT for the
            // calls after it; a nested one is drawn indented and never parents
            // anything, which is the rule the old scan encoded by filtering for
            // `Kind::Tool`.
            if let Some(at) = tool.at {
                earliest = earliest.min(at);
                // Anything that ended before the earliest start seen so far can
                // never contain a later event, whatever order the clock came in.
                open_calls.retain(|(_, end)| *end > earliest);
                if !nested {
                    open_calls.push((at, at.saturating_add(tool.ms.unwrap_or(1).max(1))));
                }
            }
        }
    }
    out
}

// How many times the log was flattened on this thread, for the performance
// test: a repaint that changes nothing must not flatten again.
#[cfg(test)]
thread_local! {
    static TRAJ_FLATTENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many times the log was flattened on this thread.
#[cfg(test)]
pub(crate) fn traj_flattens() -> usize {
    TRAJ_FLATTENS.with(|flat| flat.get())
}
