#!/usr/bin/env bash
# End-to-end release gate for the terminal interface.
#
# Boots a standalone Runtime Host, boots `bsh tui` against it on a real PTY,
# asserts that the client attached and painted its frame, sends Ctrl-D, and
# asserts the client exited cleanly while the Host kept running. This is the
# platform gate TUI-R001/TUI-042 ask for: attach, render, exit, and Host
# survival are one scripted pass, not two separate unit suites.
#
# Usage:
#   scripts/ci/tui-release-gate.sh
#   BSH_BIN=/path/to/bsh scripts/ci/tui-release-gate.sh
#
# The script is POSIX-flavoured (pty + process signalling) and is verified on
# macOS; Linux is expected to pass through the same Python pty API, and Windows
# needs a ConPTY equivalent and is not claimed. See docs/tui/gap-analysis.md.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BIN="${BSH_BIN:-$ROOT/target/debug/bsh}"

if [[ -z "${BSH_BIN:-}" ]]; then
  # The gate must exercise this working copy, not whatever binary a previous
  # run left behind, so the default binary is rebuilt incrementally.
  echo "tui-release-gate: building $BIN" >&2
  (cd "$ROOT" && cargo build -p bsh)
fi
if [[ ! -x "$BIN" ]]; then
  echo "tui-release-gate: $BIN is not executable" >&2
  exit 1
fi

DATA="$(mktemp -d "${TMPDIR:-/tmp}/bsh-tui-gate-data.XXXXXX")"
WS="$(mktemp -d "${TMPDIR:-/tmp}/bsh-tui-gate-ws.XXXXXX")"
HOST_PID=""
client_out="$DATA/tui.out"

cleanup() {
  if [[ -n "$HOST_PID" ]]; then
    kill "$HOST_PID" 2>/dev/null || true
    wait "$HOST_PID" 2>/dev/null || true
  fi
  rm -rf "$DATA" "$WS"
}
trap cleanup EXIT

"$BIN" host --echo --data-dir "$DATA" --workspace "$WS" >"$DATA/host.log" 2>&1 &
HOST_PID=$!

for _ in $(seq 1 100); do
  [[ -f "$DATA/runtime.json" ]] && break
  if ! kill -0 "$HOST_PID" 2>/dev/null; then
    echo "tui-release-gate: host exited during startup" >&2
    cat "$DATA/host.log" >&2
    exit 1
  fi
  sleep 0.1
done
if [[ ! -f "$DATA/runtime.json" ]]; then
  echo "tui-release-gate: host did not publish runtime.json" >&2
  cat "$DATA/host.log" >&2
  exit 1
fi

python3 - "$BIN" "$DATA" "$WS" "$client_out" <<'PY'
import fcntl
import os
import pty
import select
import signal
import struct
import sys
import termios
import time

binary, data_dir, workspace, capture = sys.argv[1:5]
pid, fd = pty.fork()
if pid == 0:
    os.execv(
        binary,
        [binary, "tui", "--echo", "--data-dir", data_dir, "--workspace", workspace],
    )

# A pty opens at 0x0, and Ratatui paints into the area the terminal reports.
# Without a size the frame is real but its viewport is empty, so the gate would
# see cursor updates and no text. The gate uses the 80x24 the UX checklist
# names.
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))

output = bytearray()
deadline = time.time() + 30
attached = False
while time.time() < deadline:
    ready, _, _ = select.select([fd], [], [], 0.5)
    if fd in ready:
        try:
            chunk = os.read(fd, 65536)
        except OSError:
            break
        if not chunk:
            break
        output.extend(chunk)
        if b"Host Connected" in output:
            attached = True
            break
os.set_blocking(fd, False)
if not attached:
    os.write(fd, b"\x04")
    time.sleep(0.3)
    try:
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            output.extend(chunk)
    except OSError:
        pass
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    with open(capture, "wb") as handle:
        handle.write(output)
    raise SystemExit(
        "tui-release-gate: the client never painted 'Host Connected'; frame saved to "
        + capture
    )

# A frame that names the attached Host is a painted frame, not only a socket:
# the header's verdict is painted by the renderer, and the session rail follows
# it in the same frame.
os.write(fd, b"\x04")
exit_deadline = time.time() + 15
status = None
while time.time() < exit_deadline:
    ready, _, _ = select.select([fd], [], [], 0.2)
    if fd in ready:
        try:
            chunk = os.read(fd, 65536)
        except OSError:
            chunk = b""
        if chunk:
            output.extend(chunk)
    reaped, raw = os.waitpid(pid, os.WNOHANG)
    if reaped == pid:
        status = raw
        break
if status is None:
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    with open(capture, "wb") as handle:
        handle.write(output)
    raise SystemExit("tui-release-gate: Ctrl-D did not exit the client in 15s")

with open(capture, "wb") as handle:
    handle.write(output)

if not os.WIFEXITED(status) or os.WEXITSTATUS(status) != 0:
    raise SystemExit(f"tui-release-gate: the client exited with status {status}")

print("attach+render+exit: PASS")
PY

if ! kill -0 "$HOST_PID" 2>/dev/null; then
  echo "tui-release-gate: the Host stopped when the client exited" >&2
  exit 1
fi
if [[ ! -f "$DATA/runtime.json" ]]; then
  echo "tui-release-gate: the Host's endpoint record disappeared" >&2
  exit 1
fi

echo "tui-release-gate: PASS (attach, render, exit; Host survived)"
