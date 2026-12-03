import os
os.environ["BSH_TOOL_SOCKET"] = "/Users/gaosg/Projects/bos/.bsh-run/8afae61d-dac8-4166-aab0-445eed412694/tools-151.sock"
import bsh as _bsh
globals()["bsh"] = _bsh
import os, subprocess, time, tempfile, shlex

BIN = "target/debug/bsh"
TMP = os.environ.get("TMPDIR", "/tmp")
ROOT = tempfile.mkdtemp(dir=TMP, prefix="bsh-engine-probe")
marker = f"bsh-browser-{os.getpid()}-{int(time.time()*1000)}-1"
profile = os.path.join(TMP, marker)
os.makedirs(profile)
pipe = os.path.join(ROOT, "owner.fifo")
os.mkfifo(pipe)
ready = os.path.join(ROOT, "ready")
held = os.path.join(ROOT, "child")

guard = subprocess.Popen([BIN, "--engine-guardian", marker],
                         stdin=open(pipe, "r"), stdout=open(ready, "w"),
                         stderr=open(os.path.join(ROOT, "g.log"), "w"))
print("guardian pid", guard.pid)
owner = subprocess.Popen(["bash", "-c", 'exec 9>"$1"; exec sleep 60', "_", pipe])
print("owner pid", owner.pid)
stub = subprocess.Popen(["perl", "-e", "setpgrp(0,0); exec @ARGV", "sh", "-c",
                         'sleep 60 & echo $! > "$2"; wait', "_", profile, held,
                         "--user-data-dir=" + profile],
                        stdout=open(os.path.join(ROOT, "e.log"), "w"), stderr=subprocess.STDOUT)
print("stub pid", stub.pid)
time.sleep(2)
print("ready file:", repr(open(ready).read()))
print("child file:", open(held).read().strip() if os.path.exists(held) else "MISSING")
print("owner poll:", owner.poll())
print("ps:")
ps = subprocess.run(["ps","-axo","pid=,ppid=,pgid=,stat=,command="],capture_output=True,text=True).stdout
for line in ps.splitlines():
    if marker in line or str(owner.pid)==line.split()[0] or str(guard.pid)==line.split()[0]:
        print("  ", line.strip())
print("--- guardian log:", repr(open(os.path.join(ROOT,"g.log")).read()))
print("--- stub log:", repr(open(os.path.join(ROOT,"e.log")).read()))
print("=== now SIGKILL the owner")
owner.kill(); owner.wait()
t0=time.time(); rc = guard.wait(timeout=20)
print(f"guardian exit={rc} after {time.time()-t0:.2f}s")
print("guardian log:", repr(open(os.path.join(ROOT,"g.log")).read()))
print("profile exists:", os.path.exists(profile))
print("stub poll:", stub.poll())
ps = subprocess.run(["ps","-axo","pid=,ppid=,pgid=,stat=,command="],capture_output=True,text=True).stdout
print("survivors:")
for line in ps.splitlines():
    if marker in line:
        print("  ", line.strip())
print("ROOT", ROOT)
