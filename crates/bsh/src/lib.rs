//! BOS Harness - a native desktop harness for the BOS agent framework.
//!
//! The crate is split the way the work is: framework-free state and transport
//! (store, settings, model, runner) underneath a GPUI Kit shell. Nothing in the
//! state layer imports GPUI, so the same code can be driven by a test, a CLI or
//! the window.
#![recursion_limit = "256"]
#![warn(missing_docs)]

rust_i18n::i18n!("locales", fallback = "en");

// The Agent Client Protocol adapter: the editor-facing interface of the same
// Runtime Host the window and the terminal use (RFC: docs/rfc/acp-shared-runtime.md).
pub(crate) mod acp;
pub(crate) mod assets;
pub(crate) mod atomic_replace;
pub(crate) mod browser;
pub(crate) mod caps;
// Installing the running app as the `bsh` command: the account menu's setup
// gesture, shared by the window and the surfaces it documents.
pub(crate) mod cli_install;
// The workspace's code index: the identity the `codel` tool and the manual
// `/` palette trigger share, and the rebuild they both write.
pub(crate) mod codel_index;
pub(crate) mod command_invocation;
pub(crate) mod compositions;
pub(crate) mod context;
pub(crate) mod context_assembly;
pub(crate) mod export;
pub(crate) mod extension;
pub(crate) mod federation;
pub(crate) mod federation_audit;
mod federation_knowledge;
mod federation_lock;
mod federation_node;
pub(crate) mod federation_tools;
pub(crate) mod file_result;
pub(crate) mod files;
// The composer's fuzzy matcher (skim's subsequence scorer), one implementation
// for the slash palette and the reference card.
pub(crate) mod fuzzy;
pub(crate) mod glob;
pub(crate) mod grep;
pub(crate) mod history;
pub(crate) mod i18n;
pub(crate) mod installed;
pub(crate) mod instructions;
pub(crate) mod intent;
pub(crate) mod market;
pub(crate) mod mcp;
pub(crate) mod memory_capture;
pub(crate) mod memory_scope;
pub(crate) mod model;
pub(crate) mod notes;
mod open_in_app;
pub(crate) mod plugins;
pub(crate) mod preset_catalogue;
pub(crate) mod prompts;
pub(crate) mod recent;
pub(crate) mod reference;
#[cfg(test)]
mod reliability_harness;
pub(crate) mod review;
pub(crate) mod runner;
pub(crate) mod session_access;
pub(crate) mod session_view;
// The standalone Runtime Host and its clients (RFC-011 … RFC-016). The GUI
// stays the shell it is today; this module is the second interface, and the
// contract both interfaces speak.
pub(crate) mod runtime;
pub(crate) mod schedule;
pub(crate) mod sed;
pub(crate) mod settings;
pub(crate) mod skill_invocation;
pub(crate) mod state;
pub(crate) mod store;
pub(crate) mod subagent;
pub(crate) mod task_tools;
pub(crate) mod terminal;
// The software screen the Windows terminal pane parses (issue #296). macOS
// and Linux draw Ghostty's own surface, so only Windows needs this module in a
// build; its VT parsing is still unit-tested on every host.
#[cfg(any(windows, test))]
pub(crate) mod terminal_grid;
// The Windows pane's ConPTY host (issue #296); Windows-only.
#[cfg(windows)]
pub(crate) mod terminal_windows;
pub(crate) mod theme;
pub(crate) mod tool_metadata;
pub(crate) mod tool_output;
pub(crate) mod tool_view;
pub(crate) mod trash;
// The terminal client of the Runtime Host: it renders projections and sends
// Commands over the contract. Everything it shares with the window - the
// session store, context assembly, transcript replay, command grammar and
// display formatting - lives in `runtime`, not in either view, so the two
// interfaces are one application with two renderers.
pub(crate) mod tui;
pub(crate) mod ui;
// The folders bsh owns in a workspace, kept out of the reader's git.
pub(crate) mod untracked;
pub(crate) mod vault;
pub(crate) mod vcs;
/// The local web-search tool: the model's own search client.
pub(crate) mod web;
pub(crate) mod workspace_ignore;
// The `@` picker's flat path index, built off the input path.
pub(crate) mod workspace_index;
pub(crate) mod workspace_templates;

/// Run the extension developer CLI and return its exit code.
///
/// The entry point is public because the binary answers `bsh ext ...` before
/// it builds a window; everything behind it stays crate-private so the
/// platform's internal types are not a second public API.
pub fn extension_cli(args: &[String]) -> i32 {
    extension::cli(args)
}

/// Run `bsh host`, the standalone Runtime Host (RFC-011).
///
/// It is a separate process on purpose: the Host owns execution and durable
/// state, so an interface can be closed, restarted or upgraded without owning - or
/// losing - the work that is running.
pub fn runtime_host_main(args: &[String]) -> i32 {
    runtime::host_main(args)
}

/// Run `bsh acp`, the Agent Client Protocol agent an IDE drives.
///
/// The editor starts it as a child process and speaks JSON-RPC over its stdin
/// and stdout; the agent answers by commanding the Runtime Host, so an IDE turn
/// is an ordinary BSH session. It attaches to the Host serving the data
/// directory and starts one only when that directory has none.
pub fn runtime_acp_main(args: &[String]) -> i32 {
    runtime::acp_main(args)
}

/// Run `bsh tui`, the terminal client of a Runtime Host (RFC-015).
///
/// The client discovers the Host through its published endpoint. It starts one
/// only for a data directory that has none, and stops only the Host it started
/// itself, so `bsh tui` alone is a complete runtime while an existing
/// `bsh host` keeps owning the work.
pub fn runtime_tui_main(args: &[String]) -> i32 {
    runtime::tui_main(args)
}

/// Run `bsh config`, the template writer for both configuration files.
///
/// It resolves `settings.toml` and the runtime data directory the same way the
/// window, `bsh host` and `bsh tui` do, so the templates it writes are the files
/// those surfaces read when bsh has no model configured.
pub fn runtime_config_main(args: &[String]) -> i32 {
    runtime::config_main(args)
}

/// Run the federation management CLI, returning its exit code.
///
/// This is the headless surface for a node's identity and peer grants: it works
/// before any window exists, and it is the same state a running node loads.
/// Select the federation node profile this process runs.
///
/// The launch flag (`--federation-profile=work`) calls this before the window
/// exists; two app instances on one machine share `settings.toml`, so a
/// per-process switch is what lets the second one run a node of its own.
/// Returns false for a name that cannot be a directory, so the caller can
/// refuse the launch instead of silently falling back to the default node.
pub fn set_federation_profile(name: &str) -> bool {
    if federation::valid_profile(name) {
        federation::set_profile(name);
        true
    } else {
        false
    }
}

/// The subcommands this build answers without opening a window.
///
/// One list feeds three decisions: which bare words are commands rather than a
/// typo in the shell's launch flags, which launches keep their console on
/// Windows, and which dispatch the binary answers before it builds a window.
/// Keeping them in one place is what stops those three from drifting apart.
pub const HEADLESS_COMMANDS: [&str; 6] = ["config", "ext", "federation", "fed", "host", "tui"];

/// The hidden mode a browser engine's guardian runs in.
///
/// A guardian is this same binary started with this argument: it watches the
/// parent's death pipe and stops the launch it owns when that pipe closes. It
/// is not a launch flag and not a command, which is why it is answered before
/// either is parsed.
pub const ENGINE_GUARDIAN_ARG: &str = "--engine-guardian";

/// Run the hidden engine-guardian mode and return its exit code.
///
/// Called only by the binary, before any window or subcommand exists: the
/// guardian is a child process of a launch, not a surface a reader uses.
pub fn engine_guardian_main(args: &[String]) -> i32 {
    browser::engine_guardian(args)
}

/// Start a guardian for every browser engine this process launches.
///
/// The binary turns this on once, before it dispatches any mode, so the window,
/// `bsh host` and `bsh tui` all get the same guarantee: a browser that outlives
/// the process that started it is stopped by a watcher that did not.
pub fn enable_engine_guardian() {
    browser::enable_engine_guardian();
}

/// The first bare argument, when it is not a command this build handles.
///
/// A misspelt subcommand used to fall through to the GUI launch: the app then
/// started a second instance with the DEFAULT federation profile, and the only
/// visible symptom was the data-directory lock warning. A typo is a command
/// error and must be reported as one.
pub fn unknown_launch_command(args: &[String]) -> Option<String> {
    let first = args.first()?;
    if first.starts_with('-') {
        return None;
    }
    if HEADLESS_COMMANDS.contains(&first.as_str()) {
        return None;
    }
    Some(first.clone())
}

/// Run one `bsh federation` command, profile-aware.
///
/// `--profile NAME` (or `-p`) selects which node's files the command reads or
/// writes; without it the saved profile, then `default`. `profiles` lists every
/// node on the machine instead of acting on one.
pub fn federation_cli(args: &[String]) -> i32 {
    let mut out = std::io::stdout();
    // `--profile` (or `-p`) may lead the command, so it is taken out before the
    // command dispatch and every subcommand below is profile-scoped.
    let mut rest: Vec<String> = Vec::with_capacity(args.len());
    let mut requested: Vec<String> = Vec::new();
    let mut grants: Vec<String> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--profile" || arg == "-p" {
            match iter.next() {
                Some(name) => requested.push(name.clone()),
                None => {
                    eprintln!("--profile needs a name");
                    return 2;
                }
            }
        } else if let Some(name) = arg.strip_prefix("--profile=") {
            requested.push(name.to_string());
        } else if arg == "--grant" {
            match iter.next() {
                Some(name) => grants.push(name.clone()),
                None => {
                    eprintln!("--grant needs a capability id");
                    return 2;
                }
            }
        } else if let Some(name) = arg.strip_prefix("--grant=") {
            grants.push(name.to_string());
        } else {
            rest.push(arg.clone());
        }
    }
    for name in &requested {
        if !federation::valid_profile(name) {
            eprintln!(
                "'{name}' is not a valid federation profile name (letters, digits, '-', '_', '.')"
            );
            return 2;
        }
    }
    if let Some(name) = requested.first() {
        federation::set_profile(name);
    }
    let settings = settings::Settings::load();
    let profile = federation::resolve_profile(Some(&settings.global.federation.profile));
    let name = federation::display_name(settings.global.federation.node_name.as_deref(), &profile);
    let command = rest.first().map(String::as_str);
    if command == Some("serve") {
        // One process, one node per profile: repeating --profile runs several.
        let profiles = if requested.is_empty() {
            vec![profile.clone()]
        } else {
            requested.clone()
        };
        return federation::serve(&settings, &profiles);
    }
    if command == Some("pair") {
        let Some(other) = rest.get(1) else {
            eprintln!("pair needs the other profile's name: bsh federation pair <profile>");
            return 2;
        };
        return federation::pair(&federation::dir(), &profile, other, &grants, &mut out);
    }
    if !grants.is_empty() {
        eprintln!("--grant is only meaningful for the pair command");
        return 2;
    }
    if command == Some("profiles") {
        return federation::profiles(
            &federation::dir(),
            settings.global.federation.node_name.as_deref(),
            &mut out,
        );
    }
    federation::command(
        &rest,
        &federation::node_dir_for(&profile),
        Some(&name),
        &mut out,
    )
}

/// Launch the BOS Harness desktop window. Blocks until the window closes.
pub fn run() {
    let dir = settings::dir().join("log");
    std::fs::create_dir_all(&dir).ok();
    logging::auto_init_tracing_in(dir, "bsh");
    // A previous SIGKILL can leave Chromium behind; clean it before the next
    // window, not only when the browser pane is first opened.
    browser::reap_orphans();
    // The federation node starts off the window's path: with the node on by
    // default, opening a Zenoh session must not delay the first frame. A node
    // that cannot start is logged and the app runs without it.
    std::thread::Builder::new()
        .name("bsh-federation".to_string())
        .spawn(|| {
            crate::federation_node::start_from_settings(&crate::settings::Settings::load());
        })
        .ok();
    ui::run(ui::Startup::from_args());
    // The window closed, so no plugin process may outlive it. A bridged plugin is
    // a child this app started; leaving it running would be a leaked process the
    // reader never asked for and cannot see. The sessions are also reconciled on
    // every agent build and reaped by their own `Drop`, so this is the belt to
    // that pair of braces rather than the only guarantee.
    caps::stop_bridge_pool();
    crate::extension::shutdown();
    // The same for the browser engines. Their own `Drop` stops each one, but a
    // handle another thread still holds would otherwise reach the end of the
    // process with a Chromium child alive: this sweep is by the marker's
    // launcher pid, so it stops exactly what this process started.
    browser::stop_engines_at_exit();
}

#[cfg(test)]
mod launch_command_tests {
    use super::unknown_launch_command;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn known_commands_are_not_typos() {
        for value in ["config", "ext", "federation", "fed", "host", "tui"] {
            assert_eq!(unknown_launch_command(&args(&[value])), None, "{value}");
        }
    }

    #[test]
    fn flags_are_not_commands() {
        assert_eq!(unknown_launch_command(&args(&["--settings=tools"])), None);
        assert_eq!(unknown_launch_command(&args(&[])), None);
    }

    #[test]
    fn a_misspelt_command_is_reported() {
        assert_eq!(
            unknown_launch_command(&args(&["federaton", "--profile", "work"])),
            Some("federaton".to_string())
        );
    }
}
