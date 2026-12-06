//! The launch policy in front of an external ACP Agent.
//!
//! The ACP Client starts the Agent as a child process and drives it over that
//! process's pipes, so the child is the Client's to start and the Client's to
//! justify. The protocol is explicit that a session's `cwd` names a working
//! directory and not a boundary (`docs/rfc/acp-shared-runtime.md` §9.3), so
//! nothing here claims the child is confined - the sandbox that would have to
//! prove it is RFC ACP-02, a P0 gate that is still open. What this module
//! enforces is the part that IS enforceable before one byte reaches a pipe:
//!
//! - **No shell.** The program is an absolute path to an executable and every
//!   argument is its own element of the child's argv. Nothing is ever handed to
//!   `sh -c`, so no argument can be re-split, globbed or substituted, and a
//!   value that looks like `$(...)` stays a literal word.
//! - **An owned environment.** The child gets the documented platform baseline
//!   ([`hostkit::env::EnvMap::baseline`]) plus the variables the user declared,
//!   and nothing else. The vault, provider keys and unrelated workspace
//!   credentials are not filtered out of the environment - they are never
//!   copied into it, which is the difference between a policy and a blocklist.
//! - **One approval per exact launch.** [`PreparedLaunch::digest`] binds the
//!   program's path *and its bytes*, the arguments, the environment variable
//!   NAMES and the working directory. Approving one command therefore cannot
//!   approve a changed executable, one more argument or one more variable: the
//!   approval simply stops matching (RFC §9.3, §14.3). Binding the bytes is
//!   what keeps a path from standing in for its contents: an approval for
//!   `/path/agent` is not an approval for whatever is written there tomorrow,
//!   so a replaced binary is a new decision rather than a reuse of the old one.
//!   The window that stays open is between the hash and the `execve` - closing
//!   it needs the sandbox of RFC ACP-02, not a stricter digest.
//!
//! Values are deliberately not in the digest: a secret that changes must not
//! invalidate an approval, and an approval the user reads must never have to
//! show a value. What the user approves is the shape of the command and the
//! identity of the program it runs.
//!
//! Not here, on purpose: the sandbox (ACP-02), the approval UI (ACP-14) and the
//! delegation wiring (ACP-12/13). [`PreparedLaunch`] is the value they hand each
//! other, and [`PreparedLaunch::command`] is the only place a child process for
//! an external Agent is built.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;

use hostkit::env::EnvMap;

use crate::runtime::ids::ActionDigest;

/// The most arguments one launch may declare.
///
/// A bound exists for the same reason the frame bound does: the value comes
/// from a file a user or a package can write, so it must not be able to hand
/// the operating system an argv of unbounded size.
pub(crate) const MAX_ARGS: usize = 64;

/// The longest single argument, in bytes.
pub(crate) const MAX_ARG_BYTES: usize = 4096;

/// The most environment variables one launch may declare.
pub(crate) const MAX_ENV: usize = 32;

/// One external Agent, exactly as the user declared it.
///
/// This is a declaration, not a running thing: [`PreparedLaunch::inspect`]
/// validates it and nothing is started until a caller also holds the approval.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AgentSpec {
    /// How the Agent is named in a report and in the digest.
    pub(crate) name: String,
    /// Absolute path to the executable.
    pub(crate) program: PathBuf,
    /// Arguments, each its own argv element.
    pub(crate) args: Vec<String>,
    /// Variables to set in the child, by name.
    ///
    /// These are ADDED to the baseline; nothing else is inherited.
    pub(crate) env: BTreeMap<String, String>,
    /// The child's working directory; absent uses [`PreparedLaunch`]'s default.
    pub(crate) cwd: Option<PathBuf>,
}

/// Why a launch cannot be prepared, or cannot be approved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LaunchRefusal {
    /// No name was declared.
    NameEmpty,
    /// No executable was named.
    ProgramEmpty,
    /// The executable is a bare name or a relative path.
    ProgramRelative,
    /// Nothing exists at the executable's path.
    ProgramMissing,
    /// The path exists but is not a regular file.
    ProgramNotAFile,
    /// The file is not executable (its mode, or its extension on Windows).
    ProgramNotExecutable,
    /// The executable cannot be read, so its bytes cannot be bound.
    ProgramUnreadable,
    /// More arguments than [`MAX_ARGS`].
    TooManyArgs,
    /// One argument is longer than [`MAX_ARG_BYTES`].
    ArgumentTooLong,
    /// One argument carries a NUL byte.
    ArgumentHasNul,
    /// More variables than [`MAX_ENV`].
    TooManyEnv,
    /// A variable's name is empty.
    EnvNameEmpty,
    /// A variable's name carries `=`, which would split into two variables.
    EnvNameHasEquals,
    /// A variable's value carries a NUL byte, which no process can receive.
    EnvValueHasNul,
    /// No working directory was named.
    CwdEmpty,
    /// Nothing exists at the working directory's path.
    CwdMissing,
    /// The working directory is not a directory.
    CwdNotDirectory,
    /// The approval names a different command than the one this spec describes.
    ApprovalMismatch,
}

impl LaunchRefusal {
    /// The sentence a CLI or a pane shows for this refusal.
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::NameEmpty => "the agent's name is empty",
            Self::ProgramEmpty => "no executable was named",
            Self::ProgramRelative => {
                "the executable must be an absolute path: a bare name would be resolved by rules this launch does not control"
            }
            Self::ProgramMissing => "nothing exists at the executable's path",
            Self::ProgramNotAFile => "the executable's path is not a regular file",
            Self::ProgramNotExecutable => "the executable's path is not executable",
            Self::ProgramUnreadable => {
                "the executable cannot be read, so what it would run cannot be bound to an approval"
            }
            Self::TooManyArgs => "too many arguments",
            Self::ArgumentTooLong => "one argument is too long",
            Self::ArgumentHasNul => "an argument carries a NUL byte, which no process can receive",
            Self::TooManyEnv => "too many environment variables",
            Self::EnvNameEmpty => "an environment variable's name is empty",
            Self::EnvNameHasEquals => {
                "an environment variable's name carries '=', which would set two variables"
            }
            Self::EnvValueHasNul => {
                "an environment variable's value carries a NUL byte, which no process can receive"
            }
            Self::CwdEmpty => "no working directory was named",
            Self::CwdMissing => "nothing exists at the working directory's path",
            Self::CwdNotDirectory => "the working directory is not a directory",
            Self::ApprovalMismatch => "the approval names a different command than this one",
        }
    }
}

impl std::fmt::Display for LaunchRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}

/// A launch that passed the policy: what to run, where, and the digest an
/// approval has to name.
///
/// Constructing one runs every check this module owns, so a caller that holds a
/// `PreparedLaunch` knows the executable exists, is executable, has no shell in
/// the path and an argv that can be passed as-is. What it does not know - and
/// must not assume - is that the child will stay inside the workspace.
#[derive(Clone, Debug)]
pub(crate) struct PreparedLaunch {
    /// The declaration, unchanged.
    spec: AgentSpec,
    /// The working directory, resolved against the caller's default.
    cwd: PathBuf,
    /// The binding an approval names.
    digest: ActionDigest,
}

/// What the digest binds: the command's shape and the program's identity, never
/// a variable's value.
#[derive(Serialize)]
struct DigestInput<'a> {
    name: &'a str,
    program: String,
    /// SHA-256 of the executable's bytes, so the path cannot stand in for what
    /// actually runs.
    program_bytes: String,
    args: &'a [String],
    env_names: Vec<&'a str>,
    cwd: String,
}

impl PreparedLaunch {
    /// Validate `spec` and compute its digest, starting nothing.
    ///
    /// `default_cwd` is used when the spec names no working directory, so a
    /// caller that wants "the workspace this was configured in" passes it here
    /// and the digest still covers the directory the child will actually get.
    pub(crate) fn inspect(spec: AgentSpec, default_cwd: &Path) -> Result<Self, LaunchRefusal> {
        Self::validate(&spec)?;
        // A declared relative directory is resolved against the caller's
        // default, so the digest covers the directory the child will actually
        // get rather than the spelling that happened to name it.
        let cwd = match spec.cwd.clone() {
            Some(cwd) if cwd.is_absolute() => cwd,
            Some(cwd) => default_cwd.join(cwd),
            None => default_cwd.to_path_buf(),
        };
        let cwd = normalized(&cwd);
        if cwd.as_os_str().is_empty() {
            return Err(LaunchRefusal::CwdEmpty);
        }
        let Ok(metadata) = std::fs::metadata(&cwd) else {
            return Err(LaunchRefusal::CwdMissing);
        };
        if !metadata.is_dir() {
            return Err(LaunchRefusal::CwdNotDirectory);
        }
        let digest = ActionDigest::of(&DigestInput {
            name: &spec.name,
            program: spec.program.to_string_lossy().into_owned(),
            // The bytes are read after the checks and before the digest: what
            // the user approves is this program, not this path.
            program_bytes: content_digest(&spec.program).ok_or(LaunchRefusal::ProgramUnreadable)?,
            args: &spec.args,
            env_names: spec.env.keys().map(String::as_str).collect(),
            cwd: cwd.to_string_lossy().into_owned(),
        });
        Ok(Self { spec, cwd, digest })
    }

    /// Everything that can be checked about the declaration alone.
    fn validate(spec: &AgentSpec) -> Result<(), LaunchRefusal> {
        if spec.name.trim().is_empty() {
            return Err(LaunchRefusal::NameEmpty);
        }
        if spec.program.as_os_str().is_empty() {
            return Err(LaunchRefusal::ProgramEmpty);
        }
        // A bare name is resolved against PATH, and PATH resolution is a
        // search order, not an identity: the file a name picks today may be
        // another file tomorrow. The approval binds a path, so a path is what
        // is accepted.
        if !spec.program.is_absolute() {
            return Err(LaunchRefusal::ProgramRelative);
        }
        let Ok(metadata) = std::fs::metadata(&spec.program) else {
            return Err(LaunchRefusal::ProgramMissing);
        };
        if !metadata.is_file() {
            return Err(LaunchRefusal::ProgramNotAFile);
        }
        if !is_executable(&spec.program, &metadata) {
            return Err(LaunchRefusal::ProgramNotExecutable);
        }
        if spec.args.len() > MAX_ARGS {
            return Err(LaunchRefusal::TooManyArgs);
        }
        for arg in &spec.args {
            if arg.len() > MAX_ARG_BYTES {
                return Err(LaunchRefusal::ArgumentTooLong);
            }
            if arg.as_bytes().contains(&0) {
                return Err(LaunchRefusal::ArgumentHasNul);
            }
        }
        if spec.env.len() > MAX_ENV {
            return Err(LaunchRefusal::TooManyEnv);
        }
        for (name, value) in &spec.env {
            if name.is_empty() {
                return Err(LaunchRefusal::EnvNameEmpty);
            }
            if name.contains('=') || name.as_bytes().contains(&0) {
                return Err(LaunchRefusal::EnvNameHasEquals);
            }
            if value.as_bytes().contains(&0) {
                return Err(LaunchRefusal::EnvValueHasNul);
            }
        }
        Ok(())
    }

    /// Bind this launch to the digest a user approved.
    ///
    /// An approval for a different command is refused rather than applied: that
    /// is what makes a changed executable path, a rewritten executable or an
    /// added argument a NEW decision instead of a reuse of the old one.
    pub(crate) fn approve(self, approved: &str) -> Result<Self, LaunchRefusal> {
        if approved.trim() == self.digest.as_str() {
            Ok(self)
        } else {
            Err(LaunchRefusal::ApprovalMismatch)
        }
    }

    /// The digest an approval has to name.
    pub(crate) fn digest(&self) -> &str {
        self.digest.as_str()
    }

    /// The Agent's name, for a report.
    pub(crate) fn name(&self) -> &str {
        &self.spec.name
    }

    /// The program that will run.
    pub(crate) fn program(&self) -> &Path {
        &self.spec.program
    }

    /// The working directory the child gets.
    pub(crate) fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The child's whole environment: the baseline plus what was declared.
    ///
    /// Exposed so `bsh acp connect` can show a user the NAMES that will reach
    /// the child before they approve it, and so a test can read exactly what it
    /// inherits without building a command to find out.
    pub(crate) fn environment(&self) -> Vec<(String, String)> {
        self.env_map()
            .iter()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect()
    }

    /// The baseline with the declared variables laid over it.
    fn env_map(&self) -> EnvMap {
        let mut env = EnvMap::baseline();
        for (name, value) in &self.spec.env {
            env.set(name.clone(), value.clone());
        }
        env
    }

    /// The command that starts the child.
    ///
    /// The only construction site of an external Agent's process, and the
    /// reason there is no shell anywhere in this path: the program is the
    /// program, and each argument is passed as itself.
    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(&self.spec.program);
        command.args(&self.spec.args);
        command.current_dir(&self.cwd);
        // Clear first, then set: the child's environment is the baseline this
        // module chose, not this process's environment with holes punched in
        // it. A variable BSH holds and did not declare cannot survive.
        command.env_clear();
        self.env_map().apply(&mut command);
        // All three pipes, separately: stdout is protocol frames, stderr is
        // diagnostics, and stdin is the only thing the child reads a request
        // from (RFC §10.2).
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

/// Removes the `.` and `..` components a caller may have spelled into a
/// directory, without asking the filesystem.
///
/// Lexical on purpose: `canonicalize` would fail on a directory this process
/// cannot stat through and would rewrite a symlinked workspace into its
/// target, both of which would change the digest that approval is bound to.
fn normalized(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// SHA-256 of one file's bytes, read in chunks so a large executable is not
/// held in memory.
///
/// `None` when the file cannot be opened or read: an executable whose contents
/// cannot be read cannot be bound to an approval, so the caller refuses it
/// rather than approving a name it could not look behind.
fn content_digest(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    use std::io::Read;

    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(_) => return None,
        }
    }
    let digest = hasher.finalize();
    let mut text = String::with_capacity(64);
    for byte in digest {
        let _ = write!(text, "{byte:02x}");
    }
    Some(text)
}

/// Whether the kernel would let this user start the file.
///
/// The question is not "does the mode carry an execute bit": a file another
/// user made group-executable passes that test and still fails at `spawn`, so
/// the reader approves a command that then cannot run. `access(2)` with `X_OK`
/// asks the question the kernel asks at `execve` - the owner, group and other
/// bits against this process's real ids - and answers it before the approval.
#[cfg(unix)]
fn is_executable(path: &Path, _metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: the path is a valid NUL-terminated C string that outlives the
    // call, and `access` only reads its argument.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

/// Whether the file may be started by this user.
///
/// Windows decides by extension, not by mode bits, and the extensions a shell
/// would interpret (`.cmd`, `.bat`) are refused: this path never goes through
/// one, so a batch file could not run anyway.
#[cfg(windows)]
fn is_executable(path: &Path, _metadata: &std::fs::Metadata) -> bool {
    matches!(
        path.extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("exe") | Some("com")
    )
}

#[cfg(test)]
mod tests;
