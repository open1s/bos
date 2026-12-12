//! Standalone multi-interface Runtime Host.

#![allow(dead_code)]

pub(crate) mod agent_exec;
pub(crate) mod audit;
pub(crate) mod audit_count;
pub(crate) mod audit_view;
pub(crate) mod authz;
pub(crate) mod cli;
pub(crate) mod client;
pub(crate) mod clock;
pub(crate) mod compaction;
pub(crate) mod config;
pub(crate) mod context_prepare;
pub(crate) mod contract;
pub(crate) mod embed;
pub(crate) mod endpoint;
pub(crate) mod executor;
pub(crate) mod format;
pub(crate) mod goal_evidence;
pub(crate) mod grammar;
pub(crate) mod host;
pub(crate) mod ids;
pub(crate) mod journal;
pub(crate) mod projection;
pub(crate) mod prompt_facts;
pub(crate) mod queue;
pub(crate) mod review;
pub(crate) mod server;
pub(crate) mod session_repo;
#[cfg(test)]
pub(crate) mod test_support;
pub(crate) mod transcript;
pub(crate) mod turn;
pub(crate) mod turn_core;
pub(crate) mod turn_io;
pub(crate) mod workspace_record;

use std::io::Write;

/// The tool whose call replaces the model's working plan.
pub(crate) const PLAN_TOOL: &str = "update_plan";

/// Entry point of `bsh host`, the standalone Runtime Host subcommand.
pub fn host_main(args: &[String]) -> i32 {
    cli::host_main(args)
}

/// Entry point of `bsh tui`, the terminal client.
pub fn tui_main(args: &[String]) -> i32 {
    cli::tui_main(args)
}

/// Entry point of `bsh acp`, the Agent Client Protocol agent (stdio).
pub fn acp_main(args: &[String]) -> i32 {
    cli::acp_main(args)
}

/// Entry point of `bsh config`, the template writer for `settings.toml` and
/// `host.toml`.
pub fn config_main(args: &[String]) -> i32 {
    cli::config_main(args)
}

/// Print one line to stderr; shared by the binaries so both report the same
/// way when the Host is unreachable.
pub(crate) fn report(message: impl std::fmt::Display) {
    let _ = writeln!(std::io::stderr(), "bsh: {message}");
}
