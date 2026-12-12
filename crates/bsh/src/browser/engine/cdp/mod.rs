//! The rendered browser engine: Chromium over CDP.

pub(crate) mod client;
pub(crate) mod wire;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{Value, json};

use super::FrameSlot;
use client::{Client, NETWORK_IDLE};
use wire::RpcError;

/// How long a navigation waits for `Page.loadEventFired` before it settles
/// with whatever the page has.
const LOAD_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the pane waits for document structure, without waiting for
/// images, analytics, fonts or other resources to finish loading.
const PAINT_READY_TIMEOUT: Duration = Duration::from_millis(250);
/// How long after the load event a snapshot waits, so a script that runs on
/// `DOMContentLoaded` lands before the text is read.
const SETTLE: Duration = Duration::from_millis(120);
/// The capture format the pump probes with.
const FRAME_FORMAT: &str = "jpeg";
/// The quality for [`FRAME_FORMAT`].
const FRAME_QUALITY: u32 = 80;
/// How many captures the pump keeps outstanding.
const PIPELINE_DEPTH: usize = 2;

/// The frame budget while the page is changing: about thirty frames a second,
/// and a BUDGET rather than a sleep.
const FRAME_FAST: Duration = Duration::from_millis(33);
/// The frame budget while the page moves on its OWN (a carousel, a video).
const FRAME_MOTION: Duration = Duration::from_millis(66);
/// How recently the activity stamp must have moved for the input cadence.
const FRAME_INPUT_WINDOW: Duration = Duration::from_millis(600);
/// Bounded wait once the page has stopped changing, and the interval at which
/// a hidden pane notices that it is wanted again.
const FRAME_IDLE: Duration = Duration::from_millis(120);
/// Unchanged captures in a row before the pump drops to the idle cadence.
const FRAME_QUIET_TICKS: u32 = 4;
/// How long a navigation waits before its one retry.
const RETRY_PAUSE: Duration = Duration::from_millis(150);

/// `Input.dispatchKeyEvent`'s modifier bits, as the protocol defines them.
pub(crate) const ALT: u32 = 1;
/// The control bit. On Windows and Linux this is the secondary chord modifier.
pub(crate) const CTRL: u32 = 2;
/// The command/super bit, which is the secondary chord modifier on macOS.
pub(crate) const META: u32 = 4;
/// The shift bit, which turns Cmd/Ctrl-Z into redo.
pub(crate) const SHIFT: u32 = 8;

/// The pointer button an input event belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerButton {
    /// The primary button: selection, links, ordinary clicks.
    Left,
    /// The wheel button: `auxclick` and the platform's middle-click actions.
    Middle,
    /// The secondary button: the page's `contextmenu`.
    Right,
}

impl PointerButton {
    /// The protocol's name for the button, as `button` carries it.
    fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
        }
    }

    /// The protocol's bit for the button, as `buttons` carries it.
    fn mask(self) -> u32 {
        match self {
            Self::Left => 1,
            Self::Middle => 4,
            Self::Right => 2,
        }
    }
}

/// Whether a CDP failure is a transport reset rather than the page's own error.
fn is_transport_error(error: &EngineError) -> bool {
    match error {
        EngineError::Rpc { error, .. } => is_transport_text(&error.message),
        EngineError::Transport(_) => true,
        _ => false,
    }
}

/// The words Chromium uses for a dropped connection.
fn is_transport_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("connection reset")
        || lower.contains("error sending request")
        || lower.contains("connection refused")
        || lower.contains("broken pipe")
}

/// Why the engine could not do what was asked, in terms the pane can show.
#[derive(Debug, Clone)]
pub(crate) enum EngineError {
    /// No binary was found, and every place that was searched is named.
    MissingBinary {
        /// The places that were searched.
        searched: String,
        /// What to do about it.
        hint: String,
    },
    /// The process did not start.
    Spawn(String),
    /// The process started and died, or never reported a port.
    Startup {
        /// How it ended.
        status: String,
        /// The tail of its own output.
        log: String,
    },
    /// It started but the CDP handshake did not complete.
    Handshake(String),
    /// It refused a method by name, which means this build speaks less CDP.
    Unsupported {
        /// The method this client called.
        method: String,
        /// Its own error.
        error: RpcError,
    },
    /// It answered with an error.
    Rpc {
        /// The method this client called.
        method: String,
        /// Its own error.
        error: RpcError,
    },
    /// The socket failed.
    Transport(String),
    /// The socket ended.
    Closed(String),
    /// It did not answer in time.
    Timeout(String),
    /// Chromium's own sandbox cannot initialize and no outer isolation
    /// boundary applies, so an unsandboxed launch was refused (issue #325).
    Sandbox(String),
}

impl EngineError {
    /// A stable id for the failure, which the pane turns into a label.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            EngineError::MissingBinary { .. } => "binary",
            EngineError::Spawn(_) => "spawn",
            EngineError::Startup { .. } => "startup",
            EngineError::Handshake(_) => "handshake",
            EngineError::Unsupported { .. } => "protocol",
            EngineError::Rpc { .. } => "protocol",
            EngineError::Transport(_) => "transport",
            EngineError::Closed(_) => "closed",
            EngineError::Timeout(_) => "timeout",
            EngineError::Sandbox(_) => "sandbox",
        }
    }

    /// The sentence the pane shows.
    pub(crate) fn message(&self) -> String {
        match self {
            EngineError::MissingBinary { searched, .. } => {
                format!("The rendered view needs Chrome or Chromium; it is not at {searched}.")
            }
            EngineError::Spawn(message) => format!("The rendered view could not start: {message}"),
            EngineError::Startup { status, log } => {
                let tail = log.trim();
                if tail.is_empty() {
                    format!("The rendered view's engine stopped before it was ready ({status}).")
                } else {
                    format!(
                        "The rendered view's engine stopped before it was ready ({status}): {}",
                        wire::truncate(tail, 400)
                    )
                }
            }
            EngineError::Handshake(message) => {
                format!("The rendered view's engine started but did not answer CDP: {message}")
            }
            EngineError::Unsupported { method, error } => {
                format!("The rendered view's engine does not implement {method}: {error}")
            }
            EngineError::Rpc { method, error } => {
                if method.is_empty() {
                    format!("The rendered view's engine refused the call: {error}")
                } else {
                    format!("The rendered view's engine refused {method}: {error}")
                }
            }
            EngineError::Transport(message) => {
                format!("The rendered view's connection failed: {message}")
            }
            EngineError::Closed(message) => format!("The rendered view stopped: {message}"),
            EngineError::Timeout(message) => format!("The rendered view timed out: {message}"),
            EngineError::Sandbox(message) => message.clone(),
        }
    }

    /// What to do next, the pane's second line.
    pub(crate) fn hint(&self) -> String {
        match self {
            EngineError::MissingBinary { hint, .. } => hint.clone(),
            EngineError::Unsupported { .. } => String::from(
                "This Chromium build does not support the required CDP method; the text view works meanwhile.",
            ),
            _ => String::from(
                "The page's text view is still usable. Close the tab and reopen it to start a new engine.",
            ),
        }
    }
}

/// How long a navigation waits for the page to settle after its load event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settle {
    /// Tools: the full networkidle window (load + quiet).
    Idle,
    /// The pane: DOM content, without waiting for subresources to finish.
    Paint,
}

/// What a navigation decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Navigation {
    /// The page loaded.
    Loaded,
}

/// One element as the live DOM describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ElementData {
    /// Its ref number.
    pub(crate) id: u64,
    /// link, button, submit, input, textarea or select.
    pub(crate) kind: &'static str,
    /// Its visible label.
    pub(crate) label: String,
    /// A link's absolute target.
    pub(crate) href: Option<String>,
    /// A field's value.
    pub(crate) value: Option<String>,
    /// A field's type.
    pub(crate) input_type: Option<String>,
    /// A select's options.
    pub(crate) options: Vec<String>,
}

/// One page, read from the live DOM.
#[derive(Debug, Clone, Default)]
pub(crate) struct Page {
    /// The final URL.
    pub(crate) url: String,
    /// The document title, empty when it has none.
    pub(crate) title: String,
    /// The rendered text.
    pub(crate) text: String,
    /// The interactive elements, in document order.
    pub(crate) elements: Vec<ElementData>,
    /// The ref the page has focused, when it has one.
    pub(crate) focused: Option<u64>,
    /// The highest ref this read minted.
    pub(crate) max_id: u64,
}

/// What a click decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Activation {
    /// The element is a field and now has focus.
    Focused {
        /// Its ref.
        reference: String,
        /// Its kind.
        kind: String,
        /// Its label.
        label: String,
        /// How the activation was delivered: `pointer` or `script`.
        via: &'static str,
    },
    /// The click ran; the page may have changed.
    Clicked {
        /// How the click was delivered: `pointer` (a synthesized mouse event at
        /// a real box) or `script` (the DOM's own `click()`, used only when the
        /// element genuinely has no box to hit).
        via: &'static str,
    },
}

/// What typing stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Typed {
    /// The ref that was filled.
    pub(crate) reference: String,
    /// Its kind.
    pub(crate) kind: String,
    /// The value it now holds.
    pub(crate) value: String,
    /// Whether it is a password field.
    pub(crate) secret: bool,
    /// Why the type was refused, when it was: `not-on-page` or `not-an-option`.
    pub(crate) error: Option<String>,
    /// The options a select refused, when it refused.
    pub(crate) offered: Vec<String>,
}

/// The live engine.
pub(crate) struct Engine {
    /// The process and its socket.
    client: Arc<Client>,
    /// The viewport the page is laid out at.
    viewport: Mutex<(u32, u32)>,
    /// The device scale factor captures are taken at, which the pane sets to
    /// its window's own so a frame is one texture pixel per screen pixel.
    scale: Mutex<f32>,
    /// Where captured frames go.
    frames: Arc<FrameSlot>,
    /// Whether the frame pump should capture.
    streaming: Arc<AtomicBool>,
    /// The pump thread.
    pump: Mutex<Option<JoinHandle<()>>>,
    /// Told to stop when the engine drops.
    stop: Arc<AtomicBool>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Engine")
            .field("port", &self.client.port())
            .field("target", &self.client.target())
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// Start the engine and publish its frames into `frames`.
    pub(crate) fn launch(
        frames: Arc<FrameSlot>,
        viewport: (u32, u32),
    ) -> Result<Self, EngineError> {
        Self::launch_in(frames, viewport, &client::default_state_dir())
    }

    /// Launch with an explicit pidfile directory.
    pub(crate) fn launch_in(
        frames: Arc<FrameSlot>,
        viewport: (u32, u32),
        state_dir: &std::path::Path,
    ) -> Result<Self, EngineError> {
        let client = Arc::new(Client::launch_at(viewport, state_dir)?);
        let engine = Self {
            client,
            viewport: Mutex::new((viewport.0.max(1), viewport.1.max(1))),
            scale: Mutex::new(1.0),
            frames,
            streaming: Arc::new(AtomicBool::new(false)),
            pump: Mutex::new(None),
            stop: Arc::new(AtomicBool::new(false)),
        };
        // No pump yet: a pre-warmed engine that never shows a frame costs no
        // capture thread at all. set_streaming(true) starts it on first paint.
        Ok(engine)
    }

    /// The client. Tests read its own counters; nothing else needs it.
    #[cfg(test)]
    pub(crate) fn client(&self) -> &Arc<Client> {
        &self.client
    }

    /** Navigate with an explicit settle: [`Settle::Idle`] for a tool that
    reads the page, [`Settle::Paint`] for the pane whose frame is already
    live while the idle window would run. One entry point, so a caller has
    to say which need it has.

    DIRECT, on purpose (owner decision): the browser asks no egress policy,
    before or after the socket. The shell tool and the MCP transport are the
    paths the workspace allowlist governs; this pane reaches the network the
    way any browser does. */
    pub(crate) fn navigate_settling(
        &self,
        url: &str,
        settle: Settle,
    ) -> Result<Navigation, EngineError> {
        self.load(url, settle)
    }

    /// Navigate and wait for the load event.
    fn load(&self, url: &str, settle: Settle) -> Result<Navigation, EngineError> {
        self.client.shared().touch();
        let mut last = None;
        for attempt in 0..2 {
            let before = self.client.shared().loads();
            let before_dom = self.client.shared().dom_contents();
            let command = match settle {
                Settle::Idle => self.client.call("Page.navigate", json!({ "url": url })),
                Settle::Paint => self.client.call("Page.navigate", json!({ "url": url })),
            };
            match command {
                Ok(answer) => {
                    if let Some(error) = answer.get("errorText").and_then(Value::as_str) {
                        if attempt == 0 && is_transport_text(error) {
                            last = Some(error.to_string());
                            std::thread::sleep(RETRY_PAUSE);
                            continue;
                        }
                        return Err(EngineError::Rpc {
                            method: String::from("Page.navigate"),
                            error: RpcError {
                                code: 0,
                                message: error.to_string(),
                                data: None,
                            },
                        });
                    }
                    match settle {
                        Settle::Idle => {
                            self.client.wait_load(before, LOAD_TIMEOUT);
                            if !self
                                .client
                                .shared()
                                .wait_network_idle(NETWORK_IDLE, LOAD_TIMEOUT)
                            {
                                std::thread::sleep(SETTLE);
                            }
                        }
                        Settle::Paint => {
                            self.client
                                .wait_dom_content(before_dom, PAINT_READY_TIMEOUT);
                        }
                    }
                    return Ok(Navigation::Loaded);
                }
                Err(error) if attempt == 0 && is_transport_error(&error) => {
                    last = Some(error.message());
                    std::thread::sleep(RETRY_PAUSE);
                }
                Err(error) => return Err(error),
            }
        }
        Err(EngineError::Rpc {
            method: String::from("Page.navigate"),
            error: RpcError {
                code: 0,
                message: last.unwrap_or_else(|| String::from("the navigation failed twice")),
                data: None,
            },
        })
    }

    /// Re-read the live DOM, minting refs from `start`.
    pub(crate) fn snapshot(&self, start: u64) -> Result<Page, EngineError> {
        let value = self.evaluate(&snapshot_script(start))?;
        let text = value.as_str().ok_or_else(|| EngineError::Rpc {
            method: String::from("Runtime.evaluate"),
            error: RpcError {
                code: 0,
                message: String::from("the snapshot script did not return a JSON string"),
                data: Some(value.to_string()),
            },
        })?;
        let parsed: Value = serde_json::from_str(text).map_err(|error| EngineError::Rpc {
            method: String::from("Runtime.evaluate"),
            error: RpcError {
                code: 0,
                message: format!("the snapshot JSON did not parse: {error}"),
                data: Some(wire::truncate(text, 300)),
            },
        })?;
        Ok(page_from_json(&parsed))
    }

    /// Click the element a ref names.
    pub(crate) fn click(&self, reference: &str) -> Result<Activation, EngineError> {
        let point = self.evaluate(&point_script(reference))?;
        if let Some(error) = point.get("error").and_then(Value::as_str) {
            return Err(EngineError::Rpc {
                method: String::from("Runtime.evaluate"),
                error: RpcError {
                    code: 0,
                    message: error.to_string(),
                    data: None,
                },
            });
        }
        let kind = point
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("button")
            .to_string();
        let label = point
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let x = point.get("x").and_then(Value::as_f64).unwrap_or(0.0);
        let y = point.get("y").and_then(Value::as_f64).unwrap_or(0.0);
        let zero = point.get("zero").and_then(Value::as_bool).unwrap_or(false);
        if zero {
            let reference = serde_json::to_string(reference).unwrap_or_default();
            self.evaluate(&format!(
                "(() => {{ const el = document.querySelector('[data-bsh-ref=' + {reference} + ']'); if (el) {{ el.click(); return true; }} return false; }})()"
            ))?;
            std::thread::sleep(SETTLE);
            if matches!(kind.as_str(), "input" | "textarea" | "select") {
                return Ok(Activation::Focused {
                    reference: reference.to_string(),
                    kind,
                    label,
                    via: "script",
                });
            }
            return Ok(Activation::Clicked { via: "script" });
        }
        // A tool-driven activation carries no chord: it is not a reader's
        // gesture and nothing asked for a modified click.
        self.mouse(false, mouse_params("mouseMoved", x, y, None, "none", 0, 0))?;
        self.mouse(
            false,
            mouse_params(
                "mousePressed",
                x,
                y,
                Some(1),
                PointerButton::Left.name(),
                PointerButton::Left.mask(),
                0,
            ),
        )?;
        self.mouse(
            false,
            mouse_params("mouseReleased", x, y, Some(1), "left", 0, 0),
        )?;
        if matches!(kind.as_str(), "input" | "textarea" | "select") {
            // A field takes focus and stops there, which is the behaviour the
            // text view already promised: browser_type is the next call.
            return Ok(Activation::Focused {
                reference: reference.to_string(),
                kind,
                label,
                via: "pointer",
            });
        }
        std::thread::sleep(SETTLE);
        Ok(Activation::Clicked { via: "pointer" })
    }

    /// Fill a field, or choose a select option.
    pub(crate) fn type_into(&self, reference: &str, text: &str) -> Result<Typed, EngineError> {
        let prepare = self.evaluate(&type_script(reference, text))?;
        if let Some(error) = prepare.get("error").and_then(Value::as_str) {
            return Ok(Typed {
                reference: reference.to_string(),
                kind: prepare
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("input")
                    .to_string(),
                value: String::new(),
                secret: false,
                error: Some(error.to_string()),
                offered: prepare
                    .get("offered")
                    .and_then(Value::as_array)
                    .map(|options| {
                        options
                            .iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect()
                    })
                    .unwrap_or_default(),
            });
        }
        let kind = prepare
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("input")
            .to_string();
        let secret = prepare
            .get("secret")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if prepare
            .get("selected")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(Typed {
                reference: reference.to_string(),
                kind,
                value: prepare
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                secret,
                error: None,
                offered: Vec::new(),
            });
        }
        // A text field: the page has focus and its old text selected, so the
        // insert replaces it exactly.
        self.client
            .call("Input.insertText", json!({ "text": text }))?;
        let value = self.evaluate(&read_value_script(reference))?;
        Ok(Typed {
            reference: reference.to_string(),
            kind,
            value: value
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            secret,
            error: None,
            offered: Vec::new(),
        })
    }

    /// Press one key on the page's focused element.
    pub(crate) fn press(
        &self,
        key: &str,
        fire: bool,
    ) -> Result<Option<(String, String)>, EngineError> {
        self.press_with(key, 0, fire)
    }

    /// Press one key with the physical modifiers it arrived with.
    pub(crate) fn press_with(
        &self,
        key: &str,
        modifiers: u32,
        fire: bool,
    ) -> Result<Option<(String, String)>, EngineError> {
        let (name, code, vk, implied) = match key {
            "tab" => ("Tab", "Tab", 9, 0),
            "shift+tab" => ("Tab", "Tab", 9, SHIFT),
            "arrowdown" => ("ArrowDown", "ArrowDown", 40, 0),
            "arrowup" => ("ArrowUp", "ArrowUp", 38, 0),
            "arrowleft" => ("ArrowLeft", "ArrowLeft", 37, 0),
            "arrowright" => ("ArrowRight", "ArrowRight", 39, 0),
            "escape" => ("Escape", "Escape", 27, 0),
            "enter" => ("Enter", "Enter", 13, 0),
            "backspace" => ("Backspace", "Backspace", 8, 0),
            "delete" => ("Delete", "Delete", 46, 0),
            "home" => ("Home", "Home", 36, 0),
            "end" => ("End", "End", 35, 0),
            "pageup" => ("PageUp", "PageUp", 33, 0),
            "pagedown" => ("PageDown", "PageDown", 34, 0),
            other => {
                return Err(EngineError::Rpc {
                    method: String::from("browser_press"),
                    error: RpcError {
                        code: 0,
                        message: format!(
                            "{other} is not a key this view supports. Use Enter, Tab, Shift+Tab, the arrow keys, Backspace, Delete, Home, End, PageUp, PageDown or Escape."
                        ),
                        data: None,
                    },
                });
            }
        };
        let modifiers = i64::from(modifiers | implied);
        let shifted = modifiers & i64::from(SHIFT) != 0;
        self.send(
            fire,
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyDown",
                "key": name,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
                "modifiers": modifiers,
            }),
        )?;
        if let Some(text) = char_text(name) {
            self.send(
                fire,
                "Input.dispatchKeyEvent",
                json!({
                    "type": "char",
                    "key": name,
                    "text": text,
                    "unmodifiedText": text,
                    "windowsVirtualKeyCode": vk,
                    "nativeVirtualKeyCode": vk,
                    "modifiers": modifiers,
                }),
            )?;
        }
        self.send(
            fire,
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": name,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
                "modifiers": modifiers,
            }),
        )?;
        if fire {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(40));
        if key == "enter" {
            std::thread::sleep(SETTLE);
            return Ok(None);
        }
        if key == "escape" {
            return Ok(None);
        }
        let focused = self.evaluate(&focus_script(shifted || key == "arrowup"))?;
        let reference = focused.get("ref").and_then(Value::as_str);
        let label = focused
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(reference.map(|reference| (reference.to_string(), label.to_string())))
    }

    /// Go back one entry in the engine's own history.
    pub(crate) fn back(&self) -> Result<bool, EngineError> {
        self.move_history(-1)
    }

    /// Go forward one entry.
    pub(crate) fn forward(&self) -> Result<bool, EngineError> {
        self.move_history(1)
    }

    /// Move the history cursor by `step`, when that entry exists.
    fn move_history(&self, step: i64) -> Result<bool, EngineError> {
        let history = self.client.call("Page.getNavigationHistory", json!({}))?;
        let current = history
            .get("currentIndex")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let wanted = current + step;
        let entries = history
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if wanted < 0 || wanted as usize >= entries.len() {
            return Ok(false);
        }
        let Some(entry) = entries[wanted as usize].get("id").and_then(Value::as_i64) else {
            return Ok(false);
        };
        let before = self.client.shared().loads();
        self.client
            .call("Page.navigateToHistoryEntry", json!({ "entryId": entry }))?;
        self.client.wait_load(before, LOAD_TIMEOUT);
        std::thread::sleep(SETTLE);
        Ok(true)
    }

    /// Reload as a new request. Direct, like every navigation here.
    pub(crate) fn reload(&self) -> Result<(), EngineError> {
        let before = self.client.shared().loads();
        self.client.call("Page.reload", json!({}))?;
        self.client.wait_load(before, LOAD_TIMEOUT);
        std::thread::sleep(SETTLE);
        Ok(())
    }

    /// The current URL, as the page sees it.
    #[cfg(test)]
    pub(crate) fn url(&self) -> Result<String, EngineError> {
        let value = self.evaluate("location.href")?;
        Ok(value.as_str().unwrap_or_default().to_string())
    }

    /// One PNG frame, for a proof or a saved capture.
    #[cfg(test)]
    pub(crate) fn screenshot(&self) -> Result<Vec<u8>, EngineError> {
        capture(&self.client, "png", None)
    }

    /// Resize the page viewport and set the capture's device scale factor.
    pub(crate) fn resize(&self, viewport: (u32, u32), scale: f32) -> Result<(), EngineError> {
        let clamped = (viewport.0.clamp(320, 4096), viewport.1.clamp(240, 4096));
        let scale = if (0.5..=4.0).contains(&scale) {
            scale
        } else {
            1.0
        };
        if let Ok(mut slot) = self.viewport.lock() {
            *slot = clamped;
        }
        if let Ok(mut slot) = self.scale.lock() {
            *slot = scale;
        }
        self.client.resize(clamped, scale)
    }

    /// The device scale factor the page is captured at.
    pub(crate) fn scale(&self) -> f32 {
        self.scale.lock().map(|slot| *slot).unwrap_or(1.0)
    }

    /// The viewport the page is laid out at.
    pub(crate) fn viewport(&self) -> (u32, u32) {
        self.viewport
            .lock()
            .map(|slot| *slot)
            .unwrap_or((1000, 700))
    }

    /// Dispatch one page command, waiting for the answer or not.
    fn send(&self, fire: bool, method: &str, params: Value) -> Result<(), EngineError> {
        if fire {
            self.client.notify(method, params)
        } else {
            self.client.call(method, params).map(|_| ())
        }
    }

    /// Dispatch one mouse event.
    fn mouse(&self, fire: bool, params: Value) -> Result<(), EngineError> {
        self.send(fire, "Input.dispatchMouseEvent", params)
    }

    /// A press at a point: move there, then press and HOLD.
    #[cfg(test)]
    pub(crate) fn pointer_down(
        &self,
        x: f32,
        y: f32,
        clicks: u32,
        button: PointerButton,
        fire: bool,
    ) -> Result<(), EngineError> {
        self.pointer_down_with(x, y, clicks, button, 0, fire)
    }

    /// A press with the chord the reader was holding.
    pub(crate) fn pointer_down_with(
        &self,
        x: f32,
        y: f32,
        clicks: u32,
        button: PointerButton,
        modifiers: u32,
        fire: bool,
    ) -> Result<(), EngineError> {
        let (x, y) = (f64::from(x), f64::from(y));
        self.mouse(
            fire,
            mouse_params("mouseMoved", x, y, None, "none", 0, modifiers),
        )?;
        self.mouse(
            fire,
            mouse_params(
                "mousePressed",
                x,
                y,
                Some(clicks.max(1)),
                button.name(),
                button.mask(),
                modifiers,
            ),
        )
    }

    /// A pointer move: hover when no button is held, a drag while one is.
    #[cfg(test)]
    pub(crate) fn pointer_move(
        &self,
        x: f32,
        y: f32,
        pressed: Option<PointerButton>,
    ) -> Result<(), EngineError> {
        self.pointer_move_with(x, y, pressed, 0)
    }

    /// A move with the chord the reader was holding.
    pub(crate) fn pointer_move_with(
        &self,
        x: f32,
        y: f32,
        pressed: Option<PointerButton>,
        modifiers: u32,
    ) -> Result<(), EngineError> {
        self.client.notify(
            "Input.dispatchMouseEvent",
            mouse_params(
                "mouseMoved",
                f64::from(x),
                f64::from(y),
                None,
                pressed.map_or("none", PointerButton::name),
                pressed.map_or(0, PointerButton::mask),
                modifiers,
            ),
        )
    }

    /// The release that completes a press.
    #[cfg(test)]
    pub(crate) fn pointer_up(
        &self,
        x: f32,
        y: f32,
        clicks: u32,
        button: PointerButton,
        fire: bool,
    ) -> Result<(), EngineError> {
        self.pointer_up_with(x, y, clicks, button, 0, fire)
    }

    /// The release with the chord the reader was holding.
    pub(crate) fn pointer_up_with(
        &self,
        x: f32,
        y: f32,
        clicks: u32,
        button: PointerButton,
        modifiers: u32,
        fire: bool,
    ) -> Result<(), EngineError> {
        // A release reports no held buttons: `buttons` is the set STILL down,
        // and the one being released has just left it.
        self.mouse(
            fire,
            mouse_params(
                "mouseReleased",
                f64::from(x),
                f64::from(y),
                Some(clicks.max(1)),
                button.name(),
                0,
                modifiers,
            ),
        )
    }

    /// Type one printable character the way a browser does.
    pub(crate) fn type_key(
        &self,
        text: &str,
        modifiers: u32,
        fire: bool,
    ) -> Result<(), EngineError> {
        let Some((key, code, vk)) = printable_identity(text) else {
            return self.insert_text(text, fire);
        };
        let modifiers = i64::from(modifiers);
        self.send(
            fire,
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
                "modifiers": modifiers,
            }),
        )?;
        self.send(
            fire,
            "Input.dispatchKeyEvent",
            json!({
                "type": "char",
                "key": key,
                "code": code,
                "text": text,
                "unmodifiedText": text,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
                "modifiers": modifiers,
            }),
        )?;
        self.send(
            fire,
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
                "modifiers": modifiers,
            }),
        )?;
        Ok(())
    }

    /// Forward a scroll wheel event.
    #[cfg(test)]
    pub(crate) fn scroll(
        &self,
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
        fire: bool,
    ) -> Result<(), EngineError> {
        self.scroll_with(x, y, delta_x, delta_y, 0, fire)
    }

    /// Forward a wheel event with the chord the reader was holding.
    pub(crate) fn scroll_with(
        &self,
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
        modifiers: u32,
        fire: bool,
    ) -> Result<(), EngineError> {
        self.send(
            fire,
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseWheel",
                "x": f64::from(x),
                "y": f64::from(y),
                "deltaX": f64::from(delta_x),
                "deltaY": f64::from(delta_y),
                "modifiers": i64::from(modifiers),
            }),
        )
    }

    /// Forward typed text.
    pub(crate) fn insert_text(&self, text: &str, fire: bool) -> Result<(), EngineError> {
        self.send(fire, "Input.insertText", json!({ "text": text }))
    }

    /// Send one editing chord as a key event the page can see.
    fn chord(
        &self,
        key: &'static str,
        code: &'static str,
        vk: i64,
        modifiers: u32,
        fire: bool,
    ) -> Result<(), EngineError> {
        let modifiers = i64::from(modifiers);
        self.send(
            fire,
            "Input.dispatchKeyEvent",
            json!({
                "type": "rawKeyDown",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
                "modifiers": modifiers,
            }),
        )?;
        self.send(
            fire,
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": key,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
                "modifiers": modifiers,
            }),
        )?;
        Ok(())
    }

    /// Copy the page's selection.
    pub(crate) fn copy(&self, modifiers: u32) -> Result<Option<String>, EngineError> {
        self.chord("c", "KeyC", 67, modifiers, false)?;
        let value = self.evaluate(COPY_JS)?;
        Ok(value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(String::from))
    }

    /// Cut the page's selection: the copy route, then the selection is removed
    /// (the page's `cut` event may have done it itself; an accepted event is
    /// the one bsh deletes for).
    pub(crate) fn cut(&self, modifiers: u32) -> Result<Option<String>, EngineError> {
        self.chord("x", "KeyX", 88, modifiers, false)?;
        let value = self.evaluate(CUT_JS)?;
        Ok(value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(String::from))
    }

    /// Paste `text` into the page, once.
    pub(crate) fn paste(&self, text: &str, modifiers: u32) -> Result<(), EngineError> {
        self.chord("v", "KeyV", 86, modifiers, false)?;
        // A JSON string literal is the safe way to embed clipboard text in a
        // script: quotes, newlines and backslashes in the text stay data.
        let json = serde_json::to_string(text).unwrap_or_default();
        let accepted = self.evaluate(&PASTE_JS.replace("%TEXT%", &json))?;
        if accepted.as_bool().unwrap_or(true) {
            self.insert_text(text, false)?;
        }
        Ok(())
    }

    /// Select the focused field, or the whole document.
    pub(crate) fn select_all(&self, modifiers: u32, fire: bool) -> Result<(), EngineError> {
        self.chord("a", "KeyA", 65, modifiers, fire)?;
        // The selection is made by the script, whose value the pane never
        // reads: fired it still runs, in queue order behind the chord.
        self.send(
            fire,
            "Runtime.evaluate",
            json!({ "expression": SELECT_ALL_JS, "returnByValue": true, "awaitPromise": true }),
        )?;
        Ok(())
    }

    /// Undo (or redo, with SHIFT in the mask).
    pub(crate) fn undo(&self, modifiers: u32, fire: bool) -> Result<(), EngineError> {
        self.chord("z", "KeyZ", 90, modifiers, fire)
    }

    /// Forward the find chord. There is no find bar in this pane; the page's own
    /// handler is what receives it.
    pub(crate) fn find(&self, modifiers: u32, fire: bool) -> Result<(), EngineError> {
        self.chord("f", "KeyF", 70, modifiers, fire)
    }

    /// Whether frames are being captured.
    pub(crate) fn set_streaming(&self, on: bool) {
        self.streaming.store(on, Ordering::Relaxed);
        if on {
            self.ensure_pump();
        }
    }

    /// Start the frame pump once, if it is not running.
    fn ensure_pump(&self) {
        let mut slot = match self.pump.lock() {
            Ok(slot) => slot,
            Err(_) => return,
        };
        if slot.is_some() {
            return;
        }
        *slot = self.spawn_pump();
    }

    /// Spawn the capture thread: adopt a popup, probe the page, publish what
    /// changed.
    fn spawn_pump(&self) -> Option<JoinHandle<()>> {
        // The decode runs on its own thread, so the capture round trip that
        // follows it does not wait behind it. See `spawn_decoder`.
        let decoder = spawn_decoder(self.frames.clone())?;
        let stop = self.stop.clone();
        let streaming = self.streaming.clone();
        let client = self.client.clone();
        std::thread::Builder::new()
            .name(String::from("bsh-browser-pump"))
            .spawn(move || {
                let mut last: Option<String> = None;
                let mut seen_intent = client.intent();
                let mut seen_hover = client.hover();
                let mut quiet = FRAME_QUIET_TICKS;
                let mut inflight: std::collections::VecDeque<
                    std::sync::mpsc::Receiver<Result<Value, EngineError>>,
                > = std::collections::VecDeque::new();
                // When deliberate input last arrived, so the input cadence can
                // expire back to the motion one.
                let mut interacted = std::time::Instant::now() - FRAME_INPUT_WINDOW;
                // The frame count the last published change was measured from,
                // so a probe cycle can report what it cost.
                let mut cycle_started = std::time::Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    if !streaming.load(Ordering::Relaxed) {
                        // Nothing is watching: drop anything outstanding and
                        // stop spending captures on this pane.
                        inflight.clear();
                        std::thread::sleep(FRAME_IDLE);
                        continue;
                    }
                    // A click can open a window; the pane has one view, so the
                    // page it opened is shown HERE.
                    adopt_popup(&client);
                    if client.intent() != seen_intent {
                        seen_intent = client.intent();
                        quiet = 0;
                        interacted = std::time::Instant::now();
                    }
                    if client.hover() != seen_hover {
                        seen_hover = client.hover();
                        quiet = 0;
                    }
                    while inflight.len() < PIPELINE_DEPTH {
                        match client.dispatch_async(
                            "Page.captureScreenshot",
                            json!({ "format": FRAME_FORMAT, "quality": FRAME_QUALITY }),
                            Some(client.session()),
                        ) {
                            Ok(reply) => inflight.push_back(reply),
                            // The socket is down; the retry is the next loop.
                            Err(_) => break,
                        }
                    }
                    let budget = probe_budget(quiet, interacted.elapsed());
                    let remaining = budget.saturating_sub(cycle_started.elapsed());
                    client.wait_intent(remaining);
                    cycle_started = std::time::Instant::now();
                    let Some(reply) = inflight.pop_front() else {
                        continue;
                    };
                    if let Ok(Ok(answer)) = reply.recv_timeout(LOAD_TIMEOUT)
                        && let Some(text) = answer.get("data").and_then(Value::as_str)
                    {
                        if last.as_deref() == Some(text) {
                            quiet = quiet.saturating_add(1);
                        } else {
                            quiet = 0;
                            if decoder.try_send(text.to_string()).is_ok() {
                                last = Some(text.to_string());
                            }
                        }
                    }
                }
                // Dropping the sender ends the decoder once it drains.
                drop(decoder);
            })
            .ok()
    }

    /// Run one `Runtime.evaluate` and return its value.
    pub(crate) fn evaluate(&self, expression: &str) -> Result<Value, EngineError> {
        let answer = self.client.call(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
            }),
        )?;
        if let Some(details) = answer.get("exceptionDetails") {
            let text = details
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("the page script threw");
            return Err(EngineError::Rpc {
                method: String::from("Runtime.evaluate"),
                error: RpcError {
                    code: 0,
                    message: text.to_string(),
                    data: Some(wire::truncate(&details.to_string(), 300)),
                },
            });
        }
        Ok(answer
            .get("result")
            .and_then(|result| result.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(pump) = self.pump.lock().ok().and_then(|mut slot| slot.take()) {
            let _ = pump.join();
        }
    }
}

/// How long the pump waits before its next probe.
fn frame_budget(quiet: u32, since_intent: Duration, capture: Duration) -> Duration {
    if quiet >= FRAME_QUIET_TICKS {
        FRAME_IDLE.max(capture)
    } else if since_intent <= FRAME_INPUT_WINDOW {
        FRAME_FAST
    } else {
        FRAME_MOTION.max(capture)
    }
}

/// The interval between two PROBES, given the same inputs as [`frame_budget`].
fn probe_budget(quiet: u32, since_intent: Duration) -> Duration {
    frame_budget(quiet, since_intent, Duration::ZERO)
}

/// Show a page the page itself opened in THIS pane.
fn adopt_popup(client: &Client) {
    let Some((target, url)) = client.take_popup() else {
        return;
    };
    let _ = client.call_browser("Target.closeTarget", json!({ "targetId": target }));
    let _ = client.notify("Page.navigate", json!({ "url": url }));
}

/// Spawn the decode thread and return its handle.
fn spawn_decoder(frames: Arc<FrameSlot>) -> Option<async_channel::Sender<String>> {
    let (sender, queue) = async_channel::bounded::<String>(1);
    std::thread::Builder::new()
        .name(String::from("bsh-browser-decode"))
        .spawn(move || {
            while let Ok(text) = queue.recv_blocking() {
                if let Some(bytes) = wire::decode_base64(&text) {
                    store_captured(&frames, &bytes);
                }
            }
        })
        .ok()
        .map(|_| sender)
}

/// Decode one captured frame into the frame slot, paying the channel swap here.
fn store_captured(frames: &FrameSlot, bytes: &[u8]) {
    let Ok(image) = image::load_from_memory(bytes) else {
        return;
    };
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut bgra = rgba.into_raw();
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    frames.store(Arc::new(bgra), width, height);
}

/// Capture one frame as the base64 text the engine sends.
#[cfg(test)]
fn capture_b64(client: &Client, format: &str, quality: Option<u32>) -> Result<String, EngineError> {
    let mut params = json!({ "format": format });
    if let Some(quality) = quality {
        params["quality"] = json!(quality);
    }
    let answer = client.call("Page.captureScreenshot", params)?;
    answer
        .get("data")
        .and_then(Value::as_str)
        .map(String::from)
        .ok_or_else(|| EngineError::Rpc {
            method: String::from("Page.captureScreenshot"),
            error: RpcError {
                code: 0,
                message: String::from("the capture carried no data"),
                data: None,
            },
        })
}

/// Capture one frame, decoded. The path a proof or a saved capture takes,
/// where the bytes are wanted whatever they cost - so it is test-only, because
/// the pump deliberately compares text and decodes only a changed capture, and
/// a capture taken on the navigation thread is MEASURED slower than letting
/// the pump's woken probe produce the frame.
#[cfg(test)]
fn capture(client: &Client, format: &str, quality: Option<u32>) -> Result<Vec<u8>, EngineError> {
    let text = capture_b64(client, format, quality)?;
    wire::decode_base64(&text).ok_or_else(|| EngineError::Rpc {
        method: String::from("Page.captureScreenshot"),
        error: RpcError {
            code: 0,
            message: String::from("the capture was not valid base64"),
            data: None,
        },
    })
}

/// The parameters of one pointer event.
fn mouse_params(
    kind: &str,
    x: f64,
    y: f64,
    clicks: Option<u32>,
    button: &str,
    buttons: u32,
    modifiers: u32,
) -> Value {
    let mut params = json!({
        "type": kind,
        "x": x,
        "y": y,
        "button": button,
        "buttons": buttons,
        "modifiers": i64::from(modifiers),
    });
    if let Some(count) = clicks {
        params["clickCount"] = json!(count);
    }
    params
}

/// The text a named key produces, when it produces one.
fn char_text(name: &str) -> Option<&'static str> {
    match name {
        "Enter" => Some("\r"),
        _ => None,
    }
}

/// A printable character's US-keyboard identity: the DOM `key`, `code` and
/// virtual-key number a browser puts on a keydown.
fn printable_identity(text: &str) -> Option<(String, &'static str, i64)> {
    let mut chars = text.chars();
    let ch = chars.next()?;
    if chars.next().is_some() || ch.is_control() {
        return None;
    }
    let key = String::from(ch);
    let (code, vk) = match ch {
        'a'..='z' => (letter_code(ch), i64::from(ch.to_ascii_uppercase() as u8)),
        'A'..='Z' => (letter_code(ch.to_ascii_lowercase()), i64::from(ch as u8)),
        '0'..='9' => (digit_code(ch), i64::from(ch as u8)),
        ' ' => ("Space", 32),
        '`' | '~' => ("Backquote", 192),
        '-' | '_' => ("Minus", 189),
        '=' | '+' => ("Equal", 187),
        '[' | '{' => ("BracketLeft", 219),
        ']' | '}' => ("BracketRight", 221),
        '\\' | '|' => ("Backslash", 220),
        ';' | ':' => ("Semicolon", 186),
        '\'' | '"' => ("Quote", 222),
        ',' | '<' => ("Comma", 188),
        '.' | '>' => ("Period", 190),
        '/' | '?' => ("Slash", 191),
        '!' => ("Digit1", 49),
        '@' => ("Digit2", 50),
        '#' => ("Digit3", 51),
        '$' => ("Digit4", 52),
        '%' => ("Digit5", 53),
        '^' => ("Digit6", 54),
        '&' => ("Digit7", 55),
        '*' => ("Digit8", 56),
        '(' => ("Digit9", 57),
        ')' => ("Digit0", 48),
        _ => return None,
    };
    Some((key, code, vk))
}

/// The `code` of a lowercase ASCII letter.
fn letter_code(lower: char) -> &'static str {
    match lower {
        'a' => "KeyA",
        'b' => "KeyB",
        'c' => "KeyC",
        'd' => "KeyD",
        'e' => "KeyE",
        'f' => "KeyF",
        'g' => "KeyG",
        'h' => "KeyH",
        'i' => "KeyI",
        'j' => "KeyJ",
        'k' => "KeyK",
        'l' => "KeyL",
        'm' => "KeyM",
        'n' => "KeyN",
        'o' => "KeyO",
        'p' => "KeyP",
        'q' => "KeyQ",
        'r' => "KeyR",
        's' => "KeyS",
        't' => "KeyT",
        'u' => "KeyU",
        'v' => "KeyV",
        'w' => "KeyW",
        'x' => "KeyX",
        'y' => "KeyY",
        _ => "KeyZ",
    }
}

/// The `code` of an ASCII digit.
fn digit_code(digit: char) -> &'static str {
    match digit {
        '0' => "Digit0",
        '1' => "Digit1",
        '2' => "Digit2",
        '3' => "Digit3",
        '4' => "Digit4",
        '5' => "Digit5",
        '6' => "Digit6",
        '7' => "Digit7",
        '8' => "Digit8",
        _ => "Digit9",
    }
}

/// Read (and let a page override) the text a copy would put on the clipboard.
const COPY_JS: &str = r#"
(function() {
  var target = document.activeElement || document.body;
  var captured = '';
  var data = {
    setData: function(kind, value) {
      if (kind === 'text/plain' || kind === 'Text') captured = String(value);
    },
    getData: function(kind) { return kind === 'text/plain' ? captured : ''; },
    types: ['text/plain']
  };
  var event;
  try { event = new ClipboardEvent('copy', { bubbles: true, cancelable: true }); }
  catch (error) { event = new Event('copy', { bubbles: true, cancelable: true }); }
  try { Object.defineProperty(event, 'clipboardData', { value: data }); } catch (error) {}
  target.dispatchEvent(event);
  if (captured) return captured;
  var field = document.activeElement;
  if (field && (field.tagName === 'INPUT' || field.tagName === 'TEXTAREA') &&
      typeof field.selectionStart === 'number' && typeof field.selectionEnd === 'number' &&
      field.selectionEnd > field.selectionStart) {
    return String(field.value == null ? '' : field.value)
      .slice(field.selectionStart, field.selectionEnd);
  }
  var selection = window.getSelection();
  return selection ? String(selection) : '';
})()
"#;

/// Cut: the copy route, then remove the selection when the page accepted the
/// event. A page that prevents default owns the removal itself.
const CUT_JS: &str = r#"
(function() {
  var target = document.activeElement || document.body;
  var captured = '';
  var data = {
    setData: function(kind, value) {
      if (kind === 'text/plain' || kind === 'Text') captured = String(value);
    },
    getData: function(kind) { return kind === 'text/plain' ? captured : ''; },
    types: ['text/plain']
  };
  var event;
  try { event = new ClipboardEvent('cut', { bubbles: true, cancelable: true }); }
  catch (error) { event = new Event('cut', { bubbles: true, cancelable: true }); }
  try { Object.defineProperty(event, 'clipboardData', { value: data }); } catch (error) {}
  var accepted = target.dispatchEvent(event);
  var text = captured;
  var field = document.activeElement;
  var isField = field && (field.tagName === 'INPUT' || field.tagName === 'TEXTAREA') &&
    typeof field.selectionStart === 'number' && typeof field.selectionEnd === 'number';
  if (!text) {
    if (isField && field.selectionEnd > field.selectionStart) {
      text = String(field.value == null ? '' : field.value)
        .slice(field.selectionStart, field.selectionEnd);
    } else {
      var selection = window.getSelection();
      text = selection ? String(selection) : '';
    }
  }
  if (accepted) {
    if (isField && field.selectionEnd > field.selectionStart) {
      var value = String(field.value == null ? '' : field.value);
      var start = field.selectionStart;
      var end = field.selectionEnd;
      field.value = value.slice(0, start) + value.slice(end);
      field.setSelectionRange(start, start);
      var input;
      try { input = new InputEvent('input', { bubbles: true, inputType: 'deleteByCut' }); }
      catch (error) { input = new Event('input', { bubbles: true }); }
      field.dispatchEvent(input);
    } else {
      var chosen = window.getSelection();
      if (chosen && chosen.rangeCount > 0) chosen.getRangeAt(0).deleteContents();
    }
  }
  return text;
})()
"#;

/// Paste: hand the page a paste event carrying the text, and report whether the
/// page accepted it. The caller inserts the text only when accepted.
const PASTE_JS: &str = r#"
(function(text) {
  var target = document.activeElement || document.body;
  var data = {
    getData: function(kind) {
      return kind === 'text/plain' || kind === 'Text' ? text : '';
    },
    types: ['text/plain']
  };
  var event;
  try { event = new ClipboardEvent('paste', { bubbles: true, cancelable: true }); }
  catch (error) { event = new Event('paste', { bubbles: true, cancelable: true }); }
  try { Object.defineProperty(event, 'clipboardData', { value: data }); } catch (error) {}
  return target.dispatchEvent(event);
})(%TEXT%)
"#;

/// Select the focused field's whole value, or the whole document.
const SELECT_ALL_JS: &str = r#"
(function() {
  var field = document.activeElement;
  if (field && (field.tagName === 'INPUT' || field.tagName === 'TEXTAREA') &&
      typeof field.setSelectionRange === 'function') {
    field.setSelectionRange(0, String(field.value == null ? '' : field.value).length);
    return 'field';
  }
  var selection = window.getSelection();
  if (!selection) return 'none';
  var range = document.createRange();
  range.selectNodeContents(document.body);
  selection.removeAllRanges();
  selection.addRange(range);
  return 'document';
})()
"#;

/// The JS that decides what an element is. Shared by both scripts so a click
/// and a snapshot cannot disagree about a ref's kind.
pub(crate) const KIND_JS: &str = r#"
  const name = el.tagName.toLowerCase();
  let kind = 'button';
  if (name === 'a' || name === 'area') kind = 'link';
  else if (name === 'button') kind = (el.type || 'submit') === 'submit' ? 'submit' : 'button';
  else if (name === 'select') kind = 'select';
  else if (name === 'textarea') kind = 'textarea';
  else if (name === 'input') kind = (el.type === 'submit' || el.type === 'button') ? 'submit' : 'input';
  const label = ((el.innerText || '').trim().replace(/\s+/g, ' ')) ||
    el.getAttribute('aria-label') || el.getAttribute('placeholder') ||
    el.getAttribute('name') || el.getAttribute('title') || el.type || name || kind;
"#;

/// The snapshot expression: read the live DOM and stamp refs.
pub(crate) fn snapshot_script(start: u64) -> String {
    format!(
        r#"(() => {{
  const START = {start};
  const SELECTOR = 'a[href],area[href],button,input:not([type="hidden"]),textarea,select,[role="button"],[role="link"],[contenteditable="true"],[contenteditable=""]';
  let next = START;
  const elements = [];
  for (const el of Array.from(document.querySelectorAll(SELECTOR))) {{
    const style = window.getComputedStyle(el);
    if (style.display === 'none' || style.visibility === 'hidden') continue;
    let mark = el.getAttribute('data-bsh-ref');
    let id = mark ? parseInt(mark.slice(1), 10) : NaN;
    if (!Number.isFinite(id)) {{ id = next++; el.setAttribute('data-bsh-ref', 'e' + id); }}
    {KIND_JS}
    const item = {{ ref: 'e' + id, kind: kind, label: label }};
    if (kind === 'link') item.href = el.href || null;
    if (kind === 'input' || kind === 'textarea' || kind === 'select') {{
      item.value = typeof el.value === 'string' ? el.value : '';
      item.type = el.type || 'text';
    }}
    if (kind === 'select') item.options = Array.from(el.options || []).map(o => (o.textContent || '').trim()).filter(Boolean);
    elements.push(item);
  }}
  let focused = null;
  if (document.activeElement && document.activeElement.getAttribute) {{
    focused = document.activeElement.getAttribute('data-bsh-ref');
  }}
  return JSON.stringify({{
    url: location.href,
    title: document.title || '',
    text: document.body ? document.body.innerText : '',
    elements: elements,
    focused: focused,
    maxId: next - 1
  }});
}})()"#
    )
}

/// The expression that finds one ref's centre, or says why it cannot.
fn point_script(reference: &str) -> String {
    let reference = serde_json::to_string(reference).unwrap_or_else(|_| String::from("\"\""));
    format!(
        r#"(() => {{
  const el = document.querySelector('[data-bsh-ref=' + {reference} + ']');
  if (!el) return {{ error: 'not-on-page' }};
  el.scrollIntoView({{ block: 'center', inline: 'center' }});
  {KIND_JS}
  const usable = (r) => !!r && r.width > 0 && r.height > 0;
  let rect = el.getBoundingClientRect();
  let box = usable(rect);
  if (!box) {{
    let rects = Array.from(el.getClientRects()).filter(usable);
    if (!rects.length && document.createRange) {{
      try {{
        const range = document.createRange();
        range.selectNodeContents(el);
        rects = Array.from(range.getClientRects()).filter(usable);
      }} catch (_) {{}}
    }}
    if (rects.length) {{
      let left = Infinity, top = Infinity, right = -Infinity, bottom = -Infinity;
      for (const r of rects) {{
        left = Math.min(left, r.left); top = Math.min(top, r.top);
        right = Math.max(right, r.right); bottom = Math.max(bottom, r.bottom);
      }}
      if (right > left && bottom > top) {{
        rect = {{ x: left, y: top, width: right - left, height: bottom - top }};
        box = true;
      }}
    }}
  }}
  return {{
    x: rect.x + rect.width / 2,
    y: rect.y + rect.height / 2,
    zero: !box,
    kind: kind,
    label: label
  }};
}})()"#
    )
}

/// The expression that prepares a field to receive text.
fn type_script(reference: &str, text: &str) -> String {
    let reference = serde_json::to_string(reference).unwrap_or_else(|_| String::from("\"\""));
    let text = serde_json::to_string(text).unwrap_or_else(|_| String::from("\"\""));
    format!(
        r#"(() => {{
  const el = document.querySelector('[data-bsh-ref=' + {reference} + ']');
  if (!el) return {{ error: 'not-on-page', kind: 'input' }};
  const name = el.tagName.toLowerCase();
  if (name === 'select') {{
    const wanted = {text}.trim().toLowerCase();
    const options = Array.from(el.options || []);
    const exact = options.find(o => (o.textContent || '').trim().toLowerCase() === wanted);
    const prefix = options.find(o => (o.textContent || '').trim().toLowerCase().startsWith(wanted));
    const chosen = exact || prefix;
    if (!chosen) return {{ error: 'not-an-option', kind: 'select', offered: options.map(o => (o.textContent || '').trim()).filter(Boolean).slice(0, 8) }};
    el.value = chosen.value;
    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
    return {{ kind: 'select', selected: true, value: (chosen.textContent || '').trim(), secret: false }};
  }}
  el.focus();
  if (typeof el.select === 'function') el.select();
  return {{ kind: name === 'textarea' ? 'textarea' : 'input', selected: false, secret: el.type === 'password' }};
}})()"#
    )
}

/// The expression that reads a field's value back.
fn read_value_script(reference: &str) -> String {
    let reference = serde_json::to_string(reference).unwrap_or_else(|_| String::from("\"\""));
    format!(
        r#"(() => {{
  const el = document.querySelector('[data-bsh-ref=' + {reference} + ']');
  return {{ value: el && typeof el.value === 'string' ? el.value : '' }};
}})()"#
    )
}

/// The expression that names the page's focused element.
fn focus_script(_backwards: bool) -> String {
    r#"(() => {
  let el = document.activeElement;
  if (!el || el === document.body || !el.getAttribute || !el.getAttribute('data-bsh-ref')) {
    const marked = Array.from(document.querySelectorAll('[data-bsh-ref]'));
    if (!marked.length) return { ref: null, label: '' };
    el = marked[0];
    el.focus();
  }
  const label = ((el.innerText || '').trim().replace(/\s+/g, ' ')) ||
    el.getAttribute('aria-label') || el.getAttribute('placeholder') ||
    el.getAttribute('name') || el.getAttribute('title') || el.tagName.toLowerCase();
  return { ref: el.getAttribute('data-bsh-ref'), label: label };
})()"#
        .to_string()
}

/// Turn the snapshot JSON into a `Page`.
pub(crate) fn page_from_json(value: &Value) -> Page {
    let mut elements = Vec::new();
    for item in value
        .get("elements")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
    {
        let reference = item.get("ref").and_then(Value::as_str).unwrap_or("e0");
        let id = reference
            .strip_prefix('e')
            .and_then(|digits| digits.parse::<u64>().ok())
            .unwrap_or(0);
        let kind = match item.get("kind").and_then(Value::as_str) {
            Some("link") => "link",
            Some("button") => "button",
            Some("submit") => "submit",
            Some("textarea") => "textarea",
            Some("select") => "select",
            _ => "input",
        };
        elements.push(ElementData {
            id,
            kind,
            label: item
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            href: item.get("href").and_then(Value::as_str).map(String::from),
            value: item.get("value").and_then(Value::as_str).map(String::from),
            input_type: item.get("type").and_then(Value::as_str).map(String::from),
            options: item
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default(),
        });
    }
    Page {
        url: value
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        title: value
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        text: value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        elements,
        focused: value
            .get("focused")
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix('e'))
            .and_then(|digits| digits.parse::<u64>().ok()),
        max_id: value.get("maxId").and_then(Value::as_u64).unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_hand_off_must_not_be_remembered_as_displayed() {
        let (sender, queue) = async_channel::bounded::<String>(1);
        assert!(sender.try_send(String::from("frame-1")).is_ok());
        assert!(
            sender.try_send(String::from("frame-2")).is_err(),
            "a full slot must refuse: that refusal is what stops `last` advancing"
        );
        // Draining one frees exactly one slot, which is the coalescing the
        // pump relies on to catch up with a moving page.
        assert_eq!(queue.recv_blocking().as_deref(), Ok("frame-1"));
        assert!(sender.try_send(String::from("frame-3")).is_ok());
    }

    #[test]
    fn the_pipeline_depth_is_small_and_probed_between_not_around() {
        const {
            assert!(
                PIPELINE_DEPTH >= 2,
                "a serial pump pays the full queue wait"
            );
            assert!(
                PIPELINE_DEPTH <= 4,
                "a deeper pipe is latency the reader feels for little gain"
            );
        }
        assert_eq!(
            probe_budget(0, Duration::from_millis(10)),
            FRAME_FAST,
            "the probe interval is the frame budget, not the budget over depth"
        );
        assert_eq!(probe_budget(FRAME_QUIET_TICKS, Duration::ZERO), FRAME_IDLE);
    }

    #[test]
    fn the_pump_probes_losselessly_enough_but_decodes_in_jpeg() {
        assert_eq!(FRAME_FORMAT, "jpeg");
        assert!((1..=100).contains(&FRAME_QUALITY));
        // PNG is the one alternative that would still decode, and it is slower.
        assert_ne!(FRAME_FORMAT, "png");
    }

    #[test]
    fn the_frame_budget_follows_input_then_motion_then_stillness() {
        let cheap = Duration::from_millis(1);
        // A still page: the idle probe.
        assert_eq!(
            frame_budget(FRAME_QUIET_TICKS, Duration::ZERO, cheap),
            FRAME_IDLE
        );
        // The page is changing right after input: the input cadence.
        assert_eq!(
            frame_budget(0, Duration::from_millis(10), cheap),
            FRAME_FAST
        );
        // The page is changing on its own: the motion cadence, half the cost.
        assert_eq!(
            frame_budget(0, FRAME_INPUT_WINDOW + Duration::from_millis(1), cheap),
            FRAME_MOTION
        );
        // Stillness wins over a recent intent: nothing changed, so probe slowly.
        assert_eq!(
            frame_budget(FRAME_QUIET_TICKS, Duration::from_millis(10), cheap),
            FRAME_IDLE
        );
        assert!(FRAME_FAST < FRAME_MOTION && FRAME_MOTION < FRAME_IDLE);
        // A slow capture floors the page's own cadences: never more than half
        // the pump's time in a capture.
        let slow = Duration::from_millis(300);
        assert_eq!(frame_budget(FRAME_QUIET_TICKS, Duration::ZERO, slow), slow);
        assert_eq!(
            frame_budget(0, FRAME_INPUT_WINDOW + Duration::from_millis(1), slow),
            slow
        );
        // Input is the reader waiting: it keeps its cadence even on a slow host.
        assert_eq!(frame_budget(0, Duration::from_millis(10), slow), FRAME_FAST);
    }

    #[test]
    fn the_snapshot_script_keeps_an_existing_ref_and_mints_new_ones_above_the_floor() {
        let script = snapshot_script(41);
        assert!(script.contains("const START = 41;"), "{script}");
        assert!(script.contains("data-bsh-ref"), "{script}");
        assert!(!script.contains("id < START"), "{script}");
        assert!(script.contains("if (!Number.isFinite(id))"), "{script}");
    }
    #[test]
    fn a_ref_is_embedded_as_a_string_literal_not_raw() {
        let script = point_script("e3'\"");
        assert!(
            !script.contains("e3'\"'"),
            "the ref must be escaped: {script}"
        );
    }

    #[test]
    fn mouse_move_carries_the_held_button_for_drag_selection() {
        let drag = mouse_params("mouseMoved", 14.0, 22.0, None, "none", 1, 0);
        let hover = mouse_params("mouseMoved", 14.0, 22.0, None, "none", 0, 0);
        assert_eq!(drag["button"], "none");
        assert_eq!(drag["buttons"], 1);
        assert_eq!(hover["buttons"], 0);
    }

    #[test]
    fn a_right_press_names_the_right_button_and_its_mask() {
        let press = mouse_params("mousePressed", 10.0, 20.0, Some(1), "right", 2, 0);
        assert_eq!(press["button"], "right");
        assert_eq!(press["buttons"], 2);
        // A release reports no held buttons, so the page sees the press end.
        let release = mouse_params("mouseReleased", 10.0, 20.0, Some(1), "right", 0, 0);
        assert_eq!(release["button"], "right");
        assert_eq!(release["buttons"], 0);
    }

    #[test]
    fn the_mouse_params_carry_the_held_chord() {
        // A page reads `shiftKey` from this field, which is what makes
        // Shift+click extend a selection instead of replacing it.
        let shifted = mouse_params("mousePressed", 1.0, 2.0, Some(1), "left", 1, SHIFT);
        assert_eq!(shifted["modifiers"], i64::from(SHIFT));
        let plain = mouse_params("mousePressed", 1.0, 2.0, Some(1), "left", 1, 0);
        assert_eq!(plain["modifiers"], 0);
    }

    #[test]
    fn the_three_buttons_have_distinct_names_and_masks() {
        assert_eq!(PointerButton::Left.name(), "left");
        assert_eq!(PointerButton::Left.mask(), 1);
        assert_eq!(PointerButton::Right.name(), "right");
        assert_eq!(PointerButton::Right.mask(), 2);
        assert_eq!(PointerButton::Middle.name(), "middle");
        assert_eq!(PointerButton::Middle.mask(), 4);
    }

    #[test]
    fn a_snapshot_payload_becomes_the_models_page() {
        let value = json!({
            "url": "http://127.0.0.1/",
            "title": "Probe",
            "text": "hello",
            "focused": "e2",
            "maxId": 2,
            "elements": [
                { "ref": "e1", "kind": "link", "label": "a link", "href": "http://x/y" },
                { "ref": "e2", "kind": "input", "label": "type here", "value": "", "type": "text" }
            ]
        });
        let page = page_from_json(&value);
        assert_eq!(page.title, "Probe");
        assert_eq!(page.elements.len(), 2);
        assert_eq!(page.elements[0].kind, "link");
        assert_eq!(page.elements[0].id, 1);
        assert_eq!(page.elements[1].input_type.as_deref(), Some("text"));
        assert_eq!(page.focused, Some(2));
        assert_eq!(page.max_id, 2);
    }
}
