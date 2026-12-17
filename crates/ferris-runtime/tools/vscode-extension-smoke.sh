#!/usr/bin/env bash
#
# Activate real, installed VS Code extensions under the Ferris runtime.
#
# The integration test in `src/vscode.rs` is the authoritative check that the
# MainThread surface is complete: it fails when the extension host sends a
# request nothing records. This script runs that test once per extension so a
# gap shows up as a named extension instead of an abstract missing method.
#
# Usage:
#   tools/vscode-extension-smoke.sh                     # every extension under ~/.vscode/extensions
#   tools/vscode-extension-smoke.sh publisher.name-1.2.3 ...
#   tools/vscode-extension-smoke.sh --listed            # print discovered extensions and commands
#   FERRIS_VSCODE_TEST_WORKSPACE=$PWD tools/vscode-extension-smoke.sh
#
# Named targets resolve as paths or as directory names under VSCODE_EXTENSIONS_ROOT.
#
# Environment:
#   VSCODE_EXTENSIONS_ROOT          directory to scan (default ~/.vscode/extensions)
#   FERRIS_VSCODE_TEST_WORKSPACE    workspace root the runtime serves (default repo root)
#   FERRIS_VSCODE_SMOKE_LOG_DIR     keep one log per extension in this directory
#   FERRIS_VSCODE_TEST_ARGUMENTS    JSON array of arguments for the smoke command
#
# The smoke command is the extension's first contributed command, run without
# arguments. An extension that contributes no command is still activated and
# checked against the MainThread completeness gate. Many commands need editor
# state or arguments, so a command error is reported in its own column and does
# not fail the run; activation, the MainThread completeness gate and unhandled
# requests do.

set -uo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)
extensions_root=${VSCODE_EXTENSIONS_ROOT:-$HOME/.vscode/extensions}
workspace=${FERRIS_VSCODE_TEST_WORKSPACE:-$repo_root}
log_dir=${FERRIS_VSCODE_SMOKE_LOG_DIR:-}

if [ $# -gt 0 ] && [ "$1" != "--listed" ]; then
    targets=()
    for argument in "$@"; do
        if [ -d "$argument" ]; then
            targets+=("$argument")
        else
            targets+=("$extensions_root/$argument")
        fi
    done
else
    targets=()
    while IFS= read -r entry; do
        targets+=("$entry")
    done < <(find "$extensions_root" -maxdepth 1 -mindepth 1 -type d ! -name '.*' | sort)
fi

command_for() {
    python3 - "$1/package.json" 2>/dev/null <<'PY'
import json, sys
try:
    package = json.load(open(sys.argv[1]))
except Exception:
    sys.exit(0)
commands = (package.get("contributes") or {}).get("commands") or []
if commands and isinstance(commands[0], dict):
    print(commands[0].get("command", ""))
PY
}

if [ "${1:-}" = "--listed" ]; then
    for target in "${targets[@]}"; do
        printf '%-52s %s\n' "$(basename "$target")" "$(command_for "$target")"
    done
    exit 0
fi

cd "$repo_root" || exit 1
cargo test -p ferris-runtime --lib --no-run >/dev/null 2>&1 || {
    echo "ferris-runtime tests do not build" >&2
    exit 1
}
[ -n "$log_dir" ] && mkdir -p "$log_dir"

pass=0
fail=0
command_errors=0
printf '%-52s %-9s %-8s %-9s %s\n' extension activate command unhandled unrecorded
for target in "${targets[@]}"; do
    name=$(basename "$target")
    command=$(command_for "$target")
    environment=(
        "FERRIS_VSCODE_TEST_PATH=$target"
        "FERRIS_VSCODE_TEST_WORKSPACE=$workspace"
        "FERRIS_VSCODE_TEST_ALLOW_COMMAND_ERROR=1"
        "FERRIS_VSCODE_TEST_FULL_LOG=1"
    )
    if [ -n "$command" ]; then
        environment+=("FERRIS_VSCODE_TEST_COMMAND=$command")
    fi
    log=$(env "${environment[@]}" \
          cargo test -p ferris-runtime --lib \
          vscode::tests::activates_a_real_vscode_extension_when_a_path_is_given \
          -- --exact --nocapture 2>&1)
    [ -n "$log_dir" ] && printf '%s\n' "$log" > "$log_dir/$name.log"
    unhandled=$(printf '%s\n' "$log" | grep -c 'FULL unhandled MainThread request')
    unrecorded=$(printf '%s\n' "$log" | sed -n '/the host sent requests/,/^]/p' | grep -c '^ *"[0-9]')
    if [ -z "$command" ]; then
        outcome=-
    elif printf '%s\n' "$log" | grep -q '^command error: '; then
        outcome=err
        command_errors=$((command_errors + 1))
    else
        outcome=ok
    fi
    if printf '%s\n' "$log" | grep -qE 'test result: ok\. 1 passed'; then
        activated=yes
        pass=$((pass + 1))
    else
        activated=FAILED
        fail=$((fail + 1))
        if printf '%s\n' "$log" | grep -q 'activate: Runtime'; then
            outcome=activate
        fi
    fi
    printf '%-52s %-9s %-8s %-9s %s\n' "$name" "$activated" "$outcome" "$unhandled" "$unrecorded"
    if [ "$activated" = FAILED ] && [ -n "${FERRIS_VSCODE_SMOKE_VERBOSE:-}" ]; then
        printf '%s\n' "$log" | grep -E 'panicked|^    "[0-9]|command error:|activate: Runtime' | head -12
    fi
done

echo
echo "activated: $pass  failed: $fail  command errors: $command_errors  (workspace: $workspace)"
[ "$fail" -eq 0 ]
