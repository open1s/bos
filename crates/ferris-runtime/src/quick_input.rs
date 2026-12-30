//! Quick pick and input box requests a VS Code extension asks the workbench to
//! show.
//!
//! The headless runtime answers `MainThreadQuickOpen` on the extension host's
//! behalf and hands every interaction to the workbench through a
//! [`QuickInputBridge`]: the runtime publishes what to draw, the workbench
//! reports what the reader did, and the runtime turns that back into the reply
//! or the `ExtHostQuickOpen` notification the extension is waiting for.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

/// The most undrawn updates one bridge buffers before it drops the oldest.
const UPDATE_BACKLOG: usize = 64;

/// The process-unique id of the next interaction the workbench draws.
fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// One row of a quick pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickPickItem {
    /// The handle the extension host knows the row by.
    pub handle: u32,
    /// The row's label.
    pub label: String,
    /// Secondary text shown after the label.
    pub description: String,
    /// Supporting text shown beside the label.
    pub detail: String,
    /// Whether the row is picked; meaningful only for multi-select picks.
    pub picked: bool,
}

/// A quick pick the workbench should draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickPickView {
    /// The picker's title.
    pub title: String,
    /// The placeholder shown while the field is empty.
    pub placeholder: String,
    /// The prompt shown above the rows.
    pub prompt: String,
    /// The text in the field.
    pub value: String,
    /// The rows to draw, already filtered by `value`.
    pub items: Vec<QuickPickItem>,
    /// The handle of the active row.
    pub active: Option<u32>,
    /// The handles of the picked rows.
    pub selected: Vec<u32>,
    /// Whether more than one row can be picked.
    pub can_pick_many: bool,
    /// Whether the picker accepts input.
    pub enabled: bool,
    /// Whether the extension is still loading rows.
    pub busy: bool,
}

/// An input box the workbench should draw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickInputView {
    /// The input box's title.
    pub title: String,
    /// The prompt shown above the field.
    pub prompt: String,
    /// The placeholder shown while the field is empty.
    pub placeholder: String,
    /// The text in the field.
    pub value: String,
    /// Whether the field masks its text.
    pub password: bool,
    /// Whether the field accepts input.
    pub enabled: bool,
    /// Whether the extension is still busy with the last value.
    pub busy: bool,
    /// A validation message shown under the field.
    pub message: Option<String>,
}

/// What the workbench should draw for one interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickInputViewKind {
    /// Choose one or more rows.
    Pick(QuickPickView),
    /// Enter one line of text.
    Input(QuickInputView),
}

/// What the reader did to one interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickInputAction {
    /// The reader changed the text in the field.
    Edit {
        /// The new text.
        value: String,
    },
    /// The reader moved the active row.
    Active {
        /// The handle of the row now active.
        handle: u32,
    },
    /// The reader toggled one row's picked state.
    Toggle {
        /// The row's handle.
        handle: u32,
        /// Whether the row is now picked.
        picked: bool,
    },
    /// The reader accepted the interaction as it stands.
    Accept {
        /// The text in the field.
        value: String,
        /// The active row, for a pick.
        active: Option<u32>,
        /// The picked rows, for a multi-select pick.
        selected: Vec<u32>,
    },
    /// The reader dismissed the interaction.
    Cancel,
}

/// One interaction the workbench should draw, and where to send its answer.
#[derive(Debug, Clone)]
pub struct QuickInputPrompt {
    /// Identifies the interaction across updates; unique in the process.
    pub id: u64,
    /// What to draw.
    pub view: QuickInputViewKind,
    bridge: QuickInputBridge,
}

/// Equality is what the workbench draws: the same id with the same view. The
/// bridge back to the runtime is not part of an interaction's identity.
impl PartialEq for QuickInputPrompt {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.view == other.view
    }
}

impl QuickInputPrompt {
    /// Tell the runtime what the reader did.
    pub fn answer(&self, action: QuickInputAction) {
        self.bridge.answer(self.id, action);
    }
}

/// One change the workbench applies to what it draws.
#[derive(Debug, Clone, PartialEq)]
pub enum QuickInputUpdate {
    /// Draw, refresh or hide the interaction with this id.
    Show(QuickInputPrompt),
    /// Dismiss the interaction with this id.
    Hide {
        /// The interaction to dismiss.
        id: u64,
    },
}

#[derive(Debug, Default)]
struct BridgeState {
    updates: Vec<QuickInputUpdate>,
    answers: Vec<(u64, QuickInputAction)>,
}

/// The channel between the runtime that owns an interaction and the workbench
/// that draws it.
#[derive(Debug, Clone, Default)]
pub struct QuickInputBridge {
    state: Arc<Mutex<BridgeState>>,
}

impl QuickInputBridge {
    /// Queue one change for the workbench to apply.
    pub fn publish(&self, update: QuickInputUpdate) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.updates.len() >= UPDATE_BACKLOG {
            state.updates.remove(0);
        }
        state.updates.push(update);
    }

    /// Take the changes the workbench has not applied yet.
    pub fn take_updates(&self) -> Vec<QuickInputUpdate> {
        match self.state.lock() {
            Ok(mut state) => std::mem::take(&mut state.updates),
            Err(_) => Vec::new(),
        }
    }

    /// Send one answer from the workbench back to the runtime.
    pub fn answer(&self, id: u64, action: QuickInputAction) {
        if let Ok(mut state) = self.state.lock() {
            state.answers.push((id, action));
        }
    }

    /// Take the answers the runtime has not read yet.
    pub fn take_answers(&self) -> Vec<(u64, QuickInputAction)> {
        match self.state.lock() {
            Ok(mut state) => std::mem::take(&mut state.answers),
            Err(_) => Vec::new(),
        }
    }
}

/// What the session must do for one quick-input transition.
#[derive(Debug, Clone, PartialEq)]
pub enum QuickInputEffect {
    /// Show, refresh or hide the interaction in the workbench.
    Publish(QuickInputUpdate),
    /// Reply to the host request that was waiting on the reader.
    Reply {
        /// The host request to answer.
        req: u32,
        /// The reply value: a handle, an array of handles, a string or null.
        value: Value,
    },
    /// Notify `ExtHostQuickOpen`.
    Notify {
        /// The method on `ExtHostQuickOpen`.
        method: &'static str,
        /// Its arguments.
        args: Vec<Value>,
    },
    /// Ask the extension to validate one input box's text.
    Validate {
        /// The interaction the text belongs to.
        id: u64,
        /// The text to validate.
        value: String,
    },
}

#[derive(Debug, Clone)]
struct PickState {
    title: String,
    placeholder: String,
    prompt: String,
    value: String,
    items: Vec<QuickPickItem>,
    visible: Vec<QuickPickItem>,
    active: Option<u32>,
    selected: Vec<u32>,
    can_pick_many: bool,
    match_on_description: bool,
    match_on_detail: bool,
    sort_by_label: bool,
    enabled: bool,
    busy: bool,
}

impl Default for PickState {
    fn default() -> Self {
        Self {
            title: String::new(),
            placeholder: String::new(),
            prompt: String::new(),
            value: String::new(),
            items: Vec::new(),
            visible: Vec::new(),
            active: None,
            selected: Vec::new(),
            can_pick_many: false,
            match_on_description: true,
            match_on_detail: true,
            sort_by_label: true,
            enabled: true,
            busy: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct InputState {
    title: String,
    prompt: String,
    placeholder: String,
    value: String,
    password: bool,
    enabled: bool,
    busy: bool,
    message: Option<String>,
}

impl InputState {
    fn new() -> Self {
        Self {
            enabled: true,
            ..Self::default()
        }
    }
}

/// What the extension host last heard about a live interaction.
#[derive(Debug, Clone, Default)]
struct LiveTracking {
    shown: bool,
    sent_value: Option<String>,
    sent_active: Vec<u32>,
    sent_selected: Vec<u32>,
    /// A new items list renumbers the rows, so the extension must be told the
    /// active and selected rows again even when their handles did not move:
    /// it holds the row objects it was last told about, not their handles.
    active_dirty: bool,
    selection_dirty: bool,
}

#[derive(Debug)]
enum Kind {
    /// `window.showQuickPick`: one host request awaits the chosen handle(s).
    ResolvePick { req: u32, pick: PickState },
    /// `window.showInputBox`: one host request awaits the text.
    ResolveInput {
        req: u32,
        validate: bool,
        input: InputState,
    },
    /// `window.createQuickPick`: the extension host is notified as the reader
    /// acts.
    LivePick {
        ext_id: u64,
        pick: PickState,
        live: LiveTracking,
    },
    /// `window.createInputBox`.
    LiveInput {
        ext_id: u64,
        input: InputState,
        live: LiveTracking,
    },
}

#[derive(Debug)]
struct Interaction {
    kind: Kind,
}

fn view_effect(id: u64, kind: &Kind, bridge: &QuickInputBridge) -> QuickInputEffect {
    QuickInputEffect::Publish(QuickInputUpdate::Show(QuickInputPrompt {
        id,
        view: view_of(kind),
        bridge: bridge.clone(),
    }))
}

fn hide_effect(id: u64) -> QuickInputEffect {
    QuickInputEffect::Publish(QuickInputUpdate::Hide { id })
}

fn notify_effect(method: &'static str, args: Vec<Value>) -> QuickInputEffect {
    QuickInputEffect::Notify { method, args }
}

/// The quick-input interactions one extension-host session owns.
///
/// Every interaction the extension asks for yields the [`QuickInputEffect`]s
/// that publish it to the workbench; every reader action and every
/// `$validateInput` answer yields the effects that reach the extension host.
#[derive(Debug)]
pub struct QuickInputs {
    bridge: QuickInputBridge,
    active: Arc<AtomicBool>,
    interactions: BTreeMap<u64, Interaction>,
    /// `showQuickPick` instance number → interaction id.
    by_instance: HashMap<u32, u64>,
    /// `createQuickPick`/`createInputBox` id → interaction id.
    by_ext_id: HashMap<u64, u64>,
}

impl QuickInputs {
    /// Track interactions for one session, publishing through `bridge`.
    pub fn new(bridge: QuickInputBridge, active: Arc<AtomicBool>) -> Self {
        Self {
            bridge,
            active,
            interactions: BTreeMap::new(),
            by_instance: HashMap::new(),
            by_ext_id: HashMap::new(),
        }
    }

    /// Whether any interaction is still owned by the session.
    pub fn is_active(&self) -> bool {
        !self.interactions.is_empty()
    }

    /// Queue one show or hide for the workbench to apply.
    pub fn publish(&self, update: QuickInputUpdate) {
        self.bridge.publish(update);
    }

    /// Take the answers the reader gave since the last call.
    pub fn take_answers(&self) -> Vec<(u64, QuickInputAction)> {
        self.bridge.take_answers()
    }

    /// Drop every interaction, for a session that is ending.
    pub fn clear(&mut self) {
        self.interactions.clear();
        self.by_instance.clear();
        self.by_ext_id.clear();
        self.note_active();
    }

    fn note_active(&self) {
        self.active.store(self.is_active(), Ordering::SeqCst);
    }

    /// `MainThreadQuickOpen.$show`: `window.showQuickPick` opened a picker.
    pub fn show_quick_pick(
        &mut self,
        req: u32,
        instance: u32,
        options: &Value,
    ) -> Vec<QuickInputEffect> {
        let pick = PickState {
            title: text(options, "title"),
            placeholder: text(options, "placeHolder"),
            prompt: text(options, "prompt"),
            match_on_description: flag(options, "matchOnDescription").unwrap_or(true),
            match_on_detail: flag(options, "matchOnDetail").unwrap_or(true),
            can_pick_many: flag(options, "canPickMany").unwrap_or(false),
            enabled: true,
            ..PickState::default()
        };
        let id = next_id();
        let kind = Kind::ResolvePick { req, pick };
        let effect = view_effect(id, &kind, &self.bridge);
        self.by_instance.insert(instance, id);
        self.interactions.insert(id, Interaction { kind });
        self.note_active();
        vec![effect]
    }

    /// `MainThreadQuickOpen.$setItems`: the rows of a `showQuickPick` arrived.
    pub fn set_items(&mut self, instance: u32, items: &Value) -> Vec<QuickInputEffect> {
        let Some(&id) = self.by_instance.get(&instance) else {
            return Vec::new();
        };
        let Some(mut interaction) = self.interactions.remove(&id) else {
            return Vec::new();
        };
        let Kind::ResolvePick { pick, .. } = &mut interaction.kind else {
            self.interactions.insert(id, interaction);
            return Vec::new();
        };
        pick.items = parse_items(items);
        pick.refilter(true);
        let effect = view_effect(id, &interaction.kind, &self.bridge);
        self.interactions.insert(id, interaction);
        vec![effect]
    }

    /// `MainThreadQuickOpen.$setError`: the extension's own item promise failed,
    /// so the picker it was filling never opens.
    pub fn set_error(&mut self, instance: u32, _error: &Value) -> Vec<QuickInputEffect> {
        let Some(id) = self.by_instance.remove(&instance) else {
            return Vec::new();
        };
        let Some(interaction) = self.interactions.remove(&id) else {
            return Vec::new();
        };
        let mut effects = Vec::new();
        if let Kind::ResolvePick { req, .. } = interaction.kind {
            effects.push(QuickInputEffect::Reply {
                req,
                value: Value::Null,
            });
        }
        effects.push(hide_effect(id));
        self.note_active();
        effects
    }

    /// `MainThreadQuickOpen.$input`: `window.showInputBox` opened a field.
    pub fn show_input(
        &mut self,
        req: u32,
        options: &Value,
        validate: bool,
    ) -> Vec<QuickInputEffect> {
        let mut input = InputState::new();
        input.title = text(options, "title");
        input.prompt = text(options, "prompt");
        input.placeholder = text(options, "placeHolder");
        input.value = text(options, "value");
        input.password = flag(options, "password").unwrap_or(false);
        let id = next_id();
        let kind = Kind::ResolveInput {
            req,
            validate,
            input,
        };
        let effect = view_effect(id, &kind, &self.bridge);
        self.interactions.insert(id, Interaction { kind });
        self.note_active();
        vec![effect]
    }

    /// `MainThreadQuickOpen.$createOrUpdate`: a live picker or input box
    /// changed.
    pub fn create_or_update(&mut self, update: &Value) -> Vec<QuickInputEffect> {
        let Some(ext_id) = update.get("id").and_then(Value::as_u64) else {
            return Vec::new();
        };
        let mut effects = Vec::new();
        let id = match self.by_ext_id.get(&ext_id).copied() {
            Some(id) => id,
            None => match update.get("type").and_then(Value::as_str) {
                Some("quickPick") => {
                    let id = next_id();
                    self.by_ext_id.insert(ext_id, id);
                    self.interactions.insert(
                        id,
                        Interaction {
                            kind: Kind::LivePick {
                                ext_id,
                                pick: PickState {
                                    enabled: true,
                                    ..PickState::default()
                                },
                                live: LiveTracking::default(),
                            },
                        },
                    );
                    id
                }
                Some("inputBox") => {
                    let id = next_id();
                    self.by_ext_id.insert(ext_id, id);
                    self.interactions.insert(
                        id,
                        Interaction {
                            kind: Kind::LiveInput {
                                ext_id,
                                input: InputState::new(),
                                live: LiveTracking::default(),
                            },
                        },
                    );
                    id
                }
                _ => return effects,
            },
        };
        let Some(mut interaction) = self.interactions.remove(&id) else {
            return effects;
        };
        let mut became_hidden = false;
        match &mut interaction.kind {
            Kind::LivePick { pick, live, .. } => {
                let items_changed = apply_pick_update(pick, update);
                if items_changed {
                    live.active_dirty = true;
                    live.selection_dirty = true;
                }
                if let Some(visible) = flag(update, "visible") {
                    became_hidden = !visible && live.shown;
                    live.shown = visible;
                }
            }
            Kind::LiveInput { input, live, .. } => {
                apply_input_update(input, update);
                if let Some(visible) = flag(update, "visible") {
                    became_hidden = !visible && live.shown;
                    live.shown = visible;
                }
            }
            _ => {
                self.interactions.insert(id, interaction);
                return effects;
            }
        }
        let ext_id = match &interaction.kind {
            Kind::LivePick { ext_id, .. } | Kind::LiveInput { ext_id, .. } => *ext_id,
            _ => 0,
        };
        let shown = match &interaction.kind {
            Kind::LivePick { live, .. } | Kind::LiveInput { live, .. } => live.shown,
            _ => false,
        };
        if became_hidden {
            effects.push(notify_effect("$onDidHide", vec![json!(ext_id)]));
            effects.push(hide_effect(id));
        } else if shown {
            if let Kind::LivePick { pick, live, .. } = &mut interaction.kind {
                effects.extend(live_selection_notifications(ext_id, pick, live));
            }
            effects.push(view_effect(id, &interaction.kind, &self.bridge));
        }
        self.interactions.insert(id, interaction);
        self.note_active();
        effects
    }

    /// `MainThreadQuickOpen.$dispose`: the extension dropped a live picker or
    /// input box.
    pub fn dispose(&mut self, ext_id: u64) -> Vec<QuickInputEffect> {
        let Some(id) = self.by_ext_id.remove(&ext_id) else {
            return Vec::new();
        };
        let mut effects = Vec::new();
        if self.interactions.remove(&id).is_some() {
            effects.push(hide_effect(id));
        }
        self.note_active();
        effects
    }

    /// What the reader did in the workbench.
    pub fn apply_answer(&mut self, id: u64, action: QuickInputAction) -> Vec<QuickInputEffect> {
        let mut effects = Vec::new();
        let Some(mut interaction) = self.interactions.remove(&id) else {
            return effects;
        };
        let mut finished = false;
        match &mut interaction.kind {
            Kind::ResolvePick { req, pick, .. } => {
                let req = *req;
                match action {
                    QuickInputAction::Edit { value } => {
                        pick.value = value;
                        pick.refilter(false);
                        effects.push(view_effect(id, &interaction.kind, &self.bridge));
                    }
                    QuickInputAction::Active { handle } => {
                        if pick.visible.iter().any(|item| item.handle == handle) {
                            pick.active = Some(handle);
                        }
                    }
                    QuickInputAction::Toggle { handle, picked } => {
                        pick.selected.retain(|selected| *selected != handle);
                        if picked {
                            pick.selected.push(handle);
                        }
                    }
                    QuickInputAction::Accept { .. } => {
                        let value = pick.answer().unwrap_or(Value::Null);
                        finished = true;
                        effects.push(QuickInputEffect::Reply { req, value });
                    }
                    QuickInputAction::Cancel => {
                        finished = true;
                        effects.push(QuickInputEffect::Reply {
                            req,
                            value: Value::Null,
                        });
                    }
                }
            }
            Kind::ResolveInput {
                req,
                validate,
                input,
            } => {
                let req = *req;
                let validate = *validate;
                match action {
                    QuickInputAction::Edit { value } => {
                        input.value = value;
                        input.message = None;
                        effects.push(view_effect(id, &interaction.kind, &self.bridge));
                    }
                    QuickInputAction::Accept { value, .. } => {
                        input.value = value.clone();
                        if validate {
                            effects.push(QuickInputEffect::Validate { id, value });
                        } else {
                            finished = true;
                            effects.push(QuickInputEffect::Reply {
                                req,
                                value: Value::String(value),
                            });
                        }
                    }
                    QuickInputAction::Cancel => {
                        finished = true;
                        effects.push(QuickInputEffect::Reply {
                            req,
                            value: Value::Null,
                        });
                    }
                    QuickInputAction::Active { .. } | QuickInputAction::Toggle { .. } => {}
                }
            }
            Kind::LivePick { ext_id, pick, live } => {
                let ext_id = *ext_id;
                match action {
                    QuickInputAction::Edit { value } => {
                        pick.value = value.clone();
                        pick.refilter(false);
                        if live.sent_value.as_deref() != Some(value.as_str()) {
                            live.sent_value = Some(value.clone());
                            effects.push(notify_effect(
                                "$onDidChangeValue",
                                vec![json!(ext_id), json!(value)],
                            ));
                        }
                        effects.extend(live_selection_notifications(ext_id, pick, live));
                        effects.push(view_effect(id, &interaction.kind, &self.bridge));
                    }
                    QuickInputAction::Active { handle } => {
                        if pick.visible.iter().any(|item| item.handle == handle) {
                            pick.active = Some(handle);
                            effects.extend(live_selection_notifications(ext_id, pick, live));
                        }
                    }
                    QuickInputAction::Toggle { handle, picked } => {
                        if pick.can_pick_many {
                            pick.selected.retain(|selected| *selected != handle);
                            if picked {
                                pick.selected.push(handle);
                            }
                            effects.extend(live_selection_notifications(ext_id, pick, live));
                        }
                    }
                    QuickInputAction::Accept {
                        value,
                        active,
                        selected,
                    } => {
                        pick.value = value.clone();
                        if let Some(handle) = active {
                            pick.active = Some(handle);
                        }
                        if pick.can_pick_many {
                            pick.selected = selected;
                        }
                        if live.sent_value.as_deref() != Some(value.as_str()) {
                            live.sent_value = Some(value.clone());
                            effects.push(notify_effect(
                                "$onDidChangeValue",
                                vec![json!(ext_id), json!(value)],
                            ));
                        }
                        effects.extend(live_selection_notifications(ext_id, pick, live));
                        effects.push(notify_effect("$onDidAccept", vec![json!(ext_id)]));
                    }
                    QuickInputAction::Cancel => {
                        finished = true;
                        effects.push(notify_effect("$onDidHide", vec![json!(ext_id)]));
                    }
                }
            }
            Kind::LiveInput {
                ext_id,
                input,
                live,
            } => {
                let ext_id = *ext_id;
                match action {
                    QuickInputAction::Edit { value } => {
                        input.value = value.clone();
                        if live.sent_value.as_deref() != Some(value.as_str()) {
                            live.sent_value = Some(value.clone());
                            effects.push(notify_effect(
                                "$onDidChangeValue",
                                vec![json!(ext_id), json!(value)],
                            ));
                        }
                        effects.push(view_effect(id, &interaction.kind, &self.bridge));
                    }
                    QuickInputAction::Accept { value, .. } => {
                        input.value = value.clone();
                        if live.sent_value.as_deref() != Some(value.as_str()) {
                            live.sent_value = Some(value.clone());
                            effects.push(notify_effect(
                                "$onDidChangeValue",
                                vec![json!(ext_id), json!(value)],
                            ));
                        }
                        effects.push(notify_effect("$onDidAccept", vec![json!(ext_id)]));
                    }
                    QuickInputAction::Cancel => {
                        finished = true;
                        effects.push(notify_effect("$onDidHide", vec![json!(ext_id)]));
                    }
                    QuickInputAction::Active { .. } | QuickInputAction::Toggle { .. } => {}
                }
            }
        }
        if finished {
            self.by_instance.retain(|_, mapped| *mapped != id);
            self.by_ext_id.retain(|_, mapped| *mapped != id);
            effects.push(hide_effect(id));
        } else {
            self.interactions.insert(id, interaction);
        }
        self.note_active();
        effects
    }

    /// The answer to one `$validateInput` call the session sent to the
    /// extension host.
    pub fn apply_validation(&mut self, id: u64, result: &Value) -> Vec<QuickInputEffect> {
        let mut effects = Vec::new();
        let Some(mut interaction) = self.interactions.remove(&id) else {
            return effects;
        };
        let Kind::ResolveInput { req, input, .. } = &mut interaction.kind else {
            self.interactions.insert(id, interaction);
            return effects;
        };
        let req = *req;
        match validation_message(result) {
            Some(message) => {
                input.message = Some(message);
                effects.push(view_effect(id, &interaction.kind, &self.bridge));
                self.interactions.insert(id, interaction);
            }
            None => {
                let value = input.value.clone();
                effects.push(QuickInputEffect::Reply {
                    req,
                    value: Value::String(value),
                });
                effects.push(hide_effect(id));
                self.by_instance.retain(|_, mapped| *mapped != id);
            }
        }
        self.note_active();
        effects
    }
}

impl PickState {
    /// Recompute the rows shown for the current text. `keep_active` keeps the
    /// active row when it is still shown; otherwise the first row becomes
    /// active.
    fn refilter(&mut self, keep_active: bool) {
        let previous = self.active;
        self.visible = visible_items(self);
        let still_shown = keep_active
            && previous.is_some_and(|handle| self.visible.iter().any(|item| item.handle == handle));
        if !still_shown {
            self.active = self.visible.first().map(|item| item.handle);
        }
    }

    /// The reply of a `showQuickPick` accept.
    fn answer(&self) -> Option<Value> {
        if self.can_pick_many {
            if self.selected.is_empty() {
                return None;
            }
            return Some(Value::Array(
                self.selected.iter().map(|handle| json!(handle)).collect(),
            ));
        }
        self.active.map(|handle| json!(handle))
    }
}

/// The rows a pick shows for its text: matching rows, best match first.
fn visible_items(pick: &PickState) -> Vec<QuickPickItem> {
    let needle = pick.value.trim().to_lowercase();
    if needle.is_empty() {
        return pick.items.clone();
    }
    let tokens: Vec<&str> = needle.split_whitespace().collect();
    let mut ranked: Vec<(u8, usize, &QuickPickItem)> = pick
        .items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            item_score(
                item,
                &needle,
                &tokens,
                pick.match_on_description,
                pick.match_on_detail,
            )
            .map(|score| (score, index, item))
        })
        .collect();
    if pick.sort_by_label {
        ranked.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| {
                    left.2
                        .label
                        .to_lowercase()
                        .cmp(&right.2.label.to_lowercase())
                })
                .then(left.1.cmp(&right.1))
        });
    } else {
        ranked.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    }
    ranked
        .into_iter()
        .map(|(_, _, item)| item.clone())
        .collect()
}

/// Why one row matches the typed text, higher being a better match.
fn item_score(
    item: &QuickPickItem,
    needle: &str,
    tokens: &[&str],
    match_description: bool,
    match_detail: bool,
) -> Option<u8> {
    let label = item.label.to_lowercase();
    if label == needle {
        return Some(4);
    }
    if label.starts_with(needle) {
        return Some(3);
    }
    if tokens.iter().all(|token| label.contains(token)) {
        return Some(2);
    }
    let mut haystack = label;
    if match_description {
        haystack.push(' ');
        haystack.push_str(&item.description.to_lowercase());
    }
    if match_detail {
        haystack.push(' ');
        haystack.push_str(&item.detail.to_lowercase());
    }
    tokens
        .iter()
        .all(|token| haystack.contains(token))
        .then_some(1)
}

fn parse_items(items: &Value) -> Vec<QuickPickItem> {
    items
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item.get("type").and_then(Value::as_str) != Some("separator"))
        .filter_map(|item| {
            let handle = item.get("handle").and_then(Value::as_u64)? as u32;
            Some(QuickPickItem {
                handle,
                label: text(item, "label"),
                description: text(item, "description"),
                detail: text(item, "detail"),
                picked: flag(item, "picked").unwrap_or(false),
            })
        })
        .collect()
}

/// Apply one `$createOrUpdate` delta to a pick; returns whether its rows
/// changed.
fn apply_pick_update(pick: &mut PickState, update: &Value) -> bool {
    if let Some(value) = text_opt(update, "title") {
        pick.title = value;
    }
    if let Some(value) = text_opt(update, "placeholder") {
        pick.placeholder = value;
    }
    if let Some(value) = text_opt(update, "prompt") {
        pick.prompt = value;
    }
    if let Some(value) = text_opt(update, "value") {
        pick.value = value;
    }
    if let Some(value) = flag(update, "canSelectMany") {
        pick.can_pick_many = value;
    }
    if let Some(value) = flag(update, "matchOnDescription") {
        pick.match_on_description = value;
    }
    if let Some(value) = flag(update, "matchOnDetail") {
        pick.match_on_detail = value;
    }
    if let Some(value) = flag(update, "sortByLabel") {
        pick.sort_by_label = value;
    }
    if let Some(value) = flag(update, "enabled") {
        pick.enabled = value;
    }
    if let Some(value) = flag(update, "busy") {
        pick.busy = value;
    }
    let mut refreshed = false;
    let mut items_changed = false;
    if let Some(items) = update.get("items")
        && items.is_array()
    {
        // Handles are indices into the extension's own list, so the active
        // row only survives an items update when the same handle still names
        // the same label there.
        let previous = pick.active.and_then(|handle| {
            pick.items
                .iter()
                .find(|item| item.handle == handle)
                .map(|item| (handle, item.label.clone()))
        });
        pick.items = parse_items(items);
        pick.refilter(false);
        items_changed = true;
        if let Some((handle, label)) = previous
            && pick
                .visible
                .iter()
                .any(|item| item.handle == handle && item.label == label)
        {
            pick.active = Some(handle);
        }
        refreshed = true;
    }
    if let Some(active) = handles(update.get("activeItems")) {
        pick.active = active.first().copied();
        refreshed = true;
    }
    if let Some(selected) = handles(update.get("selectedItems")) {
        pick.selected = selected;
    }
    if !refreshed {
        pick.refilter(true);
    }
    items_changed
}

fn apply_input_update(input: &mut InputState, update: &Value) {
    if let Some(value) = text_opt(update, "title") {
        input.title = value;
    }
    if let Some(value) = text_opt(update, "prompt") {
        input.prompt = value;
    }
    if let Some(value) = text_opt(update, "placeholder") {
        input.placeholder = value;
    }
    if let Some(value) = text_opt(update, "value") {
        input.value = value;
    }
    if let Some(value) = flag(update, "password") {
        input.password = value;
    }
    if let Some(value) = flag(update, "enabled") {
        input.enabled = value;
    }
    if let Some(value) = flag(update, "busy") {
        input.busy = value;
    }
    if let Some(message) = text_opt(update, "validationMessage") {
        input.message = (!message.is_empty()).then_some(message);
    }
}

fn live_selection_notifications(
    ext_id: u64,
    pick: &PickState,
    live: &mut LiveTracking,
) -> Vec<QuickInputEffect> {
    let mut effects = Vec::new();
    let active: Vec<u32> = pick.active.into_iter().collect();
    if live.active_dirty || live.sent_active != active {
        live.active_dirty = false;
        live.sent_active = active.clone();
        effects.push(QuickInputEffect::Notify {
            method: "$onDidChangeActive",
            args: vec![json!(ext_id), json!(active)],
        });
    }
    let selected: Vec<u32> = if pick.can_pick_many {
        pick.selected.clone()
    } else {
        active
    };
    if live.selection_dirty || live.sent_selected != selected {
        live.selection_dirty = false;
        live.sent_selected = selected.clone();
        effects.push(QuickInputEffect::Notify {
            method: "$onDidChangeSelection",
            args: vec![json!(ext_id), json!(selected)],
        });
    }
    effects
}

fn view_of(kind: &Kind) -> QuickInputViewKind {
    match kind {
        Kind::ResolvePick { pick, .. } | Kind::LivePick { pick, .. } => {
            QuickInputViewKind::Pick(QuickPickView {
                title: pick.title.clone(),
                placeholder: pick.placeholder.clone(),
                prompt: pick.prompt.clone(),
                value: pick.value.clone(),
                items: pick.visible.clone(),
                active: pick.active,
                selected: pick.selected.clone(),
                can_pick_many: pick.can_pick_many,
                enabled: pick.enabled,
                busy: pick.busy,
            })
        }
        Kind::ResolveInput { input, .. } | Kind::LiveInput { input, .. } => {
            QuickInputViewKind::Input(QuickInputView {
                title: input.title.clone(),
                prompt: input.prompt.clone(),
                placeholder: input.placeholder.clone(),
                value: input.value.clone(),
                password: input.password,
                enabled: input.enabled,
                busy: input.busy,
                message: input.message.clone(),
            })
        }
    }
}

/// The message a `$validateInput` result shows, or `None` when the text is
/// valid.
fn validation_message(result: &Value) -> Option<String> {
    match result {
        Value::Null => None,
        Value::String(message) if message.is_empty() => None,
        Value::String(message) => Some(message.clone()),
        Value::Object(map) => {
            let content = map
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let severity = map.get("severity").and_then(Value::as_u64).unwrap_or(0);
            // Severity 0 is `Ignore`: the extension reported nothing to show.
            if content.is_empty() || severity == 0 {
                None
            } else {
                Some(content.to_string())
            }
        }
        _ => None,
    }
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// A string field of a delta, when the update carries it.
fn text_opt(value: &Value, key: &str) -> Option<String> {
    let entry = value.get(key)?;
    Some(match entry {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        _ => entry.to_string(),
    })
}

fn flag(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(Value::as_bool)
}

fn handles(value: Option<&Value>) -> Option<Vec<u32>> {
    let array = value?.as_array()?;
    Some(
        array
            .iter()
            .filter_map(Value::as_u64)
            .map(|handle| handle as u32)
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Value {
        json!([
            { "handle": 0, "label": "main", "detail": "abc1234 — First change" },
            { "handle": 1, "label": "feature", "detail": "def5678 — Second change" },
            { "handle": 2, "label": "fix", "detail": "fedcba9 — Third change" },
        ])
    }

    fn new_inputs() -> (QuickInputs, QuickInputBridge) {
        let bridge = QuickInputBridge::default();
        let active = Arc::new(AtomicBool::new(false));
        (QuickInputs::new(bridge.clone(), active), bridge)
    }

    fn shown(effects: &[QuickInputEffect]) -> Vec<&QuickInputPrompt> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                QuickInputEffect::Publish(QuickInputUpdate::Show(prompt)) => Some(prompt),
                _ => None,
            })
            .collect()
    }

    fn notifies(effects: &[QuickInputEffect]) -> Vec<(&'static str, Vec<Value>)> {
        effects
            .iter()
            .filter_map(|effect| match effect {
                QuickInputEffect::Notify { method, args } => Some((*method, args.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_quick_pick_filters_rows_by_value_and_resolves_the_chosen_handle() {
        let (mut inputs, _bridge) = new_inputs();
        let mut effects = inputs.show_quick_pick(
            7,
            1,
            &json!({ "placeHolder": "Select a branch", "matchOnDetail": true }),
        );
        effects.extend(inputs.set_items(1, &items()));
        let view = match &shown(&effects).last().expect("shown").view {
            QuickInputViewKind::Pick(view) => view.clone(),
            other => panic!("not a pick: {other:?}"),
        };
        assert_eq!(view.placeholder, "Select a branch");
        assert_eq!(view.active, Some(0));
        assert_eq!(view.items.len(), 3);

        let effects = inputs.apply_answer(
            shown(&effects).last().expect("shown").id,
            QuickInputAction::Edit {
                value: "feat".to_string(),
            },
        );
        let view = match &shown(&effects).last().expect("filtered").view {
            QuickInputViewKind::Pick(view) => view.clone(),
            other => panic!("not a pick: {other:?}"),
        };
        assert_eq!(
            view.items
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            vec!["feature"]
        );
        assert_eq!(view.active, Some(1));

        let effects = inputs.apply_answer(
            view_id(&effects),
            QuickInputAction::Accept {
                value: "feat".to_string(),
                active: Some(1),
                selected: Vec::new(),
            },
        );
        assert!(effects.contains(&QuickInputEffect::Reply {
            req: 7,
            value: json!(1),
        }));
        assert!(!inputs.is_active());
    }

    fn view_id(effects: &[QuickInputEffect]) -> u64 {
        shown(effects).last().expect("a shown view").id
    }

    #[test]
    fn a_cancelled_quick_pick_resolves_null() {
        let (mut inputs, _bridge) = new_inputs();
        let mut effects = inputs.show_quick_pick(3, 1, &json!({}));
        effects.extend(inputs.set_items(1, &items()));
        let id = view_id(&effects);
        let effects = inputs.apply_answer(id, QuickInputAction::Cancel);
        assert!(effects.contains(&QuickInputEffect::Reply {
            req: 3,
            value: Value::Null,
        }));
    }

    #[test]
    fn a_live_pick_notifies_value_active_selection_and_accept() {
        let (mut inputs, _bridge) = new_inputs();
        let effects = inputs.create_or_update(&json!({
            "id": 4,
            "type": "quickPick",
            "visible": true,
            "placeholder": "Select existing branch or enter name for a new branch.",
            "items": items(),
        }));
        let id = view_id(&effects);
        assert_eq!(
            notifies(&effects),
            vec![
                ("$onDidChangeActive", vec![json!(4), json!([0])]),
                ("$onDidChangeSelection", vec![json!(4), json!([0])]),
            ]
        );

        let effects = inputs.apply_answer(
            id,
            QuickInputAction::Edit {
                value: "main".to_string(),
            },
        );
        let methods: Vec<&str> = notifies(&effects)
            .iter()
            .map(|(method, _)| *method)
            .collect();
        assert_eq!(methods, vec!["$onDidChangeValue"]);

        let effects = inputs.apply_answer(
            id,
            QuickInputAction::Accept {
                value: "main".to_string(),
                active: Some(0),
                selected: Vec::new(),
            },
        );
        let methods: Vec<&str> = notifies(&effects)
            .iter()
            .map(|(method, _)| *method)
            .collect();
        assert!(methods.contains(&"$onDidAccept"));
        assert!(
            inputs.is_active(),
            "the extension decides when the picker hides"
        );
    }

    #[test]
    fn new_rows_are_announced_again_even_when_the_active_handle_stays() {
        let (mut inputs, _bridge) = new_inputs();
        inputs.create_or_update(&json!({
            "id": 6,
            "type": "quickPick",
            "visible": true,
            "items": items(),
        }));
        let effects = inputs.create_or_update(&json!({
            "id": 6,
            "items": [
                { "handle": 0, "label": "m" },
                { "handle": 1, "label": "main" },
                { "handle": 2, "label": "feature" },
            ],
        }));
        assert!(
            notifies(&effects)
                .iter()
                .any(|(method, args)| *method == "$onDidChangeActive" && args[1] == json!([0])),
            "the active row is re-announced for the new list: {:?}",
            notifies(&effects)
        );
    }

    #[test]
    fn hiding_a_live_pick_tells_the_extension_and_a_dispose_drops_it() {
        let (mut inputs, _bridge) = new_inputs();
        inputs.create_or_update(&json!({ "id": 9, "type": "quickPick", "visible": true }));
        let effects = inputs.create_or_update(&json!({ "id": 9, "visible": false }));
        assert_eq!(notifies(&effects), vec![("$onDidHide", vec![json!(9)])]);
        assert!(matches!(
            effects
                .iter()
                .find(|effect| matches!(effect, QuickInputEffect::Publish(_))),
            Some(QuickInputEffect::Publish(QuickInputUpdate::Hide { .. }))
        ));
        inputs.dispose(9);
        assert!(!inputs.is_active());
    }

    #[test]
    fn a_show_input_box_validates_before_it_resolves() {
        let (mut inputs, _bridge) = new_inputs();
        let effects = inputs.show_input(
            11,
            &json!({ "prompt": "Enter your email", "placeHolder": "your@email.com" }),
            true,
        );
        let id = view_id(&effects);
        let effects = inputs.apply_answer(
            id,
            QuickInputAction::Accept {
                value: "nope".to_string(),
                active: None,
                selected: Vec::new(),
            },
        );
        assert_eq!(
            effects,
            vec![QuickInputEffect::Validate {
                id,
                value: "nope".to_string(),
            }]
        );
        let effects = inputs.apply_validation(id, &json!("Please enter a valid email address"));
        let message = match &shown(&effects)[0].view {
            QuickInputViewKind::Input(view) => view.message.clone(),
            other => panic!("not an input: {other:?}"),
        };
        assert_eq!(
            message.as_deref(),
            Some("Please enter a valid email address")
        );
        assert!(inputs.is_active());

        let effects = inputs.apply_validation(id, &Value::Null);
        assert!(effects.contains(&QuickInputEffect::Reply {
            req: 11,
            value: json!("nope"),
        }));
        assert!(!inputs.is_active());
    }

    #[test]
    fn an_input_box_without_validation_resolves_at_once() {
        let (mut inputs, _bridge) = new_inputs();
        let effects = inputs.show_input(12, &json!({ "value": "start" }), false);
        let effects = inputs.apply_answer(
            view_id(&effects),
            QuickInputAction::Accept {
                value: "start".to_string(),
                active: None,
                selected: Vec::new(),
            },
        );
        assert!(effects.contains(&QuickInputEffect::Reply {
            req: 12,
            value: json!("start"),
        }));
    }

    #[test]
    fn a_live_input_box_reports_edits_and_accepts() {
        let (mut inputs, _bridge) = new_inputs();
        let effects = inputs.create_or_update(&json!({
            "id": 2,
            "type": "inputBox",
            "visible": true,
            "prompt": "Enter a name for the new workspace",
        }));
        let id = view_id(&effects);
        let effects = inputs.apply_answer(
            id,
            QuickInputAction::Edit {
                value: "demo".to_string(),
            },
        );
        assert_eq!(
            notifies(&effects),
            vec![("$onDidChangeValue", vec![json!(2), json!("demo")])]
        );
        let effects = inputs.apply_answer(
            id,
            QuickInputAction::Accept {
                value: "demo".to_string(),
                active: None,
                selected: Vec::new(),
            },
        );
        assert!(
            notifies(&effects)
                .iter()
                .any(|(method, _)| *method == "$onDidAccept")
        );
    }

    #[test]
    fn the_bridge_hands_updates_and_answers_both_ways() {
        let (mut inputs, bridge) = new_inputs();
        let effects = inputs.show_input(1, &json!({ "title": "Name" }), false);
        let prompt = shown(&effects)[0].clone();
        bridge.publish(QuickInputUpdate::Show(prompt.clone()));
        let updates = bridge.take_updates();
        assert_eq!(updates.len(), 1);
        prompt.answer(QuickInputAction::Cancel);
        assert_eq!(
            bridge.take_answers(),
            vec![(prompt.id, QuickInputAction::Cancel)]
        );
    }

    #[test]
    fn separators_are_not_rows() {
        let (mut inputs, _bridge) = new_inputs();
        inputs.show_quick_pick(1, 1, &json!({}));
        let effects = inputs.set_items(
            1,
            &json!([
                { "type": "separator", "label": "Branches" },
                { "handle": 0, "label": "main" },
            ]),
        );
        let view = match &shown(&effects)[0].view {
            QuickInputViewKind::Pick(view) => view.clone(),
            other => panic!("not a pick: {other:?}"),
        };
        assert_eq!(view.items.len(), 1);
        assert_eq!(view.items[0].label, "main");
    }

    #[test]
    fn rows_are_ranked_by_match_quality_before_the_label() {
        let (mut inputs, _bridge) = new_inputs();
        inputs.show_quick_pick(1, 1, &json!({}));
        let mut effects = inputs.set_items(
            1,
            &json!([
                { "handle": 0, "label": "afeat" },
                { "handle": 1, "label": "feat-x" },
                { "handle": 2, "label": "feat" },
            ]),
        );
        effects.extend(inputs.apply_answer(
            view_id(&effects),
            QuickInputAction::Edit {
                value: "feat".to_string(),
            },
        ));
        let view = match &shown(&effects).last().expect("filtered").view {
            QuickInputViewKind::Pick(view) => view.clone(),
            other => panic!("not a pick: {other:?}"),
        };
        assert_eq!(
            view.items
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>(),
            vec!["feat", "feat-x", "afeat"]
        );
        assert_eq!(view.active, Some(2));
    }
}
