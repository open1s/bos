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
#   FERRIS_VSCODE_TEST_WORKSPACE=$PWD tools/vscode-extension-smoke.sh --listed
#
# `--listed` prints the discovered extensions and their smoke command, then
# exits. `FERRIS_VSCODE_SMOKE_VERBOSE=1` prints why an extension failed.

set -uo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)
extensions_root=${VSCODE_EXTENSIONS_ROOT:-$HOME/.vscode/extensions}
workspace=${FERRIS_VSCODE_TEST_WORKSPACE:-$repo_root}

if [ $# -gt 0 ] && [ "$1" != "--listed" ]; then
    targets=("$@")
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

pass=0
fail=0
printf '%-52s %-12s %-9s %s\n' extension result unhandled unrecorded
for target in "${targets[@]}"; do
    name=$(basename "$target")
    command=$(command_for "$target")
    if [ -z "$command" ]; then
        printf '%-52s %-12s %s\n' "$name" skipped "no contributed command"
        continue
    fi
    log=$(FERRIS_VSCODE_TEST_PATH="$target" \
          FERRIS_VSCODE_TEST_WORKSPACE="$workspace" \
          FERRIS_VSCODE_TEST_COMMAND="$command" \
          FERRIS_VSCODE_TEST_FULL_LOG=1 \
          cargo test -p ferris-runtime --lib \
          vscode::tests::activates_a_real_vscode_extension_when_a_path_is_given \
          -- --exact --nocapture 2>&1)
    unhandled=$(printf '%s\n' "$log" | grep -c 'unhandled MainThread request')
    unrecorded=$(printf '%s\n' "$log" | grep -c '^    "[0-9]* MainThread')
    if printf '%s\n' "$log" | grep -qE 'test result: ok. 1 passed'; then
        result=activated
        pass=$((pass + 1))
    else
        result=FAILED
        fail=$((fail + 1))
    fi
    printf '%-52s %-12s %-9s %s\n' "$name" "$result" "$unhandled" "$unrecorded"
    if [ "$result" = FAILED ] && [ -n "${FERRIS_VSCODE_SMOKE_VERBOSE:-}" ]; then
        printf '%s\n' "$log" | grep -E 'unhandled|^    "|panicked|Error:|error:' | head -20
    fi
done

echo
echo "activated: $pass  failed: $fail  (workspace: $workspace)"
[ "$fail" -eq 0 ]
