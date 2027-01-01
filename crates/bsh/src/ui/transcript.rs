//! The conversation, the trajectory, and the empty states.

use gpui_kit::component::highlighter::HighlightTheme;
use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::component::tooltip::Tooltip;

/// What a click on a link in a message does.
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

/// The most bytes of one segment body (a thought or an answer) one page
/// paints. A longer segment is cut on line boundaries and paged: the transcript
/// pages its rows, and this pages the text inside one row, so a single long
/// thought cannot lay out unbounded height.
const SEGMENT_PAGE_BYTES: usize = 4 * 1024;

/// Steps an open process group draws before its first "show more" page.
const PROCESS_STEP_PAGE: usize = 12;

/// Rows one message timeline draws before its "show more" page. A thinking or
/// content segment is a row even when the tool calls are grouped.
const TIMELINE_ROW_PAGE: usize = 12;

/// A page value that means "stay on the last page". Set when a message is
/// live, so a streaming turn keeps showing its newest rows and does not jump
/// back to the first page when it settles.
const FOLLOW_END: usize = usize::MAX;

/// Which pager a page bar drives: the message's timeline rows, its open
/// process group, or one segment body inside it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PagePane {
    /// The message's timeline rows.
    Timeline,
    /// The message's tool process group.
    Process,
    /// One segment body inside the message's timeline, by part index.
    Segment(usize),
}

impl PagePane {
    /// The selector prefix that keeps one pane's page buttons apart.
    fn prefix(self) -> String {
        match self {
            Self::Timeline => "timeline".to_string(),
            Self::Process => "process".to_string(),
            Self::Segment(part) => format!("segment-{part}"),
        }
    }
}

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
        live: bool,
    },
    Group,
    Tool(usize),
}

/// The byte ranges of one segment body's pages, each at most `budget` bytes.
///
/// Greedy from the start, so appending to a live segment extends its last page
/// without moving the earlier ones; a cut lands on a line boundary, or on a
/// character boundary when a single line is longer than the budget.
fn segment_pages(text: &str, budget: usize) -> Vec<std::ops::Range<usize>> {
    let mut pages = Vec::new();
    let mut start = 0;
    let budget = budget.max(1);
    while start < text.len() {
        let mut end = (start + budget).min(text.len());
        if end < text.len() {
            // The budget may land inside a multi-byte character.
            let mut scan = end;
            while scan > start && !text.is_char_boundary(scan) {
                scan -= 1;
            }
            match text[start..scan].rfind('\n') {
                Some(at) => end = start + at + 1,
                None => {
                    end = scan;
                    // A budget under one character still has to make progress.
                    if end == start {
                        end = start + text[start..].chars().next().map_or(1, char::len_utf8);
                    }
                }
            }
        }
        pages.push(start..end);
        start = end;
    }
    pages
}

/// The text one page of a segment body paints: the page's slice, reopened with
/// a fence when the cut lands inside a code block so the opaque region stays
/// one block instead of turning the page's prose into code.
fn segment_page_text<'a>(
    text: &'a str,
    page: &std::ops::Range<usize>,
) -> std::borrow::Cow<'a, str> {
    let slice = &text[page.clone()];
    if text[..page.start].matches("```").count() % 2 == 1 {
        std::borrow::Cow::Owned(format!("```\n{slice}"))
    } else {
        std::borrow::Cow::Borrowed(slice)
    }
}

/// Whether a message's timeline still describes its text.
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
fn think_selector(prefix: &str, index: usize, part: usize) -> String {
    if part == 0 {
        format!("{prefix}-{index}")
    } else {
        format!("{prefix}-{index}-{part}")
    }
}
/// A reasoning block's collapsed summary: the first line, with the emphasis
/// markers stripped.
pub(crate) fn think_summary(text: &str) -> String {
    text.lines().next().unwrap_or_default().replace("**", "")
}

/// The summary a LIVE reasoning row carries: the first line of the paragraph the
/// thought has reached.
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
                _ => "markdown",
            })
        }
        _ => None,
    }
}

/// The input a step's body shows: a command as the command itself, a
/// run_code step as its Python source, anything else as its raw arguments.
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
    if json_field_exact(output, "network_diagnostic").as_deref()
        == Some(agent::tools::bash::UNPROXIED_DIRECT_SOCKET)
    {
        body.push_str("\n\n");
        body.push_str(&tr(lang, "tool.bash.unproxiedNetwork"));
    }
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
const MOUSE_GAIN: f32 = 2.0;

/// One wheel event's vertical delta in pixels.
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
fn has_images(session: &Session, index: usize) -> bool {
    index > 0
        && session
            .messages
            .get(index - 1)
            .is_some_and(|message| !message.images.is_empty())
}

/// The marks a rail frame builds, as `(first, end)` over the turn ordinals.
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

pub(crate) fn turn_tick_width(hover: Option<usize>, turn: usize) -> f32 {
    match hover.map(|current| current.abs_diff(turn)) {
        Some(distance @ 0..=4) => 22.0 - 2.0 * distance as f32,
        _ => 8.0,
    }
}

/// Push the run of culled rows accumulated so far as one spacer.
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
const TRANSCRIPT_PREFETCH_ROWS: usize = 10;
/// How far from the viewport a row the last paint built is kept built.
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
#[derive(Clone, Copy, Default)]
struct RowTurn {
    /// The fold policy treats this row's turn as settled.
    settled: bool,
    /// The live turn is still writing into this row.
    writing: bool,
}

/// The durable identity of one transcript row.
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
            code_block: StyleRefinement::default()
                .text_size(px(theme::code_size_at(content)))
                .line_height(px(theme::code_line_at(content)))
                .font_family(theme::code_font()),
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
        layout.observe(&self.transcript_scroll);
        let view = self.transcript_scroll.bounds();
        let view_h = f32::from(view.size.height);
        let view_top = -f32::from(self.transcript_scroll.offset().y);
        let estimate = layout.estimate();
        let painted = matches!(prepared, Prepared::Exact);
        let painted_before = if painted {
            layout.built_rows()
        } else {
            std::collections::HashSet::new()
        };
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
            let painted_near = painted_before.contains(&index)
                && index.abs_diff(nearest) <= TRANSCRIPT_PAINTED_ROWS;
            // An image row keeps building: its gallery can grow when a data URL
            // finishes decoding, so a spacer would go stale.
            let build =
                forced || has_images(session, index) || in_band || painted_near || prefetch(index);
            if anchor.is_none() && view_h > 0.0 && top + row_h > view_top {
                anchor = Some(Anchor { index, top });
            }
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
        let rows_len = 1 + session.messages.len();
        let plans = self.transcript_plan(
            session,
            rows_len,
            chrome.content_size,
            chrome.compact_usage,
            chrome.policy,
        );
        let mut children = rows;
        let mut built: Vec<(usize, usize)> = vec![(0, 0)];
        // A run's heights and row count are accumulated here; flush_run turns
        // them into one spacer whose height is exact (see its own note).
        let mut spacer = 0.0f32;
        let mut spacer_rows = 0usize;
        let last = session.messages.len().saturating_sub(1);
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
        if let Some(command) = &session.compact_command {
            flush_run(&mut children, &mut spacer, &mut spacer_rows);
            children.push(
                self.compact_command_row(command, &chrome)
                    .into_any_element(),
            );
        }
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
        let turns = self.turn_indices();
        let narrow = self.conversation_w > px(0.0)
            && self.conversation_w <= px(theme::TURN_RAIL_MIN_CONTAINER);

        let active = self.rail_pinned.or_else(|| self.visible_turn(&turns));
        let last_ordinal = turns.len().saturating_sub(1);
        let marks_h = theme::TURN_RAIL_INSET * 2.0 + theme::TURN_PITCH * turns.len() as f32;
        let frame_h = marks_h.min(theme::TURN_RAIL_MAX_H);
        let rail_overflow = marks_h > theme::TURN_RAIL_MAX_H;
        let rail_view_h = f32::from(self.rail_scroll.bounds().size.height);
        let rail_top = -f32::from(self.rail_scroll.offset().y);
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
                    let on = self.rail_over_tick.or(active) == Some(turn);
                    let width = turn_tick_width(self.rail_over_tick, turn);
                    let row = *index + 1;
                    let is_last = turn == last_ordinal;
                    marks.push(
                        div()
                            .debug_selector(|| format!("turn-tick-{turn}"))
                            .id(SharedString::from(format!("turn-tick-{turn}")))
                            .flex_shrink_0()
                            .w(px(theme::TURN_RAIL_W))
                            .h(px(theme::TURN_PITCH))
                            .flex()
                            .items_center()
                            .justify_end()
                            .cursor_pointer()
                            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                                if *hovered {
                                    this.rail_hover = Some(turn);
                                    this.rail_over_tick = Some(turn);
                                    this.rail_over_preview = None;
                                } else {
                                    if this.rail_over_tick == Some(turn) {
                                        this.rail_over_tick = None;
                                    }
                                    this.dismiss_rail_preview_later(turn, cx);
                                }
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .debug_selector(|| format!("turn-bar-{turn}"))
                                    .h(px(2.0))
                                    .w(px(width))
                                    .rounded(px(2.0))
                                    .bg(rgb(if on {
                                        theme::solid_fill()
                                    } else {
                                        theme::border()
                                    })),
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
        let offset = f32::from(self.rail_scroll.offset().y);
        let preview = self.rail_hover.and_then(|ordinal| {
            let turn = *turns.get(ordinal)?;
            // The card tracks the hovered mark's centre within the frame
            // (`--turn-preview-center`).
            let centre = theme::TURN_RAIL_INSET
                + theme::TURN_PITCH * ordinal as f32
                + theme::TURN_PITCH / 2.0
                + offset;
            Some((ordinal, turn, centre))
        });
        let frame = div()
            .debug_selector(|| "turn-rail-frame".to_string())
            .relative()
            .w(px(theme::TURN_RAIL_W))
            .flex()
            .flex_col()
            .child(track)
            .children(preview.map(|(ordinal, turn, centre)| {
                self.turn_preview(ordinal, turn, centre, frame_h, cx)
            }));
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
                    .on_scroll(cx.listener(chat_wheel))
                    .on_scroll(cx.listener(|_this, _event, _window, cx| cx.notify()))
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
            .children(self.changes_preview_overlay(cx))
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

    fn dismiss_rail_preview_later(&self, ordinal: usize, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(250))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.rail_hover == Some(ordinal)
                    && this.rail_over_tick != Some(ordinal)
                    && this.rail_over_preview != Some(ordinal)
                {
                    this.rail_hover = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn turn_preview(
        &self,
        ordinal: usize,
        turn: usize,
        centre: f32,
        frame_h: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (prompt, response) = self.turn_preview_texts(turn);
        let prompt = if prompt.is_empty() {
            self.state
                .lang
                .tr("chat.railTurn")
                .replace("{turn}", &(ordinal + 1).to_string())
        } else {
            prompt
        };
        let bookmarked = self
            .state
            .active_session()
            .and_then(|session| session.messages.get(turn))
            .and_then(|message| message.meta.as_ref())
            .is_some_and(|meta| meta.bookmarked);
        let height = if response.is_empty() {
            60.0
        } else {
            theme::TURN_PREVIEW_H
        };
        let top = if frame_h < height {
            centre - height / 2.0
        } else {
            (centre - height / 2.0).clamp(0.0, frame_h - height)
        };
        let label = self.state.lang.tr(if bookmarked {
            "chat.removeTurnBookmark"
        } else {
            "chat.bookmarkTurn"
        });
        div()
            .debug_selector(|| "turn-preview".to_string())
            .id("turn-preview")
            .absolute()
            .top(px(top))
            .right(px(theme::TURN_RAIL_W + theme::TURN_PREVIEW_GAP))
            .w(px(theme::TURN_PREVIEW_W))
            .h(px(height))
            .rounded(px(20.0))
            .border_1()
            .border_color(rgb(theme::border_soft()))
            .bg(rgb(theme::page()))
            .shadow_lg()
            .px(px(16.0))
            .py(px(14.0))
            .overflow_hidden()
            .occlude()
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered {
                    this.rail_over_preview = Some(ordinal);
                } else {
                    if this.rail_over_preview == Some(ordinal) {
                        this.rail_over_preview = None;
                    }
                    this.dismiss_rail_preview_later(ordinal, cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div().flex_1().min_w_0().child(
                            txt(prompt, 16.0, theme::text())
                                .font_weight(FontWeight::SEMIBOLD)
                                .line_height(px(24.0))
                                .whitespace_nowrap()
                                .text_ellipsis(),
                        ),
                    )
                    .when(self.state.subagent.is_none(), |row| {
                        row.child(
                            div()
                                .id("turn-preview-bookmark")
                                .debug_selector(|| "turn-preview-bookmark".to_string())
                                .flex_none()
                                .w(px(28.0))
                                .h(px(28.0))
                                .rounded(px(8.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(theme::hover())))
                                .child(icon(
                                    if bookmarked {
                                        IconName::BookmarkCheck
                                    } else {
                                        IconName::Bookmark
                                    },
                                    18.0,
                                    if bookmarked {
                                        theme::accent()
                                    } else {
                                        theme::faint()
                                    },
                                ))
                                .tooltip(move |window, cx| {
                                    Tooltip::new(label.clone()).build(window, cx)
                                })
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    if this.state.subagent.is_none()
                                        && let Some(id) = this.state.active_id.clone()
                                    {
                                        this.state.toggle_turn_bookmark(&id, turn);
                                        cx.notify();
                                    }
                                })),
                        )
                    }),
            )
            .when(!response.is_empty(), |card| {
                card.child(
                    div()
                        .mt(px(8.0))
                        .flex()
                        .items_start()
                        .gap(px(10.0))
                        .child(txt("•", 16.0, theme::faint()).line_height(px(24.0)))
                        .child(
                            div().flex_1().min_w_0().child(
                                txt(response, 16.0, theme::faint())
                                    .line_height(px(24.0))
                                    .max_h(px(120.0))
                                    .overflow_hidden(),
                            ),
                        ),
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
        if !turns.is_empty() {
            let max = self.transcript_scroll.max_offset().y;
            let at_bottom = max > px(0.0) && self.transcript_scroll.offset().y <= -max + px(1.0);
            if self.following_tail || at_bottom {
                return Some(turns.len() - 1);
            }
        }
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
            let group = SharedString::from(format!("user-turn-{index}"));
            let mut actions = self.user_actions(index, message, chrome, cx);
            if last_user != Some(index) {
                actions = actions
                    .opacity(0.0)
                    .group_hover(group.clone(), |style| style.opacity(1.0));
            }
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
                    div()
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
            for (slot, skill) in message.skills.iter().enumerate() {
                stack = stack.child(self.skill_block(index, slot, skill, chrome));
            }
            let mut injects = div().w_full().flex().flex_col().gap(px(6.0));
            let mut has_injects = false;
            for (slot, injection) in message.injections.iter().enumerate() {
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

        if timeline_is_consistent(message) {
            column = self.timeline_column(column, index, message, turn, chrome, cx);
        } else {
            column = self.legacy_column(column, index, message, turn, chrome, cx);
        }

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
                let chip = div()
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
                                } else {
                                    theme::muted()
                                },
                            )),
                    );
                let chip = chip
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme::hover())))
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.question_goto(&sess, index, i);
                        cx.notify();
                    }));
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
            body = body.child(self.tool_row(index, tool_index, tool, chrome, cx));
        }
        if pages > 1 {
            body = body.child(self.page_bar(index, page, pages, PagePane::Process, cx));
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
        let x = theme::INSET.min((view_w - W - 8.0).max(8.0));
        const HEAD_H: f32 = 28.0;
        const ROW_H: f32 = 18.0;
        let panel_h = (HEAD_H + rows.len() as f32 * ROW_H).min(MAX_H);
        let y = crate::ui::diff_pane::preview_top(hover.at.1 - origin_y, panel_h, view_h);
        let lines: Vec<AnyElement> = rows
            .iter()
            .map(|row| {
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
                                    .font_family(theme::code_font())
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
                                .font_family(theme::code_font()),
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
                        .py(px(4.0))
                        .children(lines),
                )
                .into_any_element(),
        )
    }

    /// The turn's changed files, as the reference's closing card.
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
                .font_family(theme::code_font())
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
            .font_family(theme::code_font())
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
                this.open_diff_turn_at(message, &path, cx);
            }))
            .into_any_element()
    }

    /// The compaction marker: one line that says a span was condensed, and the
    /// summary the model was given in its place when expanded.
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
            if !turn.settled && turn.writing {
                column = column.child(self.running_line());
            }
        } else {
            column =
                column.child(self.body_view(BodySlot::Row(BODY, index), &message.text, chrome, cx));
        }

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
    fn timeline_column(
        &self,
        mut column: Div,
        index: usize,
        message: &ChatMessage,
        turn: RowTurn,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> Div {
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
                    slots.push(TimelineSlot::Content {
                        part,
                        start,
                        end,
                        live: turn.writing && part + 1 == message.parts.len(),
                    });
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
                TimelineSlot::Content {
                    part,
                    start,
                    end,
                    live,
                } => {
                    let (painted, page, pages) =
                        self.segment_body_page(index, *part, &message.text[*start..*end], *live);
                    let mut body =
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(self.body_view(
                                BodySlot::Segment(BODY, index, *part),
                                &painted,
                                chrome,
                                cx,
                            ));
                    if pages > 1 {
                        body = body.child(self.page_bar(
                            index,
                            page,
                            pages,
                            PagePane::Segment(*part),
                            cx,
                        ));
                    }
                    column = column.child(
                        div()
                            .debug_selector({
                                let selector = format!("msg-part-{index}-{part}");
                                move || selector.clone()
                            })
                            .w_full()
                            .child(body),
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
            column = column.child(self.page_bar(index, page, pages, PagePane::Timeline, cx));
        }
        // The running line, while the turn works and no text has landed yet.
        if message.text.is_empty() && message.error.is_none() && turn.writing && !turn.settled {
            column = column.child(self.running_line());
        }
        column
    }

    /// The body page one segment shows: the reader's page, the end while the
    /// turn still writes the segment, or the first page otherwise.
    fn segment_showing_page(&self, index: usize, part: usize, pages: usize, live: bool) -> usize {
        let key = (index, part);
        let stored = self.segment_page.borrow().get(&key).copied();
        match stored {
            Some(FOLLOW_END) => pages - 1,
            Some(page) => page.min(pages - 1),
            None if live => {
                self.segment_page.borrow_mut().insert(key, FOLLOW_END);
                pages - 1
            }
            None => 0,
        }
    }

    /// The text one segment body paints for its page, the page it is on and
    /// how many pages the segment holds.
    fn segment_body_page<'a>(
        &self,
        index: usize,
        part: usize,
        text: &'a str,
        live: bool,
    ) -> (std::borrow::Cow<'a, str>, usize, usize) {
        let ranges = segment_pages(text, SEGMENT_PAGE_BYTES);
        let pages = ranges.len().max(1);
        let page = self.segment_showing_page(index, part, pages, live);
        let painted = match ranges.get(page) {
            Some(range) => segment_page_text(text, range),
            None => std::borrow::Cow::Borrowed(text),
        };
        (painted, page, pages)
    }

    /// First / previous / next / last, with the page the reader is on.
    fn page_bar(
        &self,
        index: usize,
        page: usize,
        pages: usize,
        pane: PagePane,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let lang = self.state.lang;
        let prefix = pane.prefix();
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .h(px(24.0))
            .px(px(8.0))
            .child(self.page_button(
                format!("{prefix}-first-{index}"),
                lang.tr("transcript.pageFirst"),
                0,
                index,
                pane,
                cx,
            ))
            .child(self.page_button(
                format!("{prefix}-prev-{index}"),
                lang.tr("transcript.pagePrev"),
                page.saturating_sub(1),
                index,
                pane,
                cx,
            ))
            .child(txt(format!("{}/{}", page + 1, pages), 10.5, theme::faint()))
            .child(self.page_button(
                format!("{prefix}-next-{index}"),
                lang.tr("transcript.pageNext"),
                (page + 1).min(pages - 1),
                index,
                pane,
                cx,
            ))
            .child(self.page_button(
                format!("{prefix}-last-{index}"),
                lang.tr("transcript.pageLast"),
                FOLLOW_END,
                index,
                pane,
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
        pane: PagePane,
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
                match pane {
                    PagePane::Timeline => {
                        this.timeline_page.borrow_mut().insert(index, page);
                    }
                    PagePane::Process => {
                        this.process_page.borrow_mut().insert(index, page);
                    }
                    PagePane::Segment(part) => {
                        this.segment_page.borrow_mut().insert((index, part), page);
                    }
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
                                    theme::code_size_at(content),
                                    theme::muted(),
                                    index as u64 * 1024 + 4 + slot as u64,
                                )
                                .font_family(theme::code_font())
                                .line_height(px(theme::code_line_at(content))),
                            ),
                    ),
            );
        }
        root
    }

    /// One reasoning disclosure: one Thinking segment of a turn.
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
            let (painted, page, pages) = self.segment_body_page(index, part, text, live);
            let body = self.body_state(BodySlot::Segment(THINK, index, part), &painted, cx);
            let mut column = div()
                .debug_selector({
                    let selector = think_selector("think-body", index, part);
                    move || selector.clone()
                })
                .min_w_0()
                .pt(px(4.0))
                .pb(px(4.0))
                .pl(px(22.0 + theme::delta_at(content)))
                .flex()
                .flex_col()
                .child(
                    TextView::new(&body)
                        .on_link_click(open_link)
                        .selectable(true)
                        .style(chrome.style.clone())
                        .line_height(px(theme::summary_line_at(content)))
                        .text_size(px(small))
                        .text_color(rgb(theme::muted())),
                );
            if pages > 1 {
                column =
                    column.child(self.page_bar(index, page, pages, PagePane::Segment(part), cx));
            }
            root = root.child(column);
        }
        root
    }

    /// A prompt's own action row: the time it was sent, then copy.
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
    fn tool_row(
        &self,
        message_index: usize,
        tool_index: usize,
        tool: &ToolEvent,
        chrome: &RowChrome<'_>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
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
        if let Some(change) = step_change(&name, &args, output.as_deref()) {
            let lines = change.lines;
            if let Some(path) = tool_path(&args) {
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
                        size,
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
        let content = chrome.content_size;
        let step_size = theme::step_size_at(content);
        let step_line = theme::step_line_at(content);
        let code_size = theme::code_size_at(content);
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
                    .child(txt(label, step_size, theme::faint()).flex_1())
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
            .text_size(px(code_size))
            .into_any_element(),
            None => selectable_txt(
                (
                    "step-body",
                    step_message * 64 + step_tool * 2 + usize::from(!is_input),
                ),
                text.to_string(),
                step_size,
                if is_input {
                    theme::muted()
                } else {
                    theme::faint()
                },
                step_message as u64 * 1024 + 8 + step_tool as u64 * 2 + u64::from(!is_input),
            )
            .line_height(px(step_line))
            .into_any_element(),
        };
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
        code_lang, output_body, process_summary, segment_page_text, segment_pages, single_fit,
        think_summary_live, timeline_is_consistent, tool_input_text, turn_changes,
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
    /// A body that already fits is one page: a short thought is never cut.
    #[test]
    fn a_short_segment_is_one_page() {
        let pages = segment_pages("weigh the options", super::SEGMENT_PAGE_BYTES);
        assert_eq!(pages.len(), 1, "a short thought fits one page");
        assert_eq!(pages[0], 0.."weigh the options".len());
        let just_fits = "x".repeat(super::SEGMENT_PAGE_BYTES);
        assert_eq!(
            segment_pages(&just_fits, super::SEGMENT_PAGE_BYTES),
            vec![0..just_fits.len()],
            "a body that fits the budget is not cut"
        );
    }

    /// A long segment is cut into bounded pages that cover every byte, so a
    /// single thought longer than a page still pages instead of laying out
    /// unbounded height.
    #[test]
    fn a_long_segment_is_cut_into_bounded_pages() {
        let body: String = (0..40_000)
            .map(|i| format!("line {i} of a long thought\n"))
            .collect();
        let pages = segment_pages(&body, super::SEGMENT_PAGE_BYTES);
        assert!(pages.len() > 1, "a long thought pages: {}", pages.len());
        let mut at = 0;
        for page in &pages {
            assert_eq!(page.start, at, "pages are contiguous");
            assert!(
                page.end - page.start <= super::SEGMENT_PAGE_BYTES,
                "a page is bounded: {} bytes",
                page.end - page.start
            );
            assert!(body[page.clone()].ends_with('\n'), "a page ends a line");
            at = page.end;
        }
        assert_eq!(at, body.len(), "the pages cover the whole body");
        let last = pages.last().expect("a page");
        assert!(
            body.ends_with(&body[last.clone()]),
            "the last page is the END of the thought"
        );
    }

    /// The cut lands on a line boundary, so a page does not open with half of
    /// a marker or half of a multi-byte character.
    #[test]
    fn the_cut_lands_on_a_character_and_line_boundary() {
        let body = "列车进站，车门打开。车厢里坐着一个女孩。\n".repeat(4_000);
        let pages = segment_pages(&body, super::SEGMENT_PAGE_BYTES);
        assert!(pages.len() > 1, "the body is windowed");
        for page in pages.iter().skip(1) {
            let head: String = body[page.clone()].chars().take(8).collect();
            assert!(
                head.starts_with("列车进站"),
                "the page starts at a line: {head:?}"
            );
        }
    }

    /// A single line longer than a page is cut on a character boundary, so a
    /// minified one-line thought still pages instead of becoming one huge page.
    #[test]
    fn a_long_line_is_cut_on_a_character_boundary() {
        let body = "思".repeat(6_000);
        let pages = segment_pages(&body, 1_000);
        assert!(pages.len() >= 6, "the line pages: {}", pages.len());
        for page in &pages {
            assert!(page.end - page.start <= 1_000, "a page is bounded");
            assert!(
                body.is_char_boundary(page.start) && body.is_char_boundary(page.end),
                "a cut never splits a character"
            );
        }
        assert_eq!(pages.last().expect("a page").end, body.len());
    }

    /// A cut inside a code fence keeps the opaque region opaque: the page
    /// opens with an opener, because otherwise the closing fence would swallow
    /// the page's prose.
    #[test]
    fn a_cut_inside_a_code_fence_keeps_the_code_block() {
        let prose = "thinking about the shape\n".repeat(300);
        let body = format!(
            "{prose}```rust\n{}",
            "let total = rows.sum();\n".repeat(900)
        );
        let pages = segment_pages(&body, super::SEGMENT_PAGE_BYTES);
        let inside = pages
            .iter()
            .find(|page| page.start >= prose.len())
            .expect("a page opens inside the fence");
        let painted = segment_page_text(&body, inside);
        assert!(
            painted.starts_with("```\n"),
            "the page opens with a fence: {:?}",
            &painted[..12.min(painted.len())]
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

    /// Between two lengths inside one page, the later text EXTENDS the earlier
    /// one: pages are cut greedily from the start, so a growing live segment
    /// only extends its last page and never moves the earlier ones.
    #[test]
    fn the_pages_extend_while_the_thought_grows() {
        let body: String = (0..12_000).map(|i| format!("word{i} and more\n")).collect();
        let early = segment_pages(&body[..8_000], super::SEGMENT_PAGE_BYTES);
        let later = segment_pages(&body[..8_100], super::SEGMENT_PAGE_BYTES);
        let shared = early.len().min(later.len()) - 1;
        assert!(
            early[..shared] == later[..shared],
            "pages before the last one do not move as text appends"
        );
        let grew = &body[later[early.len() - 1].clone()];
        assert!(
            grew.starts_with(&body[early[early.len() - 1].clone()]),
            "the last page extends with the new delta"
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
