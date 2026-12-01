//! Per-client presentation preferences for the terminal interface.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::term::Key;

/// A saved theme choice. `Auto` follows terminal capability detection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Theme {
    /// Respect NO_COLOR, TERM and COLORTERM.
    #[default]
    Auto,
    /// Use the sixteen terminal palette slots.
    Ansi,
    /// Preserve shape and contrast without hue.
    Mono,
    /// Use the design's full RGB palette.
    Truecolor,
}

/// One keyboard chord a client preference can bind.
///
/// The vocabulary is deliberately non-printing: a printable character is the
/// composer's text, so a preference that bound `j` to "quit" would make the
/// prompt unusable. Control and Alt letters, plus the named editing keys, are
/// the safe set. The spelling is the storage form as well as the `/tui`
/// argument form, so a preference file and a typed command say the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chord {
    /// Control plus one ASCII letter.
    Ctrl(char),
    /// Alt plus one ASCII letter.
    Alt(char),
    /// Submit the input block (the terminal's Enter).
    Enter,
    /// Insert a line break (Shift-Enter).
    Newline,
    /// Escape, the terminal's transient-mode gesture.
    Escape,
    /// Tab, which cycles the inspector's tabs while that pane owns the keys.
    Tab,
    /// Shift-Tab, which walks the inspector's tabs backwards.
    BackTab,
    /// Backspace.
    Backspace,
    /// Delete.
    Delete,
    /// Start of line.
    Home,
    /// End of line.
    End,
    /// One character left.
    Left,
    /// One character right.
    Right,
    /// One line up in a list or the prompt history.
    Up,
    /// One line down in a list or the prompt history.
    Down,
    /// One page up.
    PageUp,
    /// One page down.
    PageDown,
}

impl Chord {
    /// Parse one chord spelling, such as `ctrl+p`, `alt+g` or `shift+tab`.
    ///
    /// Only the safe set is accepted: a bare printable character, a modifier
    /// with no key, and an unknown name all return `None` so a typo cannot
    /// silently leave a stale binding in place.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let text = text.trim().to_ascii_lowercase();
        if text.is_empty() {
            return None;
        }
        let (modifier, name) = match text.split_once('+') {
            Some((modifier, name)) => (modifier.trim(), name.trim()),
            None => ("", text.as_str()),
        };
        match modifier {
            "" => match name {
                "enter" | "return" => Some(Self::Enter),
                "newline" | "shift+enter" | "shift+return" => Some(Self::Newline),
                "esc" | "escape" => Some(Self::Escape),
                "tab" => Some(Self::Tab),
                "backtab" | "shift+tab" => Some(Self::BackTab),
                "backspace" => Some(Self::Backspace),
                "delete" | "del" => Some(Self::Delete),
                "home" => Some(Self::Home),
                "end" => Some(Self::End),
                "left" => Some(Self::Left),
                "right" => Some(Self::Right),
                "up" => Some(Self::Up),
                "down" => Some(Self::Down),
                "pageup" | "page-up" | "pgup" => Some(Self::PageUp),
                "pagedown" | "page-down" | "pgdn" => Some(Self::PageDown),
                _ => None,
            },
            "ctrl" | "control" => {
                let key = single_letter(name)?;
                Some(Self::Ctrl(key))
            }
            "alt" | "option" => {
                let key = single_letter(name)?;
                Some(Self::Alt(key))
            }
            "shift" => match name {
                "enter" | "return" => Some(Self::Newline),
                "tab" => Some(Self::BackTab),
                _ => None,
            },
            _ => None,
        }
    }

    /// The canonical spelling a preference file stores.
    pub(crate) fn spelling(self) -> String {
        match self {
            Self::Ctrl(key) => format!("ctrl+{key}"),
            Self::Alt(key) => format!("alt+{key}"),
            Self::Enter => "enter".to_string(),
            Self::Newline => "shift+enter".to_string(),
            Self::Escape => "esc".to_string(),
            Self::Tab => "tab".to_string(),
            Self::BackTab => "shift+tab".to_string(),
            Self::Backspace => "backspace".to_string(),
            Self::Delete => "delete".to_string(),
            Self::Home => "home".to_string(),
            Self::End => "end".to_string(),
            Self::Left => "left".to_string(),
            Self::Right => "right".to_string(),
            Self::Up => "up".to_string(),
            Self::Down => "down".to_string(),
            Self::PageUp => "pageup".to_string(),
            Self::PageDown => "pagedown".to_string(),
        }
    }

    /// Human-readable binding, as the footer and `/tui` print it.
    pub(crate) fn label(self) -> String {
        match self {
            Self::Ctrl(key) => format!("Ctrl+{}", key.to_ascii_uppercase()),
            Self::Alt(key) => format!("Alt+{}", key.to_ascii_uppercase()),
            Self::Enter => "Enter".to_string(),
            Self::Newline => "Shift-Enter".to_string(),
            Self::Escape => "Esc".to_string(),
            Self::Tab => "Tab".to_string(),
            Self::BackTab => "Shift-Tab".to_string(),
            Self::Backspace => "Backspace".to_string(),
            Self::Delete => "Delete".to_string(),
            Self::Home => "Home".to_string(),
            Self::End => "End".to_string(),
            Self::Left => "Left".to_string(),
            Self::Right => "Right".to_string(),
            Self::Up => "Up".to_string(),
            Self::Down => "Down".to_string(),
            Self::PageUp => "PageUp".to_string(),
            Self::PageDown => "PageDown".to_string(),
        }
    }

    /// Whether this chord is the key event a reader pressed.
    pub(crate) fn matches(self, key: &Key) -> bool {
        match (self, key) {
            (Self::Ctrl(left), Key::Ctrl(right)) => left == *right,
            (Self::Alt(left), Key::Alt(right)) => left == *right,
            (Self::Enter, Key::Enter) => true,
            (Self::Newline, Key::Newline) => true,
            (Self::Escape, Key::Escape) => true,
            (Self::Tab, Key::Tab) => true,
            (Self::BackTab, Key::BackTab) => true,
            (Self::Backspace, Key::Backspace) => true,
            (Self::Delete, Key::Delete) => true,
            (Self::Home, Key::Home) => true,
            (Self::End, Key::End) => true,
            (Self::Left, Key::Left) => true,
            (Self::Right, Key::Right) => true,
            (Self::Up, Key::Up) => true,
            (Self::Down, Key::Down) => true,
            (Self::PageUp, Key::PageUp) => true,
            (Self::PageDown, Key::PageDown) => true,
            _ => false,
        }
    }
}

impl Serialize for Chord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.spelling())
    }
}

impl<'de> Deserialize<'de> for Chord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown key chord {text:?}")))
    }
}

/// One action a client keymap can bind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyAction {
    /// Leave the terminal client.
    Quit,
    /// Open the command palette.
    Palette,
    /// Create a session.
    NewSession,
    /// Walk to the next session.
    CycleSession,
    /// Walk to the previous session.
    CycleSessionBack,
    /// Submit the composer.
    Submit,
    /// Insert a line break in the composer.
    Newline,
    /// Ask to cancel the running execution, with confirmation.
    Cancel,
}

impl KeyAction {
    /// The preference spelling of one action.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::Palette => "palette",
            Self::NewSession => "new_session",
            Self::CycleSession => "cycle_session",
            Self::CycleSessionBack => "cycle_session_back",
            Self::Submit => "submit",
            Self::Newline => "newline",
            Self::Cancel => "cancel",
        }
    }

    /// Parse one preference spelling. The historical names are accepted as
    /// aliases so a reader can use the wording they remember.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "quit" | "exit" => Some(Self::Quit),
            "palette" => Some(Self::Palette),
            "new_session" | "new" => Some(Self::NewSession),
            "cycle_session" | "next_session" | "cycle" => Some(Self::CycleSession),
            "cycle_session_back" | "previous_session" | "prev_session" | "back" => {
                Some(Self::CycleSessionBack)
            }
            "submit" | "send" => Some(Self::Submit),
            "newline" => Some(Self::Newline),
            "cancel" | "interrupt" => Some(Self::Cancel),
            _ => None,
        }
    }
}

/// The client's configurable key bindings.
///
/// Every field has the historical chord as its serde default, so a preference
/// file written before the keymap existed keeps the bindings that file was
/// written under, and an unknown field name never shifts another action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Keymap {
    /// Leave the client.
    #[serde(default = "default_quit")]
    pub(crate) quit: Chord,
    /// Open the command palette.
    #[serde(default = "default_palette")]
    pub(crate) palette: Chord,
    /// Create a session.
    #[serde(default = "default_new_session")]
    pub(crate) new_session: Chord,
    /// Walk to the next session.
    #[serde(default = "default_cycle_session")]
    pub(crate) cycle_session: Chord,
    /// Walk to the previous session.
    #[serde(default = "default_cycle_session_back")]
    pub(crate) cycle_session_back: Chord,
    /// Submit the composer.
    #[serde(default = "default_submit")]
    pub(crate) submit: Chord,
    /// Insert a line break.
    #[serde(default = "default_newline")]
    pub(crate) newline: Chord,
    /// Ask to cancel the running execution.
    #[serde(default = "default_cancel")]
    pub(crate) cancel: Chord,
}

impl Default for Keymap {
    fn default() -> Self {
        Self {
            quit: default_quit(),
            palette: default_palette(),
            new_session: default_new_session(),
            cycle_session: default_cycle_session(),
            cycle_session_back: default_cycle_session_back(),
            submit: default_submit(),
            newline: default_newline(),
            cancel: default_cancel(),
        }
    }
}

impl Keymap {
    /// The chord bound to one action.
    pub(crate) fn binding(&self, action: KeyAction) -> Chord {
        match action {
            KeyAction::Quit => self.quit,
            KeyAction::Palette => self.palette,
            KeyAction::NewSession => self.new_session,
            KeyAction::CycleSession => self.cycle_session,
            KeyAction::CycleSessionBack => self.cycle_session_back,
            KeyAction::Submit => self.submit,
            KeyAction::Newline => self.newline,
            KeyAction::Cancel => self.cancel,
        }
    }

    /// Rebind one action.
    pub(crate) fn bind(&mut self, action: KeyAction, chord: Chord) {
        match action {
            KeyAction::Quit => self.quit = chord,
            KeyAction::Palette => self.palette = chord,
            KeyAction::NewSession => self.new_session = chord,
            KeyAction::CycleSession => self.cycle_session = chord,
            KeyAction::CycleSessionBack => self.cycle_session_back = chord,
            KeyAction::Submit => self.submit = chord,
            KeyAction::Newline => self.newline = chord,
            KeyAction::Cancel => self.cancel = chord,
        }
    }

    /// Which action one key event performs, if any.
    ///
    /// The order is fixed so a conflicting preference resolves the same way on
    /// every frame and in every test: quit first, then the session gestures,
    /// then submission. `/tui keymap` reports the same order so a reader can
    /// see which binding would win.
    pub(crate) fn action(&self, key: &Key) -> Option<KeyAction> {
        const ORDER: [KeyAction; 8] = [
            KeyAction::Quit,
            KeyAction::Cancel,
            KeyAction::Palette,
            KeyAction::NewSession,
            KeyAction::CycleSession,
            KeyAction::CycleSessionBack,
            KeyAction::Submit,
            KeyAction::Newline,
        ];
        ORDER
            .into_iter()
            .find(|action| self.binding(*action).matches(key))
    }

    /// Every action and its chord, in the order a preference page lists them.
    pub(crate) fn rows(&self) -> Vec<(KeyAction, Chord)> {
        const ORDER: [KeyAction; 8] = [
            KeyAction::Quit,
            KeyAction::Palette,
            KeyAction::NewSession,
            KeyAction::CycleSession,
            KeyAction::CycleSessionBack,
            KeyAction::Submit,
            KeyAction::Newline,
            KeyAction::Cancel,
        ];
        ORDER
            .into_iter()
            .map(|action| (action, self.binding(action)))
            .collect()
    }

    /// The bindings as one sentence, for the status row and `/help`.
    pub(crate) fn text(&self) -> String {
        self.rows()
            .into_iter()
            .map(|(action, chord)| format!("{} {}", chord.label(), action.name()))
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

fn single_letter(name: &str) -> Option<char> {
    let mut characters = name.chars();
    let key = characters.next()?;
    (characters.next().is_none() && key.is_ascii_alphabetic()).then_some(key)
}

fn default_quit() -> Chord {
    Chord::Ctrl('q')
}
fn default_palette() -> Chord {
    Chord::Ctrl('p')
}
fn default_new_session() -> Chord {
    Chord::Ctrl('t')
}
fn default_cycle_session() -> Chord {
    Chord::Ctrl('n')
}
fn default_cycle_session_back() -> Chord {
    Chord::Ctrl('b')
}
fn default_submit() -> Chord {
    Chord::Enter
}
fn default_newline() -> Chord {
    Chord::Newline
}
fn default_cancel() -> Chord {
    Chord::Ctrl('c')
}

/// The most per-session drafts this client keeps.
///
/// A draft is the reader's unfinished line, so dropping one is a loss; the cap
/// only exists so a client that visited thousands of sessions does not grow a
/// preference file forever. The oldest session id is dropped first, which is
/// the same order the rail lists them.
const MAX_DRAFTS: usize = 128;

/// Preferences that belong to this terminal client, not to a Host session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Preferences {
    /// Color selection.
    pub(crate) theme: Theme,
    /// Configurable key bindings.
    pub(crate) keymap: Keymap,
    /// Composer drafts, keyed by the session they were typed for.
    ///
    /// The map is the persistence of the composer: a draft survives a session
    /// switch and a relaunch, and a send clears that session's entry. An empty
    /// draft is never stored, so "no entry" and "empty" are one state.
    pub(crate) drafts: BTreeMap<String, String>,
}

impl Preferences {
    /// Load the client's private settings; malformed or absent files use defaults.
    pub(crate) fn load(data_dir: &Path) -> Self {
        std::fs::read(data_dir.join("tui-preferences.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Persist settings with a same-directory replace.
    pub(crate) fn save(&self, data_dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(data_dir).map_err(|error| error.to_string())?;
        let target = data_dir.join("tui-preferences.json");
        let temporary = data_dir.join(format!("tui-preferences.{}.tmp", std::process::id()));
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        std::fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
        #[cfg(windows)]
        if target.exists() {
            std::fs::remove_file(&target).map_err(|error| error.to_string())?;
        }
        std::fs::rename(&temporary, &target).map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            error.to_string()
        })
    }

    /// The stored draft for one session, when it has one.
    pub(crate) fn draft(&self, session: &str) -> Option<&str> {
        self.drafts.get(session).map(String::as_str)
    }

    /// Store one session's draft, removing the entry when the text is empty.
    ///
    /// Whitespace alone is not a draft: an empty composer and a line of spaces
    /// look the same to the reader, and keeping the spaces would restore a
    /// prompt that sends nothing.
    pub(crate) fn set_draft(&mut self, session: &str, text: &str) {
        if text.trim().is_empty() {
            self.drafts.remove(session);
            return;
        }
        if self.drafts.len() >= MAX_DRAFTS
            && !self.drafts.contains_key(session)
            && let Some(oldest) = self.drafts.keys().next().cloned()
        {
            self.drafts.remove(&oldest);
        }
        self.drafts.insert(session.to_string(), text.to_string());
    }

    /// Clear one session's draft, returning whether an entry was removed.
    pub(crate) fn clear_draft(&mut self, session: &str) -> bool {
        self.drafts.remove(session).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("the clock is after the epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "bsh-tui-prefs-{label}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn a_chord_parses_only_safe_spellings() {
        assert_eq!(Chord::parse("ctrl+p"), Some(Chord::Ctrl('p')));
        assert_eq!(Chord::parse("CTRL+G"), Some(Chord::Ctrl('g')));
        assert_eq!(Chord::parse("alt+o"), Some(Chord::Alt('o')));
        assert_eq!(Chord::parse("enter"), Some(Chord::Enter));
        assert_eq!(Chord::parse("shift+enter"), Some(Chord::Newline));
        assert_eq!(Chord::parse("shift+tab"), Some(Chord::BackTab));
        assert_eq!(Chord::parse("page-up"), Some(Chord::PageUp));
        // A printable key is the composer's text and a missing key names
        // nothing, so neither can become a binding by accident.
        assert_eq!(Chord::parse("q"), None);
        assert_eq!(Chord::parse("ctrl+"), None);
        assert_eq!(Chord::parse("ctrl+1"), None);
        assert_eq!(Chord::parse("meta+x"), None);
    }

    #[test]
    fn a_chord_round_trips_through_its_spelling() {
        for text in [
            "ctrl+p",
            "alt+g",
            "enter",
            "shift+enter",
            "esc",
            "tab",
            "shift+tab",
            "backspace",
            "delete",
            "home",
            "end",
            "left",
            "right",
            "up",
            "down",
            "pageup",
            "pagedown",
        ] {
            let chord = Chord::parse(text).unwrap_or_else(|| panic!("{text} parses"));
            assert_eq!(chord.spelling(), text);
            assert_eq!(Chord::parse(&chord.spelling()), Some(chord));
        }
    }

    #[test]
    fn the_default_keymap_keeps_the_historical_bindings() {
        let keymap = Keymap::default();
        assert_eq!(keymap.quit, Chord::Ctrl('q'));
        assert_eq!(keymap.palette, Chord::Ctrl('p'));
        assert_eq!(keymap.new_session, Chord::Ctrl('t'));
        assert_eq!(keymap.cycle_session, Chord::Ctrl('n'));
        assert_eq!(keymap.cycle_session_back, Chord::Ctrl('b'));
        assert_eq!(keymap.submit, Chord::Enter);
        assert_eq!(keymap.newline, Chord::Newline);
        assert_eq!(keymap.cancel, Chord::Ctrl('c'));
    }

    #[test]
    fn a_remapped_chord_changes_which_action_a_key_dispatches() {
        let mut keymap = Keymap::default();
        assert_eq!(keymap.action(&Key::Ctrl('q')), Some(KeyAction::Quit));
        keymap.bind(KeyAction::Quit, Chord::Ctrl('d'));
        assert_eq!(keymap.action(&Key::Ctrl('q')), None);
        assert_eq!(keymap.action(&Key::Ctrl('d')), Some(KeyAction::Quit));
        keymap.bind(KeyAction::Submit, Chord::Ctrl('s'));
        assert_eq!(keymap.action(&Key::Ctrl('s')), Some(KeyAction::Submit));
        assert_eq!(
            keymap.action(&Key::Enter),
            None,
            "the old submit chord stops sending once it is remapped"
        );
        keymap.bind(KeyAction::Newline, Chord::Ctrl('j'));
        assert_eq!(keymap.action(&Key::Ctrl('j')), Some(KeyAction::Newline));
    }

    #[test]
    fn a_conflict_resolves_in_the_documented_order() {
        let mut keymap = Keymap::default();
        keymap.bind(KeyAction::CycleSession, Chord::Ctrl('q'));
        assert_eq!(
            keymap.action(&Key::Ctrl('q')),
            Some(KeyAction::Quit),
            "quit is checked before the session walk"
        );
    }

    #[test]
    fn a_preference_file_without_a_keymap_gets_the_defaults() {
        let preferences: Preferences =
            serde_json::from_str(r#"{"theme":"mono"}"#).expect("the old shape parses");
        assert_eq!(preferences.theme, Theme::Mono);
        assert_eq!(preferences.keymap, Keymap::default());
        assert!(preferences.drafts.is_empty());
    }

    #[test]
    fn preferences_round_trip_through_the_file() {
        let root = scratch("round-trip");
        let mut preferences = Preferences {
            theme: Theme::Truecolor,
            ..Preferences::default()
        };
        preferences.keymap.bind(KeyAction::Quit, Chord::Ctrl('q'));
        preferences.set_draft("session-a", "fix the parser");
        preferences
            .save(&root)
            .expect("the preference file is writable");
        let loaded = Preferences::load(&root);
        assert_eq!(loaded, preferences);
        assert_eq!(loaded.draft("session-a"), Some("fix the parser"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_draft_belongs_to_its_session_and_an_empty_line_clears_it() {
        let mut preferences = Preferences::default();
        preferences.set_draft("a", "first");
        preferences.set_draft("b", "second");
        assert_eq!(preferences.draft("a"), Some("first"));
        assert_eq!(preferences.draft("b"), Some("second"));
        preferences.set_draft(
            "a", "   
",
        );
        assert_eq!(preferences.draft("a"), None, "whitespace is not a draft");
        assert_eq!(preferences.draft("b"), Some("second"));
        assert!(preferences.clear_draft("b"));
        assert!(!preferences.clear_draft("b"));
        assert!(preferences.drafts.is_empty());
    }

    #[test]
    fn a_malformed_preference_file_uses_the_defaults() {
        let root = scratch("malformed");
        std::fs::create_dir_all(&root).expect("the scratch directory is writable");
        std::fs::write(root.join("tui-preferences.json"), b"{not json")
            .expect("the scratch file is writable");
        assert_eq!(Preferences::load(&root), Preferences::default());
        let _ = std::fs::remove_dir_all(root);
    }
}
