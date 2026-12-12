//! The terminal pane's model: the policy gate, its audit ring, and the line the
//! gate is shown.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use regorus::{Engine as RegoEngine, Value as RegoValue};

use crate::i18n::Lang;

/// How much of a decision's subject the audit ring keeps, in characters.
const AUDIT_SUBJECT_CAP: usize = 160;
/// How much of a policy's own reason the audit ring keeps, in characters. The
/// ring holds a fixed number of rows, so an uncapped reason would make its
/// memory a function of the policy file rather than of the ring.
const AUDIT_REASON_CAP: usize = 512;
/// How many decisions the audit ring retains.
pub(crate) const AUDIT_LIMIT: usize = 256;

/// Where a gate's rules came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PolicySource {
    /// The shipped allow-all policy: no workspace policy file exists.
    Default,
    /// The workspace's .bsh/terminal-policy.rego file.
    File,
}

impl PolicySource {
    /// The label an audit row carries.
    pub(crate) fn label(self) -> &'static str {
        match self {
            PolicySource::Default => "default",
            PolicySource::File => "file",
        }
    }
}

/// One gate point's decision.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Decision {
    allow: bool,
    reason: Option<String>,
    redact: Option<String>,
}

impl Decision {
    /// Let the action through untouched.
    fn allow() -> Self {
        Self {
            allow: true,
            ..Self::default()
        }
    }

    /// Refuse the action, optionally with the policy's own reason.
    fn refuse(reason: Option<String>) -> Self {
        Self {
            allow: false,
            reason,
            redact: None,
        }
    }

    /// Whether the action may proceed.
    pub(crate) fn allowed(&self) -> bool {
        self.allow
    }

    /// The policy's reason for refusing.
    pub(crate) fn reason(&self) -> Option<&str> {
        self.reason.as_deref()
    }

    /// The text a decision asked to substitute.
    pub(crate) fn redaction(&self) -> Option<&str> {
        self.redact.as_deref()
    }
}

/// One decision, as the audit ring keeps it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Audit {
    /// When the decision was made.
    pub(crate) at: SystemTime,
    /// The gate point: "start", "input" or "policy".
    pub(crate) action: &'static str,
    /// The command, or the policy path the loader refused.
    pub(crate) subject: String,
    /// Whether the action proceeded.
    pub(crate) allow: bool,
    /// Whether the action proceeded with substituted output. Always false for
    /// the two points that remain; kept so a stored ring stays readable.
    pub(crate) redacted: bool,
    /// The policy's own reason, when it gave one.
    pub(crate) reason: Option<String>,
    /// "file" or "default": which rules decided.
    pub(crate) source: &'static str,
}

/// The most recent refused input, for the pane's status line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InputRefusal {
    /// The exact line the gate refused.
    pub(crate) line: String,
    /// The policy's own reason, when it gave one.
    pub(crate) reason: Option<String>,
}

/// One editing keystroke, in the terms the input gate mirrors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Edit {
    /// A printable text run: a typed character, a composed commit, or pasted
    /// text.
    Text(String),
    /// Backspace.
    Backspace,
    /// Ctrl-U / Ctrl-C: the shell's line editor kills the whole line.
    KillLine,
    /// Ctrl-W: the shell's line editor kills the trailing word.
    KillWord,
}

/// What the pane writes to the shell for one gated answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Emission {
    /// Submit the line: the carriage return Enter would have sent.
    Enter,
    /// Erase the echoed line: the shell's kill-whole-line (Ctrl-U).
    KillLine,
}

/// What one keystroke did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyOutcome {
    /// The keystroke reached the shell.
    Sent,
    /// The gate refused the submitted line; nothing was submitted.
    Refused,
    /// There is no running shell to write to.
    Closed,
}

/// The policy module the gate is born with.
const DEFAULT_POLICY: &str = r#"
package terminal

# The shipped default: every gate point is open. input.deny is the shim's own
# escape hatch and is always false, so it never closes anything on its own.
default allow := true

allow := false if {
    input.deny
}

# The gate reads exactly one rule. A policy that wants to give a reason defines
# decision (a boolean or an object) instead of allow; both shapes are accepted
# and decision wins.
verdict := answer if {
    answer := data.terminal.decision
} else := allow
"#;

/// The regorus gate that decides whether the terminal may act.
pub(crate) struct Gate {
    engine: RegoEngine,
    source: PolicySource,
    /// The parse error that closed the gate, if it was closed.
    closed: Option<String>,
}

impl Gate {
    /// A gate whose policy allows every action.
    pub(crate) fn allow_all() -> Self {
        Self::new(PolicySource::Default)
    }

    fn new(source: PolicySource) -> Self {
        let mut engine = RegoEngine::new();
        engine
            .add_policy("terminal.rego".to_string(), DEFAULT_POLICY.to_string())
            .expect("the shipped policy is valid Rego");
        Self {
            engine,
            source,
            closed: None,
        }
    }

    /// A gate closed by the parse error that made its policy unusable.
    fn closed(source: PolicySource, error: String) -> Self {
        let mut gate = Self::new(source);
        gate.closed = Some(error);
        gate
    }

    /// A gate built from a workspace policy's source text.
    pub(crate) fn for_file(source: &str) -> anyhow::Result<Self> {
        let mut gate = Self::new(PolicySource::File);
        gate.load_policy("workspace.rego", source)?;
        Ok(gate)
    }

    /// Where this gate's rules came from.
    pub(crate) fn source(&self) -> PolicySource {
        self.source
    }

    /// Load an additional policy module.
    pub(crate) fn load_policy(&mut self, id: &str, source: &str) -> anyhow::Result<()> {
        if let Err(error) = self.engine.add_policy(id.to_string(), source.to_string()) {
            self.closed = Some(error.to_string());
            return Err(error);
        }
        Ok(())
    }

    /// Whether the gate permits this shell to start in this directory.
    pub(crate) fn start(&mut self, shell: &Path, cwd: &Path) -> Decision {
        let command = shell.to_string_lossy();
        let cwd = cwd.to_string_lossy();
        self.decide(
            "start",
            input_document([
                ("action", RegoValue::from("start")),
                ("command", RegoValue::from(command.as_ref())),
                ("shell", RegoValue::from(command.as_ref())),
                ("cwd", RegoValue::from(cwd.as_ref())),
                ("deny", RegoValue::from(false)),
            ]),
        )
    }

    /// Whether the gate permits this submitted line to reach the shell.
    pub(crate) fn input(&mut self, line: &str, cwd: &Path) -> Decision {
        let cwd = cwd.to_string_lossy();
        self.decide(
            "input",
            input_document([
                ("action", RegoValue::from("input")),
                ("command", RegoValue::from(line)),
                ("cwd", RegoValue::from(cwd.as_ref())),
                ("deny", RegoValue::from(false)),
            ]),
        )
    }

    /// Ask the policy one question and read its verdict.
    fn decide(&mut self, action: &str, input: RegoValue) -> Decision {
        if let Some(reason) = self.closed.as_ref() {
            return Decision::refuse(Some(reason.clone()));
        }
        self.engine.set_input(input);
        let Ok(results) = self
            .engine
            .eval_query("data.terminal.verdict".to_string(), false)
        else {
            return Decision::refuse(Some(String::from("the policy returned no verdict")));
        };
        let Some(expression) = results
            .result
            .first()
            .and_then(|row| row.expressions.first())
        else {
            return Decision::refuse(Some(String::from("the policy returned no verdict")));
        };
        match serde_json::to_value(&expression.value) {
            Ok(json) => {
                let decision = decision_from_json(json);
                if action != "start" && !decision.allowed() && decision.reason().is_none() {
                    return Decision::refuse(Some(format!(
                        "refused by the {}",
                        self.source().label()
                    )));
                }
                decision
            }
            Err(_) => Decision::refuse(Some(String::from("the policy's verdict is not readable"))),
        }
    }
}

/// One gate question's input document, as a Regorus object.
fn input_document<const N: usize>(fields: [(&'static str, RegoValue); N]) -> RegoValue {
    let map: BTreeMap<RegoValue, RegoValue> = fields
        .into_iter()
        .map(|(key, value)| (RegoValue::from(key), value))
        .collect();
    RegoValue::from(map)
}

/// Read one policy verdict: a boolean, or an object with an optional reason.
fn decision_from_json(json: serde_json::Value) -> Decision {
    match json {
        serde_json::Value::Bool(true) => Decision::allow(),
        serde_json::Value::Bool(false) => Decision::refuse(None),
        serde_json::Value::Object(fields) => Decision {
            allow: fields
                .get("allow")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
            reason: fields
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            redact: fields
                .get("redact")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
        },
        _ => Decision::refuse(Some(String::from(
            "the policy's verdict is neither a boolean nor an object",
        ))),
    }
}

/// What reading the workspace policy found.
enum PolicyRead {
    /// A policy file that parsed. Boxed because the engine is far larger than
    /// the other two answers, and this enum is built on every reload.
    Loaded(Box<Gate>),
    /// No policy file: the documented allow-all default.
    Missing,
    /// A policy file that exists and does not parse. The message names the file.
    Broken(String),
}

/// Append one keystroke decision to a native per-session trace file.
pub(crate) fn trace_key(key: &str, bytes: Option<&[u8]>) {
    use std::io::Write as _;
    if !trace_enabled() {
        return;
    }
    let line = match bytes {
        Some(bytes) => format!("key={key} bytes={bytes:?}\n"),
        None => format!("key={key} unmapped\n"),
    };
    let path = trace_path();
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(mut file) => {
            if let Err(error) = file.write_all(line.as_bytes()) {
                warn_trace_once(&format!("could not write {}: {error}", path.display()));
            }
        }
        Err(error) => warn_trace_once(&format!("could not open {}: {error}", path.display())),
    }
}

/// The per-process trace file in the platform temp directory.
fn trace_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("bsh-term-{}.log", std::process::id()))
}

/// Report a trace failure once, so a broken diagnostics path is visible
/// without flooding the log on every keystroke.
fn warn_trace_once(message: &str) {
    static WARNED: OnceLock<()> = OnceLock::new();
    if WARNED.set(()).is_ok() {
        log::warn!("terminal keystroke trace disabled: {message}");
    }
}

/// Whether the opt-in keystroke trace is on, read once.
fn trace_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("BSH_TERM_TRACE").is_some())
}

/// The policy body written into a workspace the first time its terminal opens,
/// and the body of the '.bsh/terminal-policy.rego.tpl' authoring template.
pub(crate) const WORKSPACE_POLICY_TEMPLATE: &str = r##"package terminal

# The terminal gate asks this policy at two points, each with its own input
# document. Every field is always present; 'deny' is bsh's own escape hatch and
# is always false, so a policy may ignore it.
#
#   start   {"action": "start",  "command": <shell path>, "shell": <shell path>,
#            "cwd": <workspace>, "deny": false}
#           Asked before any process exists. 'command' and 'shell' are the same
#           path. A refused start spawns NOTHING: it is the only door that
#           guarantees no process runs.
#
#   input   {"action": "input",  "command": <the submitted line, exactly>,
#            "cwd": <workspace>, "deny": false}
#           Asked on Enter, before the submitting carriage return is written.
#           'cwd' is the directory the terminal STARTED in, so a 'cd' the shell
#           made is invisible here.
#
# There used to be a third point, 'output', asked per chunk read from the PTY.
# The pane's terminal is now libghostty, which reads the PTY itself and draws
# the bytes directly, so no chunk passes through bsh and no output rule is ever
# consulted. Rules that mention action "output" are accepted and ignored.
#
# Answer with a BOOLEAN, or with an OBJECT to explain a refusal:
#
#   {"allow": true}
#   {"allow": false, "reason": "<shown in the pane's status line>"}
#
# An object that omits 'allow' reads as false. Telling the points apart is one
# test on the action: input.action == "start" / "input".
#
# The default is open. Narrow it by naming what to refuse below.
default allow := true

# The switch. Every worked example is guarded by it AND reads a list that starts
# EMPTY, so flipping it to true on its own changes NOTHING: name what to refuse
# in the list first, then flip. Flipping it back to false disables every example
# at once without deleting it.
examples := false

# 1. Refuse a destructive input line.
#
# A line containing one of these substrings is refused and never submitted: no
# carriage return reaches the shell, and Ctrl-U clears what it echoed.
denied_commands := [
    # "rm -rf",
    # "mkfs",
    # "dd of=/dev/",
]

denied_command(command) if {
    some needle in denied_commands
    contains(command, needle)
}

decision := {"allow": false, "reason": "this command is on the workspace's destructive list"} if {
    examples
    input.action == "input"
    denied_command(input.command)
}

# 2. Refuse to start one shell.
#
# The start gate is the hard boundary: a refusal leaves the pane with no process
# at all. 'shell' is the shell's path, and it is the same value as 'command'.
deny_shells := [
    # "/bin/bash",
]

denied_shell(shell) if {
    some refused in deny_shells
    shell == refused
}

decision := {"allow": false, "reason": "this shell is not used in this workspace"} if {
    examples
    input.action == "start"
    denied_shell(input.shell)
}
"##;

fn policy_path(cwd: &Path) -> PathBuf {
    cwd.join(".bsh").join("terminal-policy.rego")
}

/// Write the starter policy when the workspace has none, so a reader can edit
/// the file the gate actually reads instead of inventing it from the docs.
fn seed_policy(path: &Path) {
    if path.as_os_str().is_empty() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    else {
        return;
    };
    let _ = file.write_all(WORKSPACE_POLICY_TEMPLATE.as_bytes());
}

/// The file's stamp: its modification time and length, which is what a reload
/// compares so a quiet terminal pays one stat.
fn policy_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Read the workspace policy, keeping a parse failure separate from a missing
/// file: one closes every gate, the other is the documented default.
fn read_policy(path: &Path) -> PolicyRead {
    match std::fs::read_to_string(path) {
        Ok(text) => match Gate::for_file(&text) {
            Ok(gate) => PolicyRead::Loaded(Box::new(gate)),
            Err(error) => PolicyRead::Broken(format!("{}: {error}", path.display())),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => PolicyRead::Missing,
        Err(error) => PolicyRead::Broken(format!("{}: {error}", path.display())),
    }
}

/// The gate a policy path produces, and the parse error that closed it.
fn open_gate(path: &Path) -> (Gate, Option<String>) {
    if path.as_os_str().is_empty() {
        return (Gate::allow_all(), None);
    }
    match read_policy(path) {
        PolicyRead::Loaded(gate) => (*gate, None),
        PolicyRead::Missing => (Gate::allow_all(), None),
        PolicyRead::Broken(error) => (Gate::closed(PolicySource::File, error.clone()), Some(error)),
    }
}

/// The gate a workspace's terminal policy file produces, without a pane.
#[cfg(test)]
pub(crate) fn gate_for_workspace(root: &Path) -> Gate {
    open_gate(&policy_path(root)).0
}

/// Keep at most cap characters of a subject, on a character boundary.
fn truncate_chars(text: &str, cap: usize) -> &str {
    match text.char_indices().nth(cap) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// The bounded decision log, with the count the pane reports kept as it goes.
#[derive(Default)]
struct AuditRing {
    rows: VecDeque<Audit>,
    /// Rows that refused something. Maintained as rows go in and out, because
    /// the ring trims its front and a count cannot be recovered from a
    /// high-water mark.
    blocked: u64,
}

impl AuditRing {
    /// Append one row, trimming the oldest first so the ring stays bounded.
    fn push(&mut self, row: Audit) {
        while self.rows.len() >= AUDIT_LIMIT {
            if let Some(old) = self.rows.pop_front()
                && (!old.allow || old.redacted)
            {
                self.blocked = self.blocked.saturating_sub(1);
            }
        }
        if !row.allow || row.redacted {
            self.blocked += 1;
        }
        self.rows.push_back(row);
    }
}

/// Append one decision to the audit ring.
fn record_decision(
    audit: &Mutex<AuditRing>,
    action: &'static str,
    subject: &str,
    decision: &Decision,
    source: PolicySource,
) {
    let redacted = decision.redaction().is_some();
    let row = Audit {
        at: SystemTime::now(),
        action,
        subject: truncate_chars(subject, AUDIT_SUBJECT_CAP).to_string(),
        allow: decision.allowed(),
        redacted,
        reason: decision
            .reason()
            .map(|reason| truncate_chars(reason, AUDIT_REASON_CAP).to_string()),
        source: source.label(),
    };
    if let Ok(mut ring) = audit.lock() {
        ring.push(row);
    }
}

/// The POLICY that left the pane's shell unconfined, when one did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SandboxOff {
    /// The sandbox master switch is off in the settings.
    Settings,
    /// The preset in force asked for an unconfined shell.
    Preset,
}

/// The terminal pane: what the policy decided, and the line Enter will submit.
pub(crate) struct Terminal {
    gate: Arc<Mutex<Gate>>,
    audit: Arc<Mutex<AuditRing>>,
    /// The shell's working directory, which is also the input gate's cwd.
    pub(crate) cwd: PathBuf,
    /// The value the shell sees as BSH_SANDBOX, when there is one to report.
    pub(crate) sandbox_env: Option<&'static str>,
    /// Why this shell is not inside the turn's sandbox, when it is not.
    pub(crate) sandbox_note: Option<String>,
    /// The POLICY that released this shell, when one did.
    pub(crate) sandbox_off: Option<SandboxOff>,
    /// Why the shell is not running, when it is not.
    pub(crate) failure: Option<String>,
    /// The gate refused the start, so no process was ever created.
    pub(crate) refused: bool,
    /// The reader explicitly released confinement for this pane (issue #323).
    /// A confined turn whose terminal backend cannot host a sandboxed shell
    /// refuses to spawn until this is set, so an unconfined shell never starts
    /// silently under a confined permission tier.
    pub(crate) unconfined_release: bool,
    /// The workspace policy's path and stamp, so a reload costs one stat.
    policy_path: PathBuf,
    policy_stamp: Option<(SystemTime, u64)>,
    /// The last policy that failed to load or reload.
    policy_error: Option<String>,
    /// The line typed since the last submit: what the input gate is shown.
    typed_line: String,
    /// The shell this pane runs.
    pub(crate) shell: PathBuf,
}

impl Terminal {
    /// A terminal in cwd, with no process of its own: the gate, the policy
    /// read, and the start decision.
    #[cfg(test)]
    pub(crate) fn new(cwd: PathBuf, lang: Lang) -> Self {
        Self::build(cwd, lang, None, None)
    }

    /// A terminal whose start was told what the turn may touch.
    pub(crate) fn new_with_sandbox(
        cwd: PathBuf,
        lang: Lang,
        spec: Option<&agent::sandbox::SandboxSpec>,
    ) -> Self {
        Self::build(cwd, lang, spec, None)
    }

    /// The same start, with the attribution a policy release needs.
    pub(crate) fn new_with_sandbox_note(
        cwd: PathBuf,
        lang: Lang,
        spec: Option<&agent::sandbox::SandboxSpec>,
        off: Option<(SandboxOff, String)>,
    ) -> Self {
        Self::build(cwd, lang, spec, off)
    }

    /// Why this shell is not sandboxed, when it is not.
    pub(crate) fn sandbox_note(&self) -> Option<&str> {
        self.sandbox_note.as_deref()
    }

    /// What the shell sees as BSH_SANDBOX, when there is something to say.
    pub(crate) fn sandbox_label(&self) -> Option<&'static str> {
        self.sandbox_env
    }

    /// Whether this pane must wait for an explicit confinement release before
    /// it spawns (issue #323): the turn is confined, the backend cannot host a
    /// sandboxed PTY, and the reader has not released it.
    pub(crate) fn needs_unconfined_release(&self) -> bool {
        self.sandbox_env == Some("unsupported-pty") && !self.unconfined_release
    }

    /// The reader's explicit release of confinement for this pane.
    pub(crate) fn release_unconfined(&mut self) {
        self.unconfined_release = true;
    }

    /// Build the model, record the sandbox answer, and ask the start gate.
    fn build(
        cwd: PathBuf,
        lang: Lang,
        spec: Option<&agent::sandbox::SandboxSpec>,
        off: Option<(SandboxOff, String)>,
    ) -> Self {
        let path = if cwd.as_os_str().is_empty() {
            PathBuf::new()
        } else {
            policy_path(&cwd)
        };
        if !path.as_os_str().is_empty() {
            seed_policy(&path);
        }
        let (gate, policy_error) = open_gate(&path);
        let stamp = if path.as_os_str().is_empty() {
            None
        } else {
            policy_stamp(&path)
        };
        let (mut sandbox_env, mut sandbox_note) = sandbox_answer(lang, spec);
        let sandbox_off = off.as_ref().map(|(kind, _)| *kind);
        if let Some((_, note)) = off {
            sandbox_env = Some("none");
            sandbox_note = Some(note);
        }
        let mut terminal = Self {
            gate: Arc::new(Mutex::new(gate)),
            audit: Arc::new(Mutex::new(AuditRing::default())),
            cwd,
            sandbox_env,
            sandbox_note,
            sandbox_off,
            failure: policy_error.clone(),
            refused: policy_error.is_some(),
            unconfined_release: false,
            policy_path: path,
            policy_stamp: stamp,
            policy_error,
            typed_line: String::new(),
            shell: shell_program(),
        };
        if let Some(error) = terminal.policy_error.clone() {
            let subject = terminal.policy_path.display().to_string();
            let decision = Decision::refuse(Some(error));
            record_decision(
                &terminal.audit,
                "policy",
                &subject,
                &decision,
                PolicySource::File,
            );
        }
        terminal.ask_start();
        terminal
    }

    /// Ask the start gate about the shell and remember the answer.
    fn ask_start(&mut self) -> bool {
        if self.refused {
            return false;
        }
        let shell = self.shell.clone();
        let cwd = self.cwd.clone();
        let decision = self.decide("start", &shell.display().to_string(), |gate| {
            gate.start(&shell, &cwd)
        });
        if !decision.allowed() {
            self.refused = true;
            self.failure = decision.reason().map(str::to_string);
        }
        decision.allowed()
    }

    /// Ask the start gate again for a fresh shell.
    pub(crate) fn restart(&mut self) -> bool {
        if self.refused && self.policy_error.is_none() {
            return false;
        }
        self.typed_line.clear();
        self.failure = None;
        self.refused = false;
        self.ask_start()
    }

    /// The command Ghostty runs: the shell, with the environment the pane
    /// promises it.
    pub(crate) fn command(&self) -> String {
        let mut assignments: Vec<String> = Vec::new();
        if let Some(label) = self.sandbox_env {
            assignments.push(format!("BSH_SANDBOX={}", shell_word(label)));
        }
        #[cfg(unix)]
        {
            // A pane with no rc files would otherwise draw monochrome: BSD ls
            // reads these two, and git's colour.ui already defaults to auto.
            assignments.push("CLICOLOR=1".to_string());
            assignments.push(format!("LSCOLORS={}", shell_word("ExFxCxDxBxegedabagacad")));
        }
        let shell = shell_word(&self.shell.display().to_string());
        if assignments.is_empty() {
            shell
        } else {
            format!("/usr/bin/env {} {}", assignments.join(" "), shell)
        }
    }

    /// Mirror one editing keystroke into the line the input gate will see.
    pub(crate) fn track(&mut self, edit: Edit) {
        match edit {
            Edit::Text(text) => {
                if text.chars().all(|ch| !ch.is_control()) {
                    self.typed_line.push_str(&text);
                }
            }
            Edit::Backspace => {
                self.typed_line.pop();
            }
            Edit::KillLine => self.typed_line.clear(),
            Edit::KillWord => {
                let trimmed = self.typed_line.trim_end().len();
                self.typed_line.truncate(trimmed);
                match self.typed_line.rfind(' ') {
                    Some(index) => self.typed_line.truncate(index + 1),
                    None => self.typed_line.clear(),
                }
            }
        }
    }

    /// Submit the mirrored line through the input gate.
    pub(crate) fn submit(&mut self, emit: &mut dyn FnMut(Emission) -> bool) -> KeyOutcome {
        let subject = std::mem::take(&mut self.typed_line);
        let cwd = self.cwd.clone();
        let decision = self.decide("input", &subject, |gate| gate.input(&subject, &cwd));
        if decision.allowed() {
            if emit(Emission::Enter) {
                KeyOutcome::Sent
            } else {
                KeyOutcome::Closed
            }
        } else {
            let _ = emit(Emission::KillLine);
            KeyOutcome::Refused
        }
    }

    /// Ask the gate one question, and record the answer in the audit ring.
    fn decide(
        &self,
        action: &'static str,
        subject: &str,
        evaluate: impl FnOnce(&mut Gate) -> Decision,
    ) -> Decision {
        let (decision, source) = match self.gate.lock() {
            Ok(mut gate) => {
                let decision = evaluate(&mut gate);
                let source = gate.source();
                (decision, source)
            }
            Err(_) => (
                Decision::refuse(Some(String::from("the terminal's policy lock is poisoned"))),
                PolicySource::Default,
            ),
        };
        record_decision(&self.audit, action, subject, &decision, source);
        decision
    }

    /// Re-read the workspace policy when its file changed.
    pub(crate) fn refresh_policy(&mut self) -> bool {
        if self.policy_path.as_os_str().is_empty() {
            return false;
        }
        let stamp = policy_stamp(&self.policy_path);
        if stamp == self.policy_stamp {
            return false;
        }
        self.policy_stamp = stamp;
        match read_policy(&self.policy_path) {
            PolicyRead::Loaded(gate) => {
                self.policy_error = None;
                self.clear_start_refusal();
                self.install(*gate);
            }
            PolicyRead::Missing => {
                self.policy_error = None;
                self.clear_start_refusal();
                self.install(Gate::allow_all());
            }
            PolicyRead::Broken(error) => {
                self.policy_error = Some(error.clone());
                let subject = self.policy_path.display().to_string();
                let decision = Decision::refuse(Some(error));
                record_decision(
                    &self.audit,
                    "policy",
                    &subject,
                    &decision,
                    PolicySource::File,
                );
            }
        }
        true
    }

    /// Let the pane start again once a usable policy is in place.
    fn clear_start_refusal(&mut self) {
        if self.refused {
            self.refused = false;
            self.failure = None;
        }
    }

    /// Put a gate in place, keeping the Arc the pane holds.
    fn install(&self, gate: Gate) {
        match self.gate.lock() {
            Ok(mut current) => *current = gate,
            Err(poisoned) => {
                self.gate.clear_poison();
                *poisoned.into_inner() = gate;
            }
        }
    }

    /// Every decision the gate has made, oldest first, at most AUDIT_LIMIT.
    #[cfg(test)]
    pub(crate) fn audit(&self) -> Vec<Audit> {
        self.audit
            .lock()
            .map(|ring| ring.rows.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// How many decisions refused something.
    pub(crate) fn blocked_decisions(&self) -> u64 {
        self.audit.lock().map(|ring| ring.blocked).unwrap_or(0)
    }

    /// The last policy that failed to load, when one did.
    pub(crate) fn policy_error(&self) -> Option<&str> {
        self.policy_error.as_deref()
    }

    /// The most recent refused input, for the status line.
    pub(crate) fn last_refusal(&self) -> Option<InputRefusal> {
        let ring = self.audit.lock().ok()?;
        ring.rows
            .iter()
            .rev()
            .find(|row| row.action == "input")
            .filter(|row| !row.allow)
            .map(|row| InputRefusal {
                line: row.subject.clone(),
                reason: row.reason.clone(),
            })
    }

    /// The lines the input gate refused, oldest first.
    #[cfg(test)]
    pub(crate) fn refused_inputs(&self) -> Vec<String> {
        self.audit()
            .into_iter()
            .filter(|row| row.action == "input" && !row.allow)
            .map(|row| row.subject)
            .collect()
    }
}

/// What the pane reports about the spec's answer for its terminal.
fn sandbox_answer(
    lang: Lang,
    spec: Option<&agent::sandbox::SandboxSpec>,
) -> (Option<&'static str>, Option<String>) {
    let Some(spec) = spec else {
        return (None, None);
    };
    match spec.terminal() {
        agent::sandbox::TerminalSandbox::Unconfined => (Some("full-access"), None),
        agent::sandbox::TerminalSandbox::Sandboxed => (
            Some("unsupported-pty"),
            Some(crate::i18n::tr(lang, "right.terminal.ptyNotHostable")),
        ),
        agent::sandbox::TerminalSandbox::PtyNotHostable { .. } => (
            Some("unsupported-pty"),
            spec.terminal().reason().map(str::to_string),
        ),
    }
}

/// One shell word, quoted for the command string Ghostty parses.
fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "/._-:=@+,".contains(ch))
    {
        return word.to_string();
    }
    let mut quoted = String::with_capacity(word.len() + 2);
    quoted.push('\'');
    for ch in word.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

/// The shell the terminal runs: the reader's own when it is usable, then the
/// shells a macOS install carries, then /bin/sh as the last resort.
/// Whether this host can create the pane's native terminal surface, with an
/// actionable sentence when it cannot (issues #296, #297).
pub(crate) fn surface_support() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Ok(());
        }
        if std::env::var_os("DISPLAY").is_some() {
            return Err(String::from(
                "The integrated terminal needs a Wayland session; this is an X11 session. \
                 Run BSH under Wayland, or use the shell tool for commands.",
            ));
        }
        Err(String::from(
            "The integrated terminal needs a Wayland display; none is available in this session.",
        ))
    }
    #[cfg(target_os = "windows")]
    {
        // Windows draws a ConPTY-backed software screen (issue #296); there is
        // no display-server gate as on Linux.
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err(String::from(
            "The integrated terminal is not supported on this platform.",
        ))
    }
}

pub(crate) fn shell_program() -> PathBuf {
    let reader = std::env::var_os("SHELL")
        .or_else(|| std::env::var_os("COMSPEC"))
        .map(PathBuf::from);
    shell_choice(
        agent::sandbox::TerminalPlatform::current(),
        reader.as_deref(),
        &lookup_program,
    )
}

/// The shells a platform carries, most preferred first.
pub(crate) fn shell_candidates(
    platform: agent::sandbox::TerminalPlatform,
) -> &'static [&'static str] {
    use agent::sandbox::TerminalPlatform;
    match platform {
        TerminalPlatform::MacOs => &["/bin/zsh", "/bin/bash", "/bin/sh"],
        TerminalPlatform::Linux => &["/bin/bash", "/bin/zsh", "/bin/sh"],
        TerminalPlatform::Windows => &["pwsh.exe", "powershell.exe", "cmd.exe"],
        TerminalPlatform::Other => &["/bin/sh"],
    }
}

/// The shell decision itself, with resolution injected so every platform's
/// table can be tested from any one of them.
fn shell_choice(
    platform: agent::sandbox::TerminalPlatform,
    reader: Option<&Path>,
    lookup: &dyn Fn(&str) -> Option<PathBuf>,
) -> PathBuf {
    if let Some(shell) = reader.and_then(|path| {
        let raw = path.to_str()?;
        lookup(raw)
    }) {
        return shell;
    }
    let candidates = shell_candidates(platform);
    for candidate in candidates {
        if let Some(path) = lookup(candidate) {
            return path;
        }
    }
    PathBuf::from(candidates[0])
}

/// Resolve a program the way the platform would: a path must exist, a bare name
/// is searched on PATH.
fn lookup_program(name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.is_absolute() || path.components().count() > 1 {
        return path.is_file().then(|| path.to_path_buf());
    }
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/bsh-terminal")
            .join(format!("{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch workspace");
        dir
    }

    fn write_policy(root: &Path, source: &str) {
        let dir = root.join(".bsh");
        std::fs::create_dir_all(&dir).expect("policy folder");
        std::fs::write(dir.join("terminal-policy.rego"), source).expect("policy file");
    }

    /// Submit one line through the gate, returning the outcome and what the
    /// shell was told.
    fn submit(terminal: &mut Terminal, line: &str) -> (KeyOutcome, Vec<Emission>) {
        terminal.track(Edit::Text(line.to_string()));
        let mut emitted = Vec::new();
        let outcome = terminal.submit(&mut |emission| {
            emitted.push(emission);
            true
        });
        (outcome, emitted)
    }

    #[test]
    fn the_default_gate_allows_the_shell_to_start() {
        let root = scratch("gate-start");
        let terminal = Terminal::new(root, Lang::En);
        assert!(!terminal.refused);
        assert!(terminal.failure.is_none());
    }

    #[test]
    fn a_refused_command_writes_nothing_and_keeps_the_reason() {
        let root = scratch("gate-refuse");
        write_policy(
            &root,
            r#"
package terminal
decision := {"allow": false, "reason": "no rm here"} if {
    input.action == "input"
    contains(input.command, "rm -rf")
}
"#,
        );
        let mut terminal = Terminal::new(root, Lang::En);
        let (outcome, emitted) = submit(&mut terminal, "rm -rf build");
        assert_eq!(outcome, KeyOutcome::Refused);
        assert_eq!(emitted, vec![Emission::KillLine]);
        assert_eq!(
            terminal.last_refusal(),
            Some(InputRefusal {
                line: String::from("rm -rf build"),
                reason: Some(String::from("no rm here")),
            })
        );
        assert_eq!(terminal.blocked_decisions(), 1);
        assert_eq!(
            terminal.refused_inputs(),
            vec![String::from("rm -rf build")]
        );

        let (outcome, emitted) = submit(&mut terminal, "ls");
        assert_eq!(outcome, KeyOutcome::Sent);
        assert_eq!(emitted, vec![Emission::Enter]);
        assert!(terminal.last_refusal().is_none());
    }

    #[test]
    fn the_mirror_follows_editing_keystrokes() {
        let root = scratch("mirror");
        let mut terminal = Terminal::new(root, Lang::En);
        terminal.track(Edit::Text(String::from("git statu")));
        terminal.track(Edit::Backspace);
        terminal.track(Edit::Text(String::from("us")));
        submit(&mut terminal, "");
        assert_eq!(
            terminal.audit().last().map(|row| row.subject.as_str()),
            Some("git status")
        );

        terminal.track(Edit::Text(String::from("git commit foo bar")));
        terminal.track(Edit::KillWord);
        submit(&mut terminal, "");
        assert_eq!(
            terminal.audit().last().map(|row| row.subject.as_str()),
            Some("git commit foo ")
        );

        terminal.track(Edit::Text(String::from("oops")));
        terminal.track(Edit::KillLine);
        submit(&mut terminal, "");
        assert_eq!(
            terminal.audit().last().map(|row| row.subject.as_str()),
            Some("")
        );
    }

    #[test]
    fn a_broken_policy_fails_closed_and_names_the_file() {
        let root = scratch("gate-broken");
        write_policy(&root, "package terminal\nthis is not rego");
        let terminal = Terminal::new(root, Lang::En);
        assert!(terminal.refused, "an unusable rule must not open the door");
        assert!(
            terminal
                .policy_error()
                .is_some_and(|error| error.contains("terminal-policy.rego")),
            "the refusal names the file: {:?}",
            terminal.policy_error()
        );
        assert!(
            terminal
                .audit()
                .iter()
                .any(|row| row.action == "policy" && !row.allow)
        );
    }

    #[test]
    fn a_changed_policy_takes_effect_without_a_restart() {
        let root = scratch("gate-reload");
        let mut terminal = Terminal::new(root.clone(), Lang::En);
        let (outcome, _) = submit(&mut terminal, "touch x");
        assert_eq!(outcome, KeyOutcome::Sent);

        write_policy(
            &root,
            r#"
package terminal
decision := {"allow": false, "reason": "touched nothing"} if {
    input.action == "input"
}
"#,
        );
        assert!(terminal.refresh_policy());
        let (outcome, emitted) = submit(&mut terminal, "touch y");
        assert_eq!(outcome, KeyOutcome::Refused);
        assert_eq!(emitted, vec![Emission::KillLine]);
    }

    #[test]
    fn a_broken_reload_keeps_the_last_good_policy() {
        let root = scratch("gate-broken-reload");
        write_policy(
            &root,
            r#"
package terminal
decision := {"allow": false, "reason": "kept"} if { input.action == "input" }
"#,
        );
        let mut terminal = Terminal::new(root.clone(), Lang::En);
        let (outcome, _) = submit(&mut terminal, "ls");
        assert_eq!(outcome, KeyOutcome::Refused);

        write_policy(&root, "package terminal\nnonsense");
        assert!(terminal.refresh_policy());
        assert!(terminal.policy_error().is_some());
        let (outcome, _) = submit(&mut terminal, "ls");
        assert_eq!(outcome, KeyOutcome::Refused);
        assert_eq!(
            terminal.last_refusal().and_then(|refusal| refusal.reason),
            Some(String::from("kept")),
            "the last good rule still decides"
        );
    }

    #[test]
    fn a_deny_start_policy_spawns_nothing() {
        let root = scratch("gate-deny-start");
        write_policy(
            &root,
            r#"
package terminal
decision := {"allow": false, "reason": "no shells"} if { input.action == "start" }
"#,
        );
        let terminal = Terminal::new(root, Lang::En);
        assert!(terminal.refused);
        assert_eq!(terminal.failure.as_deref(), Some("no shells"));
    }

    #[test]
    fn the_command_carries_the_sandbox_answer_and_the_shell() {
        let root = scratch("command");
        let mut terminal = Terminal::new(root, Lang::En);
        terminal.sandbox_env = Some("none");
        terminal.shell = PathBuf::from("/bin/zsh");
        let command = terminal.command();
        assert!(command.contains("BSH_SANDBOX=none"), "{command}");
        assert!(command.ends_with("/bin/zsh"), "{command}");
        assert!(command.starts_with("/usr/bin/env "), "{command}");
    }

    #[test]
    fn a_shell_path_with_a_space_is_quoted() {
        let root = scratch("command-quote");
        let mut terminal = Terminal::new(root, Lang::En);
        terminal.sandbox_env = None;
        terminal.shell = PathBuf::from("/Applications/My Shell.app/bin/zsh");
        let command = terminal.command();
        assert!(
            command.ends_with("'/Applications/My Shell.app/bin/zsh'"),
            "{command}"
        );
    }

    #[test]
    fn a_shell_program_is_found() {
        assert!(!shell_program().as_os_str().is_empty());
    }

    fn lookup_map(
        entries: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Option<PathBuf> {
        move |name| {
            entries
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, path)| PathBuf::from(path))
        }
    }

    #[test]
    fn the_shell_decision_table_covers_all_three_platforms() {
        use agent::sandbox::TerminalPlatform;
        let present = lookup_map(&[
            ("/bin/zsh", "/bin/zsh"),
            ("/bin/bash", "/bin/bash"),
            ("/bin/sh", "/bin/sh"),
        ]);
        assert_eq!(
            shell_choice(
                TerminalPlatform::MacOs,
                Some(Path::new("/bin/bash")),
                &present
            ),
            PathBuf::from("/bin/bash")
        );
        assert_eq!(
            shell_choice(TerminalPlatform::MacOs, Some(Path::new("/gone")), &present),
            PathBuf::from("/bin/zsh"),
            "a reader shell that does not exist falls back to the platform's own"
        );
        let absent = lookup_map(&[]);
        assert_eq!(
            shell_choice(TerminalPlatform::Windows, None, &absent),
            PathBuf::from("pwsh.exe")
        );
    }

    #[test]
    fn the_program_lookup_resolves_paths_and_path_names() {
        assert_eq!(lookup_program("/bin/sh"), Some(PathBuf::from("/bin/sh")));
        assert_eq!(lookup_program("/definitely/not/here"), None);
        assert!(lookup_program("sh").is_some(), "PATH resolution");
    }

    #[test]
    fn the_shell_candidates_are_platform_appropriate() {
        use agent::sandbox::TerminalPlatform;
        assert_eq!(shell_candidates(TerminalPlatform::MacOs)[0], "/bin/zsh");
        assert_eq!(shell_candidates(TerminalPlatform::Linux)[0], "/bin/bash");
        assert_eq!(shell_candidates(TerminalPlatform::Windows)[0], "pwsh.exe");
        assert_eq!(shell_candidates(TerminalPlatform::Other)[0], "/bin/sh");
    }

    #[test]
    fn the_blocked_count_tracks_the_ring_as_it_trims() {
        let root = scratch("audit-count");
        write_policy(
            &root,
            r#"
package terminal
decision := {"allow": false, "reason": "no"} if { input.action == "input" }
"#,
        );
        let mut terminal = Terminal::new(root, Lang::En);
        for _ in 0..(AUDIT_LIMIT + 8) {
            let (outcome, _) = submit(&mut terminal, "nope");
            assert_eq!(outcome, KeyOutcome::Refused);
        }
        assert_eq!(terminal.blocked_decisions(), AUDIT_LIMIT as u64);
        assert_eq!(terminal.audit().len(), AUDIT_LIMIT);
    }

    #[test]
    fn a_fixed_policy_lets_the_pane_start_again() {
        let root = scratch("policy-fixed");
        write_policy(&root, "package terminal\nbroken");
        let mut terminal = Terminal::new(root.clone(), Lang::En);
        assert!(terminal.refused);
        write_policy(&root, "package terminal\ndefault allow := true\n");
        assert!(terminal.refresh_policy());
        assert!(!terminal.refused, "a reload clears the start refusal");
        assert!(terminal.restart());
    }

    #[test]
    fn the_audit_caps_a_long_reason() {
        let root = scratch("audit-cap");
        let reason = "x".repeat(2000);
        write_policy(
            &root,
            &format!(
                r#"
package terminal
decision := {{"allow": false, "reason": "{reason}"}} if {{ input.action == "input" }}
"#
            ),
        );
        let mut terminal = Terminal::new(root, Lang::En);
        submit(&mut terminal, "ls");
        let row = terminal.audit().pop().expect("one row");
        assert_eq!(
            row.reason.map(|reason| reason.len()),
            Some(AUDIT_REASON_CAP)
        );
    }

    #[test]
    fn a_missing_policy_is_written_from_the_template() {
        let root = scratch("seed");
        let _ = Terminal::new(root.clone(), Lang::En);
        let text = std::fs::read_to_string(root.join(".bsh/terminal-policy.rego"))
            .expect("the starter policy");
        assert_eq!(text, WORKSPACE_POLICY_TEMPLATE);
    }

    /// A confined turn whose backend cannot host a sandboxed PTY waits for an
    /// explicit release before it spawns (issue #323).
    #[test]
    fn a_confined_terminal_needs_an_explicit_release() {
        let root = scratch("confined-release");
        let spec = agent::sandbox::SandboxSpec::workspace_write(&root);
        let mut terminal = Terminal::new_with_sandbox(root, Lang::En, Some(&spec));
        // The backend cannot join Ghostty's PTY, so the confined shell is
        // unsupported-pty and must not start silently.
        assert_eq!(terminal.sandbox_label(), Some("unsupported-pty"));
        assert!(terminal.needs_unconfined_release());
        terminal.release_unconfined();
        assert!(!terminal.needs_unconfined_release());
    }

    /// An unconfined (full-access) terminal needs no release.
    #[test]
    fn an_unconfined_terminal_needs_no_release() {
        let root = scratch("unconfined-no-release");
        let terminal = Terminal::new(root, Lang::En);
        assert!(!terminal.needs_unconfined_release());
    }

    /// The surface support answer matches the host: macOS always, Windows
    /// never (yet), Linux only under Wayland (issues #296, #297).
    #[test]
    fn surface_support_matches_the_host() {
        let answer = surface_support();
        #[cfg(target_os = "macos")]
        assert!(answer.is_ok());
        #[cfg(target_os = "windows")]
        assert!(answer.is_err());
        #[cfg(target_os = "linux")]
        {
            if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                assert!(answer.is_ok());
            } else {
                assert!(answer.is_err());
            }
        }
    }
}
