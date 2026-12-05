#!/usr/bin/env bash
# End-to-end release gate for the terminal interface.
#
# Boots a standalone Runtime Host, boots `bsh tui` against it on a real PTY,
# asserts that the client attached and painted its frame, sends fragmented SGR
# wheel reports at every byte boundary, asserts that no report tail is rendered
# as composer text, sends Ctrl-Q, and asserts clean exit + Host survival.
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
import re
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


def send(payload):
    """Write a keystroke burst to the pty master while draining its output.

    A pty has two small buffers, and a burst larger than the input one only
    lands if the client keeps reading. The client, in turn, only reads while it
    can paint - and it cannot finish painting if nobody drains the output side.
    Writing without reading therefore deadlocks the pair: the write raises
    BlockingIOError (EAGAIN) and the keystrokes never arrive, which looks like a
    broken interface when the harness caused it. So pump both directions until
    the kernel has taken the whole payload.
    """
    view = memoryview(payload)
    deadline = time.time() + 30
    while view:
        ready, writable, _ = select.select([fd], [fd], [], 0.05)
        if fd in ready:
            try:
                chunk = os.read(fd, 65536)
            except OSError:
                chunk = b""
            if chunk:
                output.extend(chunk)
        if fd in writable:
            try:
                written = os.write(fd, view)
            except BlockingIOError:
                written = 0
            view = view[written:]
        if time.time() > deadline:
            raise SystemExit(
                "tui-release-gate: the client stopped reading its input after "
                f"{len(payload) - len(view)} of {len(payload)} bytes"
            )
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
        if b"Chat" in output:
            attached = True
            break
os.set_blocking(fd, False)
if not attached:
    send(b"\x11")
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
        "tui-release-gate: the client never painted its tab strip; frame saved to "
        + capture
    )

# Exercise the real Crossterm reader behind Terminal::next_key, not a mocked
# Key queue. A mouse report is split after every possible byte boundary. Both
# wheel directions are included because Ghostty trackpads can emit a burst of
# adjacent reports while the user reverses direction. The short gap gives the
# Unix reader an opportunity to observe each short read without introducing
# the unrelated standalone-Escape timeout ambiguity.
reports = []
for button in (64, 65):  # SGR wheel up, wheel down
    report = f"\x1b[<{button};73;22M".encode("ascii")
    for split in range(1, len(report)):
        reports.append((report, split))

for report, split in reports:
    send(report[:split])
    time.sleep(0.002)
    send(report[split:])

# Follow the fragmented cases with a single queued burst that alternates wheel
# direction. 128 reports cross the event loop's per-frame budget exactly, so
# this exercises reversal ordering and the backlog-yield path as well.
burst = []
for index in range(128):
    button = 64 if index % 2 == 0 else 65
    report = f"\x1b[<{button};73;22M".encode("ascii")
    burst.append(report)
    reports.append((report, 1))
send(b"".join(burst))

# Allow the event loop to dispatch and paint any leaked tail before inspecting
# the PTY output. The report itself is input and must never be echoed by BSH.
time.sleep(0.25)
try:
    while True:
        chunk = os.read(fd, 65536)
        if not chunk:
            break
        output.extend(chunk)
except BlockingIOError:
    pass
except OSError:
    pass

# Strip terminal CSI control sequences before looking for printable input;
# otherwise the final one-byte suffix ("M") could match a cursor/style command.
visible = re.sub(rb"\x1b\[[0-?]*[ -/]*[@-~]", b"", bytes(output))
leaked = [
    report[split:]
    for report, split in reports
    if len(report[split:]) >= 4 and report[split:] in visible
]
if leaked:
    with open(capture, "wb") as handle:
        handle.write(output)
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    raise SystemExit(
        "tui-release-gate: fragmented SGR mouse report tail reached terminal output; "
        f"captured {len(leaked)} leaked report fragment(s); frame saved to {capture}"
    )

# A standalone Escape remains a valid key and must not wedge the reader.
send(b"\x1b")
time.sleep(0.08)
try:
    while True:
        chunk = os.read(fd, 65536)
        if not chunk:
            break
        output.extend(chunk)
except BlockingIOError:
    pass
except OSError:
    pass

# Ctrl-Q exits the client; the Host must remain alive after its view detaches.
send(b"\x11")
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
    raise SystemExit("tui-release-gate: Ctrl-Q did not exit the client in 15s")

with open(capture, "wb") as handle:
    handle.write(output)

if not os.WIFEXITED(status) or os.WEXITSTATUS(status) != 0:
    raise SystemExit(f"tui-release-gate: the client exited with status {status}")

print(f"SGR input: PASS ({len(reports)} assertions; split boundaries + 128-event reversal burst)")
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

echo "tui-release-gate: PASS (fragmented input, attach, render, exit; Host survived)"
