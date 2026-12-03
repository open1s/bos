#!/usr/bin/env bash
# End-to-end verification of browser engine lifecycle on ONE host, without a
# browser.
#
# A stub stands in for the engine: it leads its own process group (the way
# hostkit starts Chromium), carries the launch's profile path on its command
# line (the way `--user-data-dir` does) and has a child inside that group.
#
# The hidden `--engine-guardian` mode is the watcher the binary starts for every
# launch. Its owner holds the write end of the guardian's stdin, so the pipe
# closes however the owner ends - a return from main, an exit call, a signal,
# a crash - and the guardian must then stop the whole engine tree, through its
# group, and reclaim the profile.
#
#   cargo build -p bsh --bin bsh
#   BIN=target/debug/bsh scripts/verify-browser-engines.sh
#
# Exits non-zero if any check fails. Uses a scratch profile under the temp
# directory the guardian resolves markers in, so the reader's own browsers and
# profiles are never touched.

set -uo pipefail

BIN=${BIN:-target/debug/bsh}
if [ ! -x "$BIN" ]; then
    echo "FAIL  $BIN is not an executable: cargo build -p bsh --bin bsh"
    exit 1
fi
if ! command -v perl >/dev/null 2>&1; then
    echo "SKIP  perl puts the engine stub in its own process group, as Chromium is started"
    exit 0
fi
# The real browser, when this host has one. The stub proves the mechanics; a
# real Chromium proves the tree the guardian must take is the one the BROWSER
# builds - a dozen helpers in its group, every one of them naming the launch's
# profile on its command line. Absent, the stub scenarios are the whole check.
chromium_binary() {
    local candidate
    for candidate in "${BSH_CHROMIUM_BIN:-}" \
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
        "/Applications/Chromium.app/Contents/MacOS/Chromium" \
        "$(command -v google-chrome 2>/dev/null)" \
        "$(command -v chromium 2>/dev/null)" \
        "$(command -v chromium-browser 2>/dev/null)"; do
        if [ -n "$candidate" ] && [ -x "$candidate" ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    return 1
}
CHROMIUM=$(chromium_binary) || CHROMIUM=""
# Where a marker's profile lives: the binary resolves one with
# `std::env::temp_dir()`, which takes TMPDIR when it is set and, on macOS,
# falls back to the per-user temp directory rather than /tmp.
temp_dir() {
    if [ -n "${TMPDIR:-}" ]; then
        printf '%s\n' "$TMPDIR"
    elif darwin=$(getconf DARWIN_USER_TEMP_DIR 2>/dev/null) && [ -n "$darwin" ]; then
        printf '%s\n' "$darwin"
    else
        printf '/tmp\n'
    fi
}
TMP=$(temp_dir)
TMP=${TMP%/}
ROOT=$(mktemp -d "$TMP/bsh-engine-verify.XXXXXX") || exit 1
PIDS=()
TOKENS=()
PROFILES=()

cleanup() {
    for pid in ${PIDS[@]:-}; do
        [ -n "$pid" ] && kill -9 "$pid" 2>/dev/null
    done
    for token in ${TOKENS[@]:-}; do
        [ -n "$token" ] && pkill -9 -f -- "$token" 2>/dev/null
    done
    for profile in ${PROFILES[@]:-}; do
        [ -n "$profile" ] && rm -rf "$profile"
    done
    rm -rf "$ROOT"
}
trap cleanup EXIT

pass=0
fail=0
ok() { echo "PASS  $1"; pass=$((pass + 1)); }
bad() { echo "FAIL  $1"; fail=$((fail + 1)); }

wait_for() { # seconds, command...
    local deadline=$((SECONDS + $1))
    shift
    until eval "$*"; do
        [ "$SECONDS" -ge "$deadline" ] && return 1
        sleep 0.2
    done
    return 0
}

# Whether a pid is still a running process. A pid bash has already reaped has
# no state, and a zombie is a process that has ended, so only a live state
# counts as alive.
alive() {
    local state
    state=$(ps -o stat= -p "$1" 2>/dev/null | tr -d ' ')
    [ -n "$state" ] && [ "${state#Z}" = "$state" ]
}

# One launch: <label> <signal the owner dies from>.
#
# Everything a launch would do with a real browser, done with a stub the
# guardian can see in the process table.
scenario() {
    local label=$1 signal=$2
    local marker="bsh-browser-$$-$(date +%s)$RANDOM-1"
    # A marker names a profile directly under the temp directory: that is the
    # path the guardian resolves, and the token it matches on.
    local profile="$TMP/$marker"
    local pipe="$ROOT/$label.owner"
    local ready="$ROOT/$label.ready"
    local held="$ROOT/$label.child"
    mkdir -p "$profile"
    mkfifo "$pipe"
    TOKENS+=("$marker")
    PROFILES+=("$profile")

    # The watcher: this binary, hidden mode, stdin held by the owner.
    "$BIN" --engine-guardian "$marker" <"$pipe" >"$ready" 2>"$ROOT/$label.guardian.log" &
    local guardian=$!
    PIDS+=("$guardian")

    # The owner: holds the guardian's stdin open for as long as it lives.
    bash -c 'exec 9>"$1"; exec sleep 600' _ "$pipe" &
    local owner=$!
    PIDS+=("$owner")

    # The engine: own group, the profile on its command line, a child inside
    # that group - a Chromium's shape.
    perl -e 'setpgrp(0,0); exec @ARGV' \
        sh -c 'sleep 600 & echo $! > "$2"; wait' _ "$profile" "$held" \
        --user-data-dir="$profile" >"$ROOT/$label.engine.log" 2>&1 &
    local engine=$!
    PIDS+=("$engine")

    if ! wait_for 20 "grep -q '^ready' '$ready'"; then
        bad "$label: the guardian reports ready"
        return 1
    fi
    ok "$label: the guardian reports ready"

    if ! wait_for 10 "[ -s '$held' ]"; then
        bad "$label: the engine tree is up"
        return 1
    fi
    local child
    child=$(cat "$held")
    ok "$label: the engine tree is up (root $engine, child $child)"

    kill -"$signal" "$owner" 2>/dev/null
    wait "$owner" 2>/dev/null

    local status=0
    if ! wait_for 20 "! kill -0 $guardian 2>/dev/null"; then
        bad "$label: the guardian exits when the owner is gone"
        return 1
    fi
    wait "$guardian" 2>/dev/null || status=$?
    if [ "$status" -eq 0 ]; then
        ok "$label: the guardian exits clean"
    else
        bad "$label: the guardian exits clean (status $status)"
        cat "$ROOT/$label.guardian.log"
    fi

    if alive "$engine"; then
        bad "$label: the engine root is gone ($engine survived)"
    else
        ok "$label: the engine root is gone"
    fi
    # The child is only reachable through the root's GROUP, so its survival
    # would prove a pid-only kill.
    if alive "$child"; then
        bad "$label: the engine's child is gone ($child survived)"
    else
        ok "$label: the engine's child is gone"
    fi
    if [ -e "$profile" ]; then
        bad "$label: the profile is reclaimed"
    else
        ok "$label: the profile is reclaimed"
    fi
    return 0
}

# A crash in the FORK-TO-EXEC window: the owner dies before its engine has a
# command line of its own.
#
# A real launch forks its engine, and the child still carries the OWNER's argv
# until exec lands. Kill the owner at that instant and the guardian's opening
# table read can legitimately find nothing; the engine only appears a moment
# later, as an orphan. The guardian must still be watching - one clean read is
# not proof - and this scenario fails if that settle is ever removed.
scenario_late() {
    local marker="bsh-browser-$$-$(date +%s)$RANDOM-2"
    local profile="$TMP/$marker"
    local pipe="$ROOT/late.owner"
    local ready="$ROOT/late.ready"
    local held="$ROOT/late.child"
    mkdir -p "$profile"
    mkfifo "$pipe"
    TOKENS+=("$marker")
    PROFILES+=("$profile")

    "$BIN" --engine-guardian "$marker" <"$pipe" >"$ready" 2>"$ROOT/late.guardian.log" &
    local guardian=$!
    PIDS+=("$guardian")
    bash -c 'exec 9>"$1"; exec sleep 600' _ "$pipe" &
    local owner=$!
    PIDS+=("$owner")
    if ! wait_for 20 "grep -q '^ready' '$ready'"; then
        bad "late: the guardian reports ready"
        return 1
    fi
    ok "late: the guardian reports ready"

    # The owner goes FIRST, and the engine's exec only lands afterwards.
    kill -9 "$owner" 2>/dev/null
    wait "$owner" 2>/dev/null
    sleep 0.03
    perl -e 'setpgrp(0,0); exec @ARGV' \
        sh -c 'sleep 600 & echo $! > "$2"; wait' _ "$profile" "$held" \
        --user-data-dir="$profile" >"$ROOT/late.engine.log" 2>&1 &
    local engine=$!
    PIDS+=("$engine")
    if ! wait_for 10 "[ -s '$held' ]"; then
        bad "late: the engine appeared after the owner died"
        return 1
    fi
    ok "late: the engine appeared after the owner died"

    local status=0
    if ! wait_for 20 "! kill -0 $guardian 2>/dev/null"; then
        bad "late: the guardian settles and exits"
        return 1
    fi
    wait "$guardian" 2>/dev/null || status=$?
    if [ "$status" -eq 0 ]; then
        ok "late: the guardian exits clean"
    else
        bad "late: the guardian exits clean (status $status)"
        cat "$ROOT/late.guardian.log"
    fi
    local child
    child=$(cat "$held" 2>/dev/null)
    if alive "$engine"; then
        bad "late: the engine root is gone ($engine survived)"
    else
        ok "late: the engine root is gone"
    fi
    if [ -n "$child" ] && alive "$child"; then
        bad "late: the engine's child is gone ($child survived)"
    else
        ok "late: the engine's child is gone"
    fi
    if [ -e "$profile" ]; then
        bad "late: the profile is reclaimed"
    else
        ok "late: the profile is reclaimed"
    fi
}

# The real Chromium, when this host has one.
#
# The stub is a tree of two; a browser is a tree of a dozen, in a group the
# BROWSER built, every one of them naming the launch's profile while the
# launch's owner is SIGKILLed. Nothing may name the profile afterwards, and the
# profile itself must be gone.
scenario_chromium() {
    if [ -z "$CHROMIUM" ]; then
        echo "SKIP  no Chrome or Chromium on this host: the stub scenarios cover the kill path"
        return 0
    fi
    local marker="bsh-browser-$$-$(date +%s)$RANDOM-3"
    local profile="$TMP/$marker"
    local pipe="$ROOT/chromium.owner"
    local ready="$ROOT/chromium.ready"
    mkdir -p "$profile"
    mkfifo "$pipe"
    TOKENS+=("$marker")
    PROFILES+=("$profile")

    "$BIN" --engine-guardian "$marker" <"$pipe" >"$ready" 2>"$ROOT/chromium.guardian.log" &
    local guardian=$!
    PIDS+=("$guardian")
    bash -c 'exec 9>"$1"; exec sleep 600' _ "$pipe" &
    local owner=$!
    PIDS+=("$owner")
    if ! wait_for 20 "grep -q '^ready' '$ready'"; then
        bad "chromium: the guardian reports ready"
        return 1
    fi
    ok "chromium: the guardian reports ready"

    perl -e 'setpgrp(0,0); exec @ARGV' "$CHROMIUM" \
        --headless=new --remote-debugging-port=0 \
        --remote-debugging-address=127.0.0.1 \
        --user-data-dir="$profile" --no-first-run --no-default-browser-check \
        --disable-gpu about:blank >"$ROOT/chromium.engine.log" 2>&1 &
    local engine=$!
    PIDS+=("$engine")
    # `grep -q` would close the pipe on its first match and, under `pipefail`,
    # turn that match into a SIGPIPE failure from `ps`, so every reader below
    # consumes the whole listing.
    if ! wait_for 40 "ps -axo command= | grep -F -- '--user-data-dir=$profile' | grep -v grep >/dev/null"; then
        bad "chromium: the real engine is up"
        cat "$ROOT/chromium.engine.log"
        return 1
    fi
    local holders
    holders=$(ps -axo command= | grep -F -- "$profile" | grep -v grep | wc -l | tr -d ' ')
    ok "chromium: the real engine is up ($holders process(es) naming its profile)"

    kill -9 "$owner" 2>/dev/null
    wait "$owner" 2>/dev/null
    local status=0
    if ! wait_for 30 "! kill -0 $guardian 2>/dev/null"; then
        bad "chromium: the guardian exits when the owner is gone"
        return 1
    fi
    wait "$guardian" 2>/dev/null || status=$?
    if [ "$status" -eq 0 ]; then
        ok "chromium: the guardian exits clean"
    else
        bad "chromium: the guardian exits clean (status $status)"
        cat "$ROOT/chromium.guardian.log"
    fi
    local left
    left=$(ps -axo pid=,command= | grep -F -- "$profile" | grep -v grep | wc -l | tr -d ' ')
    if [ "$left" -eq 0 ]; then
        ok "chromium: no process names the profile"
    else
        bad "chromium: $left process(es) still name the profile"
        ps -axo pid=,ppid=,pgid=,rss=,command= | grep -F -- "$profile" | grep -v grep
    fi
    if alive "$engine"; then
        bad "chromium: the engine root is gone ($engine survived)"
    else
        ok "chromium: the engine root is gone"
    fi
    if [ -e "$profile" ]; then
        bad "chromium: the profile is reclaimed"
    else
        ok "chromium: the profile is reclaimed"
    fi
}

echo "== abnormal exit: the owner is SIGKILLed =="
scenario killed 9

echo "== normal exit: the owner is SIGTERMed =="
scenario termed 15

echo "== a crash before the engine had its own command line: the owner is gone first =="
scenario_late

echo "== a crash of a REAL Chromium tree =="
scenario_chromium

echo "== the guardian refuses a name that is not a marker =="
if "$BIN" --engine-guardian bsh-browser-notes </dev/null >/dev/null 2>"$ROOT/refuse.log"; then
    bad "a name that is not a marker is refused"
else
    ok "a name that is not a marker is refused"
fi

echo
echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ]
