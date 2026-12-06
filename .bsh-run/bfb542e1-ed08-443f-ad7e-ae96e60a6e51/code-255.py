import os
os.environ["BSH_TOOL_SOCKET"] = "/Users/gaosg/Projects/bos/.bsh-run/bfb542e1-ed08-443f-ad7e-ae96e60a6e51/tools-255.sock"
import bsh as _bsh
globals()["bsh"] = _bsh
def sh(c):
    return bsh.bash(c)
r = sh("jj squash --from @ --into @- -- .bsh-run 2>&1")
print("SQUASH:", r.get("stdout") if isinstance(r,dict) else r)
r = sh("jj status 2>&1 | head -15; echo ---; jj diff -r @ --stat")
print("STATUS:", r.get("stdout") if isinstance(r,dict) else r)
r = sh("jj git fetch 2>&1 | tail -3; echo ---; jj log -r 'main@origin' --no-graph -T 'commit_id.short() ++ \" \" ++ description.first_line() ++ \"\\n\"' 2>&1")
print("REMOTE MAIN:", r.get("stdout") if isinstance(r,dict) else r)