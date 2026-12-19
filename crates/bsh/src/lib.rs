//! BOS Harness - a native desktop harness for the BOS agent framework.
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
/// The addressable agents of one process and the inboxes between them.
pub(crate) mod mailbox;
pub(crate) mod market;
pub(crate) mod mcp;
pub(crate) mod memory_capture;
pub(crate) mod memory_scope;
pub(crate) mod model;
// The workspace model tune (`MODEL.md`) and the skill tune that outranks it.
pub(crate) mod model_tune;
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
pub(crate) mod runtime;
pub(crate) mod schedule;
pub(crate) mod sed;
pub(crate) mod session_access;
pub(crate) mod session_view;
pub(crate) mod settings;
pub(crate) mod skill_invocation;
pub(crate) mod state;
pub(crate) mod store;
pub(crate) mod subagent;
pub(crate) mod task_tools;
pub(crate) mod terminal;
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
pub fn extension_cli(args: &[String]) -> i32 {
    extension::cli(args)
}

/// Run `bsh host`, the standalone Runtime Host (RFC-011).
pub fn runtime_host_main(args: &[String]) -> i32 {
    runtime::host_main(args)
}

/// Run `bsh acp`, the Agent Client Protocol agent an IDE drives.
pub fn runtime_acp_main(args: &[String]) -> i32 {
    runtime::acp_main(args)
}

/// Run `bsh tui`, the terminal client of a Runtime Host (RFC-015).
pub fn runtime_tui_main(args: &[String]) -> i32 {
    runtime::tui_main(args)
}

/// Run `bsh config`, the template writer for both configuration files.
pub fn runtime_config_main(args: &[String]) -> i32 {
    runtime::config_main(args)
}

/// Run the federation management CLI, returning its exit code.
pub fn set_federation_profile(name: &str) -> bool {
    if federation::valid_profile(name) {
        federation::set_profile(name);
        true
    } else {
        false
    }
}

/// The subcommands this build answers without opening a window.
pub const HEADLESS_COMMANDS: [&str; 6] = ["config", "ext", "federation", "fed", "host", "tui"];

/// The hidden mode a browser engine's guardian runs in.
pub const ENGINE_GUARDIAN_ARG: &str = "--engine-guardian";

/// Run the hidden engine-guardian mode and return its exit code.
pub fn engine_guardian_main(args: &[String]) -> i32 {
    browser::engine_guardian(args)
}

/// Start a guardian for every browser engine this process launches.
pub fn enable_engine_guardian() {
    browser::enable_engine_guardian();
}

/// The first bare argument, when it is not a command this build handles.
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
    std::thread::Builder::new()
        .name("bsh-federation".to_string())
        .spawn(|| {
            crate::federation_node::start_from_settings(&crate::settings::Settings::load());
        })
        .ok();
    ui::run(ui::Startup::from_args());
    caps::stop_bridge_pool();
    crate::extension::shutdown();
    browser::stop_engines_at_exit();
}

/// Lift the soft descriptor cap inherited from the test runner to the hard
/// limit. One test binary hosts thousands of headless GPUI tests, each opening
/// watchers and platform descriptors that outlive the test body; the macOS
/// default soft limit (256) is exhausted mid-run and unrelated tests fail.
#[cfg(test)]
pub(crate) fn raise_fd_limit() {
    #[cfg(unix)]
    {
        use std::sync::OnceLock;
        static ONCE: OnceLock<()> = OnceLock::new();
        ONCE.get_or_init(|| {
            // SAFETY: both calls receive a valid rlimit pointer for the current
            // process; a failure leaves the inherited limit in place.
            unsafe {
                let mut limit = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
                    return;
                }
                let target = limit.rlim_max;
                if target > limit.rlim_cur {
                    let raised = libc::rlimit {
                        rlim_cur: target,
                        rlim_max: target,
                    };
                    let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &raised);
                }
            }
        });
    }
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
