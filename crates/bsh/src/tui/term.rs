//! Terminal driver for the TUI client.

use std::io::{self, Write};
use std::time::Duration;

use base64::Engine as _;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::style::Print;
use ratatui::{DefaultTerminal, Frame};

/// Any-event tracking with SGR coordinates: clicks, wheel and hover motion.
const MOUSE_ON: &str = "\x1b[?1003h\x1b[?1006h";
/// The same modes off.
const MOUSE_OFF: &str = "\x1b[?1003l\x1b[?1006l";

/// One key the application understands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Key {
    /// A printable character, inserted at the input cursor.
    Char(char),
    /// Submit the input block.
    Enter,
    /// Steer the typed line into the running turn; falls back to submit when
    /// no turn is running.
    CtrlEnter,
    /// Insert a line break in the input block.
    Newline,
    /// Delete the character before the cursor.
    Backspace,
    /// Delete the character under the cursor.
    Delete,
    /// Clear the input line.
    Escape,
    /// Move the input cursor left.
    Left,
    /// Move the input cursor right.
    Right,
    /// Move the input cursor to the start of its line.
    Home,
    /// Move the input cursor past the end of its line.
    End,
    /// Move the input cursor back to the start of the previous word.
    WordLeft,
    /// Move the input cursor past the end of the next word.
    WordRight,
    /// Recall the previous prompt line.
    Up,
    /// Recall the next prompt line.
    Down,
    /// Scroll the transcript up by one page.
    PageUp,
    /// Scroll the transcript down by one page.
    PageDown,
    /// Scroll the transcript up one wheel notch.
    ScrollUp,
    /// Scroll the transcript down one wheel notch.
    ScrollDown,
    /// Toggle the open session's plan mode, or walk the inspector's tabs.
    Tab,
    /// Walk the inspector's tabs backwards.
    BackTab,
    /// A control chord: `Ctrl('c')` for `^C`.
    Ctrl(char),
    /// An Alt chord: the navigation rail's destinations, as `Alt('j')`.
    Alt(char),
    /// Text the terminal delivered as one paste, newlines and all.
    Paste(String),
    /// A left click at one cell, in the frame's own coordinates.
    Click { row: usize, column: usize },
    /// The pointer moved to one cell, in the frame's own coordinates.
    Move { row: usize, column: usize },
}

/// The most text one clipboard escape carries, in bytes.
pub(crate) const COPY_LIMIT: usize = 100_000;

/// What one copy put on the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Copied {
    /// How many characters of the message went out.
    pub(crate) chars: usize,
    /// Whether the message was longer than one escape carries.
    pub(crate) cut: bool,
}

/// Put `text` on the reader's clipboard through the terminal.
pub(crate) fn copy(text: &str) -> io::Result<Copied> {
    let (kept, cut) = carried(text);
    let sequence = copy_sequence(kept);
    let mut out = io::stdout();
    out.write_all(sequence.as_bytes())?;
    out.flush()?;
    Ok(Copied {
        chars: kept.chars().count(),
        cut,
    })
}

/// The part of `text` one copy carries, and whether anything was left behind.
fn carried(text: &str) -> (&str, bool) {
    let end = text
        .char_indices()
        .map(|(index, character)| index + character.len_utf8())
        .take_while(|end| *end <= COPY_LIMIT)
        .last()
        .unwrap_or(0);
    (&text[..end], end < text.len())
}

/// The OSC 52 sequence that makes `text` the clipboard's contents.
fn copy_sequence(text: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    format!("\x1b]52;c;{encoded}\x07")
}

/// The terminal in alternate-screen mode, restored on drop.
pub(crate) struct Terminal {
    inner: DefaultTerminal,
    /// Whether this instance currently owns terminal modes that need restoring.
    active: bool,
}

impl Terminal {
    /// Enter the alternate screen and raw mode.
    pub(crate) fn new() -> io::Result<Self> {
        let inner = ratatui::try_init()?;
        let mut terminal = Self {
            inner,
            active: true,
        };
        // Wheel and click events; plain motion is not tracked.
        if let Err(error) = execute!(io::stdout(), Print(MOUSE_ON)) {
            terminal.restore();
            return Err(error);
        }
        // A pasted block arrives as one event, not as keys.
        if let Err(error) = execute!(io::stdout(), EnableBracketedPaste) {
            terminal.restore();
            return Err(error);
        }
        Ok(terminal)
    }

    /// Paint one frame. The renderer gets the terminal's own size, so no
    /// separate resize polling is needed.
    pub(crate) fn draw(&mut self, render: impl FnOnce(&mut Frame)) -> io::Result<()> {
        self.inner.draw(render)?;
        Ok(())
    }

    /// Drop the last frame so the next draw repaints every cell.
    pub(crate) fn repaint(&mut self) -> io::Result<()> {
        self.inner.clear()?;
        Ok(())
    }

    /// Wait at most `timeout` for one key; `None` means the timeout elapsed or
    /// the terminal was resized (both are "redraw, no input").
    pub(crate) fn next_key(&mut self, timeout: Duration) -> io::Result<Option<Key>> {
        let mut wait = timeout;
        loop {
            if !event::poll(wait)? {
                return Ok(None);
            }
            match event::read()? {
                Event::Key(key) => {
                    if let Some(key) = decode(key) {
                        if key == Key::Escape && Self::swallow_sgr_report()? {
                            let _ = execute!(io::stdout(), Print(MOUSE_ON));
                            wait = Duration::ZERO;
                            continue;
                        }
                        return Ok(Some(key));
                    }
                }
                // A resize invalidates the last frame: end the wait so the
                // loop repaints against the new size.
                Event::Resize(_, _) => return Ok(None),
                // The wheel scrolls, and a left click is a selection; a drag
                // or a moved pointer is not a key and is dropped.
                Event::Mouse(mouse) => match mouse.kind {
                    MouseEventKind::ScrollUp => return Ok(Some(Key::ScrollUp)),
                    MouseEventKind::ScrollDown => return Ok(Some(Key::ScrollDown)),
                    MouseEventKind::Down(MouseButton::Left) => {
                        return Ok(Some(Key::Click {
                            row: usize::from(mouse.row),
                            column: usize::from(mouse.column),
                        }));
                    }
                    MouseEventKind::Moved => {
                        return Ok(Some(Key::Move {
                            row: usize::from(mouse.row),
                            column: usize::from(mouse.column),
                        }));
                    }
                    _ => {}
                },
                // A bracketed paste arrives as one event carrying its own
                // newlines, which is exactly what the composer wants.
                Event::Paste(text) => return Ok(Some(Key::Paste(text))),
                _ => {}
            }
            wait = Duration::ZERO;
        }
    }

    /// Consume the literal bytes of a mouse report that lost its ESC framing.
    fn swallow_sgr_report() -> io::Result<bool> {
        if !event::poll(Duration::from_millis(1))? {
            return Ok(false);
        }
        let Event::Key(first) = event::read()? else {
            return Ok(false);
        };
        if !matches!(first.code, KeyCode::Char('[')) {
            return Ok(false);
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(20);
        while std::time::Instant::now() < deadline {
            if !event::poll(Duration::from_millis(1))? {
                return Ok(true);
            }
            if let Event::Key(key) = event::read()?
                && matches!(key.code, KeyCode::Char('M') | KeyCode::Char('m'))
            {
                return Ok(true);
            }
        }
        Ok(true)
    }

    /// Hand the terminal back for the length of `run`, then take it again.
    pub(crate) fn hand_over<T>(&mut self, run: impl FnOnce() -> T) -> io::Result<T> {
        let _ = execute!(io::stdout(), DisableBracketedPaste, Print(MOUSE_OFF));
        ratatui::try_restore()?;
        self.active = false;
        let value = run();
        self.inner = ratatui::try_init()?;
        self.inner.clear()?;
        self.active = true;
        if let Err(error) = execute!(io::stdout(), Print(MOUSE_ON)) {
            self.restore();
            return Err(error);
        }
        if let Err(error) = execute!(io::stdout(), EnableBracketedPaste) {
            self.restore();
            return Err(error);
        }
        Ok(value)
    }

    /// Leave the alternate screen and restore the terminal mode.
    pub(crate) fn restore(&mut self) {
        if !self.active {
            return;
        }
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        let _ = execute!(io::stdout(), Print(MOUSE_OFF));
        let _ = ratatui::try_restore();
        self.active = false;
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Map one crossterm key event to the key the application understands.
/// `None` means "not a binding" (a function key, a chord with Alt, a release).
fn decode(key: KeyEvent) -> Option<Key> {
    // Windows reports separate press/release; only a press is input.
    if key.kind != KeyEventKind::Press {
        return None;
    }
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        // A control chord keeps its character, so Ctrl-C arrives as
        // `Ctrl('c')` rather than as a printable letter.
        KeyCode::Char(character) if control => Some(Key::Ctrl(character.to_ascii_lowercase())),
        KeyCode::Char(character) if key.modifiers.contains(KeyModifiers::ALT) => {
            Some(Key::Alt(character.to_ascii_lowercase()))
        }
        KeyCode::Char(character) => Some(Key::Char(character)),
        // Shift-Enter is a line break, the desktop composer's own binding: a
        // prompt can carry several lines, and Enter alone still sends.
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => Some(Key::Newline),
        KeyCode::Enter if control => Some(Key::CtrlEnter),
        KeyCode::Enter => Some(Key::Enter),
        KeyCode::Backspace => Some(Key::Backspace),
        KeyCode::Delete => Some(Key::Delete),
        KeyCode::Esc => Some(Key::Escape),
        KeyCode::Left
            if key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
        {
            Some(Key::WordLeft)
        }
        KeyCode::Right
            if key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
        {
            Some(Key::WordRight)
        }
        KeyCode::Left => Some(Key::Left),
        KeyCode::Right => Some(Key::Right),
        KeyCode::Home => Some(Key::Home),
        KeyCode::End => Some(Key::End),
        KeyCode::Up => Some(Key::Up),
        KeyCode::Down => Some(Key::Down),
        KeyCode::PageUp => Some(Key::PageUp),
        KeyCode::PageDown => Some(Key::PageDown),
        KeyCode::Tab => Some(Key::Tab),
        KeyCode::BackTab => Some(Key::BackTab),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_enter_is_an_explicit_submit_chord_and_shift_enter_is_a_newline() {
        let press = |modifiers: KeyModifiers| KeyEvent {
            code: KeyCode::Enter,
            modifiers,
            kind: KeyEventKind::Press,
            state: ratatui::crossterm::event::KeyEventState::empty(),
        };
        assert_eq!(decode(press(KeyModifiers::NONE)), Some(Key::Enter));
        assert_eq!(decode(press(KeyModifiers::CONTROL)), Some(Key::CtrlEnter));
        assert_eq!(decode(press(KeyModifiers::SHIFT)), Some(Key::Newline));
    }

    #[test]
    fn a_copy_is_one_osc_sequence_around_the_encoded_text() {
        let sequence = copy_sequence("héllo\nsecond line");
        let payload = sequence
            .strip_prefix("\x1b]52;c;")
            .and_then(|rest| rest.strip_suffix('\x07'))
            .expect("one OSC 52 sequence, terminated by BEL");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .expect("the payload is base64");
        assert_eq!(
            String::from_utf8(decoded).expect("the payload decodes to text"),
            "héllo\nsecond line"
        );
        // A terminal splits its input on line breaks: the sequence must not
        // carry one, or the rest of the copy would arrive as a keystroke.
        assert!(!sequence.trim_end_matches('\x07').contains(['\n', '\r']));
    }

    #[test]
    fn a_message_past_the_limit_is_cut_on_a_character_boundary() {
        // Two bytes per character, so the limit lands in the middle of one:
        // the cut has to move back to the boundary rather than split it.
        let long = "é".repeat(COPY_LIMIT);
        let (kept, cut) = carried(&long);
        assert!(cut, "a message longer than one escape is cut");
        assert!(kept.len() <= COPY_LIMIT, "the copy stays inside the limit");
        assert_eq!(
            kept.chars().count(),
            COPY_LIMIT / 2,
            "the whole characters that fit are kept"
        );
        // Cutting on a boundary is what makes the payload decode back to text.
        assert_eq!(&long[..kept.len()], kept);
        assert!(carried(&long[..kept.len()]).eq(&(kept, false)));
    }

    #[test]
    fn a_short_message_is_carried_whole() {
        let (kept, cut) = carried("one line");
        assert_eq!(kept, "one line");
        assert!(!cut);
    }
}
