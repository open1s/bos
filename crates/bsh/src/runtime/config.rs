//! Host configuration: where durable state lives and how the executor is built.
//!
//! Paths come from the command line and the environment; everything else
//! comes from `host.toml` beside the journal, so a Host is reproducible from
//! its data directory.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::runtime::executor::ReactSettings;

/// Default number of committed events retained for cursor replay.
pub const DEFAULT_REPLAY_WINDOW: u64 = 4096;

/// Default per-subscription live buffer.
pub const DEFAULT_SUBSCRIPTION_BUFFER: usize = 256;

/// Default maximum size of one IPC frame.
pub const DEFAULT_MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Default number of simultaneous client connections.
pub const DEFAULT_MAX_CONNECTIONS: usize = 64;

/// Default request budget per connection, per second.
pub const DEFAULT_REQUESTS_PER_SECOND: u32 = 200;

/// Default graceful-shutdown in-flight budget.
pub const DEFAULT_SHUTDOWN_GRACE_SECS: u64 = 5;

/// Everything a [`super::host::RuntimeHost`] needs to start.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Directory holding the journal, audit log, lock and endpoint record.
    pub data_dir: PathBuf,
    /// Directory the agent works in. Its canonical path derives the
    /// `WorkspaceId`, so the identity is stable across restarts.
    pub workspace_root: PathBuf,
    /// Directory holding one memory-mapped queue file per client connection.
    /// Defaults to `<data_dir>/ipc`.
    pub ipc_dir: PathBuf,
    /// Committed events retained for replay.
    pub replay_window: u64,
    /// Per-subscription live buffer.
    pub subscription_buffer: usize,
    /// Maximum accepted frame size in bytes.
    pub max_frame_bytes: usize,
    /// Maximum simultaneous connections.
    pub max_connections: usize,
    /// Per-connection request budget per second.
    pub requests_per_second: u32,
    /// How long a graceful shutdown lets in-flight turns finish.
    pub shutdown_grace: Duration,
    /// Use the deterministic echo executor instead of the model-backed one.
    pub echo: bool,
    /// Provider settings for the model-backed executor.
    pub provider: ReactSettings,
    /// Workspace id the sessions this Host writes are tagged with.
    ///
    /// The desktop's registry minted it. `None` derives one from the workspace
    /// root, which is right for a scratch data directory (a test, a smoke run)
    /// and wrong for a real one: a session tagged with a derived id is invisible
    /// to the window's workspace filter.
    pub session_workspace: Option<String>,
    /// Display name recorded on a bin entry for this workspace.
    pub session_workspace_name: String,
    /// The desktop's recycle bin, when the Host should share it.
    ///
    /// `None` parks under `<data_dir>/trash`, which keeps a scratch run out of
    /// the reader's real bin.
    pub session_trash_dir: Option<PathBuf>,
    /// Credentials that must never be written into a session document.
    pub session_secrets: Vec<String>,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        let data_dir = PathBuf::from(".bos/bsh-runtime");
        Self {
            ipc_dir: data_dir.join("ipc"),
            data_dir,
            workspace_root: PathBuf::from("."),
            replay_window: DEFAULT_REPLAY_WINDOW,
            subscription_buffer: DEFAULT_SUBSCRIPTION_BUFFER,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            requests_per_second: DEFAULT_REQUESTS_PER_SECOND,
            shutdown_grace: Duration::from_secs(DEFAULT_SHUTDOWN_GRACE_SECS),
            echo: false,
            provider: ReactSettings::default(),
            session_workspace: None,
            session_workspace_name: String::new(),
            session_trash_dir: None,
            session_secrets: Vec::new(),
        }
    }
}

/// The commented template `bsh config` writes to `<data_dir>/host.toml`.
///
/// Every field [`FileConfig`] parses appears with its built-in default, so the
/// file documents the whole surface and a written template changes nothing
/// until a value is filled in. A `[agent]` with no `model`/`base_url` is still
/// "no model configured", which is why the template names the two fields a
/// fresh machine has to fill in instead of shipping guesses.
pub const TEMPLATE: &str = "\
# BSH Runtime Host configuration.
#
# `bsh host` and `bsh tui` read this file from their data directory. Both model
# their agent on what bsh itself is configured with - `settings.toml`, the vault
# and the open workspace - so this file is the fallback for a machine whose
# app has no default model yet: filling in [agent] below is the shortest way to
# make `bsh tui` send a turn.
#
# The values are the built-in defaults. Edit and save; the next `bsh host` or
# `bsh tui` reads the file again. Delete it to go back to the defaults.

[agent]
# Wire form is `<provider>/<model>`, the same id the window stores; the prefix
# picks the vendor, so an OpenAI-compatible endpoint is `openai/<model>`.
model = \"\"
# The API root, not the full endpoint: no trailing `/chat/completions`.
base_url = \"\"
# Credential for `base_url`. A machine that keeps the key in bsh's vault needs
# nothing here; this is the plain-text fallback for a Host that has no vault.
api_key = \"\"
# Persona for the turns this Host runs. Empty keeps the agent's own default.
system_prompt = \"\"
# ReAct step cap; 0 means unbounded, the same as the window's agent.
max_steps = 0

[runtime]
# Committed events kept for cursor replay.
replay_window = 4096
# Per-subscription live buffer, in events.
subscription_buffer = 256
# Largest accepted IPC frame, in bytes.
max_frame_bytes = 1048576
# Simultaneous client connections.
max_connections = 64
# Per-connection request budget, per second.
requests_per_second = 200
# Grace a graceful shutdown gives in-flight turns, in seconds.
shutdown_grace_secs = 5
";

/// The on-disk `host.toml` surface.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileConfig {
    runtime: FileRuntime,
    agent: FileAgent,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileRuntime {
    replay_window: u64,
    subscription_buffer: usize,
    max_frame_bytes: usize,
    max_connections: usize,
    requests_per_second: u32,
    shutdown_grace_secs: u64,
}

impl Default for FileRuntime {
    fn default() -> Self {
        Self {
            replay_window: DEFAULT_REPLAY_WINDOW,
            subscription_buffer: DEFAULT_SUBSCRIPTION_BUFFER,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            requests_per_second: DEFAULT_REQUESTS_PER_SECOND,
            shutdown_grace_secs: DEFAULT_SHUTDOWN_GRACE_SECS,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct FileAgent {
    model: String,
    base_url: String,
    api_key: String,
    system_prompt: String,
    max_steps: usize,
}

impl RuntimeConfig {
    /// A configuration rooted at `data_dir` with the default file settings.
    #[must_use]
    pub fn with_data_dir(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        Self {
            ipc_dir: data_dir.join("ipc"),
            data_dir,
            ..Self::default()
        }
    }

    /// Move the durable state to `dir`, keeping the settings already loaded.
    ///
    /// A surface that serves one workspace keeps its state in that workspace's
    /// own directory while it still reads the `host.toml` of the shared one, so
    /// this runs after [`RuntimeConfig::load`]: the configuration stays what the
    /// data root describes, and only the journal, audit log, lock, endpoint
    /// record and connection directory move. The connection directory follows
    /// the move only when it was the default one, so a directory the reader
    /// named still wins.
    pub fn relocate(&mut self, dir: impl Into<PathBuf>) {
        let dir = dir.into();
        let default_ipc = self.data_dir.join("ipc");
        if self.ipc_dir == default_ipc {
            self.ipc_dir = dir.join("ipc");
        }
        self.data_dir = dir;
    }

    /// Load `<data_dir>/host.toml` when present and apply it.
    ///
    /// A missing file is not an error: a fresh Host starts with defaults and
    /// the echo executor is refused unless explicitly requested.
    pub fn load(mut self) -> Result<Self, String> {
        let path = self.data_dir.join("host.toml");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(self),
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let file: FileConfig =
            toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        self.replay_window = file.runtime.replay_window.max(1);
        self.subscription_buffer = file.runtime.subscription_buffer.max(1);
        self.max_frame_bytes = file.runtime.max_frame_bytes.max(1024);
        self.max_connections = file.runtime.max_connections.max(1);
        self.requests_per_second = file.runtime.requests_per_second.max(1);
        self.shutdown_grace = Duration::from_secs(file.runtime.shutdown_grace_secs);
        self.provider = ReactSettings {
            model: file.agent.model,
            base_url: file.agent.base_url,
            api_key: file.agent.api_key,
            system_prompt: file.agent.system_prompt,
            max_steps: file.agent.max_steps,
        };
        Ok(self)
    }

    /// Path of the durable event journal.
    #[must_use]
    pub fn journal_path(&self) -> PathBuf {
        self.data_dir.join("journal.jsonl")
    }

    /// Path of the security audit log.
    #[must_use]
    pub fn audit_path(&self) -> PathBuf {
        self.data_dir.join("audit.jsonl")
    }

    /// Path of the single-instance lock file.
    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        // `hostkit::coord::FileLock` appends `.lock`, so the identity path is
        // `host` and the file on disk is `host.lock`.
        self.data_dir.join("host")
    }

    /// Path of the discovery record clients read.
    #[must_use]
    pub fn endpoint_path(&self) -> PathBuf {
        self.data_dir.join("runtime.json")
    }

    /// Path of an existing `host.toml`, for diagnostics.
    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.data_dir.join("host.toml")
    }

    /// Write the commented [`TEMPLATE`] to [`RuntimeConfig::config_path`].
    ///
    /// The data directory is created, so this works on a machine that has never
    /// run the app. An existing file is refused unless `force`: it is the
    /// reader's configuration, and a second `bsh config` must not replace a
    /// working one with the template. Returns the path written.
    pub fn write_template(&self, force: bool) -> Result<PathBuf, String> {
        let path = self.config_path();
        if path.exists() && !force {
            return Err(format!(
                "{} already exists; edit it, or run `bsh config --force` to replace it with the template",
                path.display()
            ));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("{}: {error}", parent.display()))?;
        }
        std::fs::write(&path, TEMPLATE).map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(path)
    }

    /// Whether the connection directory is inside the data directory.
    ///
    /// The files there are the connection credentials: a queue the Host would
    /// pick up from another user's directory could be planted by that user.
    #[must_use]
    pub fn ipc_dir_is_private(&self) -> bool {
        self.ipc_dir.starts_with(&self.data_dir)
    }

    /// Normalize the workspace identity: the canonical directory path.
    #[must_use]
    pub fn canonical_workspace(&self) -> PathBuf {
        std::fs::canonicalize(&self.workspace_root).unwrap_or_else(|_| self.workspace_root.clone())
    }

    /// The data directory, for diagnostics.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory under the test's own name, emptied first.
    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bsh-config-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// The template is a valid document: it parses, and every value in it is
    /// the built-in default, so writing one changes nothing until it is edited.
    #[test]
    fn the_template_matches_the_defaults_it_documents() {
        let file: FileConfig = toml::from_str(TEMPLATE).expect("the template parses");
        let runtime = FileRuntime::default();
        assert_eq!(file.runtime.replay_window, runtime.replay_window);
        assert_eq!(
            file.runtime.subscription_buffer,
            runtime.subscription_buffer
        );
        assert_eq!(file.runtime.max_frame_bytes, runtime.max_frame_bytes);
        assert_eq!(file.runtime.max_connections, runtime.max_connections);
        assert_eq!(
            file.runtime.requests_per_second,
            runtime.requests_per_second
        );
        assert_eq!(
            file.runtime.shutdown_grace_secs,
            runtime.shutdown_grace_secs
        );
        // The two fields a fresh machine has to fill in are the two whose
        // absence produces "no model configured".
        assert!(file.agent.model.is_empty());
        assert!(file.agent.base_url.is_empty());
        assert!(!ReactSettings::default().is_configured());
    }

    /// `bsh config` writes beside the journal it configures, creates the data
    /// directory on a machine that has none, and never replaces a file the
    /// reader already has unless asked to.
    #[test]
    fn the_template_lands_in_the_data_directory_and_is_not_replaced_by_accident() {
        let data_dir = scratch("write").join("never").join("created");
        let config = RuntimeConfig::with_data_dir(&data_dir);
        let path = config
            .write_template(false)
            .expect("a fresh data directory takes the template");
        assert_eq!(path, config.config_path());
        assert_eq!(
            std::fs::read_to_string(&path).expect("the template was written"),
            TEMPLATE
        );

        // A second run refuses: the file there is the reader's now.
        let refused = config
            .write_template(false)
            .expect_err("an existing host.toml is not replaced");
        assert!(refused.contains("already exists"), "{refused}");
        std::fs::write(&path, "[agent]\nmodel = \"mine\"\n").expect("the reader edited the file");
        assert!(config.write_template(false).is_err());

        // `--force` is how a reader asks for the template back.
        config.write_template(true).expect("--force replaces it");
        assert_eq!(
            std::fs::read_to_string(&path).expect("the template was written"),
            TEMPLATE
        );
    }

    /// A written template loads without error and leaves the provider
    /// unconfigured, so the failure a reader sees is still the one that names
    /// the fields to fill in - not a parse error.
    #[test]
    fn a_written_template_loads_as_the_defaults() {
        let config = RuntimeConfig::with_data_dir(scratch("load"));
        config
            .write_template(false)
            .expect("the template is written");
        let loaded = config.load().expect("the template loads");
        let defaults = RuntimeConfig::default();
        assert_eq!(loaded.replay_window, defaults.replay_window);
        assert_eq!(loaded.max_connections, defaults.max_connections);
        assert_eq!(loaded.subscription_buffer, defaults.subscription_buffer);
        assert!(!loaded.provider.is_configured());
    }
}
