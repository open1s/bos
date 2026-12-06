import os
os.environ["BSH_TOOL_SOCKET"] = "/Users/gaosg/Projects/bos/.bsh-run/bfb542e1-ed08-443f-ad7e-ae96e60a6e51/tools-260.sock"
import bsh as _bsh
globals()["bsh"] = _bsh
def sh(c):
    return bsh.bash(c)
r = sh("nohup bash -c 'ulimit -n 65536; cargo test -p bsh --lib' > .tmp/test-bsh-lib2.log 2>&1 & echo started")
print(r.get("stdout") if isinstance(r,dict) else r)
r = sh("for i in $(seq 1 45); do if grep -q 'test result' .tmp/test-bsh-lib2.log; then break; fi; sleep 20; done; grep -E 'test result|FAILED' .tmp/test-bsh-lib2.log | head -20")
print("TESTS:", r.get("stdout") if isinstance(r,dict) else r)