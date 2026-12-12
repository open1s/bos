//! One sandbox specification for every confined process an agent turn starts.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::policy::{Action, Decision, PolicyInput, PolicySet, Target};

/// The probe name used to ask the policy about a directory write.
const WRITE_PROBE: &str = ".bsh-sandbox-probe";

/// Directory names inside the workspace that are build caches.
const BUILD_CACHES: &[&str] = &["target", "node_modules", ".venv"];

/// Toolchain paths a shell needs in order to run a build.
const TOOLCHAIN_PATHS: &[ToolchainPath] = &[
    ToolchainPath::home(".cargo/bin", true),
    ToolchainPath::home(".cargo/registry", false),
    ToolchainPath::home(".cargo/git", false),
    ToolchainPath::home(".rustup", true),
    ToolchainPath::home(".local/bin", true),
    ToolchainPath::home(".bun/bin", true),
    ToolchainPath::home(".nvm", true),
    ToolchainPath::home(".local/share/mise", true),
    ToolchainPath::home(".asdf", true),
    ToolchainPath::home(".volta", true),
    ToolchainPath::home("Library/pnpm", true),
    ToolchainPath::home(".local/share/pnpm", true),
    ToolchainPath::absolute("/opt/homebrew", true),
    ToolchainPath::absolute("/opt/local", true),
    ToolchainPath::absolute("/usr/local", true),
    ToolchainPath::absolute("/usr/share", false),
    ToolchainPath::absolute("/Library/Developer/CommandLineTools", true),
    ToolchainPath::local_app_data("pnpm", true),
    ToolchainPath::local_app_data("Volta", true),
    ToolchainPath::local_app_data("Programs/Git", true),
    ToolchainPath::program_files("Git", true),
    ToolchainPath::program_files("nodejs", true),
    ToolchainPath::program_files("PowerShell", true),
];

/// One toolchain candidate, absolute or relative to a user directory.
enum ToolchainPath {
    /// A path under the user's home.
    Home(&'static str, bool),
    /// An absolute path.
    Absolute(&'static str, bool),
    /// A path under the user's local application-data directory (Windows
    /// %LOCALAPPDATA%, the platform data-local dir elsewhere).
    LocalAppData(&'static str, bool),
    /// A path under the machine program-files directory (Windows only).
    ProgramFiles(&'static str, bool),
}

impl ToolchainPath {
    /// A candidate under the home directory. The flag asks for read+execute
    /// rather than read only, which is what running a toolchain binary needs.
    const fn home(path: &'static str, executable: bool) -> Self {
        Self::Home(path, executable)
    }

    /// An absolute candidate.
    const fn absolute(path: &'static str, executable: bool) -> Self {
        Self::Absolute(path, executable)
    }

    /// A candidate under the user's local app-data directory.
    const fn local_app_data(path: &'static str, executable: bool) -> Self {
        Self::LocalAppData(path, executable)
    }

    /// A candidate under the machine program-files directory.
    const fn program_files(path: &'static str, executable: bool) -> Self {
        Self::ProgramFiles(path, executable)
    }

    /// The concrete path, or none when the base directory is unknown.
    fn resolve(&self) -> Option<(PathBuf, bool)> {
        match self {
            Self::Home(path, executable) => Some((dirs::home_dir()?.join(path), *executable)),
            Self::Absolute(path, executable) => Some((PathBuf::from(path), *executable)),
            Self::LocalAppData(path, executable) => {
                let base = std::env::var_os("LOCALAPPDATA")
                    .map(PathBuf::from)
                    .or_else(dirs::data_local_dir)?;
                Some((base.join(path), *executable))
            }
            Self::ProgramFiles(path, executable) => {
                let base = std::env::var_os("ProgramFiles").map(PathBuf::from)?;
                Some((base.join(path), *executable))
            }
        }
    }
}

/// Environment variables a sandbox sets, and that nothing else may inherit.
pub const RESERVED_ENV: &[&str] = &[
    "TMPDIR",
    "TEMP",
    "TMP",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

/// The permission tier a spec was built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxMode {
    /// Nothing may be written.
    ReadOnly,
    /// Writes are confined to the workspace and its build caches.
    WorkspaceWrite,
    /// No confinement: the reader released it.
    FullAccess,
}

impl SandboxMode {
    /// The mode an effective permission string names.
    pub fn from_permission(permission: &str) -> Self {
        match permission.trim() {
            "workspace-write" => Self::WorkspaceWrite,
            "danger-full-access" => Self::FullAccess,
            _ => Self::ReadOnly,
        }
    }

    /// The stable name, for a log line or an audit row.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::FullAccess => "danger-full-access",
        }
    }

    /// Whether this mode confines anything at all.
    pub fn is_confined(&self) -> bool {
        *self != Self::FullAccess
    }
}

/// What a grant candidate asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantKind {
    /// Write on the workspace tree.
    WorkspaceWrite,
    /// Read on the workspace tree, for a tier that may not write.
    WorkspaceRead,
    /// Write and execute on a build cache.
    BuildCache,
    /// The host's temporary directory.
    HostTemp,
    /// A path the policy refuses writes to, such as .git.
    ForbiddenWrite,
    /// A toolchain path a command needs to run.
    Toolchain,
    /// One egress allowlist entry.
    Egress,
}

impl GrantKind {
    /// The stable name, for a log line or a test.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::WorkspaceWrite => "workspace-write",
            Self::WorkspaceRead => "workspace-read",
            Self::BuildCache => "build-cache",
            Self::HostTemp => "host-temp",
            Self::ForbiddenWrite => "forbidden-write",
            Self::Toolchain => "toolchain",
            Self::Egress => "egress",
        }
    }
}

/// One candidate the policy was asked about, and what it answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantDecision {
    /// What was asked about.
    pub kind: GrantKind,
    /// The concrete path or address, as the policy saw it.
    pub subject: String,
    /// Whether the policy allowed it.
    pub allowed: bool,
    /// The rule that answered, when the policy named one.
    pub rule: Option<String>,
}

impl GrantDecision {
    /// A one-line rendering: kind, subject and the rule that decided it.
    pub fn describe(&self) -> String {
        let verdict = if self.allowed { "allow" } else { "deny" };
        match self.rule.as_deref() {
            Some(rule) => format!("{} {} {verdict} ({rule})", self.kind.as_str(), self.subject),
            None => format!("{} {} {verdict}", self.kind.as_str(), self.subject),
        }
    }
}

/// The network a sandbox may reach.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Egress {
    /// Nothing, enforced by the kernel with no proxy running at all.
    #[default]
    DenyAll,
    /// No workspace allowlist was declared at all: the turn's egress is not
    /// constrained by a rule list.
    Unrestricted,
    /// The rules the policy allowlisted: addresses (and CIDRs) plus hostnames.
    Allow(Vec<String>),
}

impl Egress {
    /// Whether the network reach is not deny-all.
    pub fn is_allowed(&self) -> bool {
        match self {
            Self::DenyAll => false,
            Self::Unrestricted => true,
            Self::Allow(entries) => !entries.is_empty(),
        }
    }

    /// Whether no workspace allowlist was declared at all.
    pub fn is_unrestricted(&self) -> bool {
        matches!(self, Self::Unrestricted)
    }

    /// Whether the kernel denies every destination.
    pub fn is_deny_all(&self) -> bool {
        matches!(self, Self::DenyAll)
    }

    /// The allowlisted entries. The unrestricted state names none.
    pub fn entries(&self) -> &[String] {
        match self {
            Self::DenyAll | Self::Unrestricted => &[],
            Self::Allow(entries) => entries,
        }
    }
}

/// Who is asking, for the policy questions the spec builds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Principal {
    /// The session id, empty when the caller has none.
    pub session: String,
    /// The preset id in effect.
    pub preset: String,
    /// The tool the spec is for, for example "bash".
    pub tool: String,
}

impl Principal {
    /// The principal of one tool in one session under one preset.
    pub fn new(
        tool: impl Into<String>,
        session: impl Into<String>,
        preset: impl Into<String>,
    ) -> Self {
        Self {
            session: session.into(),
            preset: preset.into(),
            tool: tool.into(),
        }
    }
}

/// Everything one confined process may do, decided once.
#[derive(Clone)]
pub struct SandboxSpec {
    mode: SandboxMode,
    root: PathBuf,
    principal: Principal,
    /// The policy every grant was derived from, held for the live egress
    /// callback. None for a spec built without one.
    policy: Option<Arc<PolicySet>>,
    writable: Vec<PathBuf>,
    writable_executable: Vec<PathBuf>,
    executable: Vec<PathBuf>,
    readable: Vec<PathBuf>,
    denied_writes: Vec<PathBuf>,
    egress: Egress,
    decisions: Vec<GrantDecision>,
}

impl std::fmt::Debug for SandboxSpec {
    /// Render the spec without its policy: the grants are the fact a reader
    /// needs, and a compiled engine has no useful Debug form.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxSpec")
            .field("mode", &self.mode)
            .field("root", &self.root)
            .field("tool", &self.principal.tool)
            .field("writable", &self.writable)
            .field("writable_executable", &self.writable_executable)
            .field("executable", &self.executable)
            .field("readable", &self.readable)
            .field("denied_writes", &self.denied_writes)
            .field("egress", &self.egress)
            .field("decisions", &self.decisions.len())
            .finish()
    }
}

impl SandboxSpec {
    /// The spec for one permission, derived from a compiled policy.
    pub fn for_policy(policy: &Arc<PolicySet>, permission: &str, principal: Principal) -> Self {
        let mode = SandboxMode::from_permission(permission);
        let root = policy.data().workspace_root.clone();
        let mut spec = Self {
            mode,
            root: root.clone(),
            principal,
            policy: Some(Arc::clone(policy)),
            writable: Vec::new(),
            writable_executable: Vec::new(),
            executable: Vec::new(),
            readable: Vec::new(),
            denied_writes: Vec::new(),
            egress: Egress::DenyAll,
            decisions: Vec::new(),
        };
        if mode == SandboxMode::FullAccess {
            // A released turn is not sandboxed at all, so nothing constrains
            // its network either: the spec says so instead of claiming a deny.
            spec.egress = Egress::Unrestricted;
            return spec;
        }
        if root.as_os_str().is_empty() {
            // No workspace root means no egress question can be asked; the
            // deny-all default stands rather than becoming a silent allow.
            return spec;
        }
        let asked_root = root.clone();
        let root = canonical(&root);

        let mut write_candidates: Vec<PathBuf> = vec![asked_root.clone()];
        if policy.data().preset_write_restricted {
            write_candidates.extend(policy.data().preset_write_roots.iter().map(PathBuf::from));
        }
        for candidate in &write_candidates {
            if !candidate.exists() {
                continue;
            }
            let probe = candidate.join(WRITE_PROBE);
            let decision = spec.ask(policy, Action::Write, Target::path(&probe));
            spec.record(GrantKind::WorkspaceWrite, canonical(candidate), &decision);
            if decision.is_allowed() && mode == SandboxMode::WorkspaceWrite {
                spec.writable.push(canonical(candidate));
            }
        }

        let mut read_candidates: Vec<PathBuf> = vec![asked_root.clone()];
        if policy.data().preset_read_restricted {
            read_candidates.extend(policy.data().preset_read_roots.iter().map(PathBuf::from));
        }
        for candidate in &read_candidates {
            if !candidate.exists() {
                continue;
            }
            let resolved = canonical(candidate);
            if spec
                .writable
                .iter()
                .any(|writable| resolved.starts_with(writable))
            {
                continue;
            }
            let decision = spec.ask(policy, Action::Read, Target::path(candidate));
            spec.record(GrantKind::WorkspaceRead, resolved.clone(), &decision);
            if decision.is_allowed() {
                spec.readable.push(resolved);
            }
        }

        let mut forbidden: Vec<PathBuf> = vec![asked_root.join(".git"), asked_root.join(".bsh")];
        forbidden.extend(policy.data().preset_deny_roots.iter().map(PathBuf::from));
        for asked in forbidden {
            let decision = spec.ask(policy, Action::Write, Target::path(asked.join(WRITE_PROBE)));
            let denied_path = canonical(&asked);
            spec.record(GrantKind::ForbiddenWrite, denied_path.clone(), &decision);
            if decision.is_denied() {
                spec.denied_writes.push(denied_path);
            }
        }

        // 3. The host's temporary directory. Denied under Workspace Write, so
        //    the sandbox's scratch is the only temp a command gets.
        let temp_probe = std::env::temp_dir().join(WRITE_PROBE);
        let decision = spec.ask(policy, Action::Write, Target::path(&temp_probe));
        spec.record(GrantKind::HostTemp, temp_probe, &decision);
        let temp_writable = decision.is_allowed() && mode == SandboxMode::WorkspaceWrite;

        // 4. Build caches: the one place write-then-execute is given up, and
        //    only where the policy permits the write.
        for name in BUILD_CACHES {
            let path = root.join(name);
            if !path.is_dir() {
                continue;
            }
            let probe = asked_root.join(name).join(WRITE_PROBE);
            let decision = spec.ask(policy, Action::Write, Target::path(&probe));
            spec.record(GrantKind::BuildCache, path.clone(), &decision);
            if decision.is_allowed() && mode == SandboxMode::WorkspaceWrite {
                spec.writable_executable.push(path);
            }
        }
        if temp_writable {
            spec.writable.push(std::env::temp_dir());
        }

        for candidate in TOOLCHAIN_PATHS {
            let Some((path, executable)) = candidate.resolve() else {
                continue;
            };
            if !path.exists() {
                continue;
            }
            let decision = spec.ask(policy, Action::Read, Target::path(&path));
            let path = canonical(&path);
            spec.record(GrantKind::Toolchain, path.clone(), &decision);
            if narrowed_read(&decision) {
                continue;
            }
            if executable {
                spec.executable.push(path);
            } else {
                spec.readable.push(path);
            }
        }

        let path_var = crate::shell_env::login_environment()
            .get("PATH")
            .cloned()
            .or_else(|| std::env::var("PATH").ok());
        let home = dirs::home_dir();
        for dir in path_var
            .as_deref()
            .map(std::env::split_paths)
            .into_iter()
            .flatten()
        {
            if !dir.is_absolute() || !dir.is_dir() {
                continue;
            }
            if home.as_ref().is_some_and(|home| home.starts_with(&dir)) {
                continue;
            }
            let path = canonical(&dir);
            if spec.executable.contains(&path)
                || spec.readable.contains(&path)
                || spec.writable.contains(&path)
            {
                continue;
            }
            let decision = spec.ask(policy, Action::Read, Target::path(&path));
            spec.record(GrantKind::Toolchain, path.clone(), &decision);
            if !narrowed_read(&decision) {
                spec.executable.push(path);
            }
        }

        let data = policy.data();
        let probe_port = data.egress_ports.first().copied();
        let mut allowed: Vec<String> = Vec::new();
        for entry in union_entries(&data.egress_allowlist, &data.preset_egress_allowlist) {
            let address = entry.split('/').next().unwrap_or(&entry).to_string();
            let target = match probe_port {
                Some(port) => Target::host_on(&entry, &address, port),
                None => Target::host(&entry, &address),
            };
            let decision = spec.ask(policy, Action::Egress, target);
            spec.record(GrantKind::Egress, entry.clone(), &decision);
            if decision.is_allowed() {
                allowed.push(entry);
            }
        }
        for entry in union_entries(&data.egress_hosts, &data.preset_egress_hosts) {
            let target = match probe_port {
                Some(port) => Target::host_on(&entry, "", port),
                None => Target::host(&entry, ""),
            };
            let decision = spec.ask(policy, Action::Egress, target);
            spec.record(GrantKind::Egress, entry.clone(), &decision);
            if decision.is_allowed() {
                allowed.push(entry);
            }
        }
        if data.egress_unrestricted && !data.preset_egress_restricted {
            spec.egress = Egress::Unrestricted;
        } else if !allowed.is_empty() {
            spec.egress = Egress::Allow(allowed);
        }
        spec
    }

    /// The default Workspace Write spec for a root, with no policy.
    pub fn workspace_write(root: impl Into<PathBuf>) -> Self {
        let root = canonical(&root.into());
        let mut spec = Self {
            mode: SandboxMode::WorkspaceWrite,
            root: root.clone(),
            principal: Principal::default(),
            policy: None,
            writable: vec![root.clone()],
            writable_executable: Vec::new(),
            executable: Vec::new(),
            readable: Vec::new(),
            denied_writes: vec![root.join(".git"), root.join(".bsh")],
            egress: Egress::DenyAll,
            decisions: Vec::new(),
        };
        for name in BUILD_CACHES {
            let path = root.join(name);
            if path.is_dir() {
                spec.writable_executable.push(path);
            }
        }
        for candidate in TOOLCHAIN_PATHS {
            let Some((path, executable)) = candidate.resolve() else {
                continue;
            };
            if !path.exists() {
                continue;
            }
            let path = canonical(&path);
            if executable {
                spec.executable.push(path);
            } else {
                spec.readable.push(path);
            }
        }
        spec
    }

    /// The spec for a permission with no policy at all.
    pub fn bare(mode: SandboxMode, root: impl Into<PathBuf>) -> Self {
        let root = canonical(&root.into());
        let readable = if mode == SandboxMode::ReadOnly {
            vec![root.clone()]
        } else {
            Vec::new()
        };
        Self {
            mode,
            root,
            principal: Principal::default(),
            policy: None,
            readable,
            writable: Vec::new(),
            writable_executable: Vec::new(),
            executable: Vec::new(),
            denied_writes: Vec::new(),
            egress: Egress::DenyAll,
            decisions: Vec::new(),
        }
    }

    /// Ask the policy one question as this spec's principal.
    fn ask(&self, policy: &PolicySet, action: Action, target: Target) -> Decision {
        let input = PolicyInput::new(self.principal.tool.clone(), action, target)
            .with_session(self.principal.session.clone())
            .with_preset(self.principal.preset.clone());
        policy.probe(&input)
    }

    /// Keep one answer, so the spec can explain itself later.
    fn record(&mut self, kind: GrantKind, subject: impl Into<PathBuf>, decision: &Decision) {
        self.decisions.push(GrantDecision {
            kind,
            subject: subject.into().to_string_lossy().to_string(),
            allowed: decision.is_allowed(),
            rule: decision.rule.clone(),
        });
    }

    /// The permission tier the spec was built for.
    pub fn mode(&self) -> SandboxMode {
        self.mode
    }

    /// The workspace root the spec confines.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The principal every question was asked as.
    pub fn principal(&self) -> &Principal {
        &self.principal
    }

    /// The policy the grants were derived from, when there was one.
    pub fn policy(&self) -> Option<&Arc<PolicySet>> {
        self.policy.as_ref()
    }

    /// Every answer the policy gave, rendered one per line.
    pub fn rationale(&self) -> Vec<String> {
        self.decisions.iter().map(GrantDecision::describe).collect()
    }

    /// Paths granted write (never execute).
    pub fn writable(&self) -> &[PathBuf] {
        &self.writable
    }

    /// Paths granted write AND execute: the build caches.
    pub fn writable_executable(&self) -> &[PathBuf] {
        &self.writable_executable
    }

    /// Paths granted execute (and read) without write.
    pub fn executable(&self) -> &[PathBuf] {
        &self.executable
    }

    /// Paths granted read without write.
    pub fn readable(&self) -> &[PathBuf] {
        &self.readable
    }

    /// Paths the policy refuses writes to.
    pub fn denied_writes(&self) -> &[PathBuf] {
        &self.denied_writes
    }

    /// The egress the spec permits.
    pub fn egress(&self) -> &Egress {
        &self.egress
    }

    /// Every candidate the policy was asked about.
    pub fn decisions(&self) -> &[GrantDecision] {
        &self.decisions
    }

    /// Whether this spec confines anything.
    pub fn is_confined(&self) -> bool {
        self.mode.is_confined()
    }

    /// The deny decision covering a path, when the policy forbids writing it.
    pub fn denies_write(&self, path: &Path) -> Option<&GrantDecision> {
        let spellings = write_spellings(path);
        self.decisions.iter().find(|decision| {
            if decision.kind != GrantKind::ForbiddenWrite || decision.allowed {
                return false;
            }
            let denied = Path::new(&decision.subject);
            spellings
                .iter()
                .any(|candidate| candidate.starts_with(denied))
        })
    }

    /// What the terminal pane may do with this spec.
    pub fn terminal(&self) -> TerminalSandbox {
        self.terminal_for(TerminalPlatform::current())
    }

    /// The same answer for a named platform, so the table is testable.
    pub fn terminal_for(&self, platform: TerminalPlatform) -> TerminalSandbox {
        if !self.is_confined() {
            return TerminalSandbox::Unconfined;
        }
        match platform {
            // heel's SBPL profile grants the pane's tty device, and the shell
            // opens it by name: see SandboxSpec::spawn_terminal.
            TerminalPlatform::MacOs => TerminalSandbox::Sandboxed,
            TerminalPlatform::Linux => TerminalSandbox::Sandboxed,
            TerminalPlatform::Windows => TerminalSandbox::PtyNotHostable {
                reason: "heel's AppContainer backend spawns through its own pipes \
                         and cannot be handed the pane's ConPTY",
            },
            TerminalPlatform::Other => TerminalSandbox::PtyNotHostable {
                reason: "no sandbox terminal integration on this platform",
            },
        }
    }
}

/// The platform a terminal spawn is planned for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalPlatform {
    /// sandbox-exec with SBPL profiles.
    MacOs,
    /// Landlock + Seccomp.
    Linux,
    /// AppContainer + job objects.
    Windows,
    /// Anything else.
    Other,
}

impl TerminalPlatform {
    /// The platform this build runs on.
    pub fn current() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            Self::Other
        }
    }

    /// The stable name, for a log line or a test.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::MacOs => "macos",
            Self::Linux => "linux",
            Self::Windows => "windows",
            Self::Other => "other",
        }
    }
}

/// What the terminal pane may do with a spec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalSandbox {
    /// The permission released confinement, so the shell runs bare.
    Unconfined,
    /// The spec confines the shell, and the pane's tty is reachable from inside
    /// the sandbox: the shell runs interactive AND confined.
    Sandboxed,
    /// The spec confines the shell, but this backend cannot host a PTY the
    /// caller already owns. The pane states this instead of implying a confine.
    PtyNotHostable {
        /// Why, in the backend's own terms.
        reason: &'static str,
    },
}

impl TerminalSandbox {
    /// Why the shell is not confined, when it is not.
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Unconfined | Self::Sandboxed => None,
            Self::PtyNotHostable { reason } => Some(reason),
        }
    }

    /// Whether the pane's shell runs inside the sandbox.
    pub fn is_sandboxed(&self) -> bool {
        matches!(self, Self::Sandboxed)
    }
}

/// Canonicalize a path when it exists, and lexically normalize it otherwise.
fn canonical(path: &Path) -> PathBuf {
    path.canonicalize()
        .unwrap_or_else(|_| canonical_lexical(path))
}

/// Absolute and lexically normalized, without touching the filesystem.
fn canonical_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                out.push(component.as_os_str())
            }
        }
    }
    out
}

/// Every spelling of a write target a comparison might see.
fn write_spellings(path: &Path) -> Vec<PathBuf> {
    let lexical = canonical_lexical(path);
    let mut spellings = vec![lexical.clone()];
    if let Ok(resolved) = path.canonicalize() {
        spellings.push(resolved);
    }
    if let Some(parent) = lexical.parent()
        && let Ok(directory) = parent.canonicalize()
    {
        spellings.push(directory.join(lexical.file_name().unwrap_or_default()));
    }
    spellings
}

/// Whether a read refusal came from a module that NARROWS the baseline.
fn narrowed_read(decision: &Decision) -> bool {
    decision.is_denied() && decision.rule.as_deref() != Some("read-outside-workspace")
}

/// The union of two rule lists, in order, without a repeat.
fn union_entries(first: &[String], second: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(first.len() + second.len());
    for entry in first.iter().chain(second.iter()) {
        if !out.contains(entry) {
            out.push(entry.clone());
        }
    }
    out
}

/// One running process, whichever backend started it.
pub struct SandboxedChild {
    inner: ChildKind,
    /// What started it: "heel" or "none". A field rather than a function of the
    /// variant, because a released turn also spawns through a plain child
    /// process.
    backend: &'static str,
}

enum ChildKind {
    Plain(std::process::Child),
    Heel {
        /// Declared before the child so it is dropped after it: dropping the
        /// engine kills the child, and the child must already be reaped.
        _engine: Box<Engine>,
        child: heel::Child,
    },
}

impl SandboxedChild {
    /// The process id.
    pub fn id(&self) -> u32 {
        match &self.inner {
            ChildKind::Plain(child) => child.id(),
            ChildKind::Heel { child, .. } => child.id(),
        }
    }

    /// Which backend started the process: "heel" or "none".
    pub fn backend(&self) -> &'static str {
        self.backend
    }

    /// Whether the process has exited, without blocking.
    pub fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match &mut self.inner {
            ChildKind::Plain(child) => child.try_wait(),
            ChildKind::Heel { child, .. } => child
                .try_wait()
                .map_err(|error| std::io::Error::other(error.to_string())),
        }
    }

    /// Kill the process and everything it started.
    pub fn kill(&mut self) {
        match &mut self.inner {
            ChildKind::Plain(child) => {
                #[cfg(unix)]
                {
                    // SAFETY: the pid is this process's own unreaped child and
                    unsafe {
                        libc::kill(-(child.id() as i32), libc::SIGKILL);
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = child.kill();
                }
            }
            ChildKind::Heel { child, .. } => {
                let _ = child.kill();
            }
        }
    }

    /// Block until the process exits.
    pub fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match &mut self.inner {
            ChildKind::Plain(child) => child.wait(),
            ChildKind::Heel { child, .. } => futures::executor::block_on(child.wait())
                .map_err(|error| std::io::Error::other(error.to_string())),
        }
    }

    /// Take the process's standard output, when it was piped.
    pub(crate) fn take_stdout(&mut self) -> Option<Box<dyn std::io::Read + Send>> {
        match &mut self.inner {
            ChildKind::Plain(child) => child
                .stdout
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>),
            ChildKind::Heel { child, .. } => child
                .take_stdout()
                .map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>),
        }
    }

    /// Take the process's standard error, when it was piped.
    pub(crate) fn take_stderr(&mut self) -> Option<Box<dyn std::io::Read + Send>> {
        match &mut self.inner {
            ChildKind::Plain(child) => child
                .stderr
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>),
            ChildKind::Heel { child, .. } => child
                .take_stderr()
                .map(|pipe| Box::new(pipe) as Box<dyn std::io::Read + Send>),
        }
    }
}

impl SandboxSpec {
    /// Start the pane's shell on a terminal the CALLER owns.
    pub fn spawn_terminal(
        &self,
        program: &Path,
        tty: &Path,
        cwd: &Path,
        envs: &[(String, String)],
    ) -> Result<SandboxedChild, String> {
        #[cfg(not(unix))]
        {
            let _ = (program, tty, cwd, envs);
            return Err(
                "this backend cannot start a shell on a caller-owned terminal: \
                 spawn it on the pane's own pty"
                    .to_string(),
            );
        }
        #[allow(unreachable_code)]
        #[cfg(unix)]
        {
            let tty = tty.display().to_string();
            // Single-quoted: a device path has no quotes today, and the shell must
            // not get the chance to interpret one if that ever changes.
            let tty = tty.replace('\'', "'\\''");
            let script = match Self::tty_exec_helper() {
                Some(helper) => format!(
                    "exec '{}' '{tty}' \"$0\" -i",
                    helper.display().to_string().replace('\'', "'\\''")
                ),
                None => format!("exec \"$0\" -i <'{tty}' >'{tty}' 2>'{tty}'"),
            };
            if self.mode.is_confined() {
                return self.spawn_heel_terminal(&script, program, cwd, envs);
            }
            self.spawn_terminal_plain(&script, program, cwd, envs)
        }
    }

    /// The login_tty helper that ships beside the running binary.
    fn tty_exec_helper() -> Option<std::path::PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?;
        [dir.join("bsh-tty-exec"), dir.join("../bsh-tty-exec")]
            .into_iter()
            .find(|candidate| candidate.is_file())
            .and_then(|candidate| candidate.canonicalize().ok())
    }

    /// Start the pane's shell with no sandbox at all.
    fn spawn_terminal_plain(
        &self,
        script: &str,
        program: &Path,
        cwd: &Path,
        envs: &[(String, String)],
    ) -> Result<SandboxedChild, String> {
        let mut process = std::process::Command::new("/bin/sh");
        process
            .args(["-c", script])
            .arg(program.to_string_lossy().as_ref());
        process.current_dir(cwd).envs(envs.iter().cloned());
        process
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let child = process.spawn().map_err(|error| error.to_string())?;
        Ok(SandboxedChild {
            inner: ChildKind::Plain(child),
            backend: "none",
        })
    }

    /// Start the pane's shell under heel, with the tty granted.
    fn spawn_heel_terminal(
        &self,
        script: &str,
        program: &Path,
        cwd: &Path,
        extra: &[(String, String)],
    ) -> Result<SandboxedChild, String> {
        let engine = futures::executor::block_on(build_engine(self, true))?;
        let mut envs: Vec<(String, String)> = std::env::vars()
            .filter(|(key, _)| {
                !RESERVED_ENV
                    .iter()
                    .any(|reserved| reserved.eq_ignore_ascii_case(key))
            })
            .collect();
        // The pane's own settings win, exactly as an explicit env does in heel.
        envs.extend(extra.iter().cloned());
        let child = match &engine {
            Engine::Deny(sandbox) => {
                spawn_terminal_command(sandbox.command("/bin/sh"), script, program, cwd, envs)
            }
            Engine::Rego(sandbox) => {
                spawn_terminal_command(sandbox.command("/bin/sh"), script, program, cwd, envs)
            }
            Engine::Allow(sandbox) => {
                spawn_terminal_command(sandbox.command("/bin/sh"), script, program, cwd, envs)
            }
        }?;
        Ok(SandboxedChild {
            inner: ChildKind::Heel {
                _engine: Box::new(engine),
                child,
            },
            backend: "heel",
        })
    }

    /// Start a shell command under this spec, with its output piped.
    pub(crate) fn spawn(&self, command: &str, cwd: &Path) -> Result<SandboxedChild, String> {
        if self.mode.is_confined() {
            return self.spawn_heel(command, cwd);
        }
        self.spawn_plain(command, cwd)
    }

    /// Start the command with no sandbox at all.
    fn spawn_plain(&self, command: &str, cwd: &Path) -> Result<SandboxedChild, String> {
        // The Bash contract is resolved, not assumed: Unix sh, or an installed
        // Git Bash / WSL on Windows, or an actionable refusal (issue #311).
        let runtime = crate::shell_backend::resolve()?;
        let mut process = std::process::Command::new(runtime.program());
        process.args(runtime.command_args(command));
        process.current_dir(runtime.spawn_cwd(cwd));
        // Not the app's accidental environment: the reader's login shell.
        process.env_clear();
        process.envs(tool_environment());
        configure_plain(&mut process);
        let child = process.spawn().map_err(|error| error.to_string())?;
        Ok(SandboxedChild {
            inner: ChildKind::Plain(child),
            backend: "none",
        })
    }

    /// Start the command under heel: the one sandbox implementation.
    fn spawn_heel(&self, command: &str, cwd: &Path) -> Result<SandboxedChild, String> {
        let runtime = crate::shell_backend::resolve()?;
        if !runtime.confinable() {
            return Err(
                "WSL Bash cannot be confined by the Windows sandbox backend: the Linux side runs \
                 outside the AppContainer. Install Git for Windows for a confined Bash, or switch \
                 the turn to an unconfined permission tier."
                    .to_string(),
            );
        }
        let program = runtime.program().to_string_lossy().into_owned();
        let engine = futures::executor::block_on(build_engine(self, false))?;
        // The interface a sandboxed process gets, minus what the sandbox owns,
        // overlayed with the reader's login shell (see shell_env).
        let envs = tool_environment();
        let child = match &engine {
            Engine::Deny(sandbox) => {
                spawn_heel_command(sandbox.command(program.clone()), command, cwd, envs)
            }
            Engine::Rego(sandbox) => {
                spawn_heel_command(sandbox.command(program.clone()), command, cwd, envs)
            }
            Engine::Allow(sandbox) => {
                spawn_heel_command(sandbox.command(program.clone()), command, cwd, envs)
            }
        }?;
        Ok(SandboxedChild {
            inner: ChildKind::Heel {
                _engine: Box::new(engine),
                child,
            },
            backend: "heel",
        })
    }
}

/// The environment a command runs with: the app's own, overlayed with the
/// reader's login shell.
fn tool_environment() -> Vec<(String, String)> {
    let reserved = |key: &str| {
        RESERVED_ENV
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(key))
    };
    // The filter runs on both sides: a profile that exports HTTPS_PROXY must
    // not override the proxy the sandbox itself installed.
    crate::shell_env::inherit(std::env::vars().filter(|(key, _)| !reserved(key)))
        .into_iter()
        .filter(|(key, _)| !reserved(key))
        .collect()
}

/// Configure the streams every spawned command shares.
fn configure_plain(process: &mut std::process::Command) {
    process
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Its own process group, so a timeout reaches the shell's children too and
    // a killed command cannot leave a grandchild holding the pipes open.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        process.process_group(0);
    }
}

/// Hand the pane's shell to the sandbox and return its child.
fn spawn_terminal_command(
    command: heel::Command<'_>,
    script: &str,
    program: &Path,
    cwd: &Path,
    envs: Vec<(String, String)>,
) -> Result<heel::Child, String> {
    futures::executor::block_on(
        command
            .arg("-c")
            .arg(script)
            .arg(program.to_string_lossy().as_ref())
            .current_dir(cwd)
            .envs(envs)
            .stdin(heel::StdioConfig::Null)
            .stdout(heel::StdioConfig::Null)
            .stderr(heel::StdioConfig::Null)
            .spawn(),
    )
    .map_err(|error| error.to_string())
}

/// Hand one assembled heel command to the sandbox and return its child.
fn spawn_heel_command(
    command: heel::Command<'_>,
    script: &str,
    cwd: &Path,
    envs: Vec<(String, String)>,
) -> Result<heel::Child, String> {
    futures::executor::block_on(
        command
            .arg("-c")
            .arg(script)
            .current_dir(cwd)
            .envs(envs)
            .stdin(heel::StdioConfig::Null)
            .stdout(heel::StdioConfig::Piped)
            .stderr(heel::StdioConfig::Piped)
            .spawn(),
    )
    .map_err(|error| error.to_string())
}

/// The sandboxed engine, one variant per egress answer.
enum Engine {
    /// No egress at all: heel starts no proxy and the kernel denies outbound
    /// traffic, which is stronger than refusing it in userspace.
    Deny(heel::Sandbox<heel::DenyAll>),
    /// An allowlist exists, so a proxy runs and asks [RegoEgress] per request.
    Rego(heel::Sandbox<RegoEgress>),
    /// No workspace allowlist was declared: the turn's reach is not restricted,
    /// so heel runs its allow-all policy. heel has no pass-through mode, so a
    /// proxy is still started (and ICMP / host-local targets stay refused).
    Allow(heel::Sandbox<heel::AllowAll>),
}

/// Build the heel configuration one spec describes.
async fn build_engine(spec: &SandboxSpec, allow_tty: bool) -> Result<Engine, String> {
    use heel::{Access, Sandbox, SandboxConfig};

    let mut builder = SandboxConfig::builder()
        .filesystem_strict(true)
        .allow_tty_write(allow_tty);
    for path in &spec.writable {
        builder = builder.writable(path);
    }
    for path in &spec.writable_executable {
        builder = builder.grant(path, Access::WRITE | Access::EXEC);
    }
    for path in &spec.executable {
        builder = builder.executable(path);
    }
    for path in &spec.readable {
        builder = builder.readable(path);
    }

    match &spec.egress {
        Egress::DenyAll => Sandbox::with_config(builder.build())
            .await
            .map(Engine::Deny)
            .map_err(|error| error.to_string()),
        Egress::Allow(entries) => {
            let policy = spec.policy.clone().ok_or_else(|| {
                "an egress allowlist needs the policy that derived it".to_string()
            })?;
            let network = RegoEgress::new(policy, spec.principal.clone(), entries.clone());
            Sandbox::with_config(builder.network(network).build())
                .await
                .map(Engine::Rego)
                .map_err(|error| error.to_string())
        }
        Egress::Unrestricted => Sandbox::with_config(builder.network(heel::AllowAll).build())
            .await
            .map(Engine::Allow)
            .map_err(|error| error.to_string()),
    }
}

/// The egress policy a sandboxed shell runs under: regorus, asked live.
pub struct RegoEgress {
    policy: std::sync::Arc<PolicySet>,
    principal: Principal,
    allowlist: Vec<String>,
}

impl heel::NetworkPolicy for RegoEgress {
    const DENIES_ALL: bool = false;

    async fn check(&self, request: &heel::DomainRequest) -> bool {
        use std::net::ToSocketAddrs as _;
        let host = request.host().to_string();
        let port = request.port();
        let Ok(addresses) = (host.as_str(), port).to_socket_addrs() else {
            return false;
        };
        let mut seen = false;
        for address in addresses {
            seen = true;
            // One entry, so the policy's own intersection runs: the workspace
            // list and the preset's egress scope both have a say.
            let input = PolicyInput::new(
                self.principal.tool.clone(),
                Action::Egress,
                Target::host_on(host.clone(), address.ip().to_string(), port),
            )
            .with_session(self.principal.session.clone())
            .with_preset(self.principal.preset.clone());
            if self.policy.check(&input).is_denied() {
                return false;
            }
        }
        seen
    }
}

/// The egress allowlist this policy derived, for a caller that wants to log it.
impl RegoEgress {
    /// The policy every request is asked about, as the turn's own principal.
    pub fn new(policy: Arc<PolicySet>, principal: Principal, allowlist: Vec<String>) -> Self {
        Self {
            policy,
            principal,
            allowlist,
        }
    }

    /// The entries the spec asked the policy about.
    pub fn allowlist(&self) -> &[String] {
        &self.allowlist
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{EgressRuleSet, PolicyData, PolicySource, baseline_source};

    /// A compiled policy for one root and permission, plus an egress allowlist.
    fn policy(root: &Path, permission: &str, egress: &[&str]) -> Arc<PolicySet> {
        // The workspace's own resolution, which is what bsh hands the policy.
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let data = PolicyData::new(root)
            .with_permission(permission)
            .with_egress_allowlist(egress.iter().map(|entry| entry.to_string()));
        let sources: Vec<PolicySource> = vec![
            baseline_source(),
            crate::policy::session_permission_source(permission),
        ];
        Arc::new(PolicySet::compile(sources, data))
    }

    /// A policy whose preset declares a read scope, a write scope and a deny
    /// list, with the module that enforces them.
    fn policy_with_scope(
        root: &Path,
        write_roots: &[PathBuf],
        read_roots: &[PathBuf],
        deny_roots: &[PathBuf],
    ) -> Arc<PolicySet> {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let text = |roots: &[PathBuf]| -> Vec<String> {
            roots
                .iter()
                .map(|path| path.to_string_lossy().to_string())
                .collect()
        };
        let data = PolicyData::new(root)
            .with_permission("workspace-write")
            .with_preset_scope(
                !read_roots.is_empty(),
                text(read_roots),
                !write_roots.is_empty(),
                text(write_roots),
                text(deny_roots),
            );
        let sources: Vec<PolicySource> = vec![
            baseline_source(),
            crate::policy::session_permission_source("workspace-write"),
            crate::policy::preset_scope_source(),
        ];
        Arc::new(PolicySet::compile(sources, data))
    }

    /// A policy with all three egress rule shapes.
    fn policy_with_egress(
        root: &Path,
        addresses: &[&str],
        hosts: &[&str],
        ports: &[u16],
    ) -> Arc<PolicySet> {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let data = PolicyData::new(root)
            .with_permission("workspace-write")
            .with_egress_allowlist(addresses.iter().map(|entry| entry.to_string()))
            .with_egress_hosts(hosts.iter().map(|entry| entry.to_string()))
            .with_egress_ports(ports.iter().copied());
        let sources: Vec<PolicySource> = vec![
            baseline_source(),
            crate::policy::session_permission_source("workspace-write"),
        ];
        Arc::new(PolicySet::compile(sources, data))
    }

    fn spec(root: &Path, permission: &str, egress: &[&str]) -> SandboxSpec {
        SandboxSpec::for_policy(
            &policy(root, permission, egress),
            permission,
            Principal::new("bash", "session", "preset"),
        )
    }

    fn scoped_spec(
        root: &Path,
        write_roots: &[PathBuf],
        read_roots: &[PathBuf],
        deny_roots: &[PathBuf],
    ) -> SandboxSpec {
        SandboxSpec::for_policy(
            &policy_with_scope(root, write_roots, read_roots, deny_roots),
            "workspace-write",
            Principal::new("bash", "session", "preset"),
        )
    }

    fn workspace() -> tempfile::TempDir {
        tempfile::tempdir().expect("a scratch workspace")
    }

    /// Deriving a spec ASKS the policy but does not AUDIT the answers: a grant
    /// candidate is the host's question, and every turn asks about .git, .bsh
    /// and the host temp dir, so an audited derivation would fill the denial
    /// ring with paths no tool touched.
    #[test]
    fn deriving_a_spec_leaves_the_audit_ring_alone() {
        let dir = workspace();
        let policy = policy(dir.path(), "workspace-write", &[]);
        let allows = policy.allows().total;
        let denials = policy.denials().len();
        let spec = SandboxSpec::for_policy(
            &policy,
            "workspace-write",
            Principal::new("bash", "session", "preset"),
        );
        assert!(
            !spec.decisions().is_empty(),
            "the derivation really did ask questions"
        );
        assert_eq!(policy.allows().total, allows, "no allow was counted");
        assert_eq!(policy.denials().len(), denials, "no denial was recorded");
        assert_eq!(policy.denials_total(), 0, "and none is pending either");
    }

    /// A preset that confines writes to one directory narrows the KERNEL grant:
    /// the workspace is not handed writable, it is handed readable, and the
    /// scoped directory is the one the sandbox may write.
    #[test]
    fn a_preset_write_scope_narrows_the_kernel_grants() {
        let dir = workspace();
        std::fs::create_dir_all(dir.path().join("docs")).expect("the write scope");
        let root = dir.path().canonicalize().expect("canonical root");
        let docs = root.join("docs");
        let spec = scoped_spec(dir.path(), std::slice::from_ref(&docs), &[], &[]);

        assert_eq!(spec.writable(), std::slice::from_ref(&docs));
        assert!(
            !spec.writable().contains(&root),
            "the whole workspace was granted writable despite the scope: {:?}",
            spec.writable()
        );
        assert!(
            spec.readable().contains(&root),
            "the rest of the workspace stays readable: {:?}",
            spec.readable()
        );
        let workspace_question = spec
            .decisions()
            .iter()
            .find(|decision| {
                decision.kind == GrantKind::WorkspaceWrite
                    && decision.subject == root.display().to_string()
            })
            .expect("the workspace was still asked about");
        assert!(!workspace_question.allowed);
        assert_eq!(
            workspace_question.rule.as_deref(),
            Some("preset-write-scope"),
            "the preset's own module refused it"
        );
        let scoped = spec
            .decisions()
            .iter()
            .find(|decision| {
                decision.kind == GrantKind::WorkspaceWrite
                    && decision.subject == docs.display().to_string()
            })
            .expect("the scoped directory was asked about");
        assert!(scoped.allowed);
        assert_eq!(scoped.rule.as_deref(), Some("write-inside-workspace"));
    }

    /// A preset's deny list is a denied write in the spec too, so the tool tier
    /// refuses it before a process exists.
    #[test]
    fn a_preset_deny_root_is_a_denied_write() {
        let dir = workspace();
        std::fs::create_dir_all(dir.path().join("secrets")).expect("the deny root");
        let root = dir.path().canonicalize().expect("canonical root");
        let secrets = root.join("secrets");
        let spec = scoped_spec(dir.path(), &[], &[], std::slice::from_ref(&secrets));

        assert!(
            spec.denied_writes().contains(&secrets),
            "the deny root is not on the deny list: {:?}",
            spec.denied_writes()
        );
        let denial = spec
            .denies_write(&secrets.join("key.txt"))
            .expect("a write inside the deny root is refused");
        assert_eq!(denial.rule.as_deref(), Some("preset-deny-path"));
        assert!(
            spec.denies_write(&root.join("src/main.rs")).is_none(),
            "an ordinary workspace path is not refused"
        );
        // The workspace itself is still writable: the deny is the only narrowing.
        assert!(spec.writable().contains(&root));
    }

    /// A hostname rule is its own door: it admits a name the ADDRESS list does
    /// not, and the decision names the weaker rule that did it.
    #[test]
    fn a_hostname_rule_admits_a_name_the_address_list_does_not() {
        let dir = workspace();
        let policy = policy_with_egress(dir.path(), &[], &["api.example.test", "*.svc.test"], &[]);
        let decision = |host: &str, ip: &str, port: Option<u16>| {
            let target = match port {
                Some(port) => Target::host_on(host, ip, port),
                None => Target::host(host, ip),
            };
            policy.probe(
                &PolicyInput::new("bash", Action::Egress, target)
                    .with_session("session")
                    .with_preset("preset"),
            )
        };
        let exact = decision("api.example.test", "203.0.113.9", Some(443));
        assert!(exact.is_allowed());
        assert_eq!(exact.rule.as_deref(), Some("egress-host-allowlisted"));
        // Case and the root label's trailing dot are the same name.
        assert!(decision("API.Example.TEST.", "203.0.113.9", Some(443)).is_allowed());
        // A wildcard covers subdomains and nothing else.
        assert!(decision("cache.svc.test", "203.0.113.9", Some(443)).is_allowed());
        assert!(!decision("svc.test", "203.0.113.9", Some(443)).is_allowed());
        assert_eq!(
            decision("other.test", "203.0.113.9", Some(443))
                .rule
                .as_deref(),
            Some("egress-not-allowlisted")
        );
        // The spec starts a proxy for a host-only policy, or the live arm would
        // never be consulted.
        let spec = SandboxSpec::for_policy(
            &policy,
            "workspace-write",
            Principal::new("bash", "session", "preset"),
        );
        assert!(
            spec.egress().is_allowed(),
            "a hostname rule must start the proxy: {:?}",
            spec.egress()
        );
        assert!(
            spec.egress()
                .entries()
                .iter()
                .any(|entry| entry == "api.example.test"),
            "the rationale names the host rule: {:?}",
            spec.egress()
        );
    }

    /// A port list constrains every door, and a target whose port is unknown
    /// fails a non-empty list rather than riding through it.
    #[test]
    fn a_port_rule_refuses_every_other_port() {
        let dir = workspace();
        let policy =
            policy_with_egress(dir.path(), &["203.0.113.7"], &["api.example.test"], &[443]);
        let decide = |host: &str, ip: &str, port: Option<u16>| {
            let target = match port {
                Some(port) => Target::host_on(host, ip, port),
                None => Target::host(host, ip),
            };
            policy.probe(
                &PolicyInput::new("bash", Action::Egress, target)
                    .with_session("session")
                    .with_preset("preset"),
            )
        };
        assert!(decide("example.test", "203.0.113.7", Some(443)).is_allowed());
        let wrong_port = decide("example.test", "203.0.113.7", Some(80));
        assert!(!wrong_port.is_allowed());
        assert_eq!(wrong_port.rule.as_deref(), Some("egress-port-not-allowed"));
        // The port rule is checked before either door, so an allowlisted name
        // on a refused port is refused.
        let named = decide("api.example.test", "203.0.113.7", Some(80));
        assert_eq!(named.rule.as_deref(), Some("egress-port-not-allowed"));
        // A caller that does not state its port cannot satisfy a port list.
        let unknown = decide("example.test", "203.0.113.7", None);
        assert!(!unknown.is_allowed(), "an unknown port rode a port list");
    }

    /// The workspace grant is the policy's own answer, not a constant: the
    /// question is a write, and the rule that allows it is the baseline's
    /// in-workspace rule.
    #[test]
    fn the_workspace_grant_is_the_policys_answer() {
        let dir = workspace();
        let spec = spec(dir.path(), "workspace-write", &[]);
        let root = dir.path().canonicalize().expect("canonical root");
        assert_eq!(spec.mode(), SandboxMode::WorkspaceWrite);
        assert_eq!(spec.writable(), std::slice::from_ref(&root));
        let decision = spec
            .decisions()
            .iter()
            .find(|decision| decision.kind == GrantKind::WorkspaceWrite)
            .expect("the workspace was asked about");
        assert!(decision.allowed);
        assert_eq!(decision.rule.as_deref(), Some("write-inside-workspace"));
    }

    /// A read-only tier writes nothing, and still reads its workspace.
    #[test]
    fn a_read_only_permission_grants_no_write() {
        let dir = workspace();
        let spec = spec(dir.path(), "read-only", &[]);
        assert!(spec.writable().is_empty());
        let root = dir.path().canonicalize().expect("canonical root");
        assert!(
            spec.readable().contains(&root),
            "a read-only shell can still open its workspace: {:?}",
            spec.readable()
        );
        assert!(spec.is_confined());
        let decision = spec
            .decisions()
            .iter()
            .find(|decision| decision.kind == GrantKind::WorkspaceWrite)
            .expect("the question is still asked");
        assert!(
            !decision.allowed,
            "a read-only session refuses the write: {decision:?}"
        );
        assert_eq!(decision.rule.as_deref(), Some("session-read-only-write"));
    }

    /// Full access is no sandbox, not a permissive one.
    #[test]
    fn full_access_is_no_sandbox() {
        let dir = workspace();
        let spec = spec(dir.path(), "danger-full-access", &[]);
        assert!(!spec.is_confined());
        assert!(spec.writable().is_empty());
        assert!(spec.decisions().is_empty(), "nothing is asked of a release");
        assert_eq!(spec.terminal(), TerminalSandbox::Unconfined);
    }

    /// The .git and .bsh denies are the policy's refusals, recorded with the
    /// rule that produced them.
    #[test]
    fn the_forbidden_directories_come_from_the_policy() {
        let dir = workspace();
        let spec = spec(dir.path(), "workspace-write", &[]);
        let root = dir.path().canonicalize().expect("canonical root");
        for name in [".git", ".bsh"] {
            let path = root.join(name);
            assert!(
                spec.denied_writes().contains(&path),
                "{name} is not on the deny list: {:?}",
                spec.denied_writes()
            );
            let denial = spec
                .denies_write(&path.join("config"))
                .expect("a write inside it is refused");
            assert_eq!(denial.rule.as_deref(), Some("write-forbidden-directory"));
        }
        assert!(
            spec.denies_write(&root.join("src/main.rs")).is_none(),
            "an ordinary workspace path is not refused"
        );
    }

    /// The host temp directory is a candidate the policy refuses, so the
    /// sandbox's own scratch is the only temp a command gets.
    #[test]
    fn the_host_temp_write_is_denied() {
        let dir = workspace();
        let spec = spec(dir.path(), "workspace-write", &[]);
        let decision = spec
            .decisions()
            .iter()
            .find(|decision| decision.kind == GrantKind::HostTemp)
            .expect("the temp directory was asked about");
        assert!(!decision.allowed);
        assert_eq!(decision.rule.as_deref(), Some("write-outside-workspace"));
        assert!(
            !spec
                .writable()
                .iter()
                .any(|path| path == &std::env::temp_dir()),
            "the host temp directory is not writable: {:?}",
            spec.writable()
        );
    }

    /// A build cache the policy permits is the one place write+execute is
    /// granted; a directory that is not a cache is granted nothing extra.
    #[test]
    fn a_build_cache_is_writable_and_executable() {
        let dir = workspace();
        std::fs::create_dir_all(dir.path().join("target")).expect("the cache");
        std::fs::create_dir_all(dir.path().join("src")).expect("the source tree");
        let spec = spec(dir.path(), "workspace-write", &[]);
        let root = dir.path().canonicalize().expect("canonical root");
        assert_eq!(spec.writable_executable(), &[root.join("target")]);
        let decision = spec
            .decisions()
            .iter()
            .find(|decision| decision.kind == GrantKind::BuildCache)
            .expect("the cache was asked about");
        assert!(decision.allowed);
        assert_eq!(decision.rule.as_deref(), Some("write-inside-workspace"));
    }

    /// The egress set is the policy's allowlist, entry by entry.
    #[test]
    fn egress_is_the_policys_allowlist() {
        let dir = workspace();
        let spec = spec(
            dir.path(),
            "workspace-write",
            &["203.0.113.7", "198.51.100.0/24"],
        );
        assert_eq!(
            spec.egress(),
            &Egress::Allow(vec![
                "203.0.113.7".to_string(),
                "198.51.100.0/24".to_string()
            ])
        );
        let allowed = spec
            .decisions()
            .iter()
            .find(|decision| decision.kind == GrantKind::Egress && decision.allowed)
            .expect("an allowlisted entry");
        assert_eq!(allowed.rule.as_deref(), Some("egress-allowlisted"));

        let none = SandboxSpec::for_policy(
            &policy(dir.path(), "workspace-write", &[]),
            "workspace-write",
            Principal::new("bash", "session", "preset"),
        );
        assert_eq!(none.egress(), &Egress::DenyAll);
        assert!(!none.egress().is_allowed());
    }

    /// A compiled policy for one root whose workspace declared NO allowlist.
    fn unrestricted_policy(root: &Path) -> Arc<PolicySet> {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let data = PolicyData::new(root)
            .with_permission("workspace-write")
            .with_egress_unrestricted(true);
        let sources: Vec<PolicySource> = vec![
            baseline_source(),
            crate::policy::session_permission_source("workspace-write"),
        ];
        Arc::new(PolicySet::compile(sources, data))
    }

    /// No workspace allowlist at all means UNRESTRICTED egress: the derived
    /// spec is not DenyAll, and the policy allows any destination rather than
    /// calling the empty lists a deny. This is the fresh-workspace state.
    #[test]
    fn an_absent_allowlist_derives_unrestricted_egress() {
        let dir = workspace();
        let policy = unrestricted_policy(dir.path());
        let derived = SandboxSpec::for_policy(
            &policy,
            "workspace-write",
            Principal::new("bash", "session", "preset"),
        );
        assert_eq!(
            derived.egress(),
            &Egress::Unrestricted,
            "an absent file must not derive the empty-list deny"
        );
        assert!(derived.egress().is_unrestricted());
        assert!(!derived.egress().is_deny_all());
        assert!(derived.egress().is_allowed(), "the reach is open");
        assert!(derived.egress().entries().is_empty(), "no rule is named");

        // The policy itself agrees: a destination nothing named is allowed.
        let decision = policy.probe(
            &PolicyInput::new(
                "bash",
                Action::Egress,
                Target::host_on("example.test", "203.0.113.9", 8443),
            )
            .with_session("session")
            .with_preset("preset"),
        );
        assert!(decision.is_allowed(), "{decision:?}");
        assert_eq!(decision.rule.as_deref(), Some("egress-unrestricted"));

        // Full access is no sandbox at all, so nothing constrains its network:
        // the spec says unrestricted rather than claiming a deny it ignores.
        let released = spec(dir.path(), "danger-full-access", &[]);
        assert!(released.egress().is_unrestricted(), "a released turn");
    }

    /// A preset's declaration still narrows the unrestricted workspace: a list
    /// derives the allowlist, a declared empty list derives the kernel deny.
    #[test]
    fn a_preset_narrows_unrestricted_egress_in_the_derived_spec() {
        let dir = workspace();
        let with_preset = |preset: &[&str]| {
            let root = dir
                .path()
                .canonicalize()
                .unwrap_or_else(|_| dir.path().to_path_buf());
            let data = PolicyData::new(root)
                .with_permission("workspace-write")
                .with_egress_unrestricted(true)
                .with_preset("probe")
                .with_preset_egress(true, EgressRuleSet::parse(preset));
            Arc::new(PolicySet::compile(
                [
                    baseline_source(),
                    crate::policy::session_permission_source("workspace-write"),
                    crate::policy::preset_egress_source(),
                ],
                data,
            ))
        };
        let derive = |policy: &Arc<PolicySet>| {
            SandboxSpec::for_policy(
                policy,
                "workspace-write",
                Principal::new("bash", "session", "probe"),
            )
        };

        // A list: the proxy exists for only the preset's reach, not for the
        // open workspace, so a preset-only entry is not a widening either.
        let listed = derive(&with_preset(&["203.0.113.7"]));
        assert_eq!(
            listed.egress(),
            &Egress::Allow(vec!["203.0.113.7".to_string()]),
            "the preset's list is the reach on an open workspace"
        );

        // A declared empty list denies all: no proxy, the kernel deny.
        let denied = derive(&with_preset(&[]));
        assert_eq!(
            denied.egress(),
            &Egress::DenyAll,
            "a declared empty list denies on an open workspace"
        );
        assert!(!denied.egress().is_allowed());
    }

    /// A policy whose preset declared an `egress` field, compiled with the
    /// module that enforces it. `restricted` is true whenever the field was
    /// DECLARED, including an empty list.
    fn policy_with_preset_egress(
        root: &Path,
        addresses: &[&str],
        hosts: &[&str],
        ports: &[u16],
        preset: &[&str],
        restricted: bool,
    ) -> Arc<PolicySet> {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let data = PolicyData::new(root)
            .with_permission("workspace-write")
            .with_egress_allowlist(addresses.iter().map(|entry| entry.to_string()))
            .with_egress_hosts(hosts.iter().map(|entry| entry.to_string()))
            .with_egress_ports(ports.iter().copied())
            .with_preset("scoped")
            .with_preset_egress(restricted, EgressRuleSet::parse(preset));
        let sources: Vec<PolicySource> = vec![
            baseline_source(),
            crate::policy::session_permission_source("workspace-write"),
            crate::policy::preset_egress_source(),
        ];
        Arc::new(PolicySet::compile(sources, data))
    }

    /// A preset with a DECLARED EMPTY egress list denies all network: the
    /// derived proxy set is empty, which is what tells the backend to start no
    /// proxy at all and let the kernel deny.
    #[test]
    fn a_preset_that_denies_all_derives_no_proxy_and_refuses_every_workspace_entry() {
        let dir = workspace();
        let policy = policy_with_preset_egress(
            dir.path(),
            &["203.0.113.7", "198.51.100.0/24"],
            &["api.example.test"],
            &[],
            &[],
            true,
        );
        let spec = SandboxSpec::for_policy(
            &policy,
            "workspace-write",
            Principal::new("bash", "session", "scoped"),
        );
        assert_eq!(
            spec.egress(),
            &Egress::DenyAll,
            "a deny-all preset must leave the set empty, so no proxy runs"
        );
        assert!(!spec.egress().is_allowed());
        // Every workspace entry was still ASKED, and every one was refused by
        // the preset's own rule rather than silently dropped.
        let asked: Vec<&GrantDecision> = spec
            .decisions()
            .iter()
            .filter(|decision| decision.kind == GrantKind::Egress)
            .collect();
        assert_eq!(asked.len(), 3, "every workspace entry is a candidate");
        for decision in asked {
            assert!(!decision.allowed, "{}", decision.describe());
            assert_eq!(
                decision.rule.as_deref(),
                Some("preset-egress-not-allowed"),
                "the preset rule refused it, not the workspace list"
            );
        }
    }

    /// A preset that intersects keeps only the entries BOTH sides allow, and the
    /// derived set is non-empty exactly because one entry survived.
    #[test]
    fn a_preset_that_intersects_keeps_only_what_the_workspace_also_allows() {
        let dir = workspace();
        // The workspace permits A and B; the preset permits A only.
        let policy = policy_with_preset_egress(
            dir.path(),
            &["203.0.113.7", "198.51.100.8"],
            &[],
            &[],
            &["203.0.113.7"],
            true,
        );
        let spec = SandboxSpec::for_policy(
            &policy,
            "workspace-write",
            Principal::new("bash", "session", "scoped"),
        );
        assert_eq!(
            spec.egress(),
            &Egress::Allow(vec!["203.0.113.7".to_string()]),
            "only the intersection survives"
        );
        // The removed entry names the preset rule; the kept one does not.
        let removed = spec
            .decisions()
            .iter()
            .find(|decision| {
                decision.kind == GrantKind::Egress && decision.subject == "198.51.100.8"
            })
            .expect("the preset-only-removed entry was asked about");
        assert!(!removed.allowed);
        assert_eq!(removed.rule.as_deref(), Some("preset-egress-not-allowed"));
    }

    /// A preset that declares NO egress field inherits the workspace list, and
    /// the derived set is exactly that list.
    #[test]
    fn a_preset_with_no_egress_field_inherits_the_workspace_list() {
        let dir = workspace();
        let spec = SandboxSpec::for_policy(
            &policy(
                dir.path(),
                "workspace-write",
                &["203.0.113.7", "198.51.100.8"],
            ),
            "workspace-write",
            Principal::new("bash", "session", "scoped"),
        );
        assert_eq!(
            spec.egress(),
            &Egress::Allow(vec!["203.0.113.7".to_string(), "198.51.100.8".to_string()]),
            "an absent preset field inherits the whole workspace list"
        );
    }

    /// A preset that names a HOST the workspace also names keeps that host as a
    /// candidate, and the host passage survives the intersection; a preset-only
    /// host is refused by the baseline, so the union can never widen the reach.
    #[test]
    fn a_preset_host_rule_is_probed_and_a_preset_only_host_is_refused() {
        let dir = workspace();
        // The workspace names one host; the preset names that host and another.
        let policy = policy_with_preset_egress(
            dir.path(),
            &[],
            &["api.example.test"],
            &[],
            &["api.example.test", "evil.example.test"],
            true,
        );
        let spec = SandboxSpec::for_policy(
            &policy,
            "workspace-write",
            Principal::new("bash", "session", "scoped"),
        );
        assert_eq!(
            spec.egress(),
            &Egress::Allow(vec!["api.example.test".to_string()]),
            "the shared host survives and the preset-only host does not"
        );
        let refused = spec
            .decisions()
            .iter()
            .find(|decision| {
                decision.kind == GrantKind::Egress && decision.subject == "evil.example.test"
            })
            .expect("the preset-only host was still asked about");
        assert!(
            !refused.allowed,
            "a preset cannot widen: {}",
            refused.describe()
        );
    }

    /// The PORT dimension narrows through the derived set: the port list is one
    /// constraint, and a probe uses it, so an entry the preset allows at a
    /// different port is refused with the port rule named.
    #[test]
    fn a_preset_port_list_is_a_constraint_on_the_derived_set() {
        let dir = workspace();
        let policy =
            policy_with_preset_egress(dir.path(), &["203.0.113.7"], &[], &[], &["443"], true);
        let narrow_ports = policy.data().preset_egress_ports.clone();
        assert_eq!(
            narrow_ports,
            vec![443],
            "the preset port list is classified"
        );
        // Port 443 on the workspace address is allowed by BOTH tiers.
        let allowed = policy.check(
            &PolicyInput::new(
                "mcp",
                Action::Egress,
                Target::host_on("h", "203.0.113.7", 443),
            )
            .with_preset("scoped"),
        );
        assert!(allowed.is_allowed(), "{allowed:?}");
        // Port 80 names the PRESET'S rule, not the workspace's.
        let refused = policy.check(
            &PolicyInput::new(
                "mcp",
                Action::Egress,
                Target::host_on("h", "203.0.113.7", 80),
            )
            .with_preset("scoped"),
        );
        assert!(refused.is_denied(), "{refused:?}");
        assert_eq!(
            refused.rule.as_deref(),
            Some("preset-egress-port-not-allowed")
        );
        assert!(
            refused.reason.as_deref().unwrap_or("").contains("scoped"),
            "the reason names the preset that decided: {refused:?}"
        );
    }

    /// The terminal plan is a per-platform TABLE: only the backend whose
    /// profile can grant the pane's device claims the shell, and every other
    /// platform states why it does not.
    #[test]
    fn the_terminal_plan_is_a_per_platform_table() {
        let dir = workspace();
        let confined = spec(dir.path(), "workspace-write", &[]);
        assert_eq!(
            confined.terminal_for(TerminalPlatform::MacOs),
            TerminalSandbox::Sandboxed
        );
        // heel is required, so Linux always has its Landlock profile to apply:
        // both unix backends host the pane's tty by path.
        assert_eq!(
            confined.terminal_for(TerminalPlatform::Linux),
            TerminalSandbox::Sandboxed
        );
        for platform in [TerminalPlatform::Windows, TerminalPlatform::Other] {
            match confined.terminal_for(platform) {
                TerminalSandbox::PtyNotHostable { reason } => assert!(
                    !reason.is_empty(),
                    "{} must say why it cannot host the pane's pty",
                    platform.as_str()
                ),
                other => panic!(
                    "{} claims {other:?} but cannot join a caller-owned pty",
                    platform.as_str()
                ),
            }
        }
        // A released turn has nothing to apply on any platform.
        for platform in [
            TerminalPlatform::MacOs,
            TerminalPlatform::Linux,
            TerminalPlatform::Windows,
            TerminalPlatform::Other,
        ] {
            assert_eq!(
                spec(dir.path(), "danger-full-access", &[]).terminal_for(platform),
                TerminalSandbox::Unconfined
            );
        }
    }

    /// The terminal plan is the backend's measured answer: macOS and Linux can
    /// host the pane's tty by path and confine the shell; a backend that cannot
    /// says why.
    #[test]
    fn the_terminal_plan_matches_this_backend() {
        let dir = workspace();
        let confined = spec(dir.path(), "workspace-write", &[]);
        let answer = confined.terminal();
        // heel is required and can grant the pane's device on both unix
        // backends; Windows cannot join a ConPTY.
        let expect_sandboxed = cfg!(target_os = "macos") || cfg!(target_os = "linux");
        if expect_sandboxed {
            assert_eq!(answer, TerminalSandbox::Sandboxed);
            assert!(answer.is_sandboxed());
            assert!(answer.reason().is_none());
        } else {
            assert!(matches!(answer, TerminalSandbox::PtyNotHostable { .. }));
            assert!(answer.reason().is_some(), "the refusal says why");
        }
        // Read only is confined too, and answers the same way.
        assert_eq!(
            spec(dir.path(), "read-only", &[]).terminal().is_sandboxed(),
            expect_sandboxed
        );
        // Full access has no confinement to apply.
        assert_eq!(
            spec(dir.path(), "danger-full-access", &[]).terminal(),
            TerminalSandbox::Unconfined
        );
    }

    /// A spec built from a root alone still describes the default grants, and
    /// an unknown permission string never selects the unconfined build.
    #[test]
    fn the_policy_free_spec_and_the_mode_parser_agree_with_the_default() {
        let dir = workspace();
        std::fs::create_dir_all(dir.path().join("target")).expect("the cache");
        let spec = SandboxSpec::workspace_write(dir.path());
        let root = dir.path().canonicalize().expect("canonical root");
        assert_eq!(spec.writable(), std::slice::from_ref(&root));
        assert_eq!(spec.writable_executable(), &[root.join("target")]);
        assert_eq!(
            spec.denied_writes(),
            &[root.join(".git"), root.join(".bsh")]
        );
        assert_eq!(spec.mode(), SandboxMode::WorkspaceWrite);

        assert_eq!(SandboxMode::from_permission(""), SandboxMode::ReadOnly);
        assert_eq!(
            SandboxMode::from_permission("workspace-writ"),
            SandboxMode::ReadOnly
        );
        assert_eq!(
            SandboxMode::from_permission("danger-full-access"),
            SandboxMode::FullAccess
        );
    }

    /// The fallback build still describes the same grants: the spec is the
    /// contract, and which backend enforces it is a feature choice.
    #[test]
    fn the_spec_describes_grants_with_or_without_the_feature() {
        let dir = workspace();
        let spec = spec(dir.path(), "workspace-write", &[]);
        assert!(
            !spec.writable().is_empty(),
            "a workspace-write spec always names its writable root"
        );
        let rendered: Vec<String> = spec.rationale();
        assert!(
            rendered.iter().any(|line| line.contains("workspace-write")),
            "the rationale names the workspace question: {rendered:?}"
        );
    }
}
