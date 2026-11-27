//! What a turn's tool facts prove about a goal's progress.
//!
//! The window and the Host both need the same answer to "did this work change
//! the workspace, and has a later check covered that change?" - the goal's
//! change-then-verify gate. The predicates live here so a turn run in either
//! interface is judged by one implementation.

use crate::model::ToolEvent;

/// A tool that changes a workspace file.
pub(crate) fn is_edit_tool(name: &str) -> bool {
    matches!(
        name,
        "write_file" | "edit_file" | "patch" | "apply_patch" | "sed"
    )
}

/// The command a bash call ran, lowered, or empty when its arguments do not
/// parse.
fn command_of(args: &str) -> String {
    serde_json::from_str::<serde_json::Value>(args)
        .ok()
        .and_then(|value| {
            value
                .get("command")
                .and_then(|cmd| cmd.as_str())
                .map(str::to_lowercase)
        })
        .unwrap_or_default()
}

/// Whether a bash call's command is the project's own check.
///
/// The match is by RUNNER, not by one fixed sentence: `cargo nextest`, a
/// workspace script, `npm run lint`, `just check` are all checks. A project
/// whose command is none of them names it in `verify_command`, which matches
/// exactly.
pub(crate) fn command_is_check(args: &str, custom: Option<&str>) -> bool {
    let command = command_of(args);
    if command.is_empty() {
        return false;
    }
    if let Some(custom) = custom.map(str::trim).filter(|custom| !custom.is_empty())
        && command.contains(&custom.to_lowercase())
    {
        return true;
    }
    let verb = |word: &str| {
        command
            .split_whitespace()
            .any(|token| token == word || token.starts_with(&format!("{word}:")))
    };
    let runners = [
        "cargo",
        "npm",
        "pnpm",
        "yarn",
        "bun",
        "deno",
        "go",
        "pytest",
        "python",
        "uv",
        "make",
        "just",
        "task",
        "mvn",
        "gradle",
        "./gradlew",
        "dotnet",
        "swift",
        "xcodebuild",
        "ctest",
        "meson",
        "bazel",
        "hatch",
        "tox",
        "nox",
        "phpunit",
        "rspec",
        "mix",
    ];
    let starts_with_runner = runners
        .iter()
        .any(|runner| command.trim_start().starts_with(runner));
    let check_word = verb("test")
        || verb("tests")
        || verb("check")
        || verb("lint")
        || verb("clippy")
        || verb("verify")
        || verb("nextest")
        || verb("pytest");
    if starts_with_runner && check_word {
        return true;
    }
    // A project script: `./scripts/check.sh`, `bash tools/verify`, `make` with
    // no word still runs the project's default target and counts.
    let first = command.split_whitespace().next().unwrap_or_default();
    let script = first.contains("test")
        || first.contains("check")
        || first.contains("verify")
        || first.contains("lint");
    let bare_runner = matches!(command.trim(), "make" | "just" | "ctest" | "pytest");
    script || bare_runner
}

/// Whether a bash call's command writes a workspace file.
///
/// The prompt forbids this path, but a round that used it still CHANGED the
/// workspace; counting it as "no change" would block an honest round.
pub(crate) fn command_is_edit(args: &str) -> bool {
    let command = command_of(args);
    if command.is_empty() {
        return false;
    }
    let explicit = [
        "sed -i",
        "perl -i",
        "tee ",
        "cat >",
        "<<",
        "git apply",
        "git checkout --",
        "git restore",
        "git reset --hard",
        "patch ",
        "mv ",
        "cp ",
        "rm ",
        "touch ",
        "mkdir ",
        "truncate ",
        "ln ",
        "install ",
        "cargo fmt",
        "rustfmt",
        "gofmt -w",
        "prettier --write",
        "prettier -w",
        "eslint --fix",
        "black ",
        "isort ",
        "clang-format -i",
        "dprint fmt",
        "ruff format",
        "deno fmt",
    ];
    if explicit.iter().any(|mark| command.contains(mark)) {
        return true;
    }
    // A language one-liner writes without any shell marker; name the calls
    // that write, not the whole interpreter (an import-heavy reader must not
    // count).
    let python_writes = [
        "write_text",
        "write_bytes",
        "os.remove",
        "os.rename",
        "os.replace",
        "shutil.",
        "subprocess",
        "os.system",
        "json.dump",
        "toml.dump",
        "yaml.dump",
    ]
    .iter()
    .any(|write| command.contains(write));
    // `open(...)` alone can read; a write mode literal in the same one-liner is
    // what makes it an edit.
    let python_open_write = command.contains("open(")
        && ["'w'", "\"w\"", "'a'", "\"a\"", "'x'", "\"x\"", "'+'"]
            .iter()
            .any(|mode| command.contains(mode));
    if command.contains("python") && (python_writes || python_open_write) {
        return true;
    }
    if (command.contains("node") || command.contains("bun") || command.contains("deno"))
        && [
            "writefile",
            "writefilesync",
            "appendfile",
            "unlink",
            "rename",
            "mkdir",
            "rmdir",
            "copyfile",
            "shelljs",
        ]
        .iter()
        .any(|write| command.contains(write))
    {
        return true;
    }
    redirect_writes_workspace(&command)
}

/// Whether a shell redirect names a workspace file rather than a log, a
/// temporary file or the null device. `cargo test > /tmp/log` is the check, not
/// an edit; `cargo test > out.txt` wrote a file.
fn redirect_writes_workspace(command: &str) -> bool {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    for (index, token) in tokens.iter().enumerate() {
        if !matches!(
            *token,
            ">" | ">>" | "1>" | "1>>" | "2>" | "2>>" | "&>" | "&>>"
        ) {
            continue;
        }
        let Some(target) = tokens.get(index + 1) else {
            continue;
        };
        let target = target.trim_matches('"').trim_matches('\'');
        if target.starts_with("/dev/")
            || target.starts_with("/tmp/")
            || target.starts_with("$TMPDIR")
            || target.eq_ignore_ascii_case("nul")
            || matches!(
                std::path::Path::new(target)
                    .extension()
                    .and_then(|ext| ext.to_str()),
                Some("log" | "jsonl" | "out" | "err" | "tmp")
            )
        {
            continue;
        }
        return true;
    }
    false
}

/// Whether one turn's tool events include a successful workspace edit.
pub(crate) fn edits(tools: &[ToolEvent]) -> bool {
    tools.iter().any(|tool| {
        let changes =
            is_edit_tool(&tool.name) || (tool.name == "bash" && command_is_edit(&tool.args));
        changes
            && tool
                .output
                .as_deref()
                .is_some_and(|output| !react::tool::ToolResult::text_is_error(output))
    })
}

/// Whether one turn's tool events include a successful project check.
pub(crate) fn verified(tools: &[ToolEvent], custom: Option<&str>) -> bool {
    tools.iter().any(|tool| {
        tool.name == "bash"
            && tool
                .output
                .as_deref()
                .is_some_and(|output| !react::tool::ToolResult::text_is_error(output))
            && command_is_check(&tool.args, custom)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runner_check_is_recognised_but_a_log_redirect_is_not_an_edit() {
        assert!(command_is_check(r#"{"command":"cargo test -p bsh"}"#, None));
        assert!(command_is_check(
            r#"{"command":"just check"}"#,
            Some("just check")
        ));
        assert!(!command_is_check(r#"{"command":"echo hi"}"#, None));
        assert!(!command_is_edit(
            r#"{"command":"cargo test > /tmp/out.log"}"#,
        ));
        assert!(command_is_edit(r#"{"command":"cargo test > notes.txt"}"#,));
        assert!(!command_is_edit(r#"{"command":"cargo test"}"#));
        assert!(is_edit_tool("write_file"));
        assert!(!is_edit_tool("read_file"));
    }
}
