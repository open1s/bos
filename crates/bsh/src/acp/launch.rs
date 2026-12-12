//! The launch policy in front of an external ACP Agent.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;

use hostkit::env::EnvMap;

use crate::runtime::ids::ActionDigest;

/// The most arguments one launch may declare.
pub(crate) const MAX_ARGS: usize = 64;

/// The longest single argument, in bytes.
pub(crate) const MAX_ARG_BYTES: usize = 4096;

/// The most environment variables one launch may declare.
pub(crate) const MAX_ENV: usize = 32;

/// One external Agent, exactly as the user declared it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AgentSpec {
    /// How the Agent is named in a report and in the digest.
    pub(crate) name: String,
    /// Absolute path to the executable.
    pub(crate) program: PathBuf,
    /// Arguments, each its own argv element.
    pub(crate) args: Vec<String>,
    /// Variables to set in the child, by name.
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
    pub(crate) fn inspect(spec: AgentSpec, default_cwd: &Path) -> Result<Self, LaunchRefusal> {
        Self::validate(&spec)?;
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
    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(&self.spec.program);
        command.args(&self.spec.args);
        command.current_dir(&self.cwd);
        command.env_clear();
        self.env_map().apply(&mut command);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

/// Removes the `.` and `..` components a caller may have spelled into a
/// directory, without asking the filesystem.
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
