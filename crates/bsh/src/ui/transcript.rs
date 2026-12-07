//! The conversation, the trajectory, and the empty states.

use gpui_kit::component::highlighter::HighlightTheme;
use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::component::tooltip::Tooltip;

/// What a click on a link in a message does.
///
/// The reference routes this through its `linkOpening` preference: `new-tab`
/// hands the URL to the system browser and `sidebar` loads it in the in-app
/// sidebar browser. This shell has no in-app browser host - `gpui-pre` ships no
/// webview - so both values land on the external channel, which is the one link
/// seam `App::open_url` actually offers. Before this the text views carried no
/// handler at all, so a link was inert.
fn open_link(url: &SharedString, _event: &ClickEvent, _window: &mut Window, cx: &mut App) {
    cx.open_url(url);
}
use base64::Engine as _;
use gpui_kit::*;
use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::sync::Arc;

use super::shell::{BodySlot, ChangesHover, Shell};
use super::todo_panel::spinner;
use super::{DivExt, IconName, glyph, icon, selectable_txt, txt};
use crate::i18n::{Lang, tr};
use crate::model::{ChatMessage, PlanStatus, Role, Session, ToolEvent, TurnPart};
use crate::settings::{StepGrouping, TranscriptPolicy};
use crate::theme;

/// Body-cache kinds: the transcript draws several independent markdown
/// surfaces, and each keeps its own parsed entry.
const BODY: u8 = 0;
/// The reasoning body's kind. Named in the slot a parsed body is keyed by, and
/// by the tests that read a painted body back.
pub(crate) const THINK: u8 = 1;
const COMPACTION: u8 = 2;

/// The reference's lone-image box: a 240px long edge, no upscaling, and a
/// displayed aspect ratio clamped to `[0.25, 4]` (`singleFit`).
const IMAGE_LONG_EDGE: f32 = 240.0;
/// A gallery tile when a message carries more than one image.
const IMAGE_TILE: f32 = 64.0;
/// The frame's own minimum, so a tiny image still has a clickable box.
const IMAGE_MIN_EDGE: f32 = 44.0;
/// At most this many decoded images stay resident. The transcript only builds
/// visible rows, so the working set is normally far smaller; the cap bounds a
/// reader who scrolls a long image-heavy session.
const IMAGE_CACHE_LIMIT: usize = 64;

/// One decoded transcript image plus the natural dimensions its box uses.
#[derive(Clone)]
pub(crate) struct CachedTranscriptImage {
    pub(crate) source: Arc<gpui_kit::Image>,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// Decoded images for the ACTIVE transcript, keyed by durable row slot.
///
/// A row's global slot is `loaded_from + local index`, which paging never
/// changes; a session switch clears the map. A failed decode is cached as
/// `None`, so a malformed legacy row does not retry on every repaint.
#[derive(Default)]
pub(crate) struct TranscriptImageCache {
    session: Option<String>,
    entries: HashMap<(usize, usize), Option<CachedTranscriptImage>>,
    order: VecDeque<(usize, usize)>,
}

impl TranscriptImageCache {
    fn get(
        &mut self,
        session: &str,
        slot: usize,
        image: usize,
        url: &str,
    ) -> Option<CachedTranscriptImage> {
        if self.session.as_deref() != Some(session) {
            self.session = Some(session.to_string());
            self.entries.clear();
            self.order.clear();
        }
        let key = (slot, image);
        if let Some(hit) = self.entries.get(&key) {
            return hit.clone();
        }
        let decoded = decode_stored_image(url);
        if self.entries.len() >= IMAGE_CACHE_LIMIT
            && let Some(evicted) = self.order.pop_front()
        {
            self.entries.remove(&evicted);
        }
        self.order.push_back(key);
        self.entries.insert(key, decoded.clone());
        decoded
    }

    /// Drop cached rows from `slot` onward. A rewind can put a different image
    /// into a slot a cached row used to own, so every append/mutation that can
    /// reuse a slot invalidates from that point rather than from the beginning
    /// (images above it are still the same bytes).
    pub(crate) fn invalidate_from(&mut self, slot: usize) {
        self.entries.retain(|(message, _), _| *message < slot);
        self.order.retain(|(message, _)| *message < slot);
    }
}

/// Decode one durable data URL into a GPUI image and its natural dimensions.
///
/// The base64 payload is the ORIGINAL file, so its MIME/formats are preserved.
/// This runs once per visible row (the cache owns the result), never per frame.
fn decode_stored_image(url: &str) -> Option<CachedTranscriptImage> {
    let (mime, payload) = crate::runtime::transcript::parse_data_url(url)?;
    let format = gpui_kit::ImageFormat::from_mime_type(mime)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    let (width, height) = image::ImageReader::new(Cursor::new(bytes.as_slice()))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(CachedTranscriptImage {
        source: Arc::new(gpui_kit::Image::from_bytes(format, bytes)),
        width,
        height,
    })
}

/// The reference's lone-image `singleFit` box in logical pixels.
fn single_fit(width: u32, height: u32) -> (f32, f32) {
    let natural = width as f32 / height as f32;
    let ratio = natural.clamp(0.25, 4.0);
    let (box_w, box_h) = if ratio >= 1.0 {
        (IMAGE_LONG_EDGE, IMAGE_LONG_EDGE / ratio)
    } else {
        (IMAGE_LONG_EDGE * ratio, IMAGE_LONG_EDGE)
    };
    let scale = 1.0_f32.min(width as f32 / box_w).min(height as f32 / box_h);
    (
        (box_w * scale).round().max(1.0),
        (box_h * scale).round().max(1.0),
    )
}

/// How much of a STREAMING reasoning body the pane paints.
///
/// A reasoning body is one markdown document laid out in a single vertical
/// flow, so a frame that paints a 200 KB thought re-shapes every one of its
/// blocks: the frame's cost grows with the thought, and the tail stutters once
/// the body is long. While a turn still runs only the newest text is on screen
/// (the transcript follows the tail), so the live body paints its last
/// [THINK_STREAM_WINDOW] bytes; the moment the turn settles the COMPLETE body is
/// painted again, exactly as it was before.
///
/// The trade, stated: while a turn streams, reasoning older than the window is
/// not laid out, so a reader who scrolls up mid-thought stops at the window's
/// start instead of the beginning, and the full body is laid out once when the
/// turn completes. In exchange a streaming frame costs the same at 2 KB and at
/// 200 KB, which is what the flicker was about. The window is cut in half-window
/// steps, so the painted text usually EXTENDS the previous paint (the kit then
/// parses only the new tail) and slides once per step.
const THINK_STREAM_WINDOW: usize = 4 * 1024;

/// Steps an open process group draws before its first "show more" page.
///
/// A step is a laid-out row even when folded; a group can hold thousands of
/// them, so the page bounds a frame's work regardless of the run's length.
const PROCESS_STEP_PAGE: usize = 12;

/// Rows one message timeline draws before its "show more" page. A thinking or
/// content segment is a row even when the tool calls are grouped.
const TIMELINE_ROW_PAGE: usize = 12;

/// A page value that means "stay on the last page". Set when a message is
/// live, so a streaming turn keeps showing its newest rows and does not jump
/// back to the first page when it settles.
const FOLLOW_END: usize = usize::MAX;

/// One drawn row of a message's timeline, planned before any element is built.
enum TimelineSlot {
    Thinking {
        part: usize,
        start: usize,
        end: usize,
        live: bool,
    },
    Content {
        part: usize,
        start: usize,
        end: usize,
    },
    Group,
    Tool(usize),
}

/// The text a live reasoning body paints: the newest window of the thought.
///
/// Returns `None` when the body already fits, so a short thought paints its
/// whole text and nothing is cut. The cut lands on a line boundary, so a list or
/// a heading does not start in the middle of its own marker; when the cut lands
/// INSIDE a fenced code block the window begins with a fence opener, because the
/// tail is code and without the opener the rest of the thought would be parsed
/// as one unterminated fence. The fence test counts backtick fences in the
/// elided prefix; it is a byte scan, not a parse, and it cannot know about
/// indented fences or fences of more than three backticks.
pub(crate) fn think_stream_tail(text: &str) -> Option<std::borrow::Cow<'_, str>> {
    if text.len() <= THINK_STREAM_WINDOW {
        return None;
    }
    let step = THINK_STREAM_WINDOW / 2;
    let mut start = ((text.len() - THINK_STREAM_WINDOW) / step) * step;
    // The cut is a byte index, and a reasoning body is usually not ASCII.
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    if let Some(newline) = text[start..].find('\n') {
        start += newline + 1;
    }
    let inside_fence = text[..start].matches("```").count() % 2 == 1;
    let tail = &text[start..];
    Some(if inside_fence {
        std::borrow::Cow::Owned(format!("```\n{tail}"))
    } else {
        std::borrow::Cow::Borrowed(tail)
    })
}

/// Whether a message's timeline still describes its text.
///
/// Redaction can change a body's length after the segments were recorded, and a
/// hand-edited session file can carry anything. A timeline whose byte lengths do
/// not add up, or that names a tool call that is gone, is not used: the older
/// reasoning-then-text-then-steps order is the honest fallback, and it cannot
/// slice out of bounds.
fn timeline_is_consistent(message: &ChatMessage) -> bool {
    if message.parts.is_empty() {
        return false;
    }
    let mut reasoning = 0usize;
    let mut text = 0usize;
    for part in &message.parts {
        match *part {
            TurnPart::Thinking(bytes) => reasoning += bytes,
            TurnPart::Content(bytes) => text += bytes,
            TurnPart::Tool(index) => {
                if index >= message.tools.len() {
                    return false;
                }
            }
        }
    }
    reasoning == message.reasoning.len() && text == message.text.len()
}
/// A debug selector for one Thinking segment.
///
/// The first segment keeps the unsuffixed name the disclosure tests already
/// use; a later segment carries its part index so two rows of the same message
/// stay distinguishable.
fn think_selector(prefix: &str, index: usize, part: usize) -> String {
    if part == 0 {
        format!("{prefix}-{index}")
    } else {
        format!("{prefix}-{index}-{part}")
    }
}
/// A reasoning block's collapsed summary: the first line, with the emphasis
/// markers stripped.
///
/// `ReasoningRow` uses `firstLine(text).replaceAll("**", "")` for a settled block
/// and the last completed paragraph's first line while it streams; bsh has no
/// per-paragraph streaming state, so the settled rule is the drawn one.
pub(crate) fn think_summary(text: &str) -> String {
    text.lines().next().unwrap_or_default().replace("**", "")
}

/// The summary a LIVE reasoning row carries: the first line of the paragraph the
/// thought has reached.
///
/// The reference shows the last completed paragraph's first line while a block
/// streams, so the collapsed row keeps saying where the thought IS rather than
/// where it started. bsh keeps no per-paragraph streaming state, so the current
/// paragraph's first line is the closest stable reading: it moves when the
/// thought opens a new paragraph, not on every token.
pub(crate) fn think_summary_live(text: &str) -> String {
    let mut current: Option<&str> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            current = None;
        } else if current.is_none() {
            current = Some(line);
        }
    }
    match current {
        Some(line) => line.replace("**", ""),
        None => think_summary(text),
    }
}

/// Cap one rail preview the way the reference does: join the parts with a
/// space, collapse every whitespace run, then clip at `limit` with a trailing
/// ellipsis (`turn-navigation.js::preview`, over `PROMPT_PREVIEW_LIMIT` and
/// `RESPONSE_PREVIEW_LIMIT`).
///
/// The reference counts UTF-16 units; bsh counts characters, which differs only
/// for astral text.
pub(crate) fn rail_preview(parts: &[String], limit: usize) -> String {
    let mut text = String::new();
    let mut unread = false;
    for part in parts {
        if text.chars().count() >= limit * 2 {
            unread = true;
            break;
        }
        let clipped = part.chars().count() > limit * 2;
        let chunk: String = if clipped {
            part.chars().take(limit * 2).collect()
        } else {
            part.clone()
        };
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&chunk);
        if clipped {
            unread = true;
            break;
        }
    }
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() > limit - 1 {
        let head: String = normalized.chars().take(limit - 1).collect();
        return format!("{}…", head.trim_end());
    }
    if unread {
        format!("{normalized}…")
    } else {
        normalized
    }
}

/// The line icon for a tool, by the name it registers under.
fn tool_icon(name: &str) -> IconName {
    match name {
        "bash" => IconName::SquareTerminal,
        "read_file" => IconName::FileText,
        "write_file" | "sed" => IconName::FilePen,
        "list_dir" => IconName::Folder,
        "glob" | "grep" => IconName::Search,
        "load_skill" => IconName::Sparkles,
        "update_plan" => IconName::ClipboardList,
        _ => IconName::Wrench,
    }
}

/// The kind word a tool row shows in place of its raw tool name.
///
/// The reference labels a step by what it DID - Code, Think, Bash, Read,
/// Write, Edit - rather than by the registry name of the tool that did it, so
/// two providers' differently-named file writers read as one kind.
pub(crate) fn tool_kind_key(name: &str) -> &'static str {
    match name {
        "bash" | "run_command" | "terminal" => "tool.kind.bash",
        "read_file" => "tool.kind.read",
        "write_file" => "tool.kind.write",
        "edit_file" | "patch" | "apply_patch" | "sed" => "tool.kind.edit",
        "list_dir" => "tool.kind.list",
        "glob" | "grep" => "tool.kind.web",
        "load_skill" => "tool.kind.skill",
        "update_plan" => "tool.kind.plan",
        "web_search" => "tool.kind.web",
        _ => "tool.kind.other",
    }
}

/// The turn-level label one step kind contributes to the collapsed process
/// group.
///
/// The reference's own `message.stepProcess.done.*` table names what a group
/// DID, past tense, and its join grammar builds "Read files and Ran commands"
/// from the kinds a turn used. These are those measured strings, mapped onto
/// this crate's tool families; anything the table has no word for falls back to
/// the tools label, because "called tools" is always true of a step.
fn process_kind_key(name: &str) -> &'static str {
    match name {
        "bash" | "run_command" | "terminal" => "msg.process.commands",
        "read_file" => "msg.process.read",
        "write_file" => "msg.process.write",
        "edit_file" | "patch" | "apply_patch" | "sed" => "msg.process.edit",
        "list_dir" | "glob" | "grep" => "msg.process.search",
        "update_plan" => "msg.process.plan",
        "web_search" => "msg.process.web",
        _ => "msg.process.tools",
    }
}

/// The present-progressive label the LIVE group header carries: what the turn
/// is doing RIGHT NOW.
///
/// The first step that has not finished answers the question; its family maps
/// to the reference's own `message.stepProcess.<activity>` table, measured
/// beside the done-family one. None when every step has finished, which is
/// when the done-sentence takes the header back.
fn process_live_key(tools: &[crate::model::ToolEvent]) -> Option<&'static str> {
    let running = tools.iter().find(|tool| tool.output.is_none())?;
    Some(match running.name.as_str() {
        "bash" | "run_command" | "terminal" => "msg.processLive.commands",
        "read_file" => "msg.processLive.read",
        "write_file" => "msg.processLive.write",
        "edit_file" | "patch" | "apply_patch" | "sed" => "msg.processLive.edit",
        "list_dir" | "glob" | "grep" => "msg.processLive.search",
        "update_plan" => "msg.processLive.plan",
        "web_search" => "msg.processLive.web",
        _ => "msg.processLive.tools",
    })
}

/// The collapsed process group's title: what the turn's steps DID.
///
/// The reference's own grammar (`processTitle`): the first three DISTINCT
/// kinds, two joined by the pair form, three by the comma, and a longer list
/// ends with "etc.". The zh labels share a leading 已 that only the first
/// keeps, and the English labels lowercase every continuation, so both
/// languages read as one sentence rather than a stack of headings.
pub(crate) fn process_summary(tools: &[crate::model::ToolEvent], lang: Lang) -> String {
    let mut kinds: Vec<&'static str> = Vec::new();
    for tool in tools {
        let key = process_kind_key(&tool.name);
        if !kinds.contains(&key) {
            kinds.push(key);
        }
    }
    let label = |key: &'static str| crate::i18n::tr(lang, key);
    // The reference lowercases the first letter of every continuation; a no-op
    // in Chinese, and what makes the English read as a sentence.
    let continuation = |text: String| match text.chars().next() {
        Some(head) => head.to_lowercase().collect::<String>() + &text[head.len_utf8()..],
        None => text,
    };
    // The shared-prefix strip is the JOIN-TWO form alone: "已读取文件并搜索代码"
    // loses the second 已 (both halves carry one), while "执行了命令并已读取文件"
    // keeps it, because the sentence's first half never carried one. The comma
    // form keeps every prefix.
    let prefix = label("msg.process.prefix");
    let join = |second: String| {
        let shared = !prefix.is_empty()
            && kinds
                .first()
                .is_some_and(|first| label(first).starts_with(&prefix))
            && second.starts_with(&prefix);
        continuation(if shared {
            second[prefix.len()..].to_string()
        } else {
            second
        })
    };
    match (kinds.first(), kinds.get(1), kinds.get(2)) {
        (None, ..) => label("msg.process.tools"),
        (Some(first), None, ..) => label(first),
        (Some(first), Some(second), None) => crate::i18n::tr_args(
            lang,
            "msg.process.joinTwo",
            &[("first", label(first)), ("second", join(label(second)))],
        ),
        (Some(first), Some(second), Some(third)) => {
            let mut title = format!(
                "{}{}{}",
                label(first),
                label("msg.process.comma"),
                continuation(label(second))
            );
            title.push_str(&format!(
                "{}{}",
                label("msg.process.comma"),
                continuation(label(third))
            ));
            if kinds.len() > 3 {
                crate::i18n::tr_args(lang, "msg.process.more", &[("title", title)])
            } else {
                title
            }
        }
    }
}

/// Whether a value carries anything worth showing as a summary.
fn meaningful(text: &str) -> bool {
    text.chars()
        .any(|ch| ch.is_alphanumeric() || ch == '/' || ch == '_')
}
/// The one-line summary a tool row carries beside its kind.
///
/// The arguments arrive as the JSON the model sent, so the useful line is the
/// first well-known field's value (a command, a path, a query) rather than the
/// whole object; anything else falls back to the first string value, and then
/// to the raw arguments. Newlines collapse and long values clip, because this
/// line is a summary and the body holds the whole thing.
/// Whether one step row starts open: the mode's default, XOR the reader's own
/// toggle. The folded modes default closed, so only a click opens a step; the
/// fully-expanded mode defaults open, and a click is its exception.
fn step_is_open(default_open: bool, toggled: bool) -> bool {
    default_open != toggled
}
pub(crate) fn tool_summary(args: &str) -> String {
    const KEYS: [&str; 7] = [
        "command",
        "path",
        "file_path",
        "query",
        "code",
        "instruction",
        "prompt",
    ];
    for key in KEYS {
        if let Some(value) = json_field(args, key) {
            return clip_summary(&value);
        }
    }
    match first_json_string(args) {
        Some(value) => clip_summary(&value),
        None if !meaningful(args) => String::new(),
        None => clip_summary(args),
    }
}

/// The exact path a file tool was given.
///
/// The row's summary is CLIPPED for display (96 chars and a ellipsis), so using
/// it to open a file breaks on any path longer than that - the panel then
/// resolves a path that does not exist. This reads the argument itself.
pub(crate) fn tool_path(args: &str) -> Option<String> {
    for key in ["file_path", "path", "file"] {
        if let Some(value) = json_field(args, key) {
            return Some(value);
        }
    }
    None
}

/// The string value of `key` in an object literal, ignoring escapes' contents.
fn json_field(args: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let at = args.find(&needle)? + needle.len();
    let rest = args[at..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    quoted_span(rest).map(|(value, _)| value)
}

/// The value of `key` with its escapes decoded EXACTLY, so a body keeps its
/// newlines - a summary flattens them, a patch must not.
fn json_field_exact(args: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let at = args.find(&needle)? + needle.len();
    let rest = args[at..].trim_start().strip_prefix(':')?.trim_start();
    quoted_exact(rest)
}

/// Read one quoted string, decoding `\n` and `\t` as themselves.
fn quoted_exact(text: &str) -> Option<String> {
    let mut chars = text.char_indices();
    match chars.next() {
        Some((_, '"')) => {}
        _ => return None,
    }
    let mut value = String::new();
    while let Some((_, ch)) = chars.next() {
        match ch {
            '"' => return Some(value),
            '\\' => match chars.next() {
                Some((_, 'n')) => value.push('\n'),
                Some((_, 't')) => value.push('\t'),
                Some((_, other)) => value.push(other),
                None => break,
            },
            other => value.push(other),
        }
    }
    None
}
/// The first quoted VALUE in the arguments, whatever its key.
///
/// A key is also a quoted string, so a span followed by `:` is skipped: the
/// first span whose remainder is not a colon is a value.
fn first_json_string(args: &str) -> Option<String> {
    let mut rest = args;
    while let Some((open, _)) = rest.char_indices().find(|(_, c)| *c == '"') {
        let tail = &rest[open..];
        let (value, after) = quoted_span(tail)?;
        if !after.trim_start().starts_with(':') {
            return Some(value);
        }
        rest = after;
    }
    None
}

/// Read one quoted string off the front of `text`, with what follows it.
fn quoted_span(text: &str) -> Option<(String, &str)> {
    let mut chars = text.char_indices();
    match chars.next() {
        Some((_, '"')) => {}
        _ => return None,
    }
    let mut value = String::new();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '"' => return Some((value, &text[index + 1..])),
            '\\' => match chars.next() {
                Some((_, next)) => value.push(match next {
                    'n' | 't' => ' ',
                    other => other,
                }),
                None => break,
            },
            other => value.push(other),
        }
    }
    None
}
/// The language a step's body should be highlighted as, when the step carries
/// code at all.
///
/// A shell step's body IS the command, so it is bash; a file step's body is the
/// file it wrote or patched, so the language comes from that path's extension.
/// Nothing else claims a language, and a body with none renders as plain text
/// rather than pretending.
pub(crate) fn code_lang(name: &str, args: &str) -> Option<&'static str> {
    match name {
        "bash" | "run_command" | "terminal" => Some("bash"),
        "run_code" => Some("python"),
        "write_file" | "edit_file" | "patch" | "apply_patch" | "sed" | "read_file" => {
            let path = json_field(args, "path")
                .or_else(|| json_field(args, "file_path"))
                .unwrap_or_default();
            Some(match path.rsplit('.').next().unwrap_or_default() {
                "rs" => "rust",
                "ts" | "tsx" => "typescript",
                "js" | "jsx" | "mjs" => "javascript",
                "py" => "python",
                "go" => "go",
                "json" => "json",
                "toml" => "toml",
                "yml" | "yaml" => "yaml",
                "md" => "markdown",
                "css" => "css",
                "html" => "html",
                "sh" => "bash",
                _ => {
                    // A file step with no language still has a body worth
                    // showing; markdown is the neutral fence that keeps it
                    // readable without claiming syntax it does not have.
                    "markdown"
                }
            })
        }
        _ => None,
    }
}

/// The input a step's body shows: a command as the command itself, a
/// run_code step as its Python source, anything else as its raw arguments.
///
/// Both surfaces that open a call read it here, so the chat's step body and the
/// trajectory pane's card show the same input. The command decodes exactly,
/// keeping the lines a script was written with: this is a body, and flattening
/// belongs to the one-line summary above it.
pub(crate) fn tool_input_text(name: &str, args: &str) -> String {
    match name {
        "bash" | "shell" | "exec" | "run" | "run_command" | "terminal" => {
            json_field_exact(args, "command").unwrap_or_else(|| args.to_string())
        }
        "run_code" => json_field_exact(args, "code").unwrap_or_else(|| args.to_string()),
        _ => args.to_string(),
    }
}

/// The bytes a step moved, for the size badge the reference puts on its rows.
///
/// It is the size of the payload the step carried - its output when it has one,
/// its arguments while it runs - not a disk size: bsh keeps no file handle, and
/// a badge that read the disk would be a second source of truth for the same
/// row.
pub(crate) fn tool_bytes(tool: &ToolEvent) -> usize {
    tool.output
        .as_deref()
        .map(str::len)
        .unwrap_or_else(|| tool.args.len())
}

/// A byte count the way a row badge shows it: 812 B, 7.2 KB.
pub(crate) fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f32 / 1024.0)
    }
}

/// A tool's output as the body should read it: the streams a command returned,
/// not the JSON envelope around them.
///
/// The shell tool answers `{stdout, stderr, exit_code, success}`, and showing
/// that object puts `\n` escapes in front of a reader who wants the text. A
/// failing command keeps its stderr in the same body - the red tone is the
/// row's own signal, and the body does not hide why it failed.
pub(crate) fn output_body(lang: Lang, output: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(output) {
        let payload = value
            .get("data")
            .filter(|data| data.get("logs").is_some())
            .unwrap_or(&value);
        if let Some(logs) = payload.get("logs").and_then(serde_json::Value::as_array) {
            let mut parts: Vec<String> = logs
                .iter()
                .filter_map(|line| line.as_str().map(str::to_string))
                .collect();
            if let Some(result) = payload.get("result") {
                let rendered = match result {
                    serde_json::Value::String(text) => text.clone(),
                    _ => serde_json::to_string_pretty(result).unwrap_or_default(),
                };
                if !rendered.is_empty() {
                    parts.push(rendered);
                }
            }
            return if parts.is_empty() {
                "(run_code completed with no output)".to_string()
            } else {
                parts.join(
                    "
",
                )
            };
        }
    }
    let stdout = json_field_exact(output, "stdout");
    let stderr = json_field_exact(output, "stderr");
    if stdout.is_none() && stderr.is_none() {
        return output.to_string();
    }
    let mut text = stdout.unwrap_or_default();
    let err = stderr.unwrap_or_default();
    if !err.trim().is_empty() {
        if !text.trim().is_empty() {
            text.push('\n');
        }
        text.push_str(&err);
    }
    let trimmed = text.trim_end().to_string();
    let mut body = if trimmed.is_empty() {
        // A silent success is still a result: say so rather than drawing an
        // empty box.
        "(no output)".to_string()
    } else {
        trimmed
    };
    // The streams above are the command's OWN, byte for byte. The explanation
    // is a separate paragraph the tool's result asked for (a direct socket or
    // ICMP the sandbox does not proxy), never a rewrite of stderr and never a
    // claim that the policy refused a command it allowed.
    if json_field_exact(output, "network_diagnostic").as_deref()
        == Some(agent::tools::bash::UNPROXIED_DIRECT_SOCKET)
    {
        body.push_str("\n\n");
        body.push_str(&tr(lang, "tool.bash.unproxiedNetwork"));
    }
    // A policy that turned the sandbox off is a cost the result must state, not
    // a detail a reader has to infer from `sandbox: "none"`. The sentence names
    // both consequences: no filesystem confinement AND no egress allowlist for
    // this command, and the tool-boundary policy still applied. WHICH policy did
    // it is named too, because a preset is revoked by another preset while the
    // settings switch is revoked in General.
    if json_field_exact(output, "sandbox").as_deref() == Some("none") {
        let note = match json_field_exact(output, "sandbox_reason").as_deref() {
            Some(agent::tools::bash::PRESET_SANDBOX_OFF_REASON) => Some("tool.bash.sandboxOff"),
            Some(agent::tools::bash::SANDBOX_SETTINGS_OFF_REASON) => {
                Some("tool.bash.sandboxOffSettings")
            }
            _ => None,
        };
        if let Some(key) = note {
            body.push_str("\n\n");
            body.push_str(&tr(lang, key));
        }
    }
    body
}
impl Shell {
    /// The text a step's path holds on disk now, when it can be read.
    ///
    /// A step records the path the model wrote, which may be absolute; the
    /// workspace loader resolves relative paths only, so an absolute one inside
    /// the workspace is trimmed to its relative form first. `None` is the honest
    /// answer for a file that moved, was deleted, or sits outside the workspace -
    /// the caller then falls back to the synthetic patch header.
    pub(crate) fn current_text_of(&self, path: &str) -> Option<String> {
        let root = self.state.workspace_root()?;
        let candidate = std::path::Path::new(path);
        let rel = match candidate.strip_prefix(&root) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) => candidate.to_path_buf(),
        };
        let bytes = crate::files::read(&root, &rel).ok()?;
        String::from_utf8(bytes).ok()
    }
}
/// The patch a write or an edit asked for, as `-` / `+` lines.
///
/// This is the SHAPE of the change the model requested, not a disk diff: bsh
/// keeps the arguments and no before-image, so a write shows its content as
/// additions and an edit shows the string it replaced against the one it put
/// there. It says what the step did; it does not pretend to know what the file
/// held.
pub(crate) fn tool_diff(name: &str, args: &str) -> Option<Vec<(char, String)>> {
    match name {
        "write_file" => {
            let content = json_field_exact(args, "content")?;
            Some(
                content
                    .lines()
                    .map(|line| ('+', line.to_string()))
                    .collect(),
            )
        }
        "edit_file" | "patch" | "apply_patch" => {
            let mut lines: Vec<(char, String)> = Vec::new();
            if let Some(old) = json_field_exact(args, "old_string") {
                lines.extend(old.lines().map(|line| ('-', line.to_string())));
            }
            if let Some(new) = json_field_exact(args, "new_string") {
                lines.extend(new.lines().map(|line| ('+', line.to_string())));
            }
            if lines.is_empty() { None } else { Some(lines) }
        }
        _ => None,
    }
}
/// The change a tool reported in its own result, when its arguments cannot say.
///
/// `tool_diff` reads the request; a sed substitution only exists after the
/// engine ran, so the tool reports a bounded line diff beside `changed`. The
/// parse is total: a truncated or older result without the fields simply yields
/// no preview, never an error.
fn result_change(name: &str, output: Option<&str>) -> Option<StepChange> {
    if name != "sed" {
        return None;
    }
    // The result is read through the engine's envelope, so a legacy row (the
    // payload at the top level) and a current one read alike.
    let value: serde_json::Value = crate::tool_output::payload(output?)?;
    // The current result uses words (mode/outcome); the boolean fallback
    // keeps a replayed session written before the result contract readable.
    let dry_run = value.get("mode").and_then(serde_json::Value::as_str) == Some("dry-run")
        || value
            .get("dry_run")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
    if dry_run {
        return None;
    }
    let changed = value.get("outcome").and_then(serde_json::Value::as_str) == Some("changed")
        || value
            .get("changed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
    if !changed {
        return None;
    }
    let added = value
        .get("added")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as usize;
    let deleted = value
        .get("deleted")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0) as usize;
    let mut lines = Vec::new();
    if let Some(entries) = value.get("diff").and_then(serde_json::Value::as_array) {
        for entry in entries {
            let Some(sign) = entry
                .get("sign")
                .and_then(serde_json::Value::as_str)
                .and_then(|sign| sign.chars().next())
            else {
                continue;
            };
            let Some(line) = entry.get("line").and_then(serde_json::Value::as_str) else {
                continue;
            };
            lines.push((sign, line.to_string()));
        }
    }
    if lines.is_empty() && added == 0 && deleted == 0 {
        return None;
    }
    Some(StepChange {
        lines,
        added,
        deleted,
        recorded: true,
    })
}

/// One step's changed lines, with the full counts and whether the old side is
/// a real before-image the Diff pane can compare against.
struct StepChange {
    lines: Vec<(char, String)>,
    added: usize,
    deleted: usize,
    recorded: bool,
}

/// The change a step carried: its request when that names the text, else the
/// change the tool reported after running.
fn step_change(name: &str, args: &str, output: Option<&str>) -> Option<StepChange> {
    if let Some(lines) = tool_diff(name, args) {
        let added = lines.iter().filter(|(mark, _)| *mark == '+').count();
        let deleted = lines.iter().filter(|(mark, _)| *mark == '-').count();
        // A request-shaped diff is recorded only when it carries the old side;
        // a create or a rewrite has no before-image.
        let recorded = deleted > 0;
        return Some(StepChange {
            lines,
            added,
            deleted,
            recorded,
        });
    }
    result_change(name, output)
}

/// The file-writing tools a turn's steps can carry.
///
/// The reference does not read this off the tool registry either: it asks the
/// host for the turn's changed files so a write through any pluggable file tool
/// or a shell command that touched a file, is the same fact. bsh has no such
/// host record, so the honest source is the step's own request or the result it
/// reported, exactly like `step_change`. These are the names this crate's own
/// tool switch already treats as a write.
pub(crate) fn is_write_tool(name: &str) -> bool {
    matches!(
        name,
        "write_file"
            | "edit_file"
            | "patch"
            | "apply_patch"
            | "sed"
            | "write"
            | "edit"
            | "create_file"
    )
}

/// One file a turn wrote, as the changed-files card reports it.
///
/// `added` and `deleted` count changed lines, and `diff` is the same shape a
/// step row shows. A request-shaped tool (write, edit, patch) contributes what
/// it asked for; sed contributes the diff its engine reported, because its
/// change exists only after the program ran.
#[derive(Clone)]
pub(crate) struct ChangedFile {
    /// The path exactly as the step named it.
    pub(crate) path: String,
    /// Lines the request added.
    pub(crate) added: usize,
    /// Lines the request removed.
    pub(crate) deleted: usize,
    /// The requested change, as `+` / `-` lines for the hover preview.
    pub(crate) diff: Vec<(char, String)>,
    /// Whether the diff carries a real before-image (so the Diff pane can show
    /// its rows rather than a basis note).
    pub(crate) recorded: bool,
}

/// The files one message's own steps wrote, in the order they were touched.
///
/// Two edits to one file are ONE file, the way the reference's turn summary
/// groups them: the counts add up and the preview shows both changes in order.
/// A step with no readable path or no readable change is skipped rather than
/// shown as a nameless row.
pub(crate) fn turn_changes(tools: &[ToolEvent]) -> Vec<ChangedFile> {
    let mut files: Vec<ChangedFile> = Vec::new();
    for tool in tools {
        if !is_write_tool(&tool.name) {
            continue;
        }
        let Some(change) = step_change(&tool.name, &tool.args, tool.output.as_deref()) else {
            continue;
        };
        let Some(path) = tool_path(&tool.args) else {
            continue;
        };
        match files.iter_mut().find(|file| file.path == path) {
            Some(file) => {
                file.added += change.added;
                file.deleted += change.deleted;
                file.diff.extend(change.lines);
                file.recorded |= change.recorded;
            }
            None => files.push(ChangedFile {
                path,
                added: change.added,
                deleted: change.deleted,
                diff: change.lines,
                recorded: change.recorded,
            }),
        }
    }
    files
}

/// The file name a single-file card titles itself with.
///
/// Measured: the reference's `changes.singleTitle` names the BASENAME, because
/// the header's tile already carries the file's own kind icon and the full path
/// would ellipsise the one word that identifies it.
pub(crate) fn base_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

/// Collapse a value to one clipped line.
fn clip_summary(text: &str) -> String {
    let one_line = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    const MAX: usize = 96;
    if one_line.chars().count() <= MAX {
        return one_line;
    }
    let clipped: String = one_line.chars().take(MAX).collect();
    format!("{clipped}…")
}

/// How much further a mouse-wheel notch travels than a trackpad's own delta.
///
/// A trackpad sends precise pixels and its hardware already carries momentum, so
/// those go through 1:1. A mouse wheel sends whole LINES, one coarse step per
/// detent - at 1:1 a long transcript takes dozens of notches to cross, which is
/// what "the scroll needs to be fast" was about. Two is the smallest gain that
/// makes one notch a comfortable step without landing somewhere unrelated.
const MOUSE_GAIN: f32 = 2.0;

/// One wheel event's vertical delta in pixels.
///
/// Both kinds are resolved against the window's line height - the same conversion
/// the scroller itself would have done - and only the coarse one is gained.
fn wheel_delta(event: &ScrollEvent, window: &mut Window) -> f32 {
    wheel_pixels(&event.delta, window.line_height())
}

/// The gained pixel delta for one wheel delta, split out so a test can pin it.
pub(crate) fn wheel_pixels(delta: &ScrollDelta, line_height: Pixels) -> f32 {
    let pixels = f32::from(delta.pixel_delta(line_height).y);
    match delta {
        ScrollDelta::Lines(_) => pixels * MOUSE_GAIN,
        _ => pixels,
    }
}

/// The chat transcript's wheel handler, named so the element chain stays small.
fn chat_wheel(this: &mut Shell, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Shell>) {
    let dy = wheel_delta(event, window);
    this.wheel_chat(dy, cx);
    cx.stop_propagation();
}

/// One wheel event over a chat body.
///
/// The body takes what fits and the transcript takes the rest in the same event
/// (see `Shell::scroll_body`), so the wheel never dies at a body's edge and a
/// body never moves the conversation it cannot.
fn body_wheel(
    this: &mut Shell,
    slot: BodySlot,
    event: &ScrollEvent,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let dy = wheel_delta(event, window);
    this.scroll_body(slot, dy, cx);
    cx.stop_propagation();
}

/// The trajectory tab's wheel handler.
pub(crate) fn traj_wheel(
    this: &mut Shell,
    event: &ScrollEvent,
    window: &mut Window,
    cx: &mut Context<Shell>,
) {
    let dy = wheel_delta(event, window);
    this.wheel_trajectory(dy, cx);
    cx.stop_propagation();
}

/// One transcript row's measured height, kept between frames.
///
/// The transcript is a flex column inside a `ScrollHandle` scroller, and a frame
/// builds only the rows the viewport needs: every run of culled rows becomes ONE
/// spacer of their summed height, so the child list costs the viewport plus the
/// handful of runs around a compaction marker, not one element per message.
/// Rows are addressed by their index in the layout - a jump computes the row's
/// content-space top from these heights - because a child index no longer names
/// a row once runs share a spacer.
#[derive(Default)]
pub(crate) struct TranscriptLayout {
    /// The session shape the cached heights belong to.
    shape: Option<TranscriptShape>,
    /// Where `heights[1]` (the first loaded message) sits in the session.
    loaded_from: usize,
    /// One measured height per row, in row order (row 0 is the timestamp).
    heights: Vec<Option<f32>>,
    /// Recently laid-out sessions, so switching back is a paint, not a
    /// measure. Newest first, capped at `SAVED_LAYOUTS`.
    saved: Vec<(TranscriptShape, usize, Vec<Option<f32>>)>,
    /// A one-shot request to re-measure every row exactly, raised when a width
    /// drag ENDS (during the drag the old heights are kept, so dragging a long
    /// chat does not re-measure it on every pointer move).
    remeasure: bool,
    /// Where the last plan put the row the reader is reading. A height revision
    /// anywhere above it moves every row below, so this is the fact the offset
    /// is corrected by; see [TranscriptLayout::anchor_delta].
    anchor: Option<Anchor>,
    /// Which scroller children were ROWS in the frame that last painted, as
    /// (row index, child index).
    ///
    /// The transcript no longer gives every row a child of its own - culled
    /// rows share one spacer per run - so a row's painted height can only be
    /// read back through this map. Only built rows can change height, which is
    /// exactly what the map names.
    built: Vec<(usize, usize)>,
}

/// One row the reader is looking at, at one content-space position.
#[derive(Clone, Copy, Debug)]
struct Anchor {
    /// The row index of the row crossing the viewport's top edge.
    index: usize,
    /// Its content-space top in the layout the last frame painted.
    top: f32,
}

/// What a cached height is keyed on: the facts that decide whether the cached
/// row layout is still the one the height was measured for.
///
/// The session's `loaded_from` is deliberately NOT part of this: paging shifts
/// the rows by a known amount, so the measured heights stay valid and only the
/// prepended rows need measuring.
#[derive(Clone, PartialEq)]
struct TranscriptShape {
    session: String,
    /// The content width in bits: every wrapped line depends on it.
    width: u32,
    content_size: u32,
    lang: Lang,
    /// The whole transcript policy: fold, step grouping and the live-process
    /// rules all change how tall a turn draws.
    policy: TranscriptPolicy,
    /// Extra children interleaved with the rows: compaction markers, the
    /// `/compact` card and pending steers.
    ///
    /// They are not rows of the plan, so adding one shifts the CHILD index of
    /// every row after it. The built-row map is keyed by child, so a change here
    /// must retire the cache and re-measure once rather than assign a
    /// neighbour's height to a row.
    extras: usize,
    compact: bool,
}

impl TranscriptShape {
    /// Whether two sessions' rows would lay out the same way.
    fn same_geometry(&self, other: &Self) -> bool {
        self.width == other.width && self.same_geometry_except_width(other)
    }

    /// The same question without the width: a drag changes the width every
    /// pointer move, and re-measuring the transcript on each of those frames is
    /// exactly what the window is meant to avoid.
    fn same_geometry_except_width(&self, other: &Self) -> bool {
        self.content_size == other.content_size
            && self.lang == other.lang
            && self.policy == other.policy
            && self.extras == other.extras
            && self.compact == other.compact
    }
}

/// What the cache could reuse this frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Prepared {
    /// Every cached height is valid; the last frame's painted bounds are too.
    Exact,
    /// The heights are valid but the ROWS MOVED (a paged window was prepended
    /// or trimmed, or the session changed to a remembered layout), so last
    /// frame's child bounds address different rows. Decide visibility from the
    /// heights instead.
    Stale,
    /// Nothing was reusable: every row must be built to be measured. This is
    /// the one frame a new session (or a new width or font) costs.
    MeasureAll,
}

impl TranscriptLayout {
    /// Ask for one exact re-measure on the next frame (a width drag ended).
    pub(crate) fn request_remeasure(&mut self) {
        self.remeasure = true;
    }

    /// Reconcile the cache with the session about to be drawn.
    ///
    /// Three transitions are cheap and one is not. A plain append (a new turn)
    /// extends the table. A paged window prepended at the front SHIFTS the
    /// measured heights, so only the new page needs building. A session switch
    /// restores that session's last layout when its geometry still matches.
    /// Only a genuinely new session or geometry re-measures every row once.
    fn prepare(
        &mut self,
        shape: TranscriptShape,
        loaded_from: usize,
        rows: usize,
        freeze_width: bool,
    ) -> Prepared {
        if std::mem::take(&mut self.remeasure) {
            self.shape = Some(shape);
            self.loaded_from = loaded_from;
            self.heights = vec![None; rows];
            self.anchor = None;
            #[cfg(test)]
            LAYOUT_RESETS.with(|resets| resets.set(resets.get() + 1));
            return Prepared::MeasureAll;
        }
        let mut stale = false;
        // A resize drag changes the width every frame; the heights measured at
        // the PREVIOUS width are kept for the duration, and the rows on screen
        // re-measure themselves as they rebuild. The commit asks for the exact
        // pass.
        let frozen = freeze_width
            && self.shape.as_ref().is_some_and(|current| {
                current.session == shape.session && current.same_geometry_except_width(&shape)
            });
        if self.shape.as_ref() != Some(&shape) && !frozen {
            if let Some(old) = self.shape.take() {
                self.saved
                    .retain(|(saved, _, _)| saved.session != old.session);
                self.saved.insert(
                    0,
                    (old, self.loaded_from, std::mem::take(&mut self.heights)),
                );
                self.saved.truncate(SAVED_LAYOUTS);
            }
            let restored = self.saved.iter().position(|(saved, _, _)| {
                saved.session == shape.session && saved.same_geometry(&shape)
            });
            match restored {
                Some(index) => {
                    let (saved_shape, saved_from, heights) = self.saved.remove(index);
                    self.shape = Some(TranscriptShape {
                        session: shape.session,
                        ..saved_shape
                    });
                    self.loaded_from = saved_from;
                    self.heights = heights;
                    self.anchor = None;
                    stale = true;
                }
                None => {
                    self.shape = Some(shape);
                    self.loaded_from = loaded_from;
                    self.heights = vec![None; rows];
                    self.anchor = None;
                    #[cfg(test)]
                    LAYOUT_RESETS.with(|resets| resets.set(resets.get() + 1));
                    return Prepared::MeasureAll;
                }
            }
        }
        // A paged read moves the window's front: the rows that were measured are
        // the SAME rows, shifted by a known number, so their heights carry over.
        let delta = self.loaded_from as isize - loaded_from as isize;
        if delta != 0 {
            let timestamp = self.heights.first().copied().flatten();
            let mut messages: Vec<Option<f32>> = if self.heights.is_empty() {
                Vec::new()
            } else {
                self.heights.split_off(1)
            };
            if delta > 0 {
                let added = (delta as usize).min(rows.saturating_sub(1));
                messages.splice(0..0, std::iter::repeat_n(None, added));
            } else {
                let dropped = (-delta) as usize;
                messages.drain(0..dropped.min(messages.len()));
            }
            self.heights = Vec::with_capacity(rows);
            self.heights.push(timestamp);
            self.heights.extend(messages);
            self.loaded_from = loaded_from;
            self.anchor = None;
            stale = true;
        }
        match rows.cmp(&self.heights.len()) {
            std::cmp::Ordering::Less => self.heights.truncate(rows),
            std::cmp::Ordering::Greater => self.heights.resize(rows, None),
            std::cmp::Ordering::Equal => {}
        }
        if stale {
            Prepared::Stale
        } else {
            Prepared::Exact
        }
    }

    /// Take the heights the last painted frame measured.
    ///
    /// Only rows the last frame BUILT can have changed height, and the built
    /// map names their children; a culled row is inside a run spacer whose
    /// height is the arithmetic, not a measurement. Reading back every row's
    /// child - the old shape - walked the whole transcript on every frame.
    pub(crate) fn observe(&mut self, scroll: &ScrollHandle) {
        let built = std::mem::take(&mut self.built);
        for &(row, child) in &built {
            if let Some(bounds) = scroll.bounds_for_item(child)
                && let Some(height) = self.heights.get_mut(row)
            {
                *height = Some(bounds.size.height.as_f32());
            }
        }
        self.built = built;
    }

    /// Record where this frame put the rows it built.
    pub(crate) fn record_built(&mut self, built: Vec<(usize, usize)>) {
        self.built = built;
    }

    /// The row indices the last frame built.
    pub(crate) fn built_rows(&self) -> std::collections::HashSet<usize> {
        self.built.iter().map(|(row, _)| *row).collect()
    }

    /// The content-space top of one row, by the plan's own arithmetic.
    ///
    /// A jump asks for this instead of a child index: with culled rows sharing a
    /// spacer, child indices no longer name rows.
    pub(crate) fn row_top(&self, rows: usize, row: usize) -> f32 {
        let estimate = self.estimate();
        let mut top = TRANSCRIPT_PAD_Y;
        for index in 0..row.min(rows) {
            let row_h = self
                .height(index)
                .filter(|height| *height >= 8.0)
                .unwrap_or(estimate);
            top += row_h + TRANSCRIPT_GAP;
        }
        top
    }

    /// How far the layout moved the anchored row since the last plan.
    ///
    /// Positive means the content above the row grew, so every row below it sits
    /// that much further down. The caller subtracts this from the scroller's
    /// offset, which is what holds the reader's row still while a measured height
    /// above it replaces an estimate. The walk is the plan's own arithmetic, so
    /// the two agree row for row.
    pub(crate) fn anchor_delta(&mut self) -> Option<f32> {
        let anchor = self.anchor.take()?;
        if anchor.index == 0 || anchor.index > self.heights.len() {
            return None;
        }
        let estimate = self.estimate();
        let mut top = TRANSCRIPT_PAD_Y;
        for index in 0..anchor.index {
            let height = self
                .heights
                .get(index)
                .copied()
                .flatten()
                .filter(|height| *height >= 8.0)
                .unwrap_or(estimate);
            top += height + TRANSCRIPT_GAP;
        }
        let delta = top - anchor.top;
        (delta.abs() >= 0.5).then_some(delta)
    }

    /// Adopt one session's measured rows for another that renders the same.
    ///
    /// A branch holds the messages of the conversation it was cut from, at the
    /// same width, content size and policy, so every height already measured for
    /// the source is the height the branch's row will take. Without this the
    /// branch is a genuinely NEW session: the first frame finds no cache, falls
    /// back to `MeasureAll`, and builds every row of a long chat - the visible
    /// stall right after the click.
    pub(crate) fn adopt(&mut self, from: &str, to: &str) {
        let source = if self
            .shape
            .as_ref()
            .is_some_and(|shape| shape.session == from)
        {
            self.shape
                .clone()
                .map(|shape| (shape, self.loaded_from, self.heights.clone()))
        } else {
            None
        }
        .or_else(|| {
            self.saved
                .iter()
                .find(|(shape, _, _)| shape.session == from)
                .cloned()
        });
        let Some((shape, loaded_from, heights)) = source else {
            return;
        };
        if heights.is_empty() {
            return;
        }
        let adopted = TranscriptShape {
            session: to.to_string(),
            ..shape
        };
        self.saved
            .retain(|(saved, _, _)| saved.session != adopted.session);
        self.saved.insert(0, (adopted, loaded_from, heights));
        self.saved.truncate(SAVED_LAYOUTS);
    }

    /// A row height to use before a row has ever been painted.
    ///
    /// The average of what HAS been measured is a far better placeholder than a
    /// constant for the scrollbar, and it is only ever used to place rows a
    /// frame has chosen not to build.
    fn estimate(&self) -> f32 {
        let mut total = 0.0;
        let mut count = 0usize;
        for height in self.heights.iter().flatten() {
            total += height;
            count += 1;
        }
        if count == 0 {
            64.0
        } else {
            (total / count as f32).clamp(24.0, 240.0)
        }
    }

    /// The cached height of one row.
    fn height(&self, index: usize) -> Option<f32> {
        self.heights.get(index).copied().flatten()
    }

    /// The row the viewport's top edge falls in, by the plan's own arithmetic.
    fn row_at(&self, rows: usize, view_top: f32) -> usize {
        let estimate = self.estimate();
        let mut top = TRANSCRIPT_PAD_Y;
        for index in 0..rows {
            let row_h = self
                .height(index)
                .filter(|height| *height >= 8.0)
                .unwrap_or(estimate);
            if top + row_h > view_top {
                return index;
            }
            top += row_h + TRANSCRIPT_GAP;
        }
        rows.saturating_sub(1)
    }
}

/// Whether a message row carries images.
///
/// An image gallery can change a row's height AFTER it was measured, when a
/// data URL finishes decoding, so such a row is never culled.
fn has_images(session: &Session, index: usize) -> bool {
    index > 0
        && session
            .messages
            .get(index - 1)
            .is_some_and(|message| !message.images.is_empty())
}

/// The marks a rail frame builds, as `(first, end)` over the turn ordinals.
///
/// The marks sit on a uniform pitch, so the window is arithmetic rather than a
/// scan: three marks of overdraw on each side keep a small scroll from revealing
/// a gap, and the two spacers around the band keep the track's full height.
fn rail_marks_window(count: usize, top: f32, view: f32, overflow: bool) -> (usize, usize) {
    if !overflow || view <= 0.0 {
        return (0, count);
    }
    let pitch = theme::TURN_PITCH;
    let inset = theme::TURN_RAIL_INSET;
    let lead = 3.0;
    let first = (((top - inset) / pitch).floor() - lead).max(0.0) as usize;
    let end = (((top + view - inset) / pitch).ceil() + lead + 1.0).max(0.0) as usize;
    let first = first.min(count);
    (first, end.min(count).max(first))
}

/// Push the run of culled rows accumulated so far as one spacer.
///
/// A run always sits between two built rows (the timestamp row and the tail are
/// always built), so the original layout spent `len + 1` flex gaps around it
/// while the spacer spends two. The spacer therefore carries the rows' heights
/// plus `len - 1` gaps; counting one gap per row overcounted the transcript by
/// one gap per run.
fn flush_run(children: &mut Vec<AnyElement>, height: &mut f32, rows: &mut usize) {
    if *rows > 0 {
        let run = *height + TRANSCRIPT_GAP * rows.saturating_sub(1) as f32;
        children.push(transcript_spacer(run.max(0.0)));
        *height = 0.0;
        *rows = 0;
    }
}

/// A row kept at its measured height without building its contents.
fn transcript_spacer(height: f32) -> AnyElement {
    div()
        .flex_none()
        .w_full()
        .h(px(height.max(0.0)))
        .into_any_element()
}

/// Rows this close to the viewport are built too, so a small scroll never
/// reveals an empty frame.
const TRANSCRIPT_OVERDRAW: f32 = 1000.0;
/// The scroller's top padding and the gap between rows, in one definition:
/// the window's geometry maths and the element tree must agree.
const TRANSCRIPT_PAD_Y: f32 = 24.0;
const TRANSCRIPT_GAP: f32 = 22.0;
/// How many sessions keep their measured layout for a fast switch back.
const SAVED_LAYOUTS: usize = 8;
/// The newest rows are always built: a stream writes into them and a turn's
/// fold state changes at the tail.
const TRANSCRIPT_TAIL_BUILT: usize = 4;
/// How many rows on each side of the row at the viewport's top edge are built.
///
/// A row's first paint is also its first measurement, and the height it lands at
/// replaces the estimate the rows around it were placed by - which moves every
/// row below it. Building by DISTANCE IN ROWS, not only by the pixel band, is
/// what makes that first measurement land while the row is still far off screen:
/// the band's arithmetic is over estimated heights, and in a stretch that was
/// never painted the estimate is all there is, so a pixel band alone lets a row
/// reach the viewport before it has ever been measured.
const TRANSCRIPT_PREFETCH_ROWS: usize = 10;
/// How far from the viewport a row the last paint built is kept built.
///
/// The painted set is the drift backstop for the estimated band: keeping all of
/// it rebuilt a band the reader had already scrolled away from, so it is bounded
/// to a few prefetch widths.
const TRANSCRIPT_PAINTED_ROWS: usize = 40;

// How many message rows the last frame actually built, for the performance
// test. Per-thread, because tests run in parallel inside one process.
#[cfg(test)]
thread_local! {
    static ROWS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Frames that had to re-measure the whole transcript. A paged read or a
    /// switch back must not add one.
    static LAYOUT_RESETS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// The rows the LAST plan built, and the worst plan so far. The opening
    /// draw repaints several times while the tail settles, so the cumulative
    /// row count says little; the plan's own size is the fact that must stay
    /// bounded.
    static PLAN_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static PLAN_BUILDS_MAX: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The message rows built so far on this thread.
#[cfg(test)]
pub(crate) fn transcript_rows_built() -> usize {
    ROWS_BUILT.with(|built| built.get())
}

/// How many frames re-measured the whole transcript on this thread.
#[cfg(test)]
pub(crate) fn transcript_layout_resets() -> usize {
    LAYOUT_RESETS.with(|resets| resets.get())
}

/// Start the largest-plan counter over, for a test that pins its own window.
#[cfg(test)]
pub(crate) fn reset_transcript_plan_builds() {
    PLAN_BUILDS_MAX.with(|builds| builds.set(0));
}

/// The rows the last plan built, and the largest plan seen on this thread.
#[cfg(test)]
pub(crate) fn transcript_plan_builds() -> (usize, usize) {
    (
        PLAN_BUILDS.with(|builds| builds.get()),
        PLAN_BUILDS_MAX.with(|builds| builds.get()),
    )
}

/// The presentation facts every row of one frame shares.
///
/// A transcript resolves its settings once per frame: the policy, whether the
/// usage figure is suppressed, the content font size and the markdown style all
/// describe the same repaint, and asking per row turned a long conversation into
/// hundreds of resolutions and style allocations per frame.
struct RowChrome<'a> {
    /// How much of a completed turn the transcript view shows.
    policy: TranscriptPolicy,
    /// Whether the Compact performance preference hides the footer's usage.
    compact_usage: bool,
    /// The content font size the row's type scale derives from.
    content_size: u32,
    /// The markdown style every text view in this frame copies.
    style: &'a TextViewStyle,
}

/// One step body to draw: what it says, and where it sits.
///
/// The slot is what keys its parsed markdown, so it has to travel with the text
/// that fills it (see [super::shell::BodySlot]).
struct StepBody<'a> {
    /// The message and tool this body belongs to, and whether it is the output.
    slot: BodySlot,
    /// The measured IN / OUT label.
    label: &'static str,
    /// The payload to paint.
    text: &'a str,
    /// The code language, when the step carries one.
    lang: Option<&'static str>,
}

/// The state of the TURN one transcript row belongs to.
///
/// A turn can hold two assistant rows when a steer landed mid-turn, so "is this
/// turn settled?" and "is this the row still being written?" are separate
/// facts: the settled policy decides how much detail a finished turn keeps, and
/// only the newest row of the live turn may claim the "Running…" line.
#[derive(Clone, Copy, Default)]
struct RowTurn {
    /// The fold policy treats this row's turn as settled.
    settled: bool,
    /// The live turn is still writing into this row.
    writing: bool,
}

/// The durable identity of one transcript row.
///
/// The session and its loading floor are here beside the local index because
/// image caching keys on the GLOBAL row slot: paging shifts local indices but
/// never the global one.
#[derive(Clone, Copy)]
struct MessageSlot<'a> {
    session: &'a str,
    loaded_from: usize,
    index: usize,
}

/// One stored image inside a message gallery.
#[derive(Clone, Copy)]
struct StoredImage<'a> {
    session: &'a str,
    slot: usize,
    index: usize,
    selector: &'a str,
    url: &'a str,
    compact: bool,
}

impl Shell {
    /// The reference's own markdown scale, measured from its theme tokens.
    ///
    /// Headings are additive there - h1 21px, h2 19px, h3 18px and h4 the
    /// body size, each plus `content - 14` - while table cells sit at the
    /// secondary size and code blocks keep the fixed 11px/19px the reference
    /// pins. Every other field keeps its default, which folds the active theme
    /// in; only the highlight theme and the `is_dark` flag are named here so a
    /// dark window does not get light code colours.
    pub(crate) fn markdown_style(&self) -> TextViewStyle {
        let content = self.state.draft().global.general.content_font_size;
        let dark = theme::is_dark();
        let table = |weight: Option<FontWeight>| {
            let cell = StyleRefinement::default()
                .text_size(px(theme::small_size_at(content)))
                .line_height(px(theme::table_line_at(content)));
            match weight {
                Some(weight) => cell.font_weight(weight),
                None => cell,
            }
        };
        TextViewStyle {
            heading_base_font_size: px(theme::body_size_at(content)),
            heading_font_size: Some(Arc::new(move |level, _base| {
                px(theme::heading_size_at(content, level))
            })),
            table: table(None),
            table_head: table(Some(FontWeight::MEDIUM)),
            table_cell: table(None),
            // The reference writes a code block in its code face
            // (`--ds-font-family-code`), so the block asks for the same face the
            // trajectory's tool rows use instead of inheriting the UI one.
            code_block: StyleRefinement::default()
                .text_size(px(theme::CODE_BLOCK_SIZE))
                .line_height(px(theme::CODE_LINE))
                .font_family(theme::CODE_FONT),
            highlight_theme: if dark {
                HighlightTheme::default_dark()
            } else {
                HighlightTheme::default_light()
            },
            is_dark: dark,
            ..TextViewStyle::default()
        }
    }

    /// Which message rows this frame must build.
    ///
    /// `Some(height)` culls the row to a same-sized spacer; `None` builds it.
    /// Only the rows inside the PREFETCH BAND are built: the visible area plus
    /// TRANSCRIPT_OVERDRAW above and below, plus row 0 and the newest few. A row
    /// outside the band is a spacer at its measured height, or at the
    /// transcript's estimate while it has never been measured - so no frame ever
    /// has to lay out the whole history.
    fn transcript_plan(
        &self,
        session: &Session,
        rows: usize,
        content_size: u32,
        compact: bool,
        policy: TranscriptPolicy,
    ) -> Vec<Option<f32>> {
        let mut layout = self.transcript_layout.borrow_mut();
        let prepared = layout.prepare(
            TranscriptShape {
                session: session.id.clone(),
                width: self.chat_w().to_bits(),
                content_size,
                lang: self.state.lang,
                policy,
                extras: session.compactions.len()
                    + usize::from(session.compact_command.is_some())
                    + self.state.pending_steers(&session.id).len(),
                compact,
            },
            session.loaded_from,
            rows,
            self.chat_drag.is_some() || self.sidebar_drag.is_some(),
        );
        // One prefetch band for every state. A row inside the band is built; a
        // row outside it is a spacer at its MEASURED height when it has one and
        // at the transcript's estimate when it does not. Unmeasured rows are no
        // longer forced to build: doing that made the first frame of a long chat
        // - and every frame after a paging shift - lay out the whole history.
        layout.observe(&self.transcript_scroll);
        let view = self.transcript_scroll.bounds();
        let view_h = f32::from(view.size.height);
        let view_top = -f32::from(self.transcript_scroll.offset().y);
        let estimate = layout.estimate();
        // The rows the last paint BUILT are the only ones whose position was
        // TRUE: `top` below is arithmetic over cached heights, and a row that
        // was never measured is placed by the average. Those rows are built
        // again whatever the arithmetic says, which is what stops a visible row
        // from blinking into a blank spacer while the reader scrolls. A stale
        // plan's map names rows that moved, so only the exact case uses it.
        let painted = matches!(prepared, Prepared::Exact);
        let painted_before = if painted {
            layout.built_rows()
        } else {
            std::collections::HashSet::new()
        };
        // The rows the reader is at, and a fixed number of rows on each side of
        // them, built whatever the estimates say: the first paint of a row is its
        // first measurement, and measuring it while it is on screen moves every
        // row below it under the reader's eyes.
        let nearest = layout.row_at(rows, view_top);
        let prefetch = |index: usize| index.abs_diff(nearest) <= TRANSCRIPT_PREFETCH_ROWS;
        let mut plans = Vec::with_capacity(rows);
        let mut anchor = None;
        let mut top = TRANSCRIPT_PAD_Y;
        for index in 0..rows {
            let measured = layout.height(index).filter(|height| *height >= 8.0);
            let row_h = measured.unwrap_or(estimate);
            let forced = index == 0 || index + TRANSCRIPT_TAIL_BUILT >= rows;
            let in_band = view_h > 0.0
                && top + row_h > view_top - TRANSCRIPT_OVERDRAW
                && top < view_top + view_h + TRANSCRIPT_OVERDRAW;
            // A row the last paint BUILT is kept only while it is still near
            // the viewport in row terms: keeping every previously built row
            // rebuilt the band the tail jump left behind.
            let painted_near = painted_before.contains(&index)
                && index.abs_diff(nearest) <= TRANSCRIPT_PAINTED_ROWS;
            // An image row keeps building: its gallery can grow when a data URL
            // finishes decoding, so a spacer would go stale.
            let build =
                forced || has_images(session, index) || in_band || painted_near || prefetch(index);
            // The row the reader is reading: the first one whose span reaches the
            // viewport's top edge. Its painted position is what the next plan
            // holds still (see `anchor_delta`).
            if anchor.is_none() && view_h > 0.0 && top + row_h > view_top {
                anchor = Some(Anchor { index, top });
            }
            // A row outside the band is a spacer at its MEASURED height, or at
            // the estimate while it has never been measured: pushing `measured`
            // here would push None, which the consumer reads as "build it", and
            // the whole history came back.
            plans.push(if build { None } else { Some(row_h) });
            top += row_h + TRANSCRIPT_GAP;
        }
        layout.anchor = anchor;
        #[cfg(test)]
        {
            let builds = plans.iter().filter(|plan| plan.is_none()).count();
            PLAN_BUILDS.with(|last| last.set(builds));
            PLAN_BUILDS_MAX.with(|worst| worst.set(worst.get().max(builds)));
        }
        plans
    }

    /// The scrolling conversation.
    pub(crate) fn render_transcript(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(session) = self.state.active_session() else {
            return self.empty_state("empty.none").into_any_element();
        };
        if session.messages.is_empty() {
            // The reference draws its hero in the composer stack instead, so a
            // blank session leaves the transcript itself empty.
            return div().into_any_element();
        }
        let opened_at = crate::state::stamp(session.created_at);
        let mut rows: Vec<AnyElement> = Vec::new();
        rows.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .h(px(24.0))
                .px(px(8.0))
                .rounded(px(999.0))
                .border_1()
                .border_color(rgb(theme::border_soft()))
                .bg(rgb(theme::new_session_fill()))
                // The session's opening instant, when the record carries one.
                // `stamp(0)` is an absent instant and reads as empty, so the
                // chip draws the copy control alone rather than 1970.
                .when(!opened_at.is_empty(), |chip| {
                    chip.child(icon(IconName::Clock, 11.0, theme::faint()))
                        .child(txt(opened_at, theme::CHIP_SIZE, theme::faint()))
                })
                .child(
                    div()
                        .id("copy-transcript")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme::hover())))
                        .child(icon(IconName::Copy, 12.0, theme::faint()))
                        .child(txt(
                            self.state.lang.tr("msg.copy"),
                            theme::CHIP_SIZE,
                            theme::faint(),
                        ))
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            let text = this.state.transcript_text();
                            if text.is_empty() {
                                return;
                            }
                            cx.write_to_clipboard(gpui_kit::gpui::ClipboardItem::new_string(text));
                            let copied = this.state.lang.tr("chat.copied");
                            this.state.notice(copied);
                            cx.notify();
                        })),
                )
                .into_any_element(),
        );
        // `foldCompletedTurns` folds every closed turn but never the one still
        // streaming, so the last turn stays open while it runs.
        //
        // One settings resolution and one markdown style serve the whole frame:
        // `effective()` clones a resolved workspace, and the style allocates its
        // heading closure, so asking once per row made a long conversation pay
        // hundreds of clones on every repaint.
        let effective = self.state.settings.effective();
        let style = self.markdown_style();
        let chrome = RowChrome {
            policy: effective.transcript_view,
            compact_usage: effective.performance_usage == "compact",
            content_size: self.state.draft().global.general.content_font_size,
            style: &style,
        };
        let folded = chrome.policy.fold_completed_turns;
        let live = self
            .state
            .active_id
            .as_deref()
            .is_some_and(|id| self.state.is_streaming(id));
        // The frame's window: rows near the viewport and the newest ones are
        // built; every other row paints as a spacer of its measured height, so
        // the cost of a repaint follows the viewport, not the transcript.
        let rows_len = 1 + session.messages.len();
        let plans = self.transcript_plan(
            session,
            rows_len,
            chrome.content_size,
            chrome.compact_usage,
            chrome.policy,
        );
        // The scroller's children are now the BUILT rows plus one spacer per
        // run of culled rows, so a frame costs the viewport rather than the
        // history. The timestamp row (child 0) is always painted; its row is
        // recorded so its height is still measured.
        let mut children = rows;
        let mut built: Vec<(usize, usize)> = vec![(0, 0)];
        // A run's heights and row count are accumulated here; flush_run turns
        // them into one spacer whose height is exact (see its own note).
        let mut spacer = 0.0f32;
        let mut spacer_rows = 0usize;
        let last = session.messages.len().saturating_sub(1);
        // Where the reference anchors a compaction marker: at the checkpoint
        // EVENT's sequence, which is appended after the shadowed span and the
        // retained tail, and BEFORE anything the reader adds later. bsh records
        // the transcript length at commit (`record.after`), so the marker is
        // drawn after that many messages. A legacy record (`after == 0`) draws
        // at the end, which is still the slot the reader looks at right after
        // the command; a boundary-based placement would hide it above a tail
        // they are not looking at.
        let mut markers: Vec<(usize, usize, &crate::model::CompactionRecord)> = session
            .compactions
            .iter()
            .enumerate()
            .map(|(marker, record)| {
                (
                    crate::state::compaction_marker_position(
                        record,
                        session.messages.len(),
                        session.loaded_from,
                    ),
                    marker,
                    record,
                )
            })
            .collect();
        markers.sort_by_key(|(position, _, _)| *position);
        let mut pending = markers.into_iter().peekable();
        // One scan for the newest PROMPT, so no row has to look ahead over the
        // messages below it to decide whether its action row is revealed. A
        // steering row is not a prompt: it does not push the prompt above it
        // out of the newest slot.
        let last_user = session
            .messages
            .iter()
            .rposition(|message| message.role == Role::User && !message.steering);
        for (index, message) in session.messages.iter().enumerate() {
            while pending
                .peek()
                .is_some_and(|(position, _, _)| *position <= index)
            {
                flush_run(&mut children, &mut spacer, &mut spacer_rows);
                let (_, marker, record) = pending.next().expect("the marker just peeked");
                children.push(
                    self.compaction_row(record, marker, &chrome, cx)
                        .into_any_element(),
                );
            }
            if let Some(height) = plans.get(index + 1).copied().flatten() {
                // A culled row joins the run being accumulated; the gap
                // arithmetic is finished at the flush.
                spacer += height;
                spacer_rows += 1;
                continue;
            }
            flush_run(&mut children, &mut spacer, &mut spacer_rows);
            let settled = folded && !(live && index == last);
            // ONE running indicator per turn: after a steer the turn holds two
            // assistant rows, and both would otherwise report "Running…" while
            // only the newest is still writing.
            let row = RowTurn {
                settled,
                writing: live && index == last,
            };
            built.push((index + 1, children.len()));
            children.push(
                self.message_row(
                    MessageSlot {
                        session: &session.id,
                        loaded_from: session.loaded_from,
                        index,
                    },
                    message,
                    row,
                    last_user,
                    &chrome,
                    cx,
                )
                .into_any_element(),
            );
        }
        // Markers committed at (or beyond) the current end, and legacy records,
        // still read after the last message.
        for (_, marker, record) in pending {
            flush_run(&mut children, &mut spacer, &mut spacer_rows);
            children.push(
                self.compaction_row(record, marker, &chrome, cx)
                    .into_any_element(),
            );
        }
        // The `/compact` command card is the reference's own row while it runs
        // and after any outcome that produced no checkpoint: title "compact",
        // the running label, or the outcome text. A landed checkpoint clears
        // it and the marker above takes its place.
        if let Some(command) = &session.compact_command {
            flush_run(&mut children, &mut spacer, &mut spacer_rows);
            children.push(
                self.compact_command_row(command, &chrome)
                    .into_any_element(),
            );
        }
        // A steered message shows in the conversation IMMEDIATELY, before the
        // running step takes it: the reference keeps it in the next-step inbox
        // and renders it as a pending steering bubble, which is how the reader
        // sees their interjection land. The durable row replaces it when the
        // `Steered` delivery arrives.
        for queued in self.state.pending_steers(&session.id) {
            flush_run(&mut children, &mut spacer, &mut spacer_rows);
            children.push(
                self.pending_steer_row(&session.id, queued, cx)
                    .into_any_element(),
            );
        }
        // A run that ends the list is complete: the trailing rows are always
        // built, so this only closes a transcript shorter than the tail window.
        flush_run(&mut children, &mut spacer, &mut spacer_rows);
        // The next frame's measurements read back through this map: only built
        // rows have a child, and only built rows can change height.
        self.transcript_layout.borrow_mut().record_built(built);
        // The reference puts a turn-jump rail down the transcript's right edge.
        // The scroll handle records each child's painted bounds, so a tick can jump
        // to a measured row without knowing any row's height up front.
        let turns = self.turn_indices();
        // `if (items.length < 2) return null`, and `@container (width <= 900px)`
        // hides the frame. The container is the conversation column, measured
        // from the window; before the first frame it is not narrow.
        let narrow = self.conversation_w > px(0.0)
            && self.conversation_w <= px(theme::TURN_RAIL_MIN_CONTAINER);

        // A clicked mark stays the long one until the reader takes the wheel:
        // near the end the jump clamps, and the turn-at-top rule would light
        // the last mark instead of the one the reader chose.
        let active = self.rail_pinned.or_else(|| self.visible_turn(&turns));
        let last_ordinal = turns.len().saturating_sub(1);
        // Measured (TurnNavigator): a 28px frame parked 12px off the transcript's
        // right edge, capped at `min(band - 64, 420)` and scrolled when the marks
        // overflow. A mark is a 10px slot holding a 2px x 20px bar, right-aligned,
        // drawn at 60% while idle (border-l4), 90% on hover (label-tertiary) and
        // 100% in label-primary for the turn at the top.
        // The frame is exactly this tall, and the track with it: a max_h did not
        // cap the column (a flex child grew past it), so the marks were painted
        // below the frame's own box - and a mark outside its box cannot be
        // clicked. The height is computed here because the scroller needs it now.
        let marks_h = theme::TURN_RAIL_INSET * 2.0 + theme::TURN_PITCH * turns.len() as f32;
        let frame_h = marks_h.min(theme::TURN_RAIL_MAX_H);
        // The marks are a uniform 10px pitch, so the visible band is arithmetic
        // rather than a measurement. A mark outside it paints as a same-sized
        // blank: a hundred-turn conversation used to build a hundred tick
        // elements (hover groups, ids, click handlers) on every frame although
        // the 420px frame could only ever show forty-two of them.
        let rail_overflow = marks_h > theme::TURN_RAIL_MAX_H;
        let rail_view_h = f32::from(self.rail_scroll.bounds().size.height);
        let rail_top = -f32::from(self.rail_scroll.offset().y);
        // The marks are a uniform pitch, so the visible window is arithmetic:
        // the frame used to build a same-sized blank for every mark outside it,
        // which still cost one element per turn.
        let (rail_first, rail_end) =
            rail_marks_window(turns.len(), rail_top, rail_view_h, rail_overflow);
        let track = div()
            .debug_selector(|| "turn-rail-track".to_string())
            .id("turn-rail-track")
            .flex_none()
            .h(px(frame_h))
            // `RAIL_INSET_PX`: the mark column pads each end of the frame.
            .py(px(theme::TURN_RAIL_INSET))
            .overflow_y_scroll()
            .track_scroll(&self.rail_scroll)
            .flex()
            .flex_col()
            .items_end()
            .children({
                let mut marks: Vec<AnyElement> = Vec::new();
                // A run of marks outside the window shares one spacer, which
                // keeps the track's scroll height: the pitch is uniform, so the
                // jump below addresses a mark by arithmetic, not by child index.
                if rail_first > 0 {
                    marks.push(
                        div()
                            .flex_shrink_0()
                            .w(px(theme::TURN_RAIL_W))
                            .h(px(theme::TURN_PITCH * rail_first as f32))
                            .into_any_element(),
                    );
                }
                for (turn, index) in turns.iter().enumerate().take(rail_end).skip(rail_first) {
                    let on = active == Some(turn);
                    // The mark's ordinal is not a row: a turn's row is 1 + its
                    // message index (row 0 is the timestamp). Passing the
                    // ordinal landed every jump short by the rows above it.
                    let row = *index + 1;
                    let group = SharedString::from(format!("turn-{turn}"));
                    let bar_group = group.clone();
                    let is_last = turn == last_ordinal;
                    marks.push(
                        div()
                            .debug_selector(|| format!("turn-tick-{turn}"))
                            .id(SharedString::from(format!("turn-tick-{turn}")))
                            .group(group)
                            // The reference positions its marks absolutely; in a flex
                            // column with 1 as the default shrink they would squeeze to
                            // fit the 420 cap instead of overflowing into the scroller.
                            .flex_shrink_0()
                            .w(px(theme::TURN_RAIL_W))
                            .h(px(theme::TURN_PITCH))
                            .flex()
                            .items_center()
                            .justify_end()
                            .cursor_pointer()
                            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                                // `TurnMark` previews on pointer move and the frame
                                // clears it on leave; a mark's own leave is the same
                                // observable here.
                                if *hovered {
                                    this.rail_hover = Some(turn);
                                } else if this.rail_hover == Some(turn) {
                                    this.rail_hover = None;
                                }
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .debug_selector(|| format!("turn-bar-{turn}"))
                                    .h(px(2.0))
                                    .w(px(if on { 20.0 } else { 12.0 }))
                                    .rounded(px(2.0))
                                    .bg(rgb(if on { theme::text() } else { theme::border() }))
                                    .when(!on, |bar| {
                                        bar.group_hover(bar_group, |s| {
                                            s.w(px(18.0)).bg(rgb(theme::faint()))
                                        })
                                    }),
                            )
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.rail_pinned = Some(turn);
                                this.jump_to_turn(row, is_last);
                                cx.notify();
                            }))
                            .into_any_element(),
                    );
                }
                if rail_end < turns.len() {
                    marks.push(
                        div()
                            .flex_shrink_0()
                            .w(px(theme::TURN_RAIL_W))
                            .h(px(theme::TURN_PITCH * (turns.len() - rail_end) as f32))
                            .into_any_element(),
                    );
                }
                marks
            });
        // Measured: the navigator overlays the column at `right: 12px`, so the
        // transcript keeps its full width underneath it. The frame is the
        // positioned box the marks scroll in and the preview card hangs off;
        // `TurnNavigator` renders both from the frame, so the card is never
        // clipped by the scroller.
        let offset = f32::from(self.rail_scroll.offset().y);
        // `rail_hover` holds the mark's ORDINAL in the rail (that is what the
        // hook stores), while `turns` holds MESSAGE indices. Searching `turns`
        // for an ordinal only ever matched even marks, so every odd mark - the
        // newest one always among them - drew no card at all.
        let preview = self.rail_hover.and_then(|ordinal| {
            let turn = *turns.get(ordinal)?;
            // The card tracks the hovered mark's centre within the frame
            // (`--turn-preview-center`).
            let centre = theme::TURN_RAIL_INSET
                + theme::TURN_PITCH * ordinal as f32
                + theme::TURN_PITCH / 2.0
                + offset;
            Some((turn, centre))
        });
        let frame = div()
            .debug_selector(|| "turn-rail-frame".to_string())
            .relative()
            .w(px(theme::TURN_RAIL_W))
            .flex()
            .flex_col()
            .child(track)
            .children(preview.map(|(turn, centre)| self.turn_preview(turn, centre, frame_h)));
        // A single turn has nothing to navigate between, and the reference hides
        // the whole frame under 900px of conversation width.
        let rail = (turns.len() >= 2 && !narrow).then(|| {
            div()
                .debug_selector(|| "turn-rail".to_string())
                .id("turn-rail")
                .absolute()
                .top_0()
                .bottom_0()
                .right(px(theme::TURN_RAIL_RIGHT))
                .w(px(theme::TURN_RAIL_W))
                .flex()
                .flex_col()
                .items_end()
                .justify_center()
                .child(frame)
                .into_any_element()
        });
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_row()
            .relative()
            .child(
                div()
                    .debug_selector(|| "transcript".to_string())
                    .id("transcript")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.transcript_scroll)
                    // The wheel is taken here rather than by the scroller: the
                    // delta becomes a target the frame loop eases towards, and
                    // taking it also stops the tail-follow from pinning the
                    // transcript back to the newest message.
                    .on_scroll(cx.listener(chat_wheel))
                    .on_scroll(cx.listener(|_this, _event, _window, cx| cx.notify()))
                    // Copy on selection: the press records where it started, and
                    // a release that travelled far enough takes the window's
                    // selection to the clipboard. A click is not a selection, so
                    // it writes nothing even when an older selection is on screen.
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _window, _cx| {
                            this.selection_start = Some(event.position);
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseUpEvent, window, cx| {
                            let Some(start) = this.selection_start.take() else {
                                return;
                            };
                            let dx = event.position.x.as_f32() - start.x.as_f32();
                            let dy = event.position.y.as_f32() - start.y.as_f32();
                            if !super::shell::selection_drag(dx, dy) {
                                return;
                            }
                            if this.copy_selection(window, cx) {
                                cx.notify();
                            }
                        }),
                    )
                    .px(px(theme::INSET))
                    .py(px(TRANSCRIPT_PAD_Y))
                    .flex()
                    .flex_col()
                    .gap(px(TRANSCRIPT_GAP))
                    .children(children),
            )
            .children(rail)
            // The hover preview lives in this relative frame, not inside the
            // scroller: a scroller clips absolute children, so a card hanging off
            // a row would be cut at the viewport edge.
            .children(self.changes_preview_overlay(cx))
            // While a window of older rows is loading, the pane shows the
            // shared busy mark rather than a frame that looks idle. It is an
            // overlay, so it adds no child and the transcript's row arithmetic
            // is unchanged while it shows.
            .when(self.older.is_busy(), |frame| {
                frame.child(
                    div()
                        .debug_selector(|| "older-loading".to_string())
                        .absolute()
                        .top(px(6.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded_full()
                                .bg(rgb(theme::page()))
                                .child(spinner()),
                        ),
                )
            })
            .into_any_element()
    }

    /// The rail's hover preview card, from `TurnNavigator .preview`: at most
    /// `min(300px, container - 120px)` wide and 100px tall, filled with
    /// `bg-layer-1` under `elevation-panel`, holding a one-line 13px/20px strong
    /// prompt over up to three 12px/18px label-caption response lines.
    fn turn_preview(&self, turn: usize, centre: f32, frame_h: f32) -> AnyElement {
        let (prompt, response) = self.turn_preview_texts(turn);
        let prompt = if prompt.is_empty() {
            self.state
                .lang
                .tr("chat.railTurn")
                .replace("{turn}", &turn.to_string())
        } else {
            prompt
        };
        // `top: clamp(0px, calc(var(--turn-preview-center) - 50px), calc(100% - 100px))`
        let top = (centre - theme::TURN_PREVIEW_H / 2.0)
            .clamp(0.0, (frame_h - theme::TURN_PREVIEW_H).max(0.0));
        // `width: min(300px, 100cqw - 120px)`. The frame only exists above a
        // 900px container, where `100cqw - 120px` already exceeds 300, so the
        // measured width is the 300px cap.
        let width = theme::TURN_PREVIEW_W;
        div()
            .debug_selector(|| "turn-preview".to_string())
            .id("turn-preview")
            .absolute()
            .top(px(top))
            // `right: calc(100% + 10px)`
            .right(px(theme::TURN_RAIL_W + theme::TURN_PREVIEW_GAP))
            .w(px(width))
            .max_h(px(theme::TURN_PREVIEW_H))
            .overflow_hidden()
            .rounded(px(theme::RADIUS_LG))
            .bg(rgb(theme::page()))
            .shadow_lg()
            .px(px(12.0))
            .py(px(10.0))
            .child(
                txt(prompt, 13.0, theme::text())
                    .font_weight(FontWeight::MEDIUM)
                    .line_height(px(20.0))
                    .max_h(px(20.0))
                    .overflow_hidden(),
            )
            .when(!response.is_empty(), |card| {
                card.child(
                    txt(response, 12.0, theme::faint())
                        .line_height(px(18.0))
                        .max_h(px(54.0))
                        .mt(px(4.0))
                        .overflow_hidden(),
                )
            })
            .into_any_element()
    }

    /// The rail item's two previews (`turn-navigation.js`): the turn's user
    /// prompt and the last assistant text in the turn that has any - the
    /// reference takes `loaded.findLast((node) => responseText(node) !== "")`.
    fn turn_preview_texts(&self, turn: usize) -> (String, String) {
        let Some(session) = self.state.active_session() else {
            return (String::new(), String::new());
        };
        let end = self
            .turn_indices()
            .iter()
            .find(|index| **index > turn)
            .copied()
            .unwrap_or(session.messages.len());
        let prompt = session
            .messages
            .get(turn)
            .filter(|message| message.role == Role::User)
            .map(|message| {
                rail_preview(
                    std::slice::from_ref(&message.text),
                    theme::TURN_PREVIEW_PROMPT,
                )
            })
            .unwrap_or_default();
        let response = session
            .messages
            .get(turn..end)
            .unwrap_or_default()
            .iter()
            .rev()
            .find(|message| message.role == Role::Assistant && !message.text.is_empty())
            .map(|message| {
                rail_preview(
                    std::slice::from_ref(&message.text),
                    theme::TURN_PREVIEW_RESPONSE,
                )
            })
            .unwrap_or_default();
        (prompt, response)
    }

    /// The turn whose top is the last one at or above the transcript's top edge.
    pub(crate) fn visible_turn(&self, turns: &[usize]) -> Option<usize> {
        // At the tail the turn in front of the reader is the NEWEST one, even
        // though its top sits below the viewport's: the newest turn is the one
        // the last mark names, and highlighting the turn above it left the last
        // mark permanently dim beside a chat that had already ended.
        if !turns.is_empty() {
            let max = self.transcript_scroll.max_offset().y;
            let at_bottom = max > px(0.0) && self.transcript_scroll.offset().y <= -max + px(1.0);
            if self.following_tail || at_bottom {
                return Some(turns.len() - 1);
            }
        }
        // The row at the viewport's top comes from the SAME cached heights the
        // plan placed the rows with; a child lookup cannot answer it any more,
        // because culled rows share a spacer. A turn's row is 1 + its message
        // index, and the turns ascend, so the answer is a partition point.
        let Some(session) = self.state.active_session() else {
            return turns.first().map(|_| 0);
        };
        let rows = 1 + session.messages.len();
        let view_top = -f32::from(self.transcript_scroll.offset().y);
        let top_row = self.transcript_layout.borrow().row_at(rows, view_top);
        let position = turns.partition_point(|index| *index < top_row);
        if position == 0 {
            turns.first().map(|_| 0)
        } else {
            Some(position - 1)
        }
    }

    /// One transcript row's laid-out top and height, by the plan's arithmetic.
    ///
    /// The window builds only the rows the viewport shows, so a test (or a jump)
    /// asks the layout where a row IS rather than looking for a child index that
    /// no longer names it.
    #[cfg(test)]
    pub(crate) fn transcript_row_span(&self, row: usize) -> Option<(f32, f32)> {
        let session = self.state.active_session()?;
        let rows = 1 + session.messages.len();
        let layout = self.transcript_layout.borrow();
        let top = layout.row_top(rows, row);
        let next = layout.row_top(rows, row + 1);
        Some((top, (next - top - TRANSCRIPT_GAP).max(0.0)))
    }

    /// The plan and tool trajectory for the active session.
    pub(crate) fn render_trajectory(&self, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_trajectory_view(cx)
    }

    #[allow(dead_code)]
    fn render_trajectory_legacy(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(session) = self.state.active_session() else {
            return self.empty_state("empty.none").into_any_element();
        };
        let mut rows: Vec<AnyElement> = Vec::new();
        if let Some(goal) = &session.goal {
            rows.push(
                div()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(theme::border()))
                    .p(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(txt(
                        self.state.lang.tr("pane.goal"),
                        theme::CHIP_SIZE,
                        theme::muted(),
                    ))
                    .child(txt(
                        goal.objective.clone(),
                        theme::body_size_at(self.state.draft().global.general.content_font_size),
                        theme::text(),
                    ))
                    .into_any_element(),
            );
        }
        for item in &session.plan {
            let mark = match item.status {
                PlanStatus::Completed => "✓",
                PlanStatus::InProgress => "●",
                PlanStatus::Pending => "○",
            };
            rows.push(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(glyph(mark, 12.0, theme::muted()))
                    .child(txt(
                        item.text.clone(),
                        theme::body_size_at(self.state.draft().global.general.content_font_size),
                        theme::text(),
                    ))
                    .into_any_element(),
            );
        }
        // Tool rows come from the Parquet trajectory log, paged: the trace of a
        // long run is scrollable without being resident. The in-memory rows are
        // only drawn while nothing is paged yet (a session older than the log).
        let style = self.markdown_style();
        let chrome = RowChrome {
            policy: self.state.settings.effective().transcript_view,
            compact_usage: self.state.settings.effective().performance_usage == "compact",
            content_size: self.state.draft().global.general.content_font_size,
            style: &style,
        };
        if self.trace_rows.is_empty() && session.messages.iter().any(|m| !m.tools.is_empty()) {
            for (index, message) in session.messages.iter().enumerate() {
                for (tool_index, tool) in message.tools.iter().enumerate() {
                    rows.push(
                        self.tool_row(index, tool_index, tool, &chrome, cx)
                            .into_any_element(),
                    );
                }
            }
        } else {
            for (index, row) in self.trace_rows.iter().enumerate() {
                rows.push(self.trace_row(index, row, &chrome, cx).into_any_element());
            }
        }
        if rows.is_empty() {
            return self.empty_state("empty.none").into_any_element();
        }
        div()
            .id("trajectory")
            .debug_selector(|| String::from("trajectory"))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.traj_scroll)
            .on_scroll(cx.listener(traj_wheel))
            .px(px(theme::INSET))
            .py(px(24.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            .children(rows)
            .into_any_element()
    }

    /// One message.
    /// `folded` is the policy a completed turn folds under: the reference's
    /// `foldCompletedTurns` reading, which suppresses a settled turn's live
    /// process while leaving the running turn's rows alone.
    /// One trajectory row read from the log: the same step shape the transcript
    /// draws, keyed by its place in the paged trace rather than by a message.
    fn trace_row(
        &self,
        index: usize,
        row: &crate::history::ToolRow,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let tool = ToolEvent {
            name: row.name.clone(),
            args: row.args.clone(),
            output: row.output.clone(),
            ms: row.ms,
            at: None,
        };
        // A trace row is history: one summary line, opened on a click.
        self.tool_row(usize::MAX - index, 0, &tool, chrome, cx)
    }

    /// The stored pictures of one user row, above its optional text bubble.
    ///
    /// The image value is the durable data URL, not a file name. A lone image
    /// gets the reference `singleFit` box; two or more become 64px cover tiles.
    fn image_gallery(
        &self,
        session: &str,
        slot: usize,
        selector: &str,
        images: &[String],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let compact = images.len() > 1;
        let gallery_selector = format!("{selector}-gallery");
        let mut gallery = div()
            .debug_selector(move || gallery_selector.clone())
            .flex()
            .flex_wrap()
            .justify_end()
            .gap(px(8.0))
            .max_w(relative(1.0));
        for (index, url) in images.iter().enumerate() {
            gallery = gallery.child(self.image_frame(
                StoredImage {
                    session,
                    slot,
                    index,
                    selector,
                    url,
                    compact,
                },
                cx,
            ));
        }
        gallery.into_any_element()
    }

    /// One image frame from a stored data URL, or a quiet broken-image box.
    fn image_frame(&self, stored: StoredImage<'_>, cx: &mut Context<Self>) -> AnyElement {
        let cached = self.transcript_images.borrow_mut().get(
            stored.session,
            stored.slot,
            stored.index,
            stored.url,
        );
        let frame_selector = format!("{}-{}", stored.selector, stored.index);
        let (width, height) = match &cached {
            Some(_) if stored.compact => (IMAGE_TILE, IMAGE_TILE),
            Some(image) => single_fit(image.width, image.height),
            None => (IMAGE_MIN_EDGE, IMAGE_MIN_EDGE),
        };
        let width = if stored.compact {
            IMAGE_TILE
        } else {
            width.max(IMAGE_MIN_EDGE)
        };
        let height = if stored.compact {
            IMAGE_TILE
        } else {
            height.max(IMAGE_MIN_EDGE)
        };
        let frame = super::hairline_all(div())
            .debug_selector(move || frame_selector.clone())
            .flex_none()
            .w(px(width))
            .h(px(height))
            .rounded(px(20.0))
            .border_color(rgb(theme::border_soft()))
            .bg(rgb(theme::hover()))
            .overflow_hidden();
        match cached {
            Some(image) => {
                let opened = image.clone();
                let open_label = self.state.lang.tr("chat.openImage");
                let aria = open_label.clone();
                let tip = open_label.clone();
                frame
                    .id(SharedString::from(format!(
                        "image-frame-{}-{}",
                        stored.slot, stored.index
                    )))
                    .role(gpui_kit::Role::Button)
                    .aria_label(aria)
                    .cursor_pointer()
                    .tooltip_show_delay(std::time::Duration::from_millis(500))
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.image_lightbox = Some(opened.clone());
                        cx.notify();
                    }))
                    .child(
                        img(image.source)
                            .w(px(width))
                            .h(px(height))
                            .object_fit(ObjectFit::Cover),
                    )
                    .into_any_element()
            }
            None => {
                let unavailable = self.state.lang.tr("chat.imageUnavailable");
                let tip = unavailable.clone();
                frame
                    .id(SharedString::from(format!(
                        "image-error-{}-{}",
                        stored.slot, stored.index
                    )))
                    .tooltip_show_delay(std::time::Duration::from_millis(500))
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(IconName::Image, 16.0, theme::faint()))
                    .into_any_element()
            }
        }
    }

    /// One steered message the running turn has not taken yet.
    ///
    /// The reference renders an inbox steering item with the same bubble it
    /// uses for an admitted user row (its `data-pending-steering` bubble), so
    /// the reader sees the interjection immediately; the bubble becomes the
    /// durable row when the step claims it. No action row: there is nothing to
    /// copy or retry until it is part of the conversation.
    fn pending_steer_row(
        &self,
        session: &str,
        queued: &crate::state::Queued,
        cx: &mut Context<Self>,
    ) -> Div {
        let seq = queued.seq;
        let content = self.state.draft().global.general.content_font_size;
        let images = crate::state::attachment_images(&queued.attachments);
        let mut stack = div()
            .max_w(px((self.chat_w() - 2.0 * theme::INSET) * 0.82))
            .flex()
            .flex_col()
            .items_end()
            .gap(px(8.0));
        if !images.is_empty() {
            stack = stack.child(self.image_gallery(
                session,
                usize::MAX - seq as usize,
                &format!("steer-image-{seq}"),
                &images,
                cx,
            ));
        }
        if !queued.text.is_empty() {
            stack = stack.child(
                div()
                    .max_w(relative(1.0))
                    .px(px(16.0))
                    .py(px(10.0))
                    .rounded(px(18.0))
                    .border_1()
                    .border_color(rgb(theme::blend_into(theme::accent(), theme::page(), 0.78)))
                    .bg(linear_gradient(
                        135.0,
                        linear_color_stop(
                            rgba(
                                (theme::blend_into(theme::accent(), theme::page(), 0.88) << 8)
                                    | 0xFF,
                            ),
                            0.0,
                        ),
                        linear_color_stop(
                            rgba(
                                (theme::blend_into(theme::accent(), theme::page(), 0.95) << 8)
                                    | 0xFF,
                            ),
                            1.0,
                        ),
                    ))
                    .child(
                        txt(
                            queued.text.clone(),
                            theme::body_size_at(content),
                            theme::text(),
                        )
                        .line_height(px(theme::bubble_line_at(content))),
                    ),
            );
        }
        div()
            .debug_selector(move || format!("steer-pending-{seq}"))
            .w_full()
            .flex()
            .flex_row()
            .justify_end()
            .child(stack)
    }

    fn message_row(
        &self,
        slot: MessageSlot<'_>,
        message: &ChatMessage,
        turn: RowTurn,
        // The newest prompt in the transcript. A prompt that has a later one
        // below it hides its action row until the pointer is on the turn, which
        // is the reference's own reveal rule for user rows.
        last_user: Option<usize>,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        #[cfg(test)]
        ROWS_BUILT.with(|built| built.set(built.get() + 1));
        let index = slot.index;
        let session = slot.session;
        let loaded_from = slot.loaded_from;
        if message.role == Role::User {
            let size = theme::body_size_at(chrome.content_size);
            let line = theme::bubble_line_at(chrome.content_size);
            // Measured (MessageItem .userRow): a column aligned to the end, 6px
            // between the bubble and its action row. The action row is the
            // reference's clock="start" form - the time FIRST, then copy - and
            // only its owner keeps it in view: a prompt with a later prompt
            // below it hides the row until the pointer is on the turn.
            let group = SharedString::from(format!("user-turn-{index}"));
            let mut actions = self.user_actions(index, message, chrome, cx);
            if last_user != Some(index) {
                actions = actions
                    .opacity(0.0)
                    .group_hover(group.clone(), |style| style.opacity(1.0));
            }
            // Measured (MessageItem): the user stack is capped at 82% of the
            // row, its images sit ABOVE the optional bubble with 8px between
            // them, and the action row follows the stack after 6px. An
            // image-only message has no bubble at all.
            let steering = message.steering;
            let mut stack = div()
                .max_w(px((self.chat_w() - 2.0 * theme::INSET) * 0.82))
                .flex()
                .flex_col()
                .items_end()
                .gap(px(8.0));
            if !message.images.is_empty() {
                stack = stack.child(self.image_gallery(
                    session,
                    loaded_from + index,
                    &format!("user-image-{index}"),
                    &message.images,
                    cx,
                ));
            }
            if !message.text.is_empty() {
                stack = stack.child(
                    // Measured (MessageItem): radius-xl 20 over `10px 16px`,
                    // the bubble fill, `line-height: 22px + delta`, capped at
                    // 100% of the user stack above.
                    div()
                        // The reference draws an admitted steer with the SAME
                        // user bubble it draws a prompt with (its
                        // `data-chat-flow-kind=steering` shares the user
                        // styles), so the only difference is the identity a
                        // test can look up and the turn grouping the flag
                        // drives.
                        .debug_selector(move || {
                            if steering {
                                format!("steer-bubble-{index}")
                            } else {
                                format!("user-bubble-{index}")
                            }
                        })
                        .max_w(relative(1.0))
                        .px(px(16.0))
                        .py(px(10.0))
                        .rounded(px(20.0))
                        .bg(rgb(theme::user_bubble()))
                        .child(
                            // The prompt is the reader's own words: in the
                            // reference every glyph of it is selectable, so the
                            // bubble's text is a registered run rather than a
                            // painted leaf.
                            selectable_txt(
                                ("user-bubble-text", index),
                                message.text.clone(),
                                size,
                                theme::text(),
                                index as u64 * 1024 + 1,
                            )
                            .line_height(px(line)),
                        ),
                );
            }
            // A skill the prompt invoked shows the block the request carried,
            // not only the invocation's name: the reader asked for the skill,
            // and this is the text the model was given.
            for (slot, skill) in message.skills.iter().enumerate() {
                stack = stack.child(self.skill_block(index, slot, skill, chrome));
            }
            // The context/persona the harness auto-injected shows as an inject
            // event the reader can open: what the model was given this turn. The
            // reference draws a full-width disclosure, so it sits above the
            // right-aligned prompt rather than inside the bubble's shrink-to-fit
            // stack (which would collapse its width).
            let mut injects = div().w_full().flex().flex_col().gap(px(6.0));
            let mut has_injects = false;
            for (slot, injection) in message.injections.iter().enumerate() {
                // A persona block stored empty is a dedup reference: resolve it
                // back to the last stored persona so the event still shows the
                // full text the model received.
                let resolved;
                let injection = if injection.kind == "persona"
                    && injection.content.is_empty()
                    && self.inject_open.contains(&(index, slot))
                {
                    let content = self
                        .state
                        .active_session()
                        .filter(|s| s.id.as_str() == session)
                        .map(|s| resolve_persona_content(s, index))
                        .unwrap_or_default();
                    resolved = crate::model::ContextInjection {
                        kind: injection.kind.clone(),
                        content,
                        source: injection.source.clone(),
                    };
                    &resolved
                } else {
                    injection
                };
                injects = injects.child(self.inject_row(index, slot, injection, chrome, cx));
                has_injects = true;
            }
            let bubble = div().w_full().flex().flex_row().justify_end().child(
                div()
                    .group(group)
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap(px(6.0))
                    .child(stack)
                    .child(actions),
            );
            if has_injects {
                return div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(injects)
                    .child(bubble)
                    .into_any_element();
            }
            return bubble.into_any_element();
        }

        let mut column = div().w_full().flex().flex_col().gap(px(8.0));

        // A turn whose timeline still adds up draws its parts in the order they
        // arrived; a session from before the timeline, or one redaction
        // re-lengthned, draws the older shape.
        if timeline_is_consistent(message) {
            column = self.timeline_column(column, index, message, turn, chrome, cx);
        } else {
            column = self.legacy_column(column, index, message, turn, chrome, cx);
        }

        // The turn's changed files, as the reference's closing card. It sits after
        // the steps because it SUMMARISES them, and it is the only place a reader
        // can hover a file and see what changed in it.
        if let Some(files) = self.changed_files(index)
            && let Some(card) = self.changes_card(index, &files, cx)
        {
            column = column.child(card);
        }

        if let Some(error) = &message.error {
            column = column.child(
                div()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(theme::error()))
                    .px(px(10.0))
                    .py(px(8.0))
                    .child(selectable_txt(
                        ("message-error", index),
                        error.clone(),
                        theme::CHIP_SIZE,
                        theme::error(),
                        index as u64 * 1024 + 900,
                    )),
            );
        }

        // A stopped turn has no assistant text and no error; without this row
        // it reads as an empty reply. The marker is also what keeps the row out
        // of the next request (see Runner::seed_session).
        if message.meta.as_ref().is_some_and(|meta| meta.cancelled) {
            column = column.child(div().rounded(px(8.0)).px(px(10.0)).py(px(8.0)).child(
                selectable_txt(
                    ("message-cancelled", index),
                    self.state.lang.tr("msg.cancelled"),
                    theme::CHIP_SIZE,
                    theme::muted(),
                    index as u64 * 1024 + 901,
                ),
            ));
        }

        if let Some(question) = &message.question {
            column = column.child(self.question_card(session, index, question, cx));
        }

        column
            .child(self.message_footer(index, message, chrome.compact_usage, cx))
            .into_any_element()
    }

    /// The ask_user card: a modern stepper over the model's questions, with
    /// the current question's options as selectable tiles. Single-select
    /// advances on one click; multi-select toggles and a Next button advances;
    /// the last step sends the answers as the reader's next message. Once
    /// answered, the card settles to a compact receipt.
    fn question_card(
        &self,
        session: &str,
        index: usize,
        question: &crate::model::QuestionBlock,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut card = div()
            .debug_selector(move || format!("question-card-{index}"))
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .rounded(px(16.0))
            .border_1()
            .border_color(rgb(theme::border_soft()))
            .bg(rgb(theme::page()))
            .px(px(14.0))
            .py(px(12.0));
        if let Some(answered) = &question.answered {
            let mut receipt = div().flex().flex_col().gap(px(6.0));
            for line in answered.lines() {
                receipt = receipt.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(icon(IconName::CircleCheck, 14.0, theme::success()))
                        .child(div().flex_1().min_w_0().child(txt(
                            line.to_string(),
                            theme::CHIP_SIZE,
                            theme::muted(),
                        ))),
                );
            }
            return card
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .w(px(28.0))
                                .h(px(28.0))
                                .rounded(px(9.0))
                                .bg(rgb(theme::soft(theme::success())))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon(IconName::Check, 14.0, theme::success())),
                        )
                        .child(
                            txt(
                                self.state.lang.tr("question.answered"),
                                theme::CHIP_SIZE,
                                theme::text(),
                            )
                            .font_weight(FontWeight::MEDIUM),
                        ),
                )
                .child(receipt);
        }
        let progress = self
            .question_progress
            .get(&(session.to_string(), index))
            .cloned()
            .unwrap_or_default();
        let total = question.questions.len();
        let step = progress.step.min(total.saturating_sub(1));
        let item = &question.questions[step];
        let picks = progress.picks.get(step).cloned().unwrap_or_default();
        card = card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .w(px(32.0))
                        .h(px(32.0))
                        .rounded(px(10.0))
                        .bg(rgb(theme::accent_soft()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(IconName::CircleDashed, 16.0, theme::accent())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            txt(item.question.clone(), theme::BODY_SIZE, theme::text())
                                .font_weight(FontWeight::MEDIUM),
                        )
                        .child(txt(
                            self.state.lang.tr(if item.multi_select {
                                "question.hintMulti"
                            } else {
                                "question.hintSingle"
                            }),
                            theme::CHIP_SIZE,
                            theme::faint(),
                        )),
                )
                .child(
                    div()
                        .h(px(24.0))
                        .px(px(10.0))
                        .rounded_full()
                        .bg(rgb(theme::new_session_fill()))
                        .flex()
                        .items_center()
                        .child(txt(
                            crate::i18n::tr_args(
                                self.state.lang,
                                "question.step",
                                &[("n", (step + 1).to_string()), ("total", total.to_string())],
                            ),
                            theme::CHIP_SIZE,
                            theme::muted(),
                        )),
                ),
        );
        if total > 1 {
            let mut rail = div().flex().flex_row().flex_wrap().gap(px(6.0));
            for (i, q) in question.questions.iter().enumerate() {
                let step_picks = progress.picks.get(i).cloned().unwrap_or_default();
                let active = i == step;
                let completed = !active && !step_picks.is_empty();
                let enabled = active || completed || i < step;
                let sess = session.to_string();
                let mut badge = div()
                    .w(px(18.0))
                    .h(px(18.0))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center();
                if active {
                    badge = badge.bg(rgb(theme::accent())).child(
                        txt((i + 1).to_string(), 11.0, theme::page())
                            .font_weight(FontWeight::MEDIUM),
                    );
                } else if completed {
                    badge = badge.bg(rgb(theme::accent_soft())).child(icon(
                        IconName::Check,
                        10.0,
                        theme::accent(),
                    ));
                } else {
                    badge = badge.bg(rgb(theme::new_session_fill())).child(txt(
                        (i + 1).to_string(),
                        11.0,
                        theme::faint(),
                    ));
                }
                let mut chip = div()
                    .id(SharedString::from(format!("question-step-{index}-{i}")))
                    .debug_selector(move || format!("question-step-{index}-{i}"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .h(px(30.0))
                    .px(px(10.0))
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(if active {
                        theme::accent()
                    } else {
                        theme::border_soft()
                    }))
                    .bg(rgb(if active {
                        theme::accent_soft()
                    } else {
                        theme::page()
                    }))
                    .child(badge)
                    .child(
                        div()
                            .max_w(px(140.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(txt(
                                q.question.clone(),
                                theme::CHIP_SIZE,
                                if active {
                                    theme::text()
                                } else if completed {
                                    theme::muted()
                                } else {
                                    theme::faint()
                                },
                            )),
                    );
                if !enabled {
                    chip = chip.opacity(0.55);
                } else {
                    chip = chip
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(theme::hover())))
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.question_goto(&sess, index, i);
                            cx.notify();
                        }));
                }
                rail = rail.child(chip);
            }
            card = card.child(rail);
        }
        let mut options = div().flex().flex_col().gap(px(8.0));
        for (option_index, option) in item.options.iter().enumerate() {
            let chosen = picks.iter().any(|p| p == option);
            let label = option.clone();
            let pick = option.clone();
            let multi = item.multi_select;
            let sess = session.to_string();
            let mut indicator = div()
                .w(px(18.0))
                .h(px(18.0))
                .flex()
                .items_center()
                .justify_center()
                .border_1();
            if multi {
                indicator = indicator.rounded(px(6.0));
                if chosen {
                    indicator = indicator
                        .bg(rgb(theme::accent()))
                        .border_color(rgb(theme::accent()))
                        .child(icon(IconName::Check, 12.0, theme::page()));
                } else {
                    indicator = indicator
                        .bg(rgb(theme::page()))
                        .border_color(rgb(theme::border()));
                }
            } else {
                indicator = indicator.rounded_full();
                if chosen {
                    indicator = indicator.border_color(rgb(theme::accent())).child(
                        div()
                            .w(px(8.0))
                            .h(px(8.0))
                            .rounded_full()
                            .bg(rgb(theme::accent())),
                    );
                } else {
                    indicator = indicator.border_color(rgb(theme::border()));
                }
            }
            let mut tile = div()
                .id(SharedString::from(format!(
                    "question-option-{index}-{option_index}"
                )))
                .debug_selector(move || format!("question-option-{index}-{option_index}"))
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .px(px(12.0))
                .py(px(10.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(rgb(if chosen {
                    theme::accent()
                } else {
                    theme::border_soft()
                }))
                .bg(rgb(if chosen {
                    theme::accent_soft()
                } else {
                    theme::page()
                }))
                .child(indicator)
                .child(
                    div().flex_1().min_w_0().child(
                        txt(
                            label,
                            theme::BODY_SIZE,
                            if chosen {
                                theme::text()
                            } else {
                                theme::muted()
                            },
                        )
                        .font_weight(if chosen {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        }),
                    ),
                )
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme::hover())))
                .on_click(cx.listener(move |this, _event, window, cx| {
                    if multi {
                        this.toggle_question_option(&sess, index, pick.clone());
                        cx.notify();
                    } else {
                        this.pick_question_option(&sess, index, pick.clone(), window, cx);
                    }
                }));
            if chosen {
                tile = tile.child(icon(IconName::Check, 14.0, theme::accent()));
            }
            options = options.child(tile);
        }
        card = card.child(options);
        let mut footer = div().flex().flex_row().items_center().gap(px(8.0));
        if step > 0 {
            let sess = session.to_string();
            footer = footer.child(
                div()
                    .id(SharedString::from(format!("question-back-{index}")))
                    .debug_selector(move || format!("question-back-{index}"))
                    .flex()
                    .items_center()
                    .h(px(32.0))
                    .px(px(12.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(rgb(theme::border_soft()))
                    .bg(rgb(theme::page()))
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme::hover())))
                    .child(txt(
                        self.state.lang.tr("question.back"),
                        theme::CHIP_SIZE,
                        theme::muted(),
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.question_back(&sess, index);
                        cx.notify();
                    })),
            );
        }
        if item.multi_select {
            let sess = session.to_string();
            let last = step + 1 >= total;
            let enabled = !picks.is_empty();
            let label = self.state.lang.tr(if last {
                "question.send"
            } else {
                "question.next"
            });
            let mut next = div()
                .id(SharedString::from(format!("question-next-{index}")))
                .debug_selector(move || format!("question-next-{index}"))
                .flex()
                .items_center()
                .h(px(32.0))
                .px(px(14.0))
                .rounded(px(10.0))
                .bg(rgb(if enabled {
                    theme::accent()
                } else {
                    theme::new_session_fill()
                }))
                .child(
                    txt(
                        label,
                        theme::CHIP_SIZE,
                        if enabled {
                            theme::page()
                        } else {
                            theme::faint()
                        },
                    )
                    .font_weight(FontWeight::MEDIUM),
                );
            if enabled {
                next =
                    next.cursor_pointer()
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            this.question_next(&sess, index, window, cx);
                        }));
            }
            footer = footer.child(div().ml_auto().child(next));
        }
        if step > 0 || item.multi_select {
            card = card.child(footer);
        }
        card
    }

    /// The settled turn's process group: one disclosure over every step.
    ///
    /// Collapsed it is the shared `DisclosureRow` chrome - a 24px row whose
    /// leading box carries the wrench and swaps it for a chevron on hover -
    /// titled by [`process_summary`], the measured sentence of what the steps
    /// did ("已读取文件并执行了命令"). Open, the step rows render exactly as
    /// they did before the group existed, each keeping its own fold, so the
    /// reader who wants one step's arguments still gets one step.
    fn process_group(
        &self,
        index: usize,
        message: &ChatMessage,
        live_turn: bool,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let content = chrome.content_size;
        let row_h = theme::disclosure_row_at(content);
        let small = theme::small_size_at(content);
        let quiet = theme::faint();
        let hover = theme::muted();
        let open = self.process_open.contains(&index);
        // The live turn's header is the reference's present-progressive label
        // for the step still running ("正在搜索网页"), with the turn's own
        // elapsed time trailing it; once every step has finished the header is
        // the sentence of what the steps DID.
        let running = process_live_key(&message.tools);
        let (title, live) = match (&running, self.state.turn_elapsed()) {
            (Some(key), Some(elapsed)) => {
                (format!("{} · {elapsed}", tr(self.state.lang, key)), true)
            }
            (Some(key), None) => (tr(self.state.lang, key).to_string(), true),
            (None, _) => (process_summary(&message.tools, self.state.lang), false),
        };
        let group = SharedString::from(format!("process-{index}"));
        let row = div()
            .debug_selector(move || format!("process-row-{index}"))
            .id(SharedString::from(format!("process-row-{index}")))
            .group(group.clone())
            .flex_shrink_0()
            .h(px(row_h))
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .cursor_pointer()
            .child(
                div()
                    .debug_selector(move || format!("process-leading-{index}"))
                    .relative()
                    .flex_none()
                    .w(px(theme::DISCLOSURE_LEADING))
                    .h(px(theme::DISCLOSURE_LEADING))
                    .mr(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        icon(IconName::Wrench, theme::DISCLOSURE_GLYPH, quiet)
                            .group_hover(group.clone(), |style| style.opacity(0.0)),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .w(px(theme::DISCLOSURE_LEADING))
                            .h(px(theme::DISCLOSURE_LEADING))
                            .flex()
                            .items_center()
                            .justify_center()
                            .opacity(0.0)
                            .group_hover(group.clone(), |style| style.opacity(1.0))
                            .child(icon(
                                if open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                },
                                theme::DISCLOSURE_GLYPH,
                                hover,
                            )),
                    ),
            )
            .child(
                txt(
                    title.clone(),
                    small,
                    if live { theme::muted() } else { quiet },
                )
                .debug_selector(move || format!("process-title-{index}"))
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .line_height(px(row_h))
                .group_hover(group.clone(), |style| style.text_color(rgb(hover))),
            )
            .when(live, |head| head.child(glyph("●", 9.0, theme::accent())))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                if !this.process_open.remove(&index) {
                    this.process_open.insert(index);
                }
                cx.notify();
            }));
        if !open {
            return row.into_any_element();
        }
        let mut body = div()
            .debug_selector(move || format!("process-body-{index}"))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(6.0));
        // A process group can hold thousands of calls. Every step is a laid-out
        // row even while folded, so an open group drew the whole run in one
        // frame (measured: 280 ms for 3,715 steps). One page is drawn, and the
        // bar jumps to the first or the last page in one click.
        let total = message.tools.len();
        let pages = total.div_ceil(PROCESS_STEP_PAGE).max(1);
        let stored = self.process_page.borrow().get(&index).copied();
        let page = match stored {
            Some(FOLLOW_END) => pages - 1,
            Some(page) => page.min(pages - 1),
            None if live_turn => {
                self.process_page.borrow_mut().insert(index, FOLLOW_END);
                pages - 1
            }
            None => 0,
        };
        let start = page * PROCESS_STEP_PAGE;
        let end = (start + PROCESS_STEP_PAGE).min(total);
        for (tool_index, tool) in message.tools.iter().enumerate().take(end).skip(start) {
            // Every step starts folded: the group is the reader's first door,
            // the step's own chevron the second. Nothing opens on the model's
            // behalf, live or settled.
            body = body.child(self.tool_row(index, tool_index, tool, chrome, cx));
        }
        if pages > 1 {
            body = body.child(self.page_bar(index, page, pages, false, cx));
        }
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(row)
            .child(body)
            .into_any_element()
    }

    /// The reasoning disclosure, measured from the shared `DisclosureRow` over
    /// `ReasoningRow`.
    ///
    /// Collapsed it is a `24px + delta` row: a `16px + delta` leading box holding a
    /// `14px + delta` glyph with a 6px right margin (swapped for a chevron while the
    /// row is hovered), the secondary-size title on the same 24px line, then a 2px
    /// dot with 8px margins and a nowrap, ellipsised summary whose line is
    /// `20px + secondary delta`. Open, the complete reasoning renders in a body
    /// indented `22px + delta`. The row colour is label-tertiary, label-secondary
    /// under the pointer.
    /// The changed files of one message, from the per-frame cache.
    ///
    /// Parsing every write's arguments on every frame is the per-frame work the
    /// crate's own rule forbids, so the summary is cached on the steps it was
    /// built from.
    fn changed_files(&self, message: usize) -> Option<std::rc::Rc<Vec<ChangedFile>>> {
        let session = self.state.active_session()?;
        let tools = &session.messages.get(message)?.tools;
        let files = self.changes_cache.borrow_mut().get(message, tools);
        if files.is_empty() {
            return None;
        }
        Some(files)
    }

    /// Record the row the pointer is over and arm the 500ms preview clock.
    ///
    /// Moving WITHIN one row must not restart the clock on every pixel, so only a
    /// different row arms a new timer; the same row just follows the pointer.
    fn arm_changes_hover(
        &mut self,
        message: usize,
        file: usize,
        at: (f32, f32),
        cx: &mut Context<Self>,
    ) {
        if let Some(current) = self.changes_hover
            && current.message == message
            && current.file == file
        {
            self.changes_hover = Some(ChangesHover { message, file, at });
            return;
        }
        self.changes_hover = Some(ChangesHover { message, file, at });
        self.changes_preview = None;
        self.changes_preview_scroll
            .set_offset(point(px(0.0), px(0.0)));
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(500))
                .await;
            // Decide WHAT to resolve on the UI thread, where the state is; the
            // resolving itself costs a git subprocess and belongs off it.
            let prepared = this.update(cx, |this, _cx| {
                let hover = this.changes_hover?;
                if hover.message != message || hover.file != file {
                    return None;
                }
                let files = this.changed_files(message)?;
                let changed = files.get(file)?;
                let root = this.state.workspace_root()?;
                // The reference titles the preview with the file's resolved path;
                // a step often records a short one ("x.md"), which names nothing
                // outside the directory the reader has in mind.
                let rel = crate::ui::diff_pane::workspace_relative(&root, &changed.path);
                let absolute = root.join(&rel);
                let display = if absolute.is_file() {
                    absolute.to_string_lossy().to_string()
                } else {
                    changed.path.clone()
                };
                Some((root, display, changed.diff.clone()))
            });
            let Ok(Some((root, path, changes))) = prepared else {
                return;
            };
            let resolving = path.clone();
            let rows = cx
                .background_executor()
                .spawn(async move {
                    crate::ui::diff_pane::preview_for_workspace(&root, &resolving, &changes)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Still the same row? The pointer may have moved while the
                // subprocess ran, which is exactly what the delay exists to
                // avoid showing.
                let Some(hover) = this.changes_hover else {
                    return;
                };
                if hover.message != message || hover.file != file {
                    return;
                }
                this.changes_preview = Some((message, file, path, rows));
                cx.notify();
            });
        })
        .detach();
    }

    /// Drop the hover state and its preview.
    fn clear_changes_hover(&mut self, cx: &mut Context<Self>) {
        if self.changes_hover.is_none() && self.changes_preview.is_none() {
            return;
        }
        self.changes_hover = None;
        self.changes_preview = None;
        self.changes_preview_scroll
            .set_offset(point(px(0.0), px(0.0)));
        cx.notify();
    }

    /// The hover preview, positioned at the pointer.
    ///
    /// It is drawn in the transcript's own relative frame rather than inside the
    /// scroller: a GPUI scroller clips absolute children, so a card hanging off a
    /// row would be cut at the viewport edge. The pointer's window position is
    /// therefore taken back to that frame through the scroller's bounds, which is
    /// the box the frame wraps.
    fn changes_preview_overlay(&self, _cx: &mut Context<Self>) -> Option<AnyElement> {
        let (message, index, path, rows) = self.changes_preview.clone()?;
        let hover = self.changes_hover?;
        if hover.message != message || hover.file != index {
            return None;
        }
        if rows.is_empty() {
            return None;
        }
        const W: f32 = 460.0;
        const MAX_H: f32 = 320.0;
        let bounds = self.transcript_scroll.bounds();
        let origin_y = f32::from(bounds.origin.y);
        let view_w = f32::from(bounds.size.width);
        let view_h = f32::from(bounds.size.height);
        // The LEFT edge is the content's own edge, so the card lines up with the
        // row it explains rather than floating wherever the pointer happened to
        // sit.
        let x = theme::INSET.min((view_w - W - 8.0).max(8.0));
        // The panel's height is not measured before it is placed, so it is
        // estimated from the rows it will draw - enough to decide which side of
        // the pointer has room for it.
        const HEAD_H: f32 = 28.0;
        const ROW_H: f32 = 18.0;
        let panel_h = (HEAD_H + rows.len() as f32 * ROW_H).min(MAX_H);
        let y = crate::ui::diff_pane::preview_top(hover.at.1 - origin_y, panel_h, view_h);
        let lines: Vec<AnyElement> = rows
            .iter()
            .map(|row| {
                // The wash carries the row, but the MARKER states it: a reader
                // scanning a diff looks for the glyph, and a tint alone leaves
                // them hunting for whether a line was added or removed.
                let ink = match row.mark {
                    '-' | '+' => theme::text(),
                    _ => theme::muted(),
                };
                let fill = match row.mark {
                    '-' => theme::diff_del(),
                    '+' => theme::diff_add(),
                    _ => theme::page(),
                };
                let marker = match row.mark {
                    '-' => "\u{2212}",
                    '+' => "+",
                    _ => "",
                };
                let marker_ink = match row.mark {
                    '-' => theme::error(),
                    '+' => theme::success(),
                    _ => theme::faint(),
                };
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .h(px(ROW_H))
                    .bg(rgb(fill))
                    .child(
                        txt(
                            row.old.map(|n| n.to_string()).unwrap_or_default(),
                            theme::CHIP_SIZE,
                            theme::faint(),
                        )
                        .w(px(30.0))
                        .pr(px(6.0))
                        .flex_none()
                        .line_height(px(ROW_H))
                        .text_align(gpui_kit::TextAlign::Right),
                    )
                    .child(
                        txt(
                            row.new.map(|n| n.to_string()).unwrap_or_default(),
                            theme::CHIP_SIZE,
                            theme::faint(),
                        )
                        .w(px(30.0))
                        .pr(px(6.0))
                        .flex_none()
                        .line_height(px(ROW_H))
                        .text_align(gpui_kit::TextAlign::Right),
                    )
                    .child(
                        // The glyph the eye searches for, in its own colour.
                        txt(marker, theme::CHIP_SIZE, marker_ink)
                            .w(px(14.0))
                            .flex_none()
                            .line_height(px(ROW_H))
                            .text_align(gpui_kit::TextAlign::Center),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .child(
                                txt(row.text.clone(), theme::CHIP_SIZE, ink)
                                    .font_family(theme::CODE_FONT)
                                    .line_height(px(ROW_H)),
                            ),
                    )
                    .into_any_element()
            })
            .collect();
        Some(
            super::hairline_all(div())
                .debug_selector(|| "changes-preview".to_string())
                .id("changes-preview")
                .absolute()
                .left(px(x))
                .top(px(y))
                .border_color(rgb(theme::border_soft()))
                .w(px(W))
                .h(px(panel_h))
                .occlude()
                .rounded(px(12.0))
                .bg(rgb(theme::page()))
                .shadow_lg()
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(10.0))
                        .py(px(6.0))
                        .border_b_1()
                        .border_color(rgb(theme::border_soft()))
                        .whitespace_nowrap()
                        .child(
                            txt(path.clone(), theme::CHIP_SIZE, theme::muted())
                                .font_family(theme::CODE_FONT),
                        ),
                )
                .child(
                    div()
                        .id("changes-preview-body")
                        .debug_selector(|| "changes-preview-body".to_string())
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&self.changes_preview_scroll)
                        // Full-bleed rows, the way the reference draws a patch: a
                        // wash inset from the card edge reads as a highlighted
                        // block rather than as the line itself.
                        .py(px(4.0))
                        .children(lines),
                )
                .into_any_element(),
        )
    }

    /// The turn's changed files, as the reference's closing card.
    ///
    /// Measured (ChangedFiles.module.css): the card is a `.5px` border-l2 at
    /// radius-lg over the page fill; the header is a fixed 60 over `8px 10px` at
    /// gap 10 holding a 40x40 tile; the title is 13/20 at weight 500 and the stat
    /// line 10/16; a row is `min-height:24px` over `7px 18px 7px 14px` at a
    /// code-face 11/18; and the fold control is `10px 18px 10px 14px` at 12/18.
    ///
    /// A single changed file is only a header - the reference calls it a
    /// single-file card - and a list appears once a turn touched more than one.
    fn changes_card(
        &self,
        message: usize,
        files: &[ChangedFile],
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let lang = self.state.lang;
        let first = files.first()?;
        let single = files.len() == 1;
        let foldable = files.len() > theme::CHANGES_COLLAPSED_ROWS;
        let expanded = self.changes_open.contains(&message);
        let shown: Vec<&ChangedFile> = if foldable && !expanded {
            files.iter().take(theme::CHANGES_COLLAPSED_ROWS).collect()
        } else {
            files.iter().collect()
        };
        let added: usize = files.iter().map(|file| file.added).sum();
        let deleted: usize = files.iter().map(|file| file.deleted).sum();
        let title = if single {
            crate::i18n::tr_args(
                lang,
                "changes.singleTitle",
                &[("name", base_name(&first.path))],
            )
        } else {
            crate::i18n::tr_args(lang, "changes.title", &[("count", files.len().to_string())])
        };
        // The counts a reader scans, in the two colours the card pairs them in.
        let counts = {
            let added =
                crate::i18n::tr_args(lang, "changes.added", &[("count", added.to_string())]);
            let deleted =
                crate::i18n::tr_args(lang, "changes.deleted", &[("count", deleted.to_string())]);
            div()
                .flex()
                .flex_row()
                .gap(px(6.0))
                .font_family(theme::CODE_FONT)
                .child(txt(added, theme::CHANGES_STAT_SIZE, theme::success()))
                .child(txt(deleted, theme::CHANGES_STAT_SIZE, theme::error()))
        };
        let header = {
            let hovered = self
                .changes_hover
                .is_some_and(|state| state.message == message);
            let hint = txt(
                lang.tr("presented.preview"),
                theme::CHANGES_STAT_SIZE,
                theme::faint(),
            );
            div()
                .debug_selector(move || format!("changes-header-{message}"))
                .id(SharedString::from(format!("changes-header-{message}")))
                .h(px(theme::CHANGES_HEADER_H))
                .px(px(10.0))
                .py(px(8.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .w_full()
                .bg(rgb(theme::changes_fill()))
                .cursor_pointer()
                .hover(|row| row.bg(rgb(theme::changes_hover())))
                .on_mouse_move(
                    cx.listener(move |this, event: &MouseMoveEvent, _window, cx| {
                        this.arm_changes_hover(
                            message,
                            0,
                            (f32::from(event.position.x), f32::from(event.position.y)),
                            cx,
                        );
                    }),
                )
                .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                    if !*hovered {
                        this.clear_changes_hover(cx);
                    }
                }))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    // The card summarises the WHOLE turn, so pressing it opens
                    // the turn's file list in the Diff pane rather than one
                    // file's comparison - the list is what the card is.
                    this.open_diff_turn(message, cx);
                }))
                .child(
                    // The tile: a 40x40 radius-10 plate holding the kind's glyph,
                    // which is the reference's FileTypeIcon slot.
                    div()
                        .w(px(theme::CHANGES_TILE))
                        .h(px(theme::CHANGES_TILE))
                        .flex_none()
                        .rounded(px(theme::CHANGES_TILE_RADIUS))
                        .bg(rgb(theme::changes_tile()))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(IconName::Code, 20.0, theme::muted())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(
                                    txt(title, theme::CHANGES_TITLE_SIZE, theme::text())
                                        .font_weight(FontWeight::MEDIUM)
                                        .line_height(px(theme::CHANGES_TITLE_LINE)),
                                ),
                        )
                        .child(
                            div()
                                .h(px(theme::CHANGES_STAT_LINE))
                                .flex()
                                .flex_row()
                                .items_center()
                                // The counts swap for the preview hint under the
                                // pointer, which is the reference's own rule for
                                // telling the reader the row does something.
                                .child(if hovered {
                                    hint.into_any_element()
                                } else {
                                    counts.into_any_element()
                                }),
                        ),
                )
        };
        let mut card = super::hairline_all(div())
            .debug_selector(move || format!("changes-card-{message}"))
            .mt(px(4.0))
            .rounded(px(theme::RADIUS_LG))
            .bg(rgb(theme::page()))
            .border_color(rgb(theme::border_soft()))
            .flex()
            .flex_col()
            .overflow_hidden()
            .w_full()
            .child(header);
        if !single {
            let mut list = div()
                .flex()
                .flex_col()
                .border_t_1()
                .border_color(rgb(theme::border_soft()));
            for (index, file) in shown.iter().enumerate() {
                list = list.child(self.changes_row(message, index, file, cx));
            }
            card = card.child(list);
        }
        if foldable {
            let open = expanded;
            card = card.child(
                div()
                    .debug_selector(move || format!("changes-toggle-{message}"))
                    .id(SharedString::from(format!("changes-toggle-{message}")))
                    .w_full()
                    .px(px(theme::CHANGES_ROW_PAD_R))
                    .pl(px(theme::CHANGES_ROW_PAD_L))
                    .py(px(10.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .cursor_pointer()
                    .hover(|row| row.bg(rgb(theme::hover())))
                    .child(icon(
                        if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        },
                        14.0,
                        theme::faint(),
                    ))
                    .child(txt(
                        if open {
                            lang.tr("changes.collapse")
                        } else {
                            crate::i18n::tr_args(
                                lang,
                                "changes.all",
                                &[("count", files.len().to_string())],
                            )
                        },
                        12.0,
                        theme::faint(),
                    ))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        if !this.changes_open.remove(&message) {
                            this.changes_open.insert(message);
                        }
                        cx.notify();
                    })),
            );
        }
        Some(card.into_any_element())
    }

    /// One file row inside the card.
    fn changes_row(
        &self,
        message: usize,
        index: usize,
        file: &ChangedFile,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let path = file.path.clone();
        let added =
            crate::i18n::tr_args(lang, "changes.added", &[("count", file.added.to_string())]);
        let deleted = crate::i18n::tr_args(
            lang,
            "changes.deleted",
            &[("count", file.deleted.to_string())],
        );
        div()
            .debug_selector(move || format!("changes-row-{message}-{index}"))
            .id(SharedString::from(format!("changes-row-{message}-{index}")))
            .w_full()
            .min_h(px(24.0))
            .px(px(theme::CHANGES_ROW_PAD_R))
            .pl(px(theme::CHANGES_ROW_PAD_L))
            .py(px(theme::CHANGES_ROW_PAD_Y))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .cursor_pointer()
            .font_family(theme::CODE_FONT)
            .hover(|row| row.bg(rgb(theme::hover())))
            .on_mouse_move(
                cx.listener(move |this, event: &MouseMoveEvent, _window, cx| {
                    this.arm_changes_hover(
                        message,
                        index,
                        (f32::from(event.position.x), f32::from(event.position.y)),
                        cx,
                    );
                }),
            )
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if !*hovered {
                    this.clear_changes_hover(cx);
                }
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(txt(path.clone(), theme::CHANGES_PATH_SIZE, theme::muted())),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .gap(px(6.0))
                    .child(
                        txt(added, theme::CHANGES_ROW_SIZE, theme::success())
                            .line_height(px(theme::CHANGES_ROW_LINE)),
                    )
                    .child(
                        txt(deleted, theme::CHANGES_ROW_SIZE, theme::error())
                            .line_height(px(theme::CHANGES_ROW_LINE)),
                    ),
            )
            .on_click(cx.listener(move |this, _event, _window, cx| {
                // The row names ONE file, so the turn list opens with that
                // file already expanded - the comparison the reader asked for,
                // in the context of everything else the turn changed.
                this.open_diff_turn_at(message, &path, cx);
            }))
            .into_any_element()
    }

    /// The compaction marker: one line that says a span was condensed, and the
    /// summary the model was given in its place when expanded.
    ///
    /// Measured (MessageItem.module.css): the row is `2px 0` around a
    /// `24px + delta` button at radius-sm in label-tertiary, holding a
    /// `16px + delta` leading box with a 14px glyph, the title at the secondary
    /// size, a 2x2 caption-grey separator with 8px margins, and an ellipsised
    /// summary that takes the rest. The leading box swaps the context glyph for
    /// a chevron on hover, so the row reads as a control only when the pointer
    /// is on it.
    fn compaction_row(
        &self,
        record: &crate::model::CompactionRecord,
        index: usize,
        chrome: &RowChrome,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let content = chrome.content_size;
        let row_h = 24.0 + theme::delta_at(content);
        let small = theme::small_size_at(content);
        let quiet = theme::faint();
        let hover = theme::muted();
        let open = self.compaction_open.contains(&index);
        let group = SharedString::from(format!("compact-{index}"));
        let summary = crate::i18n::tr_args(
            self.state.lang,
            "msg.compaction.completed",
            &[
                ("items", record.items.to_string()),
                ("tokens", record.tokens.to_string()),
            ],
        );
        let title = if record.manual {
            self.state.lang.tr("msg.compaction.commandTitle")
        } else {
            self.state.lang.tr("msg.compaction")
        };
        let row = div()
            .debug_selector(move || format!("compaction-row-{index}"))
            .id(SharedString::from(format!("compaction-row-{index}")))
            .group(group.clone())
            .flex_shrink_0()
            .h(px(row_h))
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .cursor_pointer()
            .child(
                div()
                    .debug_selector(move || format!("compaction-leading-{index}"))
                    .relative()
                    .flex_none()
                    .w(px(theme::DISCLOSURE_LEADING))
                    .h(px(theme::DISCLOSURE_LEADING))
                    .mr(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        icon(IconName::CircleDashed, theme::DISCLOSURE_GLYPH, quiet)
                            .group_hover(group.clone(), |style| style.opacity(0.0)),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .w(px(theme::DISCLOSURE_LEADING))
                            .h(px(theme::DISCLOSURE_LEADING))
                            .flex()
                            .items_center()
                            .justify_center()
                            .opacity(0.0)
                            .group_hover(group.clone(), |style| style.opacity(1.0))
                            .child(icon(
                                if open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                },
                                theme::DISCLOSURE_GLYPH,
                                hover,
                            )),
                    ),
            )
            .child(
                txt(title, small, quiet)
                    .debug_selector(move || format!("compaction-title-{index}"))
                    .flex_none()
                    .line_height(px(row_h))
                    .group_hover(group.clone(), |style| style.text_color(rgb(hover))),
            )
            .child(
                div()
                    .debug_selector(move || format!("compaction-sep-{index}"))
                    .flex_none()
                    .w(px(2.0))
                    .h(px(2.0))
                    .mx(px(8.0))
                    .rounded(px(1.0))
                    .bg(rgb(quiet)),
            )
            .child(
                div()
                    .debug_selector(move || format!("compaction-summary-{index}"))
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .group_hover(group.clone(), |style| style.text_color(rgb(hover)))
                    .child(txt(summary, small, quiet).line_height(px(row_h))),
            );
        let mut root = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .child(row.on_click(cx.listener(move |this, _event, _window, cx| {
                if !this.compaction_open.remove(&index) {
                    this.compaction_open.insert(index);
                }
                cx.notify();
            })));
        if open {
            root = root.child(
                div()
                    .debug_selector(move || format!("compaction-body-{index}"))
                    .w_full()
                    .min_w_0()
                    .pl(px(22.0 + theme::delta_at(content)))
                    .py(px(4.0))
                    .child(
                        {
                            let body = self.body_state(
                                BodySlot::Row(COMPACTION, index),
                                &record.summary,
                                cx,
                            );
                            TextView::new(&body)
                        }
                        .style(chrome.style.clone())
                        .line_height(px(row_h))
                        .text_size(px(small))
                        .text_color(rgb(quiet)),
                    ),
            );
        }
        root
    }

    /// What the command card currently says, and whether it is an error.
    ///
    /// The row and this accessor share one source, so a test that asserts the
    /// wording reads the same string the frame paints - and a provider error,
    /// an empty summary and a shrink-gate refusal each keep their own line.
    #[cfg(test)]
    pub(crate) fn compact_command_summary(&self) -> Option<(String, bool)> {
        let command = self.state.active_session()?.compact_command.as_ref()?;
        Some(self.compact_command_text(command))
    }

    /// The text one command row carries.
    fn compact_command_text(&self, command: &crate::model::CompactCommand) -> (String, bool) {
        match &command.outcome {
            Some(outcome) => (outcome.text.clone(), outcome.error),
            None => (self.state.lang.tr("msg.compaction.running"), false),
        }
    }

    /// The `/compact` command card: the reference's `GenericCommandCard`.
    ///
    /// Measured from `GenericCommandCard.module.css` over the shared
    /// `DisclosureRow`: the same `24px + delta` row the checkpoint marker
    /// draws, the command name in the secondary size, the 2x2 caption separator
    /// with 8px margins, and a nowrap ellipsised summary. `data-error` paints
    /// that summary in the failure colour, which is exactly what the reference
    /// does for a `kind: "error"` result. The one difference the row carries is
    /// its glyph: the reference's `IconApiOutlineRegular` has no bsh equivalent,
    /// so the context mark the checkpoint row uses stands in.
    fn compact_command_row(
        &self,
        command: &crate::model::CompactCommand,
        chrome: &RowChrome<'_>,
    ) -> impl IntoElement {
        let content = chrome.content_size;
        let row_h = 24.0 + theme::delta_at(content);
        let small = theme::small_size_at(content);
        let quiet = theme::faint();
        let (summary, error) = self.compact_command_text(command);
        let title = self.state.lang.tr("msg.compaction.commandTitle");
        div()
            .debug_selector(|| String::from("compact-command-row"))
            .id("compact-command-row")
            .w_full()
            .min_w_0()
            .py(px(2.0))
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(row_h))
                    .flex()
                    .flex_row()
                    .items_center()
                    .min_w_0()
                    .child(
                        div()
                            .debug_selector(|| String::from("compact-command-leading"))
                            .flex_none()
                            .w(px(theme::DISCLOSURE_LEADING))
                            .h(px(theme::DISCLOSURE_LEADING))
                            .mr(px(6.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(IconName::CircleDashed, theme::DISCLOSURE_GLYPH, quiet)),
                    )
                    .child(
                        txt(title, small, quiet)
                            .debug_selector(|| String::from("compact-command-title"))
                            .flex_none()
                            .line_height(px(row_h)),
                    )
                    .child(
                        div()
                            .debug_selector(|| String::from("compact-command-sep"))
                            .flex_none()
                            .w(px(2.0))
                            .h(px(2.0))
                            .mx(px(8.0))
                            .rounded(px(1.0))
                            .bg(rgb(quiet)),
                    )
                    .child(
                        div()
                            .debug_selector(|| String::from("compact-command-summary"))
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(
                                txt(summary, small, if error { theme::error() } else { quiet })
                                    .line_height(px(row_h)),
                            ),
                    ),
            )
    }

    /// The markdown body of one content segment.
    ///
    /// Selectable, so the reader can quote a reply and so the shell's
    /// copy-on-selection can take it from the clipboard seam. The reference is a
    /// web page where every glyph is selectable; a native text view has to say
    /// so.
    fn body_view(
        &self,
        slot: BodySlot,
        text: &str,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> TextView {
        let body = self.body_state(slot, text, cx);
        TextView::new(&body)
            .on_link_click(open_link)
            .selectable(true)
            .style(chrome.style.clone())
            .line_height(px(theme::body_line_at(chrome.content_size)))
            .text_size(px(theme::body_size_at(chrome.content_size)))
            .text_color(rgb(theme::text()))
    }

    /// The pre-timeline order: reasoning, then text, then the steps.
    ///
    /// A session written before turn segments existed has no order to replay, so
    /// it keeps the shape every earlier round drew and every existing test pins:
    /// one reasoning block above the reply, then the reply, then the process.
    fn legacy_column(
        &self,
        mut column: Div,
        index: usize,
        message: &ChatMessage,
        turn: RowTurn,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
        if !message.reasoning.is_empty() {
            column = column.child(self.think_row(
                index,
                0,
                &message.reasoning,
                turn.writing,
                chrome,
                cx,
            ));
        }

        if message.text.is_empty() && message.error.is_none() {
            // An empty segment of a steered turn contributes no body: the turn
            // holds one row before the steer and one after it, and only the
            // newest is writing.
            if !turn.settled && turn.writing {
                column = column.child(self.running_line());
            }
        } else {
            column =
                column.child(self.body_view(BodySlot::Row(BODY, index), &message.text, chrome, cx));
        }

        // The turn's process, at the granularity the General pane's 工作步骤展示
        // names. The four modes are the reference's own table: the two
        // collapsed groupings fold the steps under ONE disclosure while the
        // turn works AND after it settles - a streaming turn is exactly where
        // eight open step rows are the wall the folding exists to prevent -
        // while `detailed` lays them out flat so every summary line is
        // readable without a click, and `verbose` (完全展开) opens every step's
        // body on top of that.
        if !message.tools.is_empty() {
            let grouped = chrome.policy.step_grouping == StepGrouping::Collapsed;
            if grouped {
                column = column.child(self.process_group(
                    index,
                    message,
                    turn.writing && !turn.settled,
                    chrome,
                    cx,
                ));
            } else {
                for (tool_index, tool) in message.tools.iter().enumerate() {
                    column = column.child(self.tool_row(index, tool_index, tool, chrome, cx));
                }
            }
        }
        column
    }

    /// The turn's parts, in the order the stream produced them.
    ///
    /// DSH draws a running turn as a chronological list - a Think row, the text
    /// it wrote, a Code row, the next Think row - so the transcript follows the
    /// same order instead of hoisting all reasoning above all text and all
    /// steps. A folded process policy still groups the step rows, but the group
    /// takes the position of the FIRST step instead of the end of the turn.
    fn timeline_column(
        &self,
        mut column: Div,
        index: usize,
        message: &ChatMessage,
        turn: RowTurn,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
        // A running turn keeps its steps ungrouped while the live-process
        // setting asks for that (the reference's own liveProcessDetail); a
        // compact mode folds them even while it runs, and a settled turn always
        // follows the step-grouping policy.
        let grouped = chrome.policy.step_grouping == StepGrouping::Collapsed
            && (!turn.writing || !chrome.policy.live_process_detail);
        let mut reasoning_at = 0usize;
        let mut content_at = 0usize;
        let mut slots: Vec<TimelineSlot> = Vec::new();
        let mut group_added = false;
        for (part, segment) in message.parts.iter().enumerate() {
            match *segment {
                TurnPart::Thinking(bytes) => {
                    let start = reasoning_at.min(message.reasoning.len());
                    let end = (reasoning_at + bytes).min(message.reasoning.len());
                    reasoning_at = end;
                    if start == end {
                        continue;
                    }
                    slots.push(TimelineSlot::Thinking {
                        part,
                        start,
                        end,
                        live: turn.writing && part + 1 == message.parts.len(),
                    });
                }
                TurnPart::Content(bytes) => {
                    let start = content_at.min(message.text.len());
                    let end = (content_at + bytes).min(message.text.len());
                    content_at = end;
                    if start == end {
                        continue;
                    }
                    slots.push(TimelineSlot::Content { part, start, end });
                }
                TurnPart::Tool(tool_index) => {
                    if message.tools.get(tool_index).is_none() {
                        continue;
                    }
                    if grouped {
                        if !group_added {
                            group_added = true;
                            slots.push(TimelineSlot::Group);
                        }
                    } else {
                        slots.push(TimelineSlot::Tool(tool_index));
                    }
                }
            }
        }
        // A turn's timeline can hold one part per step. One page is drawn, and
        // the bar reaches the first or the last page in one click: the frame's
        // work follows the page, never the run.
        let total = slots.len();
        let pages = total.div_ceil(TIMELINE_ROW_PAGE).max(1);
        let stored = self.timeline_page.borrow().get(&index).copied();
        let page = match stored {
            Some(FOLLOW_END) => pages - 1,
            Some(page) => page.min(pages - 1),
            None if turn.writing && !turn.settled => {
                self.timeline_page.borrow_mut().insert(index, FOLLOW_END);
                pages - 1
            }
            None => 0,
        };
        let start = page * TIMELINE_ROW_PAGE;
        let end = (start + TIMELINE_ROW_PAGE).min(total);
        for slot in &slots[start..end] {
            match slot {
                TimelineSlot::Thinking {
                    part,
                    start,
                    end,
                    live,
                } => {
                    column = column.child(self.think_row(
                        index,
                        *part,
                        &message.reasoning[*start..*end],
                        *live,
                        chrome,
                        cx,
                    ));
                }
                TimelineSlot::Content { part, start, end } => {
                    column = column.child(
                        div()
                            .debug_selector({
                                let selector = format!("msg-part-{index}-{part}");
                                move || selector.clone()
                            })
                            .w_full()
                            .child(self.body_view(
                                BodySlot::Segment(BODY, index, *part),
                                &message.text[*start..*end],
                                chrome,
                                cx,
                            )),
                    );
                }
                TimelineSlot::Group => {
                    column = column.child(self.process_group(
                        index,
                        message,
                        turn.writing && !turn.settled,
                        chrome,
                        cx,
                    ));
                }
                TimelineSlot::Tool(tool_index) => {
                    if let Some(tool) = message.tools.get(*tool_index) {
                        column = column.child(self.tool_row(index, *tool_index, tool, chrome, cx));
                    }
                }
            }
        }
        if pages > 1 {
            column = column.child(self.page_bar(index, page, pages, true, cx));
        }
        // The running line, while the turn works and no text has landed yet.
        if message.text.is_empty() && message.error.is_none() && turn.writing && !turn.settled {
            column = column.child(self.running_line());
        }
        column
    }

    /// First / previous / next / last, with the page the reader is on.
    fn page_bar(
        &self,
        index: usize,
        page: usize,
        pages: usize,
        timeline: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .h(px(24.0))
            .px(px(8.0))
            .child(self.page_button(
                format!(
                    "{}-first-{index}",
                    if timeline { "timeline" } else { "process" }
                ),
                lang.tr("transcript.pageFirst"),
                0,
                index,
                timeline,
                cx,
            ))
            .child(self.page_button(
                format!(
                    "{}-prev-{index}",
                    if timeline { "timeline" } else { "process" }
                ),
                lang.tr("transcript.pagePrev"),
                page.saturating_sub(1),
                index,
                timeline,
                cx,
            ))
            .child(txt(format!("{}/{}", page + 1, pages), 10.5, theme::faint()))
            .child(self.page_button(
                format!(
                    "{}-next-{index}",
                    if timeline { "timeline" } else { "process" }
                ),
                lang.tr("transcript.pageNext"),
                (page + 1).min(pages - 1),
                index,
                timeline,
                cx,
            ))
            .child(self.page_button(
                format!(
                    "{}-last-{index}",
                    if timeline { "timeline" } else { "process" }
                ),
                lang.tr("transcript.pageLast"),
                FOLLOW_END,
                index,
                timeline,
                cx,
            ))
            .into_any_element()
    }

    fn page_button(
        &self,
        id: String,
        label: String,
        page: usize,
        index: usize,
        timeline: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selector = id.clone();
        div()
            .id(SharedString::from(id))
            .debug_selector(move || selector.clone())
            .h(px(22.0))
            .px(px(6.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(txt(label, 10.5, theme::muted()))
            .on_click(cx.listener(move |this, _event, _window, cx| {
                if timeline {
                    this.timeline_page.borrow_mut().insert(index, page);
                } else {
                    this.process_page.borrow_mut().insert(index, page);
                }
                cx.notify();
            }))
    }

    /// The reference's live "Running · 12s" line.
    fn running_line(&self) -> Div {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(glyph("●", 9.0, theme::accent()))
            .child(txt(
                match self.state.turn_elapsed() {
                    Some(elapsed) => format!("{} · {elapsed}", self.state.lang.tr("msg.running")),
                    None => self.state.lang.tr("msg.running").to_string(),
                },
                theme::body_size_at(self.state.draft().global.general.content_font_size),
                theme::muted(),
            ))
    }

    /// The instructions one skill invocation carried, as the model received
    /// them.
    ///
    /// A prompt that invokes a skill shows the rendered block here, so the
    /// pane answers "what was actually sent" instead of repeating the name
    /// the reader typed.
    fn skill_block(
        &self,
        row: usize,
        slot: usize,
        skill: &crate::model::SkillInvocation,
        chrome: &RowChrome<'_>,
    ) -> impl IntoElement {
        let content = chrome.content_size;
        div()
            .debug_selector(move || format!("skill-block-{row}-{slot}"))
            .w_full()
            .p(px(10.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(rgb(theme::border_soft()))
            .bg(rgb(theme::page()))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(txt(
                format!(
                    "{} · {}",
                    crate::i18n::tr(self.state.lang, "skill.invoked"),
                    skill.name
                ),
                11.0,
                theme::faint(),
            ))
            .child(
                // The block is the prompt the model received, so it is reading
                // text rather than a control label.
                selectable_txt(
                    ("skill-body", row * 64 + slot),
                    skill.content.clone(),
                    theme::small_size_at(content),
                    theme::muted(),
                    row as u64 * 1024 + 2 + slot as u64,
                )
                .line_height(px(theme::body_line_at(content))),
            )
    }

    /// One auto-injection event, mirroring the reference's ContextInjectionRow:
    /// a collapsed disclosure titled "Context injection" with the producer beside
    /// it, opening to a bounded code block carrying the exact text the model
    /// received. One row per injected source (persona, snapshot, instructions).
    fn inject_row(
        &self,
        index: usize,
        slot: usize,
        injection: &crate::model::ContextInjection,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let content = chrome.content_size;
        let row_h = 24.0 + theme::delta_at(content);
        let small = theme::small_size_at(content);
        let quiet = theme::faint();
        let hover = theme::muted();
        let key = (index, slot);
        let open = self.inject_open.contains(&key);
        let group = SharedString::from(format!("inject-{index}-{slot}"));
        let title = self.state.lang.tr("inject.title");
        // The reference names the producer the durable source identifies (the
        // instruction file, runtime-context); legacy rows without a source fall
        // back to the translated kind label.
        let producer = if injection.source.is_empty() {
            self.state.lang.tr(inject_kind_key(&injection.kind))
        } else {
            injection.source.clone()
        };
        // The provenance rides with the block: resolve its source so the trust
        // boundary is preserved at the transcript, not erased (issue #333).
        let _source = crate::context_assembly::ContextSource::from_injection_kind(&injection.kind);
        let row = div()
            .debug_selector(move || format!("inject-row-{index}-{slot}"))
            .id(SharedString::from(format!("inject-row-{index}-{slot}")))
            .group(group.clone())
            .flex_shrink_0()
            .h(px(row_h))
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .cursor_pointer()
            .child(
                div()
                    .relative()
                    .flex_none()
                    .w(px(theme::DISCLOSURE_LEADING))
                    .h(px(theme::DISCLOSURE_LEADING))
                    .mr(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        icon(IconName::CircleDashed, theme::DISCLOSURE_GLYPH, quiet)
                            .group_hover(group.clone(), |style| style.opacity(0.0)),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .w(px(theme::DISCLOSURE_LEADING))
                            .h(px(theme::DISCLOSURE_LEADING))
                            .flex()
                            .items_center()
                            .justify_center()
                            .opacity(0.0)
                            .group_hover(group.clone(), |style| style.opacity(1.0))
                            .child(icon(
                                if open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                },
                                theme::DISCLOSURE_GLYPH,
                                hover,
                            )),
                    ),
            )
            .child(
                txt(title, small, quiet)
                    .flex_none()
                    .line_height(px(row_h))
                    .group_hover(group.clone(), |style| style.text_color(rgb(hover))),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(2.0))
                    .h(px(2.0))
                    .mx(px(8.0))
                    .rounded(px(1.0))
                    .bg(rgb(quiet)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .group_hover(group.clone(), |style| style.text_color(rgb(hover)))
                    .child(txt(producer, small, quiet).line_height(px(row_h))),
            );
        let mut root = div()
            .w_full()
            .flex()
            .flex_col()
            .child(row.on_click(cx.listener(move |this, _event, _window, cx| {
                if !this.inject_open.remove(&key) {
                    this.inject_open.insert(key);
                }
                cx.notify();
            })));
        if open {
            let scroll = self.body_scroll(BodySlot::Inject {
                message: index,
                source: slot,
            });
            // The reference bounds the body at 141px and writes it in its code
            // face (11px/16px) on the code-block fill, indented under the title.
            root = root.child(
                div()
                    .debug_selector(move || format!("inject-body-{index}-{slot}"))
                    .w_full()
                    .min_w_0()
                    .pl(px(22.0 + theme::delta_at(content)))
                    .pt(px(4.0))
                    .pb(px(4.0))
                    .child(
                        div()
                            .id(SharedString::from(format!("inject-scroll-{index}-{slot}")))
                            .max_h(px(141.0))
                            .overflow_y_scroll()
                            .track_scroll(&scroll)
                            // Same rule as a step body: the box takes the wheel
                            // while it can move, the transcript takes the surplus.
                            // Without a listener both moved at once.
                            .on_scroll(cx.listener(move |this, event, window, cx| {
                                body_wheel(
                                    this,
                                    BodySlot::Inject {
                                        message: index,
                                        source: slot,
                                    },
                                    event,
                                    window,
                                    cx,
                                );
                            }))
                            .rounded(px(8.0))
                            .bg(rgb(theme::new_session_fill()))
                            .pt(px(10.0))
                            .pr(px(16.0))
                            .pb(px(12.0))
                            .pl(px(12.0))
                            .child(
                                selectable_txt(
                                    ("inject-body", index * 64 + slot),
                                    injection.content.clone(),
                                    theme::CODE_BLOCK_SIZE,
                                    theme::muted(),
                                    index as u64 * 1024 + 4 + slot as u64,
                                )
                                .font_family(theme::CODE_FONT)
                                .line_height(px(16.0)),
                            ),
                    ),
            );
        }
        root
    }

    /// One reasoning disclosure: one Thinking segment of a turn.
    ///
    /// A turn can think, call a tool and think again, so the row names the
    /// segment it draws (`part`) as well as the message row. The segment's text
    /// is sliced from the message by the timeline; `live` marks the one the
    /// stream is still writing, which paints its newest window.
    fn think_row(
        &self,
        index: usize,
        part: usize,
        text: &str,
        live: bool,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let content = chrome.content_size;
        let row_h = theme::disclosure_row_at(content);
        let small = theme::small_size_at(content);
        let quiet = theme::faint();
        let hover = theme::muted();
        // The body opens on the reader's click and nothing else. The policy
        // decides only whether the collapsed row carries its first-line
        // preview; no policy may expand the body by itself, because reasoning
        // is the part of a turn a reader opens on purpose - and a policy
        // without the preview still keeps the one-line summary here rather
        // than hiding it, so a collapsed row always says what it is about.
        let key = (index, part);
        let open = self.think_open.contains(&key);
        // A live row says where the thought IS; a settled one keeps the line it
        // started on.
        let summary = if live {
            think_summary_live(text)
        } else {
            think_summary(text)
        };
        let group = SharedString::from(format!("think-{index}-{part}"));
        let row = div()
            .debug_selector({
                let selector = think_selector("think-row", index, part);
                move || selector.clone()
            })
            .id(SharedString::from(format!("think-row-{index}-{part}")))
            .group(group.clone())
            .flex_shrink_0()
            .h(px(row_h))
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .cursor_pointer()
            .child(
                div()
                    .debug_selector({
                        let selector = think_selector("think-leading", index, part);
                        move || selector.clone()
                    })
                    .relative()
                    .flex_none()
                    .w(px(theme::DISCLOSURE_LEADING))
                    .h(px(theme::DISCLOSURE_LEADING))
                    .mr(px(6.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        icon(IconName::Lightbulb, theme::DISCLOSURE_GLYPH, quiet)
                            .group_hover(group.clone(), |style| style.opacity(0.0)),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .w(px(theme::DISCLOSURE_LEADING))
                            .h(px(theme::DISCLOSURE_LEADING))
                            .flex()
                            .items_center()
                            .justify_center()
                            .opacity(0.0)
                            .group_hover(group.clone(), |style| style.opacity(1.0))
                            .child(icon(
                                if open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                },
                                theme::DISCLOSURE_GLYPH,
                                hover,
                            )),
                    ),
            )
            .child(
                txt(self.state.lang.tr("msg.thinking"), small, quiet)
                    .debug_selector({
                        let selector = think_selector("think-title", index, part);
                        move || selector.clone()
                    })
                    .flex_none()
                    .line_height(px(row_h))
                    .group_hover(group.clone(), |style| style.text_color(rgb(hover))),
            );
        // A settled summary is the first line with the emphasis markers stripped;
        // the reference hides the pair entirely when the summary is empty, or while
        // the block is open.
        let row = if open || summary.is_empty() {
            row
        } else {
            row.child(
                div()
                    .debug_selector({
                        let selector = think_selector("think-dot", index, part);
                        move || selector.clone()
                    })
                    .flex_none()
                    .w(px(2.0))
                    .h(px(2.0))
                    .mx(px(8.0))
                    .rounded(px(1.0))
                    .bg(rgb(quiet)),
            )
            .child(
                div()
                    .debug_selector({
                        let selector = think_selector("think-summary", index, part);
                        move || selector.clone()
                    })
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .group_hover(group.clone(), |style| style.text_color(rgb(hover)))
                    .child(
                        txt(summary, small, quiet).line_height(px(theme::summary_line_at(content))),
                    ),
            )
        };
        let mut root = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .child(row.on_click(cx.listener(move |this, _event, _window, cx| {
                if !this.think_open.remove(&key) {
                    this.think_open.insert(key);
                }
                cx.notify();
            })));
        if open {
            root = root.child(
                div()
                    .debug_selector({
                        let selector = think_selector("think-body", index, part);
                        move || selector.clone()
                    })
                    .min_w_0()
                    .pt(px(4.0))
                    .pb(px(4.0))
                    .pl(px(22.0 + theme::delta_at(content)))
                    .child(
                        {
                            // A live thought paints its newest window; a
                            // settled one paints its complete text.
                            let window = if live { think_stream_tail(text) } else { None };
                            let painted = window.as_deref().unwrap_or(text);
                            let body =
                                self.body_state(BodySlot::Segment(THINK, index, part), painted, cx);
                            TextView::new(&body)
                        }
                        .on_link_click(open_link)
                        .selectable(true)
                        .style(chrome.style.clone())
                        .line_height(px(theme::summary_line_at(content)))
                        .text_size(px(small))
                        .text_color(rgb(theme::muted())),
                    ),
            );
        }
        root
    }

    /// A prompt's own action row: the time it was sent, then copy.
    ///
    /// Measured from `MessageIconActions` in its `clock="start"` form, which is
    /// the one the reference gives user rows: the clock LEADS (`.timeStart`, the
    /// secondary size, `padding-right: 12px`) and the copy control follows it at
    /// the 15px glyph a leading-clock row carries. There is no branch and no
    /// verdict here - a prompt is not something to branch from or rate.
    fn user_actions(
        &self,
        index: usize,
        message: &ChatMessage,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
        let lang = self.state.lang;
        let content = chrome.content_size;
        let delta = theme::delta_at(content);
        let side = 28.0 + delta;
        let mark = 15.0 + delta;
        let copied = self.copied_message == Some(index);
        let text = message.text.clone();
        // The submit instant stamps the prompt row, so the clock is the moment
        // the reader sent it rather than the moment the reply settled.
        let at = message
            .timing()
            .and_then(|timing| timing.start_ms())
            .map(|start| start / 1000);
        let mut row = div()
            .debug_selector(move || format!("user-actions-{index}"))
            .flex()
            .flex_row()
            .items_center()
            .h(px(side))
            .gap(px(8.0));
        if let Some(at) = at {
            row = row.child(
                txt(
                    crate::state::clock_at(at, lang),
                    theme::small_size_at(content),
                    theme::faint(),
                )
                .line_height(px(24.0 + delta))
                .pr(px(12.0)),
            );
        }
        let copy = div()
            .id(SharedString::from(format!("user-copy-{index}")))
            .debug_selector(move || format!("user-copy-{index}"))
            .flex_none()
            .w(px(side))
            .h(px(side))
            .p(px(6.0))
            .rounded(px(theme::RADIUS_SM))
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_center()
            .hover(|style| style.bg(rgb(theme::hover())))
            .child(
                icon(
                    if copied {
                        IconName::Check
                    } else {
                        IconName::Copy
                    },
                    mark,
                    if copied {
                        theme::success()
                    } else {
                        theme::faint()
                    },
                )
                .into_any_element(),
            )
            .tooltip({
                let label = if copied {
                    lang.tr("chat.copied")
                } else {
                    lang.tr("msg.copyMessage")
                };
                move |window, cx| Tooltip::new(label.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.copy_message(index, &text, cx);
            }));
        row.child(copy)
    }

    /// The assistant tail's action row, measured from MessageIconActions over
    /// TurnTailNodeView.
    ///
    /// The row is `28px + delta` tall and 8px apart, 20px under the tail - its
    /// own 16px column gap plus the measured 4px action margin - and pulled 6px
    /// left so the first button's own 6px padding lines its glyph up with the
    /// message text. Each action is a `28px + delta` square at radius-sm in
    /// label-tertiary, hovering to the interactive fill. Reading left to right:
    /// copy, good, bad, branch, rewind, then the turn's own figures - usage,
    /// duration and the clock - in an end group 8px apart.
    ///
    /// The branch is offered only on the last message of a completed turn,
    /// which is the reference's own rule (`branchUnavailable` when a later chat
    /// node exists); a row that cannot branch says so in its tooltip rather than
    /// hiding the control, so the reader learns the rule instead of missing it.
    fn message_footer(
        &self,
        index: usize,
        message: &ChatMessage,
        compact_usage: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let lang = self.state.lang;
        let content = self.state.draft().global.general.content_font_size;
        let delta = theme::delta_at(content);
        let side = 28.0 + delta;
        // This is the assistant row, which is the reference's `[data-clock=end]`
        // variant: its glyphs are 17px, two above the 15px a clock-leading row
        // carries. The thumbs are text glyphs, not svgs, so they take the 13px
        // the emoji family needs to sit level with a 17px line icon.
        let mark = 17.0 + delta;
        let feedback = message
            .meta
            .as_ref()
            .and_then(|meta| meta.feedback.clone())
            .unwrap_or_default();
        let usage = message
            .meta
            .as_ref()
            .and_then(|meta| meta.usage.as_ref())
            .map(|usage| usage.total())
            .unwrap_or(0);
        let duration = message.timing().and_then(|timing| timing.ms);
        // The clock reads the turn's own opening instant, in seconds; a record
        // written before timing existed carries none and draws no clock.
        let at = message
            .timing()
            .and_then(|timing| timing.start_ms())
            .map(|start| start / 1000);
        let session_id = self.state.active_id.clone().unwrap_or_default();
        let copied = self.copied_message == Some(index);
        let branchable = self.state.can_branch_at(&session_id, index);
        let text = message.text.clone();

        let action = move |id: String, element: AnyElement, hot: bool| -> Stateful<Div> {
            div()
                .id(SharedString::from(id.clone()))
                // The debug selector is the same name, so a click test can press
                // the control it asserts on.
                .debug_selector({
                    let selector = id.clone();
                    move || selector.clone()
                })
                .flex_none()
                .w(px(side))
                .h(px(side))
                .p(px(6.0))
                .rounded(px(theme::RADIUS_SM))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                // `[data-unavailable]:hover` keeps its own ink and no fill, so a
                // control that cannot act does not light up like one that can.
                .when(hot, |button| {
                    button.hover(|style| style.bg(rgb(theme::hover())))
                })
                .child(element)
        };

        let copy = action(
            format!("copy-message-{index}"),
            icon(
                if copied {
                    IconName::Check
                } else {
                    IconName::Copy
                },
                mark,
                if copied {
                    theme::success()
                } else {
                    theme::faint()
                },
            )
            .into_any_element(),
            true,
        )
        .tooltip({
            let label = if copied {
                lang.tr("chat.copied")
            } else {
                lang.tr("msg.copyMessage")
            };
            move |window, cx| Tooltip::new(label.clone()).build(window, cx)
        })
        .on_click(cx.listener(move |this, _event, _window, cx| {
            this.copy_message(index, &text, cx);
        }));

        let good_id = session_id.clone();
        let good = action(
            format!("good-{index}"),
            glyph(
                "👍",
                13.0,
                if feedback == "good" {
                    theme::accent()
                } else {
                    theme::faint()
                },
            )
            .into_any_element(),
            true,
        )
        .tooltip({
            let label = lang.tr("msg.good");
            move |window, cx| Tooltip::new(label.clone()).build(window, cx)
        })
        .on_click(cx.listener(move |this, _event, _window, cx| {
            this.state.set_feedback(&good_id, index, "good");
            cx.notify();
        }));

        let bad_id = session_id.clone();
        let bad = action(
            format!("bad-{index}"),
            glyph(
                "👎",
                13.0,
                if feedback == "bad" {
                    theme::error()
                } else {
                    theme::faint()
                },
            )
            .into_any_element(),
            true,
        )
        .tooltip({
            let label = lang.tr("msg.bad");
            move |window, cx| Tooltip::new(label.clone()).build(window, cx)
        })
        .on_click(cx.listener(move |this, _event, _window, cx| {
            this.state.set_feedback(&bad_id, index, "bad");
            cx.notify();
        }));

        let branch_tip = if branchable {
            lang.tr("msg.branchMessage")
        } else {
            lang.tr("msg.branchUnavailable")
        };
        let branch_mark = icon(
            IconName::GitBranch,
            mark,
            if branchable {
                theme::faint()
            } else {
                theme::border()
            },
        );
        let mut branch = action(
            format!("branch-{index}"),
            branch_mark.into_any_element(),
            branchable,
        )
        .tooltip(move |window, cx| Tooltip::new(branch_tip.clone()).build(window, cx));
        if branchable {
            let branch_id = session_id.clone();
            branch = branch.on_click(cx.listener(move |this, _event, window, cx| {
                this.branch_into_session(&branch_id, index, window, cx);
            }));
        } else {
            // `[data-unavailable]`: the control keeps its slot so the row's
            // order never moves, but it is not a target.
            branch = branch.cursor_default().opacity(0.4);
        }

        let cut_id = session_id;
        let cut = action(
            format!("cut-{index}"),
            icon(IconName::RefreshCw, mark, theme::faint()).into_any_element(),
            true,
        )
        .tooltip({
            let label = lang.tr("msg.truncate");
            move |window, cx| Tooltip::new(label.clone()).build(window, cx)
        })
        .on_click(cx.listener(move |this, _event, _window, cx| {
            let slot = this
                .state
                .store
                .session(&cut_id)
                .map(|session| session.loaded_from + index)
                .unwrap_or(0);
            this.state.truncate_from(&cut_id, index);
            this.transcript_images.borrow_mut().invalidate_from(slot);
            cx.notify();
        }));

        let mut row = div()
            .debug_selector(move || format!("message-footer-{index}"))
            .flex()
            .flex_row()
            .items_center()
            .h(px(side))
            .gap(px(8.0))
            // The tail's own 16px column gap plus the measured 4px action margin
            // is 20px; this row already sits inside an 8px column, so the extra
            // 12 makes the whole space match.
            .mt(px(12.0))
            .ml(px(-6.0))
            .child(
                div()
                    .h(px(side))
                    .px(px(3.0))
                    .rounded(px(999.0))
                    .border_1()
                    .border_color(rgb(theme::border_soft()))
                    .bg(rgb(theme::new_session_fill()))
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .child(copy)
                    .child(good)
                    .child(bad)
                    .child(branch)
                    .child(cut),
            )
            .child(div().flex_1());
        // Performance & usage: the reference's Compact mode keeps the per-turn
        // usage reading to itself, so the footer's own token figure is the row
        // the preference governs. The figures share one soft capsule so the
        // cost, the time and the clock read as one status object.
        let mut bits: Vec<(String, f32)> = Vec::new();
        if usage > 0 && !compact_usage {
            bits.push((
                format!("{usage} {}", lang.tr("turn.tokens")),
                theme::small_size_at(content),
            ));
        }
        if let Some(ms) = duration.filter(|ms| *ms > 0) {
            bits.push((
                super::header::job_duration(ms, lang),
                theme::small_size_at(content) - 1.0,
            ));
        }
        if let Some(at) = at {
            bits.push((
                crate::state::clock_at(at, lang),
                theme::small_size_at(content) - 1.0,
            ));
        }
        if !bits.is_empty() {
            let mut meta = div()
                .h(px(24.0))
                .px(px(8.0))
                .rounded(px(999.0))
                .border_1()
                .border_color(rgb(theme::border_soft()))
                .bg(rgb(theme::new_session_fill()))
                .flex()
                .items_center()
                .gap(px(6.0));
            for (index, (text, size)) in bits.into_iter().enumerate() {
                if index > 0 {
                    meta = meta.child(txt("·", 10.0, theme::border_strong()));
                }
                meta = meta.child(txt(text, size, theme::faint()));
            }
            row = row.child(meta);
        }
        row
    }

    /// One collapsible step row, in the reference's trace shape.
    ///
    /// Collapsed it is one line: a chevron, the KIND the step is (Code, Bash,
    /// Read, Write, ...), a `·`, then the step's own single-line summary. Open,
    /// the arguments and the output follow in the same box, indented under the
    /// row's own rail. The kind comes from the tool, but the row is labelled by
    /// what the step DID, which is what two providers' different tool names
    /// share.
    fn tool_row(
        &self,
        message_index: usize,
        tool_index: usize,
        tool: &ToolEvent,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        // A step starts closed and opens only on the reader's click: a running
        // turn must not force every body open, because a stream of long
        // arguments is a wall, not detail. 完全展开 (`stepGrouping: none`) is the
        // one mode whose DEFAULT is open, so the toggle's stored state reads as
        // the reader's EXCEPTION to the mode's default - which is why the
        // default XORs in.
        let default_open = chrome.policy.step_grouping == StepGrouping::None;
        let open = step_is_open(
            default_open,
            self.state.tool_open(message_index, tool_index),
        );
        let lang = self.state.lang;
        let size = theme::small_size_at(chrome.content_size);
        let name = tool.name.clone();
        let kind = tr(lang, tool_kind_key(&name));
        let summary = tool_summary(&tool.args);
        let args = tool.args.clone();
        let output = tool.output.clone();
        let ms = tool.ms;
        let done = output.is_some();
        let mut row = div()
            // The nesting the trace shows: every step sits one rail in from the
            // message it belongs to.
            .debug_selector(move || format!("tool-{message_index}-{tool_index}"))
            .w_full()
            .pl(px(theme::TOOL_INDENT))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .border_l_1()
            .border_color(rgb(theme::border_soft()));
        // A file step's path inside the row is its own control, so the row-wide
        // fold handler is attached only when there is no link to protect.
        let opens_file = matches!(
            name.as_str(),
            "read_file" | "write_file" | "edit_file" | "patch" | "apply_patch" | "sed"
        );
        let head = div()
            .id(SharedString::from(format!(
                "tool-head-{message_index}-{tool_index}"
            )))
            .debug_selector({
                let selector = format!("tool-head-{message_index}-{tool_index}");
                move || selector.clone()
            })
            .ml(px(10.0))
            .mr(px(4.0))
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .bg(rgb(theme::new_session_fill()))
            .hover(|style| style.bg(rgb(theme::soft(theme::accent()))))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            // The disclosure lives on the chevron and the label, NOT on the whole
            // row: a file step's path inside the row is its own control that opens
            // the file, and a row-wide handler swallowed it (the live click
            // unfolded the step instead of opening the file).
            .child(
                div()
                    .id(SharedString::from(format!(
                        "tool-fold-{message_index}-{tool_index}"
                    )))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .flex_none()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        // The head below folds on any press too; without this the
                        // chevron would toggle and the head would toggle it back.
                        cx.stop_propagation();
                        this.state.toggle_tool(message_index, tool_index);
                        cx.notify();
                    }))
                    .child(icon(
                        if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        },
                        12.0,
                        theme::faint(),
                    ))
                    .child(icon(tool_icon(&name), 13.0, theme::muted()))
                    .child(
                        txt(kind, size, theme::text())
                            .font_weight(FontWeight::MEDIUM)
                            .flex_none(),
                    ),
            )
            .when(!summary.is_empty(), |head| {
                // A file step's summary IS a path, and the reference makes it a
                // link: pressing it opens that file in the right panel's editor
                // instead of leaving the reader to find it in the tree.
                head.child(txt("·", size, theme::faint()).flex_none())
                    .child(
                        div()
                            // A stateful cell so the link can take a click; a
                            // plain div cannot.
                            .id(SharedString::from(format!(
                                "open-file-{message_index}-{tool_index}"
                            )))
                            .debug_selector(move || {
                                format!("open-file-{message_index}-{tool_index}")
                            })
                            .min_w_0()
                            .overflow_hidden()
                            .flex_1()
                            .when(opens_file, |cell| {
                                cell.cursor_pointer().hover(|s| s.underline()).on_click(
                                    cx.listener(move |this, _event, window, cx| {
                                        // The row below folds the step on any press;
                                        // the link is its own target.
                                        cx.stop_propagation();
                                        this.open_in_editor(message_index, tool_index, window, cx);
                                    }),
                                )
                            })
                            .child(
                                txt(summary, size, theme::muted())
                                    .whitespace_nowrap()
                                    .text_ellipsis(),
                            ),
                    )
            })
            .child(
                txt(
                    if done { "" } else { "●" },
                    theme::CHIP_SIZE,
                    theme::accent(),
                )
                .flex_none(),
            )
            .child(
                txt(
                    format_bytes(tool_bytes(tool)),
                    theme::CHIP_SIZE,
                    theme::faint(),
                )
                .flex_none(),
            )
            .when_some(ms, |head, ms| {
                head.child(txt(format!("{ms} ms"), theme::CHIP_SIZE, theme::faint()).flex_none())
            })
            // The whole row folds, file step or not: the path cell inside a file
            // step stops propagation, so the link still wins where it sits.
            .on_click(cx.listener(move |this, _event, _window, cx| {
                this.state.toggle_tool(message_index, tool_index);
                cx.notify();
            }));
        row = row.child(head);
        // The reference's own link out of a step: pressing it opens the matching
        // line in the Trajectory tab, so a reader who wants the whole call - the
        // arguments, the full output, the timing - does not have to unfold the
        // transcript and hunt for it there.
        row = row.child(
            div()
                .debug_selector(move || format!("inspect-{message_index}-{tool_index}"))
                .id(SharedString::from(format!(
                    "inspect-{message_index}-{tool_index}"
                )))
                .ml(px(10.0))
                .mb(px(4.0))
                .px(px(7.0))
                .h(px(22.0))
                .flex()
                .flex_none()
                .items_center()
                .gap(px(5.0))
                .rounded(px(6.0))
                // No border: a bordered box in a 22px row reads as a heavy frame.
                // The fill carries the shape, and it appears under the pointer.
                .cursor_pointer()
                .hover(|chip| chip.bg(rgb(theme::hover())))
                .child(icon(IconName::Code, 11.0, theme::muted()))
                .child(txt(
                    tr(lang, "chat.inspect"),
                    theme::CHIP_SIZE,
                    theme::muted(),
                ))
                .on_click(cx.listener(move |this, _event, _window, cx| {
                    this.inspect_in_trajectory(message_index, tool_index);
                    cx.notify();
                })),
        );
        // A step that wrote or edited a file can open its change in the Diff
        // pane. The patch is the one the REQUEST carried - bsh keeps no
        // before-image - so the pane shows what the step asked for, which is
        // the same shape the row already previews inline.
        if let Some(change) = step_change(&name, &args, output.as_deref()) {
            let lines = change.lines;
            if let Some(path) = tool_path(&args) {
                // The change has usually landed, so the hunk is LOCATED in the
                // file as it is now: real line numbers and real context, not the
                // synthetic `@@ -1,N` a request alone can justify. A file that
                // cannot be read falls back to that synthetic header rather than
                // refusing to open.
                let current = self.current_text_of(&path);
                let patch = match current {
                    Some(text) => crate::ui::diff_pane::patch_for_located(&path, &lines, &text)
                        .or_else(|| crate::ui::diff_pane::patch_for(&path, &lines)),
                    None => crate::ui::diff_pane::patch_for(&path, &lines),
                };
                if let Some(patch) = patch {
                    let label = path.clone();
                    row = row.child(
                        div()
                            .debug_selector(move || {
                                format!("view-diff-{message_index}-{tool_index}")
                            })
                            .id(SharedString::from(format!(
                                "view-diff-{message_index}-{tool_index}"
                            )))
                            .ml(px(10.0))
                            .mb(px(4.0))
                            .px(px(7.0))
                            .h(px(22.0))
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(5.0))
                            .rounded(px(6.0))
                            .cursor_pointer()
                            .hover(|chip| chip.bg(rgb(theme::hover())))
                            .child(icon(IconName::GitCompareArrows, 11.0, theme::muted()))
                            .child(txt(
                                tr(lang, "chat.viewDiff"),
                                theme::CHIP_SIZE,
                                theme::muted(),
                            ))
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                cx.stop_propagation();
                                this.open_diff_text(&label, &patch, cx);
                            })),
                    );
                }
            }
        }
        // A step with no recorded arguments and no output used to unfold to nothing,
        // so a press looked ignored. Say so instead.
        if open && args.trim().is_empty() && output.is_none() {
            row = row.child(
                div()
                    .debug_selector(move || format!("tool-empty-{message_index}-{tool_index}"))
                    .ml(px(10.0))
                    .mb(px(6.0))
                    .child(txt(
                        tr(lang, "chat.stepEmpty"),
                        theme::CHIP_SIZE,
                        theme::faint(),
                    )),
            );
        }
        if open {
            let lang_key = code_lang(&name, &args);
            // The patch wins over the raw arguments when the step wrote or
            // edited: `-`/`+` lines say what changed, where the JSON would make
            // the reader diff it in their head.
            if let Some(change) = step_change(&name, &args, output.as_deref()) {
                let lines = change.lines;
                let mut diff = div()
                    .ml(px(10.0))
                    .mb(px(6.0))
                    .rounded(px(8.0))
                    // The fill is the box; a hairline around a block this wide
                    // doubled every edge in the transcript.
                    .bg(rgb(theme::new_session_fill()))
                    .px(px(10.0))
                    .py(px(7.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .max_h(px(theme::TOOL_BODY_MAX))
                    .overflow_hidden();
                for (mark, line) in lines.into_iter().take(60) {
                    let (tone, fill) = if mark == '+' {
                        (theme::success(), theme::diff_add())
                    } else {
                        (theme::error(), theme::diff_del())
                    };
                    diff = diff.child(div().px(px(4.0)).rounded(px(3.0)).bg(rgb(fill)).child(txt(
                        format!("{mark} {line}"),
                        theme::CHIP_SIZE,
                        tone,
                    )));
                }
                row = row.child(diff);
            } else if !args.is_empty() {
                // A command step carries its command in the arguments, so the
                // body shows that rather than the JSON envelope around it.
                let in_text = tool_input_text(&name, &args);
                row = row.child(self.step_block(
                    StepBody {
                        slot: BodySlot::Step {
                            message: message_index,
                            tool: tool_index,
                            out: false,
                        },
                        label: "IN",
                        text: &in_text,
                        lang: lang_key,
                    },
                    chrome,
                    cx,
                ));
            }
            if let Some(output) = output.clone() {
                // The stored result is the model's evidence, and the reader
                // sees it whole: an expanded step is an inspection, and a cut
                // here would hide the very text a resumed turn relied on. The
                // engine no longer truncates a result either.
                row = row.child(self.step_block(
                    StepBody {
                        slot: BodySlot::Step {
                            message: message_index,
                            tool: tool_index,
                            out: true,
                        },
                        label: "OUT",
                        text: &output_body(lang, &output),
                        lang: None,
                    },
                    chrome,
                    cx,
                ));
            }
        }
        row
    }

    /// One labelled body of a step: the label, a copy control, and the text -
    /// highlighted as code when the step carries a language, plain otherwise.
    fn step_block(
        &self,
        body: StepBody<'_>,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let StepBody {
            slot,
            label,
            text,
            lang,
        } = body;
        // The slot already says which body this is, so the tone follows it
        // rather than a second flag that could disagree.
        let is_input = matches!(slot, BodySlot::Step { out: false, .. });
        // A plain body - a command, its output - is reading text, so it
        // registers a selectable run; the code body below is a `TextView` and
        // already does. Both the id and the order come from the slot, so a step
        // keeps its run across frames and a copy of several steps joins them in
        // transcript order.
        let (step_message, step_tool) = match slot {
            BodySlot::Step { message, tool, .. } => (message, tool),
            BodySlot::Row(..) | BodySlot::Segment(..) | BodySlot::Inject { .. } => (0, 0),
        };
        let payload = text.to_string();
        let copy_id = format!("step-copy-{label}-{}-{is_input}", payload.len());
        // The body's own eased scroll. The handler needs it to clamp against the
        // room left and to hand the rest of the notch to the transcript.
        let scroll = self.body_scroll(slot);

        let mut block = div()
            .ml(px(10.0))
            .mb(px(6.0))
            .rounded(px(8.0))
            .bg(rgb(theme::new_session_fill()))
            .px(px(10.0))
            .py(px(7.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(txt(label, theme::CHIP_SIZE, theme::faint()).flex_1())
                    .child(
                        div()
                            .id(SharedString::from(copy_id.clone()))
                            .debug_selector({
                                let selector = copy_id.clone();
                                move || selector.clone()
                            })
                            .px(px(4.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(theme::hover())))
                            .child(icon(IconName::Copy, 11.0, theme::faint()))
                            .on_click(cx.listener(move |_this, _event, _window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(payload.clone()));
                            })),
                    ),
            );
        let body = match lang {
            Some(lang) => {
                let body = self.body_state(slot, &format!("```{lang}\n{text}\n```"), cx);
                TextView::new(&body)
            }
            .style(chrome.style.clone())
            .text_size(px(theme::CHIP_SIZE))
            .into_any_element(),
            None => selectable_txt(
                (
                    "step-body",
                    step_message * 64 + step_tool * 2 + usize::from(!is_input),
                ),
                text.to_string(),
                theme::CHIP_SIZE,
                if is_input {
                    theme::muted()
                } else {
                    theme::faint()
                },
                step_message as u64 * 1024 + 8 + step_tool as u64 * 2 + u64::from(!is_input),
            )
            .line_height(px(theme::stat_line_at(chrome.content_size)))
            .into_any_element(),
        };
        // The body itself is either a markdown `TextView` (a fenced payload) or
        // a selectable plain run, so the frame a test locates it by is this
        // wrapper rather than either implementation.
        block = block.child(
            div()
                .w_full()
                .debug_selector(move || {
                    format!(
                        "step-body-{step_message}-{step_tool}-{}",
                        if is_input { "in" } else { "out" }
                    )
                })
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "step-scroll-{step_message}-{step_tool}-{is_input}"
                        )))
                        .max_h(px(theme::TOOL_BODY_MAX))
                        .overflow_y_scroll()
                        .track_scroll(&scroll)
                        // The wheel belongs to this box only while it can move.
                        // At its end the surplus carries into the transcript in
                        // the same event; stopping unconditionally here is what
                        // made the wheel die at the box's edge.
                        .on_scroll(cx.listener(move |this, event, window, cx| {
                            body_wheel(this, slot, event, window, cx);
                        }))
                        .child(body),
                ),
        );
        block.into_any_element()
    }
    /// Nothing to show.
    fn empty_state(&self, key: &'static str) -> impl IntoElement {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .child(txt(
                self.state.lang.tr(key),
                theme::body_size_at(self.state.draft().global.general.content_font_size),
                theme::muted(),
            ))
    }
}

/// Resolve a dedup'd (empty) persona block to the last stored persona text at
/// or before `index`, so an inject event shows the full persona on every turn
/// without the session storing a copy of it on every row.
fn resolve_persona_content(session: &crate::model::Session, index: usize) -> String {
    for message in session.messages[..index.min(session.messages.len())]
        .iter()
        .rev()
    {
        for injection in &message.injections {
            if injection.kind == "persona" && !injection.content.is_empty() {
                return injection.content.clone();
            }
        }
    }
    String::new()
}

/// The locale key naming one injected block kind.
fn inject_kind_key(kind: &str) -> &'static str {
    match kind {
        "persona" => "inject.persona",
        "instructions" => "inject.instructions",
        "extension" => "inject.extension",
        _ => "inject.context",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        code_lang, output_body, process_summary, single_fit, think_stream_tail, think_summary_live,
        timeline_is_consistent, tool_input_text, turn_changes,
    };
    use crate::i18n::Lang;
    use crate::model::{ChatMessage, ToolEvent, TurnPart};

    fn step(name: &str) -> ToolEvent {
        ToolEvent {
            name: name.to_string(),
            args: "{}".to_string(),
            output: None,
            ms: None,
            at: None,
        }
    }

    /// A live reasoning row says where the thought is, not where it started: the
    /// current paragraph's first line, with the emphasis markers stripped.
    #[test]
    fn a_live_summary_follows_the_current_paragraph() {
        assert_eq!(
            think_summary_live("first line\nstill the first paragraph"),
            "first line"
        );
        assert_eq!(
            think_summary_live("opening line\n\n**second** paragraph starts here\nand continues"),
            "second paragraph starts here"
        );
        assert_eq!(think_summary_live(""), "", "an empty block has no summary");
        assert_eq!(
            think_summary_live("one line\n\nanother\n"),
            "another",
            "the newest paragraph wins"
        );
    }

    /// A timeline is only used while its byte lengths describe the bodies it
    /// slices: a redacted or hand-edited message falls back to the older order
    /// instead of reading the wrong range.
    #[test]
    fn a_timeline_that_does_not_add_up_is_not_used() {
        let mut message = ChatMessage::assistant();
        message.reasoning = "think".to_string();
        message.text = "say".to_string();
        message.parts = vec![TurnPart::Thinking(4), TurnPart::Content(2)];
        assert!(
            !timeline_is_consistent(&message),
            "lengths that disagree are refused"
        );
        message.parts = vec![TurnPart::Thinking(5), TurnPart::Content(3)];
        assert!(
            timeline_is_consistent(&message),
            "the recorded lengths describe the bodies"
        );
        message.parts.push(TurnPart::Tool(0));
        assert!(
            !timeline_is_consistent(&message),
            "a tool part with no tool is refused"
        );
        assert!(
            !timeline_is_consistent(&ChatMessage::assistant()),
            "no timeline, no claim"
        );
    }
    /// A body that already fits is painted whole: the cap never cuts a short
    /// thought.
    #[test]
    fn a_short_reasoning_body_is_painted_whole() {
        assert!(think_stream_tail("weigh the options").is_none());
        let just_fits = "x".repeat(super::THINK_STREAM_WINDOW);
        assert!(think_stream_tail(&just_fits).is_none());
    }

    /// A long body paints a bounded tail, and the tail is the END of the
    /// thought: the newest text is what a following reader is looking at.
    #[test]
    fn a_long_reasoning_body_paints_a_bounded_tail() {
        let body: String = (0..40_000)
            .map(|i| format!("line {i} of a long thought\n"))
            .collect();
        let tail = think_stream_tail(&body).expect("the body is windowed");
        assert!(
            tail.len() <= super::THINK_STREAM_WINDOW * 2,
            "the window is bounded: {} bytes",
            tail.len()
        );
        assert!(
            body.ends_with(tail.as_ref()),
            "the window is the END of the body"
        );
    }

    /// The cut lands on a line boundary, so the window does not open with half
    /// of a marker or half of a multi-byte character.
    #[test]
    fn the_cut_lands_on_a_character_and_line_boundary() {
        let body = "列车进站，车门打开。车厢里坐着一个女孩。\n".repeat(4_000);
        let tail = think_stream_tail(&body).expect("the body is windowed");
        let head: String = tail.chars().take(8).collect();
        assert!(
            tail.starts_with("列车进站"),
            "the window starts at a line: {head:?}"
        );
    }

    /// A cut inside a code fence keeps the opaque region opaque: the window
    /// opens with an opener, because otherwise the closing fence would swallow
    /// the rest of the thought.
    #[test]
    fn a_cut_inside_a_code_fence_keeps_the_code_block() {
        let prose = "thinking about the shape\n".repeat(300);
        let body = format!(
            "{prose}```rust\n{}",
            "let total = rows.sum();\n".repeat(900)
        );
        let tail = think_stream_tail(&body).expect("the body is windowed");
        assert!(
            tail.starts_with("```\n"),
            "the window opens with a fence: {:?}",
            &tail[..12]
        );
    }

    /// Between two lengths inside one window step, the later tail EXTENDS the
    /// earlier one: that is what lets the kit append-parse instead of
    /// re-parsing the window on every delta.
    /// The default transcript mode starts every step closed; only the reader's
    /// toggle opens one. The fully-expanded mode keeps its open default.
    #[test]
    fn a_step_starts_closed_unless_the_mode_opens_it() {
        assert!(
            !super::step_is_open(false, false),
            "a folded mode starts closed"
        );
        assert!(super::step_is_open(false, true), "a click opens it");
        assert!(super::step_is_open(true, false), "完全展开 starts open");
        assert!(
            !super::step_is_open(true, true),
            "a click closes it in that mode"
        );
    }

    #[test]
    fn the_window_extends_within_a_step_and_slides_between_steps() {
        let body: String = (0..30_000).map(|i| format!("word{i} ")).collect();
        let early = think_stream_tail(&body[..20_000]).expect("windowed");
        let later = think_stream_tail(&body[..20_100]).expect("windowed");
        assert!(
            later.as_ref().starts_with(early.as_ref()),
            "a delta inside one step extends the painted text"
        );
        let slid = think_stream_tail(&body[..24_000]).expect("windowed");
        assert!(
            !slid.as_ref().starts_with(early.as_ref()),
            "a step boundary slides the window"
        );
    }

    /// The measured failure this round explains: ping under Standard/PTC with no
    /// allowlist file, i.e. UNRESTRICTED egress, refused by the kernel because
    /// the sandbox only grants its proxy.
    const PING: &str = r#"{"stdout":"","stderr":"ping: sendto: Operation not permitted","exit_code":2,"success":false,"sandbox":"heel","network":"unrestricted","network_diagnostic":"unproxied-direct-socket"}"#;

    /// A proxied client's body is its own streams, byte for byte: no
    /// explanation is invented for a command that worked.
    #[test]
    fn a_reachable_command_keeps_its_streams_and_gets_no_note() {
        let output = r#"{"stdout":"ok
","stderr":"","exit_code":0,"success":true,"sandbox":"heel","network":"unrestricted"}"#;
        assert_eq!(output_body(Lang::En, output), "ok");
    }

    /// A kernel refusal under UNRESTRICTED egress keeps its original stderr and
    /// gains a localized paragraph that says what actually happened, names the
    /// clients that work, and points at the policy document. It never says the
    /// policy refused the command.
    #[test]
    fn a_kernel_refused_socket_keeps_its_stderr_and_explains_itself() {
        let en = output_body(Lang::En, PING);
        assert!(
            en.starts_with("ping: sendto: Operation not permitted"),
            "the original stderr was rewritten: {en}"
        );
        assert!(en.contains("docs/bsh-tool-policy.md"), "{en}");
        assert!(en.contains("not a policy refusal"), "{en}");
        assert!(en.contains("curl, git, npm"), "{en}");
        assert!(
            en.contains("does not proxy direct sockets or ICMP"),
            "the explanation names the limitation: {en}"
        );

        let zh = output_body(Lang::Zh, PING);
        assert!(
            zh.starts_with("ping: sendto: Operation not permitted"),
            "the original stderr was rewritten: {zh}"
        );
        assert!(zh.contains("docs/bsh-tool-policy.md"), "{zh}");
        assert!(zh.contains("沙箱不代理直接套接字与 ICMP"), "{zh}");
        assert!(zh.contains("这不是策略拒绝"), "{zh}");
        assert_ne!(en, zh, "zh fell back to English");
    }

    /// Without the tool's own diagnostic id there is no note, even when the
    /// streams contain the same EPERM wording: the note follows the RESULT's
    /// condition, not a second, divergent guess in the view.
    #[test]
    fn the_note_follows_the_tools_diagnostic_field() {
        let output = r#"{"stdout":"","stderr":"ping: sendto: Operation not permitted","exit_code":2,"success":false,"sandbox":"heel","network":"deny-all"}"#;
        assert_eq!(
            output_body(Lang::En, output),
            "ping: sendto: Operation not permitted",
            "a view must not re-derive the condition"
        );
    }

    /// Non-JSON output is passed through untouched, as before.
    #[test]
    fn a_plain_body_is_unchanged() {
        assert_eq!(output_body(Lang::En, "plain text"), "plain text");
    }

    /// The reference's own grammar, in its own words: two kinds join as a
    /// sentence, the English continuation lowercased.
    #[test]
    fn two_kinds_join_as_one_sentence() {
        let tools = vec![step("bash"), step("read_file")];
        assert_eq!(
            process_summary(&tools, Lang::En),
            "Ran commands and read files"
        );
        // The zh labels share a leading 已 that only the FIRST keeps.
        assert_eq!(process_summary(&tools, Lang::Zh), "执行了命令并已读取文件");
    }

    /// Three kinds take the comma form, and the shared prefix still strips.
    #[test]
    fn three_kinds_take_the_comma_form() {
        let tools = vec![step("read_file"), step("list_dir"), step("bash")];
        assert_eq!(
            process_summary(&tools, Lang::Zh),
            "已读取文件，已搜索代码，执行了命令"
        );
        assert_eq!(
            process_summary(&tools, Lang::En),
            "Read files, searched code, ran commands"
        );
    }

    /// A fourth kind ends the title with the reference's own "etc." shape, and
    /// repeated steps of one kind never repeat their label.
    #[test]
    fn a_fourth_kind_ends_with_etc_and_duplicates_collapse() {
        let tools = vec![
            step("read_file"),
            step("read_file"),
            step("bash"),
            step("write_file"),
            step("edit_file"),
        ];
        assert_eq!(
            process_summary(&tools, Lang::En),
            "Read files, ran commands, wrote files, etc."
        );
        assert_eq!(
            process_summary(&tools, Lang::Zh),
            "已读取文件，执行了命令，已写入文件等"
        );
    }

    /// One kind is the label alone, and a turn with no recognised family falls
    /// back to the tools label rather than an empty title.
    #[test]
    fn one_kind_is_its_label_and_the_unknown_falls_back_to_tools() {
        assert_eq!(process_summary(&[step("bash")], Lang::Zh), "执行了命令");
        assert_eq!(process_summary(&[], Lang::En), "Called tools");
    }

    /// A sed step's change exists only after the engine ran, so the card takes
    /// the bounded diff its result reported instead of reading the arguments.
    #[test]
    fn a_sed_step_contributes_the_diff_its_result_reported() {
        let mut tool = step("sed");
        tool.args = r#"{"path":"a.txt","script":"s/a/b/"}"#.to_string();
        tool.output = Some(
            r#"{"path":"a.txt","outcome":"changed","mode":"applied","added":1,"deleted":1,"diff":[{"sign":"-","line":"a"},{"sign":"+","line":"b"}]}"#
                .to_string(),
        );
        let files = turn_changes(&[tool.clone()]);
        assert_eq!(files.len(), 1, "the sed step is a changed file");
        assert_eq!(files[0].path, "a.txt");
        assert_eq!(files[0].added, 1);
        assert_eq!(files[0].deleted, 1);
        assert_eq!(
            files[0].diff,
            vec![('-', "a".to_string()), ('+', "b".to_string())]
        );

        // A dry run writes nothing, and a byte-level change with no line diff
        // is not shown as a line change.
        tool.output = Some(r#"{"path":"a.txt","outcome":"changed","mode":"dry-run"}"#.to_string());
        assert!(turn_changes(&[tool]).is_empty());
    }

    /// The reference `singleFit`: long edge 240, aspect clamped to [0.25, 4],
    /// and no image upscaled past its natural size.
    #[test]
    fn the_lone_image_box_matches_the_reference() {
        assert_eq!(single_fit(1000, 1000), (240.0, 240.0));
        assert_eq!(single_fit(480, 240), (240.0, 120.0));
        assert_eq!(single_fit(240, 480), (120.0, 240.0));
        assert_eq!(single_fit(250, 1000), (60.0, 240.0));
        assert_eq!(single_fit(40, 1000), (40.0, 160.0));
        assert_eq!(single_fit(100, 10), (40.0, 10.0));
        assert_eq!(single_fit(10, 10), (10.0, 10.0));
    }
    #[test]
    fn run_code_input_is_python_source_not_json() {
        let args = r#"{"code":"def show(p):\n    print(p)\n"}"#;
        assert_eq!(code_lang("run_code", args), Some("python"));
        assert_eq!(
            tool_input_text("run_code", args),
            "def show(p):\n    print(p)\n"
        );
    }
    #[test]
    fn run_code_output_renders_logs_and_result() {
        let output = r#"{"logs":["one","two"],"result":{"count":2}}"#;
        assert_eq!(
            output_body(Lang::En, output),
            "one\ntwo\n{\n  \"count\": 2\n}"
        );
    }
    #[test]
    fn run_code_output_unwraps_the_tool_envelope() {
        let output = r#"{"status":"success","summary":"run_code completed","data":{"logs":["one"],"result":{"count":2}}}"#;
        assert!(
            output_body(Lang::En, output).starts_with(
                "one
{"
            ),
            "{}",
            output_body(Lang::En, output)
        );
    }
}
