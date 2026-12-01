import os, pty, sys, time, select, signal

argv = sys.argv[1:]
root = argv[0]
ws = argv[1]
secs = float(argv[2]) if len(argv) > 2 else 4.0
env = dict(os.environ)
env["BSH_HOME"] = root
env["TERM"] = "xterm-256color"
os.makedirs(ws, exist_ok=True)
pid, fd = pty.fork()
if pid == 0:
    os.chdir(ws)
    exe = "/Users/gaosg/Projects/bos/target/debug/bsh"
    os.execvpe(exe, [exe, "tui", "--echo"], env)
buf = b""
t0 = time.time()
while time.time() - t0 < secs:
    r, _, _ = select.select([fd], [], [], 0.3)
    if r:
        try:
            data = os.read(fd, 65536)
        except OSError:
            break
        if not data:
            break
        buf += data
try:
    os.write(fd, b"\x11")  # Ctrl-Q
except OSError:
    pass
t1 = time.time()
while time.time() - t1 < 6:
    r, _, _ = select.select([fd], [], [], 0.2)
    if r:
        try:
            data = os.read(fd, 65536)
        except OSError:
            break
        if not data:
            break
        buf += data
try:
    os.kill(pid, signal.SIGKILL)
except ProcessLookupError:
    pass
_, status = os.waitpid(pid, 0)
print("STATUS", status, "BYTES", len(buf))
print(buf.decode("utf-8", "replace").replace("\x1b", "\\e")[:1200])
