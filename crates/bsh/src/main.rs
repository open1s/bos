//! BOS Harness: the native desktop application.
//!
//! All of the work lives in the library target so the shell can be exercised
//! without a display; this binary is only the entry point.

/// Hide the console window Windows gives a console-subsystem binary when it
/// is launched as a GUI.
///
/// Explorer starts a console-subsystem process with a fresh console of its
/// own, which is the window users see behind BSH. Started from an existing
/// terminal, the console also has the shell attached, and hiding it would hide
/// the user's terminal - so only a one-process console is hidden. CLI
/// invocations (the headless subcommands, `--help`) keep their console either
/// way.
#[cfg(windows)]
fn hide_launch_console() {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleProcessList(process_list: *mut u32, count: u32) -> u32;
        fn GetConsoleWindow() -> *mut c_void;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn ShowWindow(window: *mut c_void, command: i32) -> i32;
    }

    const SW_HIDE: i32 = 0;

    // SAFETY: the buffer holds two entries and the API writes at most `count`;
    // a null window means there is no console, and ShowWindow accepts any HWND.
    unsafe {
        let mut processes = [0_u32; 2];
        let attached = GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32);
        if attached != 1 {
            return;
        }
        let window = GetConsoleWindow();
        if !window.is_null() {
            ShowWindow(window, SW_HIDE);
        }
    }
}

/// Take `--federation-profile NAME` / `--federation-profile=NAME` out of the
/// launch arguments.
///
/// The flag selects which federation node profile this process runs, so a
/// second instance on one machine is a second node instead of a refusal from
/// the first one's locked data directory.
fn split_profile_flag(args: &[String]) -> (Vec<String>, Option<String>) {
    let mut rest = Vec::with_capacity(args.len());
    let mut profile = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(name) = arg.strip_prefix("--federation-profile=") {
            profile = Some(name.to_string());
        } else if arg == "--federation-profile" {
            profile = iter.next().cloned();
        } else {
            rest.push(arg.clone());
        }
    }
    (rest, profile)
}

fn main() {
    let (args, profile) = split_profile_flag(&std::env::args().skip(1).collect::<Vec<_>>());
    // The engine guardian is answered first and without any other setup: it is
    // this binary watching an engine its owner may never get to clean up. It
    // takes no options, opens no window and logs nothing but its own failure.
    if args
        .first()
        .is_some_and(|arg| arg == bsh::ENGINE_GUARDIAN_ARG)
    {
        std::process::exit(bsh::engine_guardian_main(&args[1..]));
    }
    // Every mode below can launch a browser engine, so every mode starts each
    // launch watched: a guardian outlives the process that started it and
    // stops the engine when the owner dies, however it dies.
    bsh::enable_engine_guardian();
    if let Some(name) = profile
        && !bsh::set_federation_profile(&name)
    {
        eprintln!(
            "'{name}' is not a valid federation profile name (letters, digits, '-', '_', '.')"
        );
        std::process::exit(2);
    }
    // A GUI launch from Explorer should not leave a console window behind it.
    // A CLI invocation needs that console for its own output.
    #[cfg(windows)]
    {
        let cli = args
            .first()
            .is_some_and(|arg| bsh::HEADLESS_COMMANDS.contains(&arg.as_str()))
            || args.iter().any(|arg| arg == "--help" || arg == "-h");
        if !cli {
            hide_launch_console();
        }
    }
    // The extension CLI is answered before any window exists. It is a
    // developer surface with its own help, so it owns every argument after
    // `ext`, including --help.
    if args.first().is_some_and(|arg| arg == "ext") {
        std::process::exit(bsh::extension_cli(&args[1..]));
    }
    // Federation management is headless too: a node's identity and peer grants
    // are files, and managing them must not require a window.
    if args
        .first()
        .is_some_and(|arg| arg == "federation" || arg == "fed")
    {
        std::process::exit(bsh::federation_cli(&args[1..]));
    }
    // The runtime pair is headless too, and it lives in this binary so a
    // checkout builds one executable: `bsh host` runs a detached authority,
    // `bsh tui` attaches to one - and starts one in its own process when the
    // data directory has none (RFC-011/RFC-015).
    if args.first().is_some_and(|arg| arg == "host") {
        std::process::exit(bsh::runtime_host_main(&args[1..]));
    }
    if args.first().is_some_and(|arg| arg == "tui") {
        std::process::exit(bsh::runtime_tui_main(&args[1..]));
    }
    // Writing `host.toml` is a file operation with no display, and it is the
    // documented answer to "no model configured" on a fresh machine, so the
    // command that does it is answered before a window can exist.
    if args.first().is_some_and(|arg| arg == "config") {
        std::process::exit(bsh::runtime_config_main(&args[1..]));
    }
    // `bsh acp` is the editor's interface: an ACP client (Zed, Neovim, ...)
    // starts it as a child process and speaks JSON-RPC over stdin/stdout.
    if args.first().is_some_and(|arg| arg == "acp") {
        std::process::exit(bsh::runtime_acp_main(&args[1..]));
    }
    // --help is answered here so it works without opening a window.
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!(
            "bsh - BOS Harness\n\nUSAGE: bsh [--settings[=SECTION]] [--panel=PANE] [--browser=URL] [--federation-profile=NAME]\n       bsh ext <command> [options]\n       bsh federation [--profile NAME] <command> [options]\n       bsh host [options]\n       bsh tui [options]
       bsh acp [options]
       bsh config [options]\n\n  --settings  open the settings dialog on launch\n  SECTION     a rail cell - account | vault | general | models | web-search |\n              extensions | agent-presets - or a hosted view: tools |\n              plugin-inventory | shell | agent-loop | mcp | archived-sessions |\n              workspaces | context | plugins | automation | policy | extensions\n              (default: account)\n  --panel     open a right-hand pane on launch: files | terminal | diff |
              browser | extensions | federation | tasks | memory
  --browser   open the Browser pane on URL (http or https)
  --federation-profile NAME
              run this instance's federation node under NAME, so several BSH
              instances on one machine are several nodes\n  ext         run the extension developer CLI; bsh ext help for the commands
  federation  manage this node's identity and peer grants; bsh federation help\n  host        run the Runtime Host - sessions, executions, approvals and\n              durable state served over local IPC; bsh host --help\n  tui         run the terminal interface; it attaches to a running Host or\n              starts one itself; bsh tui --help\n  acp         run the Agent Client Protocol agent an editor drives; bsh acp --help\n  config      write template settings.toml and host.toml where the window and\n              bsh read them - the fix for \"no model configured\" on a fresh\n              machine; bsh config --help"
        );
        return;
    }
    // A bare word that is not a subcommand is a typo, not a launch. Without
    // this check the app starts a second GUI with the default federation
    // profile, and the only visible symptom is the data-directory lock warning.
    if let Some(command) = bsh::unknown_launch_command(&args) {
        eprintln!("bsh: unknown command '{command}'");
        if command.starts_with("federat") {
            eprintln!("  did you mean: bsh federation --profile NAME <status|serve|pair|profiles>");
        } else {
            eprintln!(
                "  commands: bsh ext <command> | bsh federation <command> | bsh host | bsh tui | bsh config"
            );
        }
        eprintln!("  run bsh --help for the launch flags");
        std::process::exit(2);
    }
    bsh::run();
}
