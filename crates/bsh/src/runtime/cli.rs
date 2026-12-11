//! Command-line surface of the runtime subcommands.
//!
//! `bsh host` is the detached authority: it owns execution until it is asked to
//! stop, whether or not any client is watching. `bsh tui` is a client, and it
//! starts a Host of its own only for a data directory that has none - see
//! [`crate::runtime::embed::Authority`]. Both share the argument vocabulary
//! (`--data-dir`, `--workspace`, `--echo`), so either process opens the same
//! durable state whichever one happened to start first.
//!
//! A Host these subcommands start is configured the way `bsh` itself is: the
//! model, endpoint, credential, persona and workspace come from `settings.toml`
//! and the vault, so a turn typed in the terminal is the same request a turn
//! typed in the window would send. `[agent]` in `host.toml` remains the fallback
//! for a Host that runs with no shell configuration at all; `bsh config` writes
//! that file as a commented template where these subcommands read it.

use std::path::{Path, PathBuf};

use crate::runtime::config::RuntimeConfig;
use crate::runtime::contract::ShutdownMode;
use crate::runtime::executor::ReactSettings;
use crate::runtime::host::RuntimeHost;
use crate::runtime::ids::SessionId;
use crate::runtime::server::IpcServer;
use crate::settings::Settings;
use crate::settings::workspace::WorkspaceSettings;

const HOST_USAGE: &str = "\
usage: bsh host [options]

Run the standalone BSH Runtime Host: it owns sessions, executions, approvals
and durable state, and serves them to clients over local IPC. It runs the model
bsh is configured with - `settings.toml`, the vault and the open workspace -
unless `[agent]` in `host.toml` is the only configuration it can read.

options:
  --data-dir <dir>   durable state directory (default <bsh data dir>/runtime)
  --workspace <dir>  directory the agent works in (default the workspace bsh
                     has open)
  --ipc-dir <dir>    connection directory (default <data-dir>/ipc)
  --echo             use the deterministic echo executor instead of a model
  --help             show this message
";

const TUI_USAGE: &str = "\
usage: bsh tui [options]

Run the terminal interface. When a Runtime Host already serves the data
directory - `bsh host`, or another `bsh tui` - the interface attaches to it and
leaves it running. Otherwise the Host runs built into the terminal process and
is drained on quit, so `bsh tui` needs no second command and no separate
process to be a complete runtime.

The interface shows sessions, runs turns and answers approvals on the Host the
bsh window is configured for: the same `settings.toml` and the same vault entry,
so a terminal turn and a window turn send one request. The workspace is the
folder `bsh tui` was started in - the project this terminal is open on - and
--workspace names another one.

A machine with no model configured refuses the first turn. `bsh config` writes
a commented `host.toml` template into the data directory this command reads, so
that file names the two fields to fill in; `--echo` answers turns without one.

options:
  --data-dir <dir>   durable state directory (default <bsh data dir>/runtime)
  --workspace <dir>  directory the agent works in when this process starts the
                     Host (default the workspace bsh has open)
  --echo             use the deterministic echo executor when this process
                     starts the Host, instead of the configured model
  --session <uuid>   open this session instead of the most recent one
  --help             show this message

keys:
  Enter              send the turn to the Host
  Ctrl-N / Ctrl-P    next / previous session
  Ctrl-T             create a session
  Ctrl-C             not bound to job cancellation; use /cancel [confirm]
  Ctrl-Y             approve the oldest pending approval
  Ctrl-R             global search; rejects an approval while one waits
  Up / Down          scroll the transcript
  Ctrl-Q             quit; a Host started by `bsh tui` keeps running, and a
                     Host owned by `bsh host` keeps running
";

const ACP_USAGE: &str = "\
usage: bsh acp [options]

Run the Agent Client Protocol agent: an editor (Zed, Neovim and anything else
that speaks ACP) starts `bsh acp` as a child process and drives it over
stdin/stdout with JSON-RPC frames. The agent answers by commanding the BSH
Runtime Host, so a turn started in the editor is an ordinary BSH session - the
same transcript, the same approval record and the same audit trail the window
and the terminal use.

stdout carries protocol frames and nothing else, one per line; the log is
written to <bsh data dir>/log.

A Host serves one folder, so this agent keeps its durable state in a data
directory of its own per workspace: two editors on two projects run side by
side, each behind a Host that serves its folder, and two editors on one project
still share one Host and one history. `bsh host` and `bsh tui` keep using
<bsh data dir>/runtime, so name that directory here to join the Host they run
instead of starting one for the folder.

options:
  --data-dir <dir>   durable state directory (default <bsh data dir>/runtime/
                     workspaces/<folder>-<digest>; naming one here means the
                     folder no longer chooses it)
  --workspace <dir>  directory the agent works in; a session whose cwd is
                     outside it is refused (default the directory this agent
                     was started in)
  --echo             answer with the deterministic echo executor instead of the
                     configured model
  --help             show this message

`bsh acp connect --program <path>` is the other role: it launches an external
Agent, negotiates the version and reports what it supports. Run it with --help
for its own options.
";

const CONFIG_USAGE: &str = "\
usage: bsh config [options]

Write commented templates for the two configuration files bsh reads, so a fresh
machine can be configured from a terminal without opening the window.

The first is `settings.toml` in the bsh home (~/.bos/bsh, or BSH_HOME). That is
the file the window's panes edit, and the one the window, `bsh tui` and
`bsh host` all resolve the model out of first.

The second is `host.toml` in the runtime data directory, beside the journal it
configures (<bsh home>/runtime). It holds the Host's `[runtime]` settings, and
its `[agent]` is the fallback for a machine whose `settings.toml` names no
model - which is what makes a terminal turn possible on a machine that has never
opened the window.

Both templates are all comments: every value they show is the built-in default,
so writing them changes nothing until a line is filled in. An existing file is
never replaced unless --force is given - the app maintains both.

options:
  --data-dir <dir>      write host.toml to another data directory
  --settings-dir <dir>  write settings.toml into another bsh home
  --force               replace existing files with the templates
  --print               print both templates instead of writing them
  --help                show this message
";

/// Parsed `bsh host` arguments.
struct HostOptions {
    data_dir: PathBuf,
    /// Directory `host.toml` is read from when it is not `data_dir`.
    ///
    /// A launch that serves one workspace keeps its durable state in that
    /// workspace's own directory, while the configuration the reader edits stays
    /// in the shared data root they put it in.
    config_dir: Option<PathBuf>,
    workspace: Option<PathBuf>,
    /// Directory connections are made in, when the reader named one.
    ipc_dir: Option<PathBuf>,
    echo: bool,
}

impl HostOptions {
    fn parse(args: &[String]) -> Result<Option<Self>, String> {
        let mut options = Self {
            data_dir: default_data_dir(),
            config_dir: None,
            workspace: None,
            ipc_dir: None,
            echo: false,
        };
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "--help" | "-h" => return Ok(None),
                "--echo" => options.echo = true,
                "--data-dir" | "--workspace" | "--ipc-dir" => {
                    let flag = args[index].clone();
                    let value = args
                        .get(index + 1)
                        .ok_or_else(|| format!("{flag} needs a value"))?;
                    index += 1;
                    let path = PathBuf::from(value);
                    match flag.as_str() {
                        "--data-dir" => options.data_dir = path,
                        "--workspace" => options.workspace = Some(path),
                        _ => options.ipc_dir = Some(path),
                    }
                }
                other => return Err(format!("unknown argument {other}")),
            }
            index += 1;
        }
        Ok(Some(options))
    }
}

/// Take back the browser engines a hard-killed Host left behind.
///
/// Chromium is a real child process, and quitting the Host by signal skips the
/// drop that stops it, so the next Host start is the first place a sweep can
/// run. A live window's engine still has its parent, and the sweep leaves it
/// alone; only a reparented one is reaped.
fn reclaim_leftover_engines() {
    crate::browser::reap_orphans();
}

/// Stop the engines this process launched before its exit code is returned.
///
/// The Host is a long-running process whose browser tool can launch engines, so
/// both runtime surfaces end the same way the window does: a sweep by this pid's
/// markers, which cannot reach a second instance's browsers.
fn stop_launched_engines() {
    crate::browser::stop_engines_at_exit();
}

/// Run `bsh host` and return its exit code.
pub(crate) fn host_main(args: &[String]) -> i32 {
    let options = match HostOptions::parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{HOST_USAGE}");
            return 0;
        }
        Err(message) => {
            crate::runtime::report(message);
            eprintln!("{HOST_USAGE}");
            return 2;
        }
    };
    reclaim_leftover_engines();
    let config = match build_config(options) {
        Ok(config) => config,
        Err(message) => {
            crate::runtime::report(message);
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            crate::runtime::report(format!("cannot start the async runtime: {error}"));
            return 1;
        }
    };
    let code = match runtime.block_on(serve(config)) {
        Ok(()) => 0,
        Err(message) => {
            crate::runtime::report(message);
            1
        }
    };
    // A serving Host can have launched browser engines for its tools; none may
    // outlive the process that opened them.
    stop_launched_engines();
    code
}

fn build_config(options: HostOptions) -> Result<RuntimeConfig, String> {
    let config_dir = options
        .config_dir
        .clone()
        .unwrap_or_else(|| options.data_dir.clone());
    let mut config = RuntimeConfig::with_data_dir(config_dir).load()?;
    if config.data_dir != options.data_dir {
        config.relocate(options.data_dir);
    }
    let settings = shell_settings(options.workspace.as_deref());
    apply_shell_settings(&mut config, &settings);
    // An explicit flag is the reader's own instruction, so it wins over both
    // documents: the shell's settings describe the default, not a ceiling.
    if let Some(workspace) = options.workspace {
        config.workspace_root = workspace;
    }
    // The final root, not the one the settings were read for: a `--workspace`
    // names the folder the sessions belong to.
    resolve_session_workspace(&mut config, &settings);
    if let Some(ipc_dir) = options.ipc_dir {
        config.ipc_dir = ipc_dir;
    }
    config.echo = options.echo;
    Ok(config)
}

/// Tag the Host's sessions with the workspace the final root names.
///
/// A launch reads the registry, never writes it. The folder a shell happens to
/// be started in - a build directory, a scratch checkout, whatever `cd` was
/// left at - is a fact about the launch, not something the reader asked to keep
/// in their workspace list, so the terminal (and the Host a subcommand starts)
/// must not add a row for it. Every row a launch added that way is a workspace
/// the window lists with a chat of its own under it, which is exactly the pile
/// of temp workspaces and sessions a reader gets for starting a terminal.
///
/// A folder the window already registered keeps the id (and name) it gave it,
/// so a chat made here is the window's chat under the window's row. A folder
/// the registry does not know is served under the Host's derived identity
/// instead: its chats stay in that folder's own store and out of the reader's
/// list, the same as a scratch Host. Registering a folder is the window's
/// gesture - opening it - and stays the reader's decision.
fn resolve_session_workspace(config: &mut RuntimeConfig, settings: &Settings) {
    let root = config.canonical_workspace();
    let root_text = root.display().to_string();
    if let Some(workspace) = settings.global.workspaces.iter().find(|workspace| {
        std::fs::canonicalize(&workspace.root).is_ok_and(|registered| registered == root)
    }) {
        config.session_workspace = Some(workspace.id.clone());
        config.session_workspace_name = workspace.name.clone();
        return;
    }
    // No row is minted here, so there is no id to tag the run with: the Host
    // derives one from the root, and the chats it writes are that folder's
    // alone.
    config.session_workspace = None;
    config.session_workspace_name = root
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or(root_text);
}

/// Open the Host, serve until a stop signal, then drain it.
async fn serve(config: RuntimeConfig) -> Result<(), String> {
    let host = RuntimeHost::open(config.clone())
        .await
        .map_err(|error| error.to_string())?;
    // The model id is printed with the executor: the one thing a reader has to
    // be able to check is which configuration the Host took. The Host decided
    // it at open - from the echo flag, the shell's settings and `host.toml`, in
    // that order - so the banner asks the Host rather than re-deriving it here.
    let executor = host.executor_label().to_string();
    println!(
        "bsh host: instance {} serving workspace {}",
        host.instance_id(),
        host.workspace_id()
    );
    println!("          data dir {}", config.data_dir().display());
    println!("          ipc dir  {}", config.ipc_dir.display());
    println!("          executor {executor}");

    let mut server = tokio::spawn(IpcServer::new(host.clone()).serve());
    let outcome = tokio::select! {
        result = &mut server => Some(result),
        signal = shutdown_signal() => {
            signal?;
            println!("bsh host: stopping");
            host.request_shutdown(ShutdownMode::Graceful);
            None
        }
    };
    // Whether the signal or the transport ended first, the Host still has to
    // finish in-flight work and record its stop before the process exits.
    host.drain().await;
    let served = match outcome {
        Some(result) => result,
        None => server.await,
    };
    match served {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(format!("transport task failed: {error}")),
    }
}

/// Resolve on the first stop request: Ctrl-C, or SIGTERM where it exists.
async fn shutdown_signal() -> Result<(), String> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .map_err(|error| format!("cannot install the SIGTERM handler: {error}"))?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                result.map_err(|error| format!("cannot install the Ctrl-C handler: {error}"))
            }
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .map_err(|error| format!("cannot install the Ctrl-C handler: {error}"))
    }
}

/// Parsed `bsh tui` arguments.
struct TuiOptions {
    data_dir: PathBuf,
    session: Option<SessionId>,
    workspace: Option<PathBuf>,
    echo: bool,
}

impl TuiOptions {
    fn parse(args: &[String]) -> Result<Option<Self>, String> {
        let mut options = Self {
            data_dir: default_data_dir(),
            session: None,
            workspace: None,
            echo: false,
        };
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "--help" | "-h" => return Ok(None),
                "--echo" => options.echo = true,
                "--data-dir" | "--session" | "--workspace" => {
                    let flag = args[index].clone();
                    let value = args
                        .get(index + 1)
                        .ok_or_else(|| format!("{flag} needs a value"))?;
                    index += 1;
                    match flag.as_str() {
                        "--data-dir" => options.data_dir = PathBuf::from(value),
                        "--workspace" => options.workspace = Some(PathBuf::from(value)),
                        _ => {
                            options.session = Some(
                                value
                                    .parse()
                                    .map_err(|error| format!("--session {value}: {error}"))?,
                            );
                        }
                    }
                }
                other => return Err(format!("unknown argument {other}")),
            }
            index += 1;
        }
        Ok(Some(options))
    }
}

/// Run `bsh tui` and return its exit code.
pub(crate) fn tui_main(args: &[String]) -> i32 {
    let options = match TuiOptions::parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{TUI_USAGE}");
            return 0;
        }
        Err(message) => {
            crate::runtime::report(message);
            eprintln!("{TUI_USAGE}");
            return 2;
        }
    };
    // The authority comes first: a client needs a Host to attach to, and when
    // the data directory already has one this call starts nothing.
    // The workspace to offer in the client's `@` list is the one the Host was
    // handed - the same root the window would open - not the shell's cwd.
    // The terminal keeps a log of its own - FILE ONLY. Its stdout is the frame
    // it draws, so a console copy of a log line lands in the middle of the
    // screen (measured: the mirrored debug trail made a terminal unreadable).
    // Only the window initialised logging before, so a stalled Host or a panic
    // in a turn task left nothing to read at all.
    let log_dir = crate::settings::dir().join("log");
    let _ = std::fs::create_dir_all(&log_dir);
    logging::init_tracing_file_only(&log_dir, "bsh");
    // This process may end up owning the Host, and a Host left by a previous
    // `bsh tui` that was killed hard left its engines behind.
    reclaim_leftover_engines();
    let config = tui_config(&options);
    let workspace =
        (!config.workspace_root.as_os_str().is_empty()).then(|| config.workspace_root.clone());
    // The runtime is built into the terminal: a Host in this process, or an
    // attach when another process already owns the data directory. No separate
    // child process and no endpoint for a dead Host to leave behind.
    let authority = match crate::runtime::embed::Authority::open(config.clone()) {
        Ok(authority) => authority,
        Err(error) => {
            crate::runtime::report(error);
            return 1;
        }
    };
    let outcome = crate::tui::run(&options.data_dir, options.session, workspace);
    if let crate::runtime::embed::Authority::Started(host) = authority {
        host.stop();
    }
    // The terminal's browser tools launch engines in this process too, so the
    // same sweep the window runs at its end runs here.
    stop_launched_engines();
    match outcome {
        Ok(()) => 0,
        Err(error) => {
            crate::runtime::report(error);
            1
        }
    }
}

/// Parsed `bsh acp` arguments.
struct AcpOptions {
    /// The data directory the reader named, if they named one.
    ///
    /// `None` is not "some other default": it is the launch that lets the
    /// workspace choose, which is what gives each folder a Host of its own.
    data_dir: Option<PathBuf>,
    workspace: Option<PathBuf>,
    echo: bool,
}

impl AcpOptions {
    fn parse(args: &[String]) -> Result<Option<Self>, String> {
        let mut options = Self {
            data_dir: None,
            workspace: None,
            echo: false,
        };
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "--help" | "-h" => return Ok(None),
                "--echo" => options.echo = true,
                "--data-dir" | "--workspace" => {
                    let flag = args[index].clone();
                    let value = args
                        .get(index + 1)
                        .ok_or_else(|| format!("{flag} needs a value"))?;
                    index += 1;
                    let path = PathBuf::from(value);
                    if flag == "--data-dir" {
                        options.data_dir = Some(path);
                    } else {
                        options.workspace = Some(path);
                    }
                }
                other => return Err(format!("unknown argument {other}")),
            }
            index += 1;
        }
        Ok(Some(options))
    }
}

/// Run `bsh acp`, the Agent Client Protocol agent an IDE drives.
///
/// The protocol runs over this process's own stdin and stdout, so the IDE owns
/// our stdout: every diagnostic goes to a log file and only frames go out.
pub(crate) fn acp_main(args: &[String]) -> i32 {
    // The two halves share one command because they share one protocol: the
    // IDE-facing agent is `bsh acp`, and `bsh acp connect` is the same client
    // code BSH will use to drive an external Agent, pointed at one for real.
    if args.first().is_some_and(|arg| arg == "connect") {
        return crate::acp::client::connect_main(&args[1..]);
    }
    let options = match AcpOptions::parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{ACP_USAGE}");
            return 0;
        }
        Err(message) => {
            crate::runtime::report(message);
            eprintln!("{ACP_USAGE}");
            return 2;
        }
    };
    // FILE ONLY, like the terminal's log: a console copy of a debug line would
    // land in the middle of a JSON-RPC frame and break the connection.
    let log_dir = crate::settings::dir().join("log");
    let _ = std::fs::create_dir_all(&log_dir);
    logging::init_tracing_file_only(&log_dir, "bsh-acp");
    reclaim_leftover_engines();
    // An editor starts this agent inside the folder it has open, and every
    // `session/new` names that folder. Serving the desktop's last workspace
    // instead refused each one with `unsupported_cwd`, so the editor could
    // never start a turn: the agent serves the directory it was started in,
    // and `--workspace` still names one outright. It is that directory itself,
    // not a project root guessed above it: an editor opened on
    // `<project>/target/debug` names that folder, so a Host serving `<project>`
    // writes the agent's `a.txt` outside the folder the editor showed.
    let workspace = editor_workspace(options.workspace, std::env::current_dir().ok());
    // One Host serves one workspace, so a data directory every folder shares
    // hands the second editor the first editor's Host - and refuses its
    // `session/new` for a cwd nothing serves. Keying the directory on the
    // workspace gives each folder a Host of its own: two editors on two
    // projects run side by side, and two editors on one project still attach to
    // one Host and read one history.
    let base = default_data_dir();
    let data_dir = match options.data_dir {
        Some(named) => named,
        None => match workspace.as_deref() {
            Some(root) => workspace_data_dir(&base, root),
            None => base.clone(),
        },
    };
    // `host.toml` is read from the shared data root even when the durable state
    // moved: it is the reader's configuration, not one folder's.
    let config_dir = (data_dir != base).then(|| base.clone());
    let config = match build_config(HostOptions {
        data_dir,
        config_dir,
        workspace,
        ipc_dir: None,
        echo: options.echo,
    }) {
        Ok(config) => config,
        Err(message) => {
            crate::runtime::report(message);
            return 2;
        }
    };
    // The journal, the lock and the endpoint record name the directory this
    // launch serves, so a second editor on another folder is visible as such
    // instead of looking like a Host that went missing.
    log::info!(
        "acp: serving {} with data directory {}",
        config.workspace_root.display(),
        config.data_dir().display()
    );
    // The agent is a client of the Host, so the IDE starts one command: this
    // attaches to whatever Host already serves the data directory - another
    // editor on the same folder, or `bsh host` pointed at it - and starts one
    // only when there is none.
    let authority = match crate::runtime::embed::Authority::open(config.clone()) {
        Ok(authority) => authority,
        Err(error) => {
            crate::runtime::report(error);
            return 1;
        }
    };
    // A session the editor loads may belong to the folder it was in before it
    // switched projects; `base` is what names every folder this machine served,
    // so the Host of that folder can be reached even from this one.
    let workspaces = crate::acp::hosts::WorkspaceHosts::new(base);
    let outcome = crate::acp::serve(
        config.data_dir(),
        config.workspace_root.clone(),
        Box::new(workspaces),
        std::io::stdin(),
        std::io::stdout(),
    );
    if let crate::runtime::embed::Authority::Started(host) = authority {
        host.stop();
    }
    stop_launched_engines();
    match outcome {
        Ok(()) => 0,
        Err(message) => {
            crate::runtime::report(message);
            1
        }
    }
}

/// Parsed `bsh config` arguments.
struct ConfigOptions {
    data_dir: PathBuf,
    /// Directory `settings.toml` is written to.
    ///
    /// The bsh home, where the window and every terminal surface read it from.
    /// A scratch directory is how a test writes a template without touching the
    /// reader's own configuration.
    settings_dir: PathBuf,
    force: bool,
    print_only: bool,
}

impl ConfigOptions {
    fn parse(args: &[String]) -> Result<Option<Self>, String> {
        let mut options = Self {
            data_dir: default_data_dir(),
            settings_dir: crate::settings::dir(),
            force: false,
            print_only: false,
        };
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "--help" | "-h" => return Ok(None),
                "--force" => options.force = true,
                "--print" => options.print_only = true,
                "--data-dir" | "--settings-dir" => {
                    let flag = args[index].clone();
                    let value = args
                        .get(index + 1)
                        .ok_or_else(|| format!("{flag} needs a value"))?;
                    index += 1;
                    let path = PathBuf::from(value);
                    if flag == "--data-dir" {
                        options.data_dir = path;
                    } else {
                        options.settings_dir = path;
                    }
                }
                other => return Err(format!("unknown argument {other}")),
            }
            index += 1;
        }
        Ok(Some(options))
    }
}

/// Run `bsh config` and return its exit code.
///
/// A fresh machine has no configuration at all, and the first thing it does is
/// refuse a turn: "no model configured". Guessing where that file goes is part
/// of the problem, so the command that writes it resolves the paths the same way
/// `bsh host`, `bsh tui` and the window read them, and says where it wrote.
///
/// Two files, because bsh reads two and they are not interchangeable:
/// `settings.toml` in the bsh home is the configuration the window's panes edit
/// and the one every surface resolves the model out of first, while the Host's
/// `host.toml` is the fallback a machine with no model in `settings.toml` would
/// otherwise not have. A reader who configures a machine from a terminal only is
/// the one who never sees the panes, so leaving `settings.toml` out would hide
/// the file that actually decides their turns.
pub(crate) fn config_main(args: &[String]) -> i32 {
    let options = match ConfigOptions::parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            println!("{CONFIG_USAGE}");
            return 0;
        }
        Err(message) => {
            crate::runtime::report(message);
            eprintln!("{CONFIG_USAGE}");
            return 2;
        }
    };
    let host_path = RuntimeConfig::with_data_dir(&options.data_dir).config_path();
    let settings_path = options.settings_dir.join("settings.toml");
    if options.print_only {
        // Labelled, because these are two different files for two different
        // readers of the same model setting; a bare concatenation would let a
        // reader pipe one over the other.
        println!("# {}", host_path.display());
        print!("{}", crate::runtime::config::TEMPLATE);
        println!("\n# {}", settings_path.display());
        print!("{}", crate::settings::global::GUI_TEMPLATE);
        return 0;
    }
    // Each file is attempted whatever the other did: on a machine that already
    // has one of them, the missing one is still the reason this command ran.
    let mut code = 0;
    match RuntimeConfig::with_data_dir(&options.data_dir).write_template(options.force) {
        Ok(path) => {
            println!("bsh config: wrote {}", path.display());
            // The precedence, not just the location: a machine whose bsh already
            // has a model ignores [agent] here, so promising that filling it in
            // changes the next `bsh tui` would be wrong on the very machine that
            // runs the app.
            println!("  [agent] is the fallback for a machine whose bsh has no model of its own");
            println!(
                "  [runtime] applies either way; `bsh host` and `bsh tui` both read this file"
            );
        }
        Err(message) => {
            crate::runtime::report(message);
            code = 1;
        }
    }
    match crate::settings::global::GlobalSettings::write_template(
        &options.settings_dir,
        options.force,
    ) {
        Ok(path) => {
            println!("bsh config: wrote {}", path.display());
            println!(
                "  the window, `bsh tui` and `bsh host` read their model from this file first"
            );
            println!("  uncomment the provider example and fill in base_url and the model id");
        }
        Err(message) => {
            crate::runtime::report(message);
            code = 1;
        }
    }
    code
}

/// Configuration for a Host this process would start.
///
/// A broken `host.toml` is reported by the client that follows instead of here:
/// when another process already owns the data directory its settings, not these,
/// describe the Host that is serving.
fn tui_config(options: &TuiOptions) -> RuntimeConfig {
    let mut config = match RuntimeConfig::with_data_dir(&options.data_dir).load() {
        Ok(config) => config,
        Err(message) => {
            log::warn!("ignoring unusable Host configuration: {message}");
            RuntimeConfig::with_data_dir(&options.data_dir)
        }
    };
    // The terminal runs where it was started: the folder `bsh tui` is invoked
    // from is the project, so its sessions, its `@` list, its shell and its own
    // `.bsh` document are that folder's - the way opening it in the window
    // makes it the workspace. `--workspace` still names the folder outright, and
    // only a shell with no readable cwd falls back to the one the desktop last
    // had open.
    let root = launched_workspace(options.workspace.clone(), std::env::current_dir().ok());
    let settings = shell_settings(root.as_deref());
    apply_shell_settings(&mut config, &settings);
    if let Some(root) = root {
        config.workspace_root = root;
    }
    // The terminal serves the folder it was started in, and tags its sessions
    // with that folder's existing workspace row when there is one: a launch
    // never registers a row of its own.
    resolve_session_workspace(&mut config, &settings);
    config.echo = options.echo;
    config
}

/// The folder the terminal's Host serves.
///
/// An explicit `--workspace` is the reader naming the folder, so it wins. A
/// terminal started without one serves the project its directory belongs to: a
/// shell in a checkout is the same statement the window's picker makes, and a
/// Host that served some other folder would run every turn somewhere the reader
/// is not looking. `None` leaves the decision to the shell's settings, which is
/// the only remaining source when the cwd cannot be read.
fn launched_workspace(explicit: Option<PathBuf>, cwd: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(root) = explicit {
        // An empty flag is no flag; it must not become the process root or
        // silently fall back to another folder.
        return (!root.as_os_str().is_empty()).then_some(root);
    }
    let cwd = cwd.filter(|root| !root.as_os_str().is_empty())?;
    let settings = Settings::load();
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let cwd = canonical(&cwd);
    // The terminal usually starts somewhere inside the project, not at its
    // root: `bsh tui` from `crates/bsh` must serve the repository's
    // `<root>/.bsh`, the same store the window shows, not an empty nested one.
    // The nearest ancestor that the window registered, or that already carries
    // a `.bsh` store, is that root; a folder with neither is its own workspace.
    for ancestor in cwd.ancestors() {
        let registered = settings
            .global
            .workspaces
            .iter()
            .any(|workspace| canonical(Path::new(&workspace.root)) == ancestor);
        if registered || ancestor.join(".bsh").is_dir() {
            return Some(ancestor.to_path_buf());
        }
    }
    Some(cwd)
}

/// The folder an editor's agent serves.
///
/// An editor starts the agent inside the folder it has open, and names that
/// same folder in every `session/new`, so the directory it was started in *is*
/// the workspace - no ancestor search. The walk [`launched_workspace`] does for
/// the terminal is a guess about where a project root is, and taken here it
/// overrules the one statement the editor made: opened on
/// `<project>/target/debug`, it served `<project>`, and the agent's `a.txt`
/// landed in `<project>` while the editor showed `<project>/target/debug`. The
/// same guess also pointed the store at `<project>/.bsh` and the data directory
/// at `<project>`'s Host, so the folder the editor named shared another
/// project's history. `--workspace` still names a folder outright.
fn editor_workspace(explicit: Option<PathBuf>, cwd: Option<PathBuf>) -> Option<PathBuf> {
    // An empty flag is no flag: it must not become the process root, and it
    // must not fall through to the launch directory as if `--workspace ""` had
    // named it.
    if let Some(root) = explicit {
        return (!root.as_os_str().is_empty()).then_some(root);
    }
    let cwd = cwd.filter(|root| !root.as_os_str().is_empty())?;
    // Canonicalized, so the cwd an editor sends - which it canonicalizes too -
    // is the same folder this agent says it serves.
    Some(std::fs::canonicalize(&cwd).unwrap_or(cwd))
}

/// The shell's own configuration, read where `bsh` reads it.
///
/// `root` is the workspace an explicit `--workspace` names: opening that folder
/// in the window would load its document, so that is the document which
/// describes the agent here. A workspace with no settings file is a fresh one
/// and resolves to the defaults, exactly as a first visit in the window would.
fn shell_settings(root: Option<&Path>) -> Settings {
    with_workspace_document(Settings::load(), root)
}

/// Replace the workspace document with the one an explicit `--workspace`
/// carries, keeping the global document as it was read.
fn with_workspace_document(mut settings: Settings, root: Option<&Path>) -> Settings {
    if let Some(root) = root {
        settings.workspace =
            WorkspaceSettings::load(&WorkspaceSettings::path(root)).unwrap_or_default();
    }
    settings
}

/// Fold the shell's effective agent configuration into the Host's.
///
/// Every field comes from the one resolution the window's own build uses:
/// [`Settings::effective`] for the model, endpoint, persona and root, and the
/// vault for the credential. The model is written in the wire form
/// `<provider>/<model>` because the engine registers one vendor per provider id
/// and dispatches on that prefix, so a Host that dropped it would call a
/// different endpoint than the window does.
///
/// Nothing resolves when the shell has no default model, and then `host.toml`
/// keeps whatever it says - a Host started from a scratch data directory with no
/// shell configuration still has one way to be configured.
fn apply_shell_settings(config: &mut RuntimeConfig, settings: &Settings) {
    let root = settings.active_workspace_root();
    if !root.trim().is_empty() {
        config.workspace_root = PathBuf::from(root);
    }
    // The session store is the desktop's, so the Host takes the desktop's
    // workspace identity, its bin and the credentials a session document must
    // never carry. These are read before the model check below: a Host with no
    // model still owns sessions, and a session tagged with a derived id would
    // be invisible to the window's workspace filter.
    if let Some(workspace) = settings.active_workspace() {
        config.session_workspace = Some(workspace.id.clone());
        config.session_workspace_name = workspace.name.clone();
    }
    config.session_secrets = settings.secrets();
    // `trash_dir` refuses to invent a path for a test that has no save root, so
    // a scratch configuration keeps its bin under the Host's data directory.
    if settings.save_root.is_some() || !cfg!(test) {
        config.session_trash_dir = Some(settings.trash_dir());
    }
    let effective = settings.effective();
    if effective.model.trim().is_empty() || effective.base_url.trim().is_empty() {
        return;
    }
    let model = if effective.provider.trim().is_empty() {
        effective.model.clone()
    } else {
        format!("{}/{}", effective.provider, effective.model)
    };
    // A contributed provider may declare that it needs no credential - an open
    // or anonymous lane - and the build must not invent a key for it.
    let api_key = if effective.provider.trim().is_empty()
        || settings.global.provider_requires_key(&effective.provider)
    {
        let vault = crate::vault::Vault::new(settings.vault_path());
        crate::caps::provider_credential(
            &effective.provider,
            effective.api_key_vault.as_deref(),
            &vault,
        )
        .0
    } else {
        String::new()
    };
    config.provider = ReactSettings {
        model,
        base_url: effective.base_url.clone(),
        api_key,
        // A persona the shell names is the configured system prompt; when it
        // names none, a `host.toml` that names one keeps it rather than being
        // replaced by an empty string.
        system_prompt: if effective.llm_system_prompt().trim().is_empty() {
            config.provider.system_prompt.clone()
        } else {
            effective.llm_system_prompt().to_string()
        },
        // `host.toml` owns the step cap: the shell's own build runs unbounded,
        // and a zero here means the same.
        max_steps: config.provider.max_steps,
    };
}

/// The durable state directory the standalone surfaces share.
///
/// It sits in the shell's own data root - beside `settings.toml`, under the
/// same `BSH_HOME` override - so the Host's journal, the configuration it runs
/// and the configuration the window edits are one directory rather than a
/// second home the reader has to find.
///
/// `bsh acp` keeps its state one level down, in [`workspace_data_dir`]: an
/// editor is started once per folder, and a Host serves one folder.
fn default_data_dir() -> PathBuf {
    crate::settings::dir().join("runtime")
}

/// The durable state directory of one workspace.
///
/// A Runtime Host serves one workspace, and the lock, the journal and the
/// endpoint record under a data directory belong to that one Host. A directory
/// every folder shares is therefore a directory whose Host belongs to whichever
/// folder started first: the second editor attaches to it, adopts its
/// workspace, and refuses every `session/new` with `unsupported_cwd` - the cwd
/// the second editor sends names a folder nothing serves. Keying the directory
/// on the workspace gives each folder a Host of its own, so two editors on two
/// projects run side by side, and two editors on one project still share a Host
/// (and with a `bsh tui` started there, one history).
///
/// The name is `<folder>-<digest>`. The digest - the first eight hex digits of
/// SHA-256 over the canonical path - is what separates two folders that share a
/// basename, `work/api` and `play/api`; the folder name is there so a reader
/// can tell the directories apart in a listing. It is deliberately not a hash
/// of a `std` hasher: this is a durable path, and it must not move when the
/// toolchain's hasher changes.
fn workspace_data_dir(base: &Path, root: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    base.join("workspaces").join(format!(
        "{}-{}",
        dir_slug(&canonical),
        path_digest(&canonical)
    ))
}

/// A directory-name-safe form of `path`'s last component.
fn dir_slug(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut slug = String::new();
    for character in name.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
            slug.push(character);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 32 {
            break;
        }
    }
    let slug = slug.trim_matches(|character| character == '-' || character == '.');
    if slug.is_empty() {
        "workspace".to_string()
    } else {
        slug.to_string()
    }
}

/// The stable identity of a workspace path, as eight hex digits.
fn path_digest(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(path.to_string_lossy().as_bytes());
    digest
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The configuration this machine would serve `root` with, out of the default
/// data root.
///
/// Exactly the shape `bsh acp` builds for the folder it was started in - the
/// same per-workspace data directory, the same shared `host.toml`, the same
/// workspace tag - so a second surface that reaches this folder later attaches
/// to the very Host this opens: one folder, one store, one history.
pub(crate) fn workspace_config(root: &Path) -> Result<RuntimeConfig, String> {
    workspace_config_under(&default_data_dir(), root)
}

/// [`workspace_config`] over an explicit data root.
pub(crate) fn workspace_config_under(base: &Path, root: &Path) -> Result<RuntimeConfig, String> {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    build_config(HostOptions {
        data_dir: workspace_data_dir(base, &root),
        config_dir: Some(base.to_path_buf()),
        workspace: Some(root),
        ipc_dir: None,
        echo: false,
    })
}

/// Every folder this machine knows, as far as its durable records can say.
///
/// Two sources, because either one alone misses a real case: the workspace data
/// directories name the folders a Host has served (see
/// [`crate::runtime::workspace_record`]), which covers a folder an editor or a
/// terminal opened and the window never registered; the settings registry names
/// the folders the window registered, which covers one whose data directory the
/// reader deleted.
pub(crate) fn known_workspaces() -> Vec<PathBuf> {
    known_workspaces_under(&default_data_dir())
}

/// [`known_workspaces`] over an explicit data root.
pub(crate) fn known_workspaces_under(base: &Path) -> Vec<PathBuf> {
    let mut roots = crate::runtime::workspace_record::known_roots(base);
    for workspace in Settings::load().global.workspaces {
        let root = PathBuf::from(&workspace.root);
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::global::{GlobalSettings, ModelEntry, ModelRef};

    /// A scratch directory under the test's own name, emptied first.
    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bsh-cli-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the scratch directory is writable");
        dir
    }

    /// The shell's two documents as a launch reads them: the global file names
    /// one provider with a default model, the workspace file carries a persona.
    fn shell_home(label: &str, root: &Path) -> Settings {
        let home = scratch(label);
        let mut global = GlobalSettings::default();
        global.add_provider(
            "alpha",
            "",
            "https://alpha.example/v1",
            &[ModelEntry::named("alpha-fast")],
        );
        global.default_model = Some(ModelRef {
            provider: "alpha".to_string(),
            model: "alpha-fast".to_string(),
        });
        let mut workspace = WorkspaceSettings::default();
        workspace.agent.system_prompt = "be terse".to_string();
        let mut settings = Settings {
            global,
            workspace,
            save_root: Some(home),
            ..Settings::default()
        };
        let id = settings.note_workspace("project", &root.display().to_string());
        settings.global.general.active_workspace = id;
        settings
    }

    /// The requirement: a Host a subcommand starts sends the request the shell
    /// is configured to send - one model id, one endpoint, one persona, one
    /// workspace - rather than whatever a separate `host.toml` happens to say.
    #[test]
    fn a_host_started_by_a_subcommand_runs_the_shells_configuration() {
        let root = scratch("workspace");
        let settings = shell_home("configured", &root);
        let mut config = RuntimeConfig::with_data_dir(scratch("host"));
        apply_shell_settings(&mut config, &settings);
        // The engine dispatches on the provider prefix, so the wire id keeps it.
        assert_eq!(config.provider.model, "alpha/alpha-fast");
        assert_eq!(config.provider.base_url, "https://alpha.example/v1");
        assert!(config.provider.is_configured());
        // No vault file exists in this scratch home, so there is no credential -
        // but the Host is still configured, exactly as the window would be.
        assert!(config.provider.api_key.is_empty());
        assert_eq!(config.provider.system_prompt, "be terse");
        // For `bsh host` the workspace is the one bsh has open: a detached
        // authority serves the desktop's project until a client names another.
        assert_eq!(config.workspace_root, root);
    }

    /// `bsh tui` serves the folder it was started in, so a terminal opened in a
    /// checkout runs its turns there instead of in whatever workspace the
    /// window last had open. `--workspace` still names a folder outright, and a
    /// launch whose cwd cannot be read keeps the configured one.
    #[test]
    fn the_terminal_serves_the_folder_it_was_started_in() {
        let here = scratch("terminal-cwd");
        let named = scratch("terminal-named");
        assert_eq!(
            launched_workspace(None, Some(here.clone())),
            Some(std::fs::canonicalize(&here).expect("the scratch root")),
            "the cwd is canonicalized before it becomes a workspace root"
        );
        // An explicit flag outranks the directory, so a client can point at a
        // project it is not standing in.
        assert_eq!(
            launched_workspace(Some(named.clone()), Some(scratch("terminal-elsewhere"))),
            Some(named)
        );
        // No readable directory is the one case that defers to the settings.
        assert_eq!(launched_workspace(None, None), None);
        // An empty path is no path: it must not become the process root.
        assert_eq!(
            launched_workspace(Some(PathBuf::new()), Some(PathBuf::new())),
            None
        );
    }

    /// A Host that has no shell configuration keeps `host.toml`: the settings
    /// are the default source, not a replacement that erases the other one.
    #[test]
    fn host_toml_survives_when_the_shell_names_no_model() {
        let root = scratch("unconfigured-workspace");
        let mut settings = shell_home("unconfigured", &root);
        settings.global.default_model = None;
        let mut config = RuntimeConfig::with_data_dir(scratch("toml-host"));
        config.provider = ReactSettings {
            model: "from-host-toml".to_string(),
            base_url: "https://toml.example/v1".to_string(),
            ..ReactSettings::default()
        };
        apply_shell_settings(&mut config, &settings);
        assert_eq!(config.provider.model, "from-host-toml");
        assert_eq!(config.provider.base_url, "https://toml.example/v1");
        assert_eq!(config.workspace_root, root);
    }

    /// A persona in the shell is the configured system prompt, and one in
    /// `host.toml` is not erased by a shell that names none.
    #[test]
    fn a_persona_needs_a_source_and_each_one_survives_the_other() {
        let root = scratch("persona-workspace");
        let mut settings = shell_home("persona", &root);
        settings.workspace.agent.system_prompt.clear();
        let mut config = RuntimeConfig::with_data_dir(scratch("persona-host"));
        config.provider.system_prompt = "from host.toml".to_string();
        apply_shell_settings(&mut config, &settings);
        assert_eq!(config.provider.model, "alpha/alpha-fast");
        assert_eq!(config.provider.system_prompt, "from host.toml");
    }

    /// `--workspace` names the folder the window would open, so its own document
    /// is the one that describes the agent - a checkout with no file is a fresh
    /// workspace, not an error.
    #[test]
    fn an_explicit_workspace_reads_its_own_document() {
        let root = scratch("explicit-workspace");
        let path = WorkspaceSettings::path(&root);
        std::fs::create_dir_all(path.parent().expect("a nested path"))
            .expect("the workspace settings directory is writable");
        std::fs::write(&path, "[agent]\nsystem_prompt = \"from this checkout\"\n")
            .expect("the workspace document is writable");
        let settings = with_workspace_document(Settings::default(), Some(&root));
        assert_eq!(settings.workspace.agent.system_prompt, "from this checkout");
        let absent = with_workspace_document(Settings::default(), Some(&scratch("fresh")));
        assert!(absent.workspace.agent.system_prompt.is_empty());
    }

    /// An editor's folder is the workspace the agent serves, whatever project
    /// root sits above it.
    ///
    /// The bug: Zed opened on `<project>/target/debug` launched the agent, the
    /// ancestor walk found `<project>` (it carries a `.bsh` store), and the
    /// agent's `touch a.txt` created `<project>/a.txt` - a file outside the only
    /// folder the editor had shown. The terminal keeps that walk; the editor's
    /// own statement wins here.
    #[test]
    fn the_editor_serves_the_folder_it_was_started_in() {
        let root = scratch("editor-root");
        std::fs::create_dir_all(root.join(".bsh").join("sessions")).expect("a session store");
        let opened = root.join("target").join("debug");
        std::fs::create_dir_all(&opened).expect("the folder the editor opened");
        let canonical = std::fs::canonicalize(&opened).expect("the opened folder");
        assert_eq!(
            editor_workspace(None, Some(opened.clone())),
            Some(canonical),
            "the editor's folder is the workspace, not the project above it"
        );
        // The terminal still takes the project root, which is the difference the
        // report is about - not a coincidence of this fixture.
        assert_ne!(
            launched_workspace(None, Some(opened.clone())),
            editor_workspace(None, Some(opened)),
            "the two surfaces disagree on purpose"
        );
        // A named folder outranks the launch directory, and an empty flag is no
        // flag rather than the process root.
        let named = scratch("editor-named");
        assert_eq!(
            editor_workspace(Some(named.clone()), Some(scratch("editor-elsewhere"))),
            Some(named)
        );
        assert_eq!(
            editor_workspace(Some(PathBuf::new()), Some(root.clone())),
            None
        );
        assert_eq!(editor_workspace(None, None), None);
        assert_eq!(editor_workspace(None, Some(PathBuf::new())), None);
    }

    /// Starting the terminal in a subdirectory serves the project root above it.
    #[test]
    fn the_terminal_serves_the_workspace_above_its_cwd() {
        let root = scratch("terminal-root");
        std::fs::create_dir_all(root.join(".bsh").join("sessions")).expect("a session store");
        let nested = root.join("crates").join("bsh");
        std::fs::create_dir_all(&nested).expect("a nested folder");
        let resolved = launched_workspace(None, Some(nested.clone()));
        assert_eq!(
            resolved
                .as_deref()
                .and_then(|path| std::fs::canonicalize(path).ok()),
            std::fs::canonicalize(&root).ok(),
            "the nearest .bsh folder is the workspace"
        );
        let explicit = scratch("explicit-root");
        assert_eq!(
            launched_workspace(Some(explicit.clone()), Some(nested)),
            Some(explicit),
            "an explicit --workspace wins"
        );
    }

    /// A launch never mints a workspace row: the folder it serves is tagged
    /// with the identity the window already gave it, or with none at all - the
    /// Host's derived one - so starting a terminal in a scratch folder leaves
    /// no workspace (and no chat row under one) in the reader's list.
    #[test]
    fn the_served_folder_is_never_registered_by_a_launch() {
        let root = scratch("served-folder");
        let mut settings = Settings {
            save_root: Some(scratch("register-home")),
            ..Settings::default()
        };
        let mut first = RuntimeConfig::with_data_dir(scratch("first-host"));
        first.workspace_root = root.clone();
        resolve_session_workspace(&mut first, &settings);
        assert!(
            first.session_workspace.is_none(),
            "an unknown folder gets no workspace id: the Host derives one"
        );
        assert_eq!(
            first.session_workspace_name,
            root.file_name()
                .map(|name| name.to_string_lossy().to_string())
                .expect("the scratch root's leaf")
        );
        assert_eq!(
            settings.global.workspaces.len(),
            0,
            "the launch registered nothing"
        );

        // A folder the window registered keeps that id (and name): a chat the
        // terminal makes here is the window's chat under the window's row.
        let named = settings.note_workspace("my project", &root.display().to_string());
        let mut second = RuntimeConfig::with_data_dir(scratch("second-host"));
        second.workspace_root = root;
        resolve_session_workspace(&mut second, &settings);
        assert_eq!(second.session_workspace.as_deref(), Some(named.as_str()));
        assert_eq!(second.session_workspace_name, "my project");
    }

    /// Two editors on two projects must both work: each workspace gets its own
    /// data directory, so the second one starts its own Host instead of
    /// attaching to the first - and being refused every `session/new` there.
    #[test]
    fn each_workspace_gets_a_data_directory_of_its_own() {
        let base = scratch("acp-base");
        let work = scratch("acp-work");
        let play = scratch("acp-play");
        let work_dir = workspace_data_dir(&base, &work);
        let play_dir = workspace_data_dir(&base, &play);
        assert_ne!(work_dir, play_dir, "two workspaces are two Hosts");
        assert!(
            work_dir.starts_with(base.join("workspaces")),
            "one level below the shared data root: {}",
            work_dir.display()
        );
        // The path is durable state, so the same folder must map to the same
        // directory on the next launch - not to a fresh one every time.
        assert_eq!(work_dir, workspace_data_dir(&base, &work));
        // The canonical root decides, so another spelling of the same folder
        // (on macOS `/tmp` is `/private/tmp`) is the same Host, not a second one.
        assert_eq!(
            work_dir,
            workspace_data_dir(
                &base,
                &std::fs::canonicalize(&work).expect("the scratch root")
            )
        );
        let leaf = work_dir
            .file_name()
            .expect("a leaf")
            .to_string_lossy()
            .to_string();
        assert!(leaf.contains("acp-work-"), "{leaf}");
        assert!(
            leaf.len() > "acp-work-".len(),
            "the folder name is qualified by a digest: {leaf}"
        );
    }

    /// Two folders that share a basename are still two workspaces.
    #[test]
    fn folders_with_the_same_name_get_different_data_directories() {
        let base = scratch("same-name-base");
        std::fs::create_dir_all(base.join("work").join("api")).expect("a project");
        std::fs::create_dir_all(base.join("play").join("api")).expect("a project");
        let work = workspace_data_dir(&base, &base.join("work").join("api"));
        let play = workspace_data_dir(&base, &base.join("play").join("api"));
        assert_ne!(work, play);
        let leaf = |path: &Path| {
            path.file_name()
                .expect("a leaf")
                .to_string_lossy()
                .to_string()
        };
        assert!(leaf(&work).starts_with("api-"), "{}", leaf(&work));
        assert!(leaf(&play).starts_with("api-"), "{}", leaf(&play));
    }

    /// The durable state moves into the workspace's directory, while `host.toml`
    /// is still read from the shared data root the reader put it in.
    ///
    /// This is the pair `build_config` runs for a per-workspace agent: read the
    /// configuration where the reader keeps it, then put the journal, the audit
    /// log, the lock and the endpoint record where this workspace's Host owns
    /// them.
    #[test]
    fn a_relocated_host_reads_host_toml_from_the_shared_root() {
        let base = scratch("relocate-base");
        std::fs::write(base.join("host.toml"), "[runtime]\nreplay_window = 77\n")
            .expect("the configuration is writable");
        let workspace = scratch("relocate-workspace");
        let data_dir = workspace_data_dir(&base, &workspace);
        let mut config = RuntimeConfig::with_data_dir(base.clone())
            .load()
            .expect("the configuration loads");
        assert_eq!(
            config.replay_window, 77,
            "host.toml was read from the shared data root"
        );
        config.relocate(data_dir.clone());
        assert_eq!(config.data_dir, data_dir);
        assert_eq!(config.ipc_dir, data_dir.join("ipc"));
        assert_eq!(config.endpoint_path(), data_dir.join("runtime.json"));
        assert_eq!(config.journal_path(), data_dir.join("journal.jsonl"));
        assert_eq!(config.replay_window, 77, "the settings came along");
    }

    /// A connection directory the reader named does not follow the move: it is
    /// their instruction, not a default.
    #[test]
    fn a_named_connection_directory_survives_a_relocation() {
        let mut config = RuntimeConfig::with_data_dir(scratch("ipc-before"));
        let ipc_dir = scratch("ipc").join("connections");
        config.ipc_dir = ipc_dir.clone();
        config.relocate(scratch("ipc-after"));
        assert_eq!(config.ipc_dir, ipc_dir);
    }

    /// A launch that names no `--data-dir` lets the workspace choose; one that
    /// names a directory keeps it.
    #[test]
    fn only_a_named_data_directory_outranks_the_workspace() {
        assert!(
            AcpOptions::parse(&[])
                .expect("parses")
                .expect("options")
                .data_dir
                .is_none()
        );
        assert_eq!(
            AcpOptions::parse(&["--data-dir".to_string(), "/tmp/named".to_string()])
                .expect("parses")
                .expect("options")
                .data_dir,
            Some(PathBuf::from("/tmp/named"))
        );
    }

    /// The template goes where the runtime reads it: `bsh config` and `bsh tui`
    /// resolve the data directory the same way, so a template written with no
    /// flags is the file the terminal loads.
    #[test]
    fn the_config_command_defaults_to_the_runtime_data_directory() {
        let config = ConfigOptions::parse(&[]).expect("parses").expect("options");
        assert_eq!(config.data_dir, default_data_dir());
        assert_eq!(
            RuntimeConfig::with_data_dir(&config.data_dir).config_path(),
            config.data_dir.join("host.toml")
        );
        let tui = TuiOptions::parse(&[]).expect("parses").expect("options");
        assert_eq!(config.data_dir, tui.data_dir);
        // `settings.toml` goes to the bsh home the window reads it from - one
        // directory, not a second home beside the runtime data.
        assert_eq!(config.settings_dir, crate::settings::dir());
        assert_eq!(
            config.settings_dir.join("settings.toml"),
            crate::settings::global::GlobalSettings::path()
        );
        // `--help` is answered with the usage text, not a write.
        assert!(
            ConfigOptions::parse(&["--help".to_string()])
                .expect("parses")
                .is_none()
        );
        assert!(ConfigOptions::parse(&["--nonsense".to_string()]).is_err());
    }

    /// `bsh config` writes both templates, refuses to replace a file that is
    /// there, and `--force` is how a reader asks for them back.
    ///
    /// `--settings-dir` is what keeps this test off the reader's own
    /// `~/.bos/bsh/settings.toml`: the home the command writes to is the same
    /// one the window reads, which is exactly why it cannot be assumed in a test.
    #[test]
    fn the_config_command_writes_refuses_and_forces() {
        let base = scratch("config-data-dir");
        let home = scratch("config-home");
        let mut args = vec![
            "--data-dir".to_string(),
            base.display().to_string(),
            "--settings-dir".to_string(),
            home.display().to_string(),
        ];
        assert_eq!(config_main(&args), 0);
        assert_eq!(
            std::fs::read_to_string(base.join("host.toml")).expect("the template was written"),
            crate::runtime::config::TEMPLATE
        );
        // The window's own file, in the bsh home rather than the runtime data
        // directory: the two are different readers of the same model setting.
        assert_eq!(
            std::fs::read_to_string(home.join("settings.toml")).expect("the template was written"),
            crate::settings::global::GUI_TEMPLATE
        );
        assert_eq!(config_main(&args), 1, "existing files are refused");
        args.push("--force".to_string());
        assert_eq!(config_main(&args), 0);

        // `--print` is the templates with no write: a reader piping them
        // somewhere gets the same bytes without touching either directory.
        let other = scratch("config-print");
        let other_home = scratch("config-print-home");
        assert_eq!(
            config_main(&[
                "--data-dir".to_string(),
                other.display().to_string(),
                "--settings-dir".to_string(),
                other_home.display().to_string(),
                "--print".to_string()
            ]),
            0
        );
        assert!(!other.join("host.toml").exists());
        assert!(!other_home.join("settings.toml").exists());
    }

    /// Each file is attempted whatever the other did, and a file that is
    /// already there is reported without swallowing the one that is missing:
    /// a machine with `host.toml` but no `settings.toml` is the case this
    /// command exists for.
    #[test]
    fn a_refused_host_template_still_writes_the_settings_template() {
        let base = scratch("config-partial");
        let home = scratch("config-partial-home");
        std::fs::write(base.join("host.toml"), "[agent]\nmodel = \"mine\"\n")
            .expect("the reader's host.toml");
        let args = vec![
            "--data-dir".to_string(),
            base.display().to_string(),
            "--settings-dir".to_string(),
            home.display().to_string(),
        ];
        assert_eq!(config_main(&args), 1, "the refusal is the exit code");
        assert_eq!(
            std::fs::read_to_string(base.join("host.toml")).expect("the reader's file survives"),
            "[agent]\nmodel = \"mine\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(home.join("settings.toml"))
                .expect("the missing template is still written"),
            crate::settings::global::GUI_TEMPLATE
        );
    }
}
