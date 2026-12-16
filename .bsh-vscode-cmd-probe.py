
import os, socket, struct, subprocess, tempfile, time, json, sys, re, urllib.parse

BUNDLE="/Applications/RSCode.app/Contents/Resources/app/out-exthost/bootstrap-exthost.js"
src=open(BUNDLE,encoding='utf-8').read()
start=src.index('MainContext = {')
end=src.index('// out-exthost/build/src/vs/base/common/uriIpc.ts', start)
block=src[start:end]
names=re.findall(r'(MainThread\w+|ExtHost\w+): createProxyIdentifier\("([^"]+)"\)', block)
ids={}; byid={}; n=0
# duplicates in textual dict (ExtHostConfiguration appears twice) but actual object duplicate key still evaluates both createProxyIdentifier? The second overwrites property, count increments still! handle raw order
for key,sid in names:
    n+=1
    ids[key]=(n,sid); byid[n]=key
print('proxy count',n,'MainThreadLogger',ids.get('MainThreadLogger'),'MainThreadStorage',ids.get('MainThreadStorage'),'ExtHostWorkspace',ids.get('ExtHostWorkspace'),'ExtHostConfiguration',ids.get('ExtHostConfiguration'),'ExtHostExtensionService',ids.get('ExtHostExtensionService'))

sock_path=tempfile.mktemp(prefix="bsh-exthost-", suffix=".sock")
srv=socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
srv.bind(sock_path); srv.listen(1)
env=os.environ.copy()
env.update({"VSCODE_EXTHOST_IPC_HOOK":sock_path,"VSCODE_HANDLES_UNCAUGHT_ERRORS":"1","DO_NOT_TRACK":"1"})
p=subprocess.Popen(["bun", BUNDLE, "--skipWorkspaceStorageLock"], env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
srv.settimeout(10)
conn,_=srv.accept(); conn.settimeout(1)
print("connected pid",p.pid)
seq=0; ack=0; pending={}; next_req=10000
def frame_send(data,mtype=1,req=0,ack=0):
    conn.sendall(struct.pack(">BIII",mtype,req,ack,len(data))+data)
def send_msg(data):
    global seq
    seq+=1
    frame_send(data,1,seq,ack)
def rpc_call(key, method, args):
    global next_req
    next_req+=1; req=next_req
    rpcid=ids[key][0]
    m=method.encode()
    a=json.dumps(args).encode()
    body=bytes([1])+struct.pack(">I",req)+bytes([rpcid])+bytes([len(m)])+m+struct.pack(">I",len(a))+a
    send_msg(body); pending[req]=(key,method)
    print("CALL",key,method,"req",req)
def rpc_reply(req, value=None, is_json=True):
    if value is None:
        body=bytes([7])+struct.pack(">I",req)
    elif is_json:
        s=json.dumps(value).encode()
        body=bytes([9])+struct.pack(">I",req)+struct.pack(">I",len(s))+s
    send_msg(body)
def rpc_ack(req):
    send_msg(bytes([5])+struct.pack(">I",req))

def fileuri(path): return {"$mid":1,"fsPath":path,"external":"file://"+urllib.parse.quote(path),"path":path,"scheme":"file"}

def build_init():
    ext_dir="/Users/gaosg/.rscode/extensions/visualjj.visualjj-0.38.1-darwin-arm64"
    pkg=json.load(open(ext_dir+"/package.json"))
    eid={"value":"visualjj.visualjj","_lower":"visualjj.visualjj"}
    ext={"type":0,"isBuiltin":False,"identifier":eid,"name":"visualjj","version":"0.38.1","publisher":"visualjj","extensionLocation":fileuri(ext_dir),"displayName":pkg.get("displayName","VisualJJ"),"description":pkg.get("description",""),"activationEvents":pkg.get("activationEvents",[]),"main":pkg.get("main"),"engines":{"vscode":pkg["engines"]["vscode"]},"contributes":pkg.get("contributes",{}),"categories":pkg.get("categories",[])}
    approot="/Applications/RSCode.app/Contents/Resources/app"
    return {
      "quality":"stable","commit":"a2b0c4cf65842689954e3b9b266de2d4852d1661","logLevel":2,"parentPid":os.getpid(),"uiKind":1,"consoleForward":{"includeStack":False,"logNative":False},
      "product":{"nameShort":"RSCode","nameLong":"RSCode","applicationName":"rscode","dataFolderName":".rscode","version":"1.0.0","commit":"a2b0c4cf65842689954e3b9b266de2d4852d1661","quality":"stable"},
      "loggers":[], "logsLocation":fileuri("/tmp/rscode-logs"), "logFile":fileuri("/tmp/rscode-logs/exthost.log"), "autoStart":True,
      "remote":{"authority":None,"isRemote":False,"connectionData":None},
      "environment":{"appHost":"desktop","isPortable":False,"isSessionsWindow":False,"extensionDevelopmentLocationURI":None,"extensionLogLevel":[],"isExtensionDevelopmentDebug":False,"appName":"RSCode","appUriScheme":"rscode","appLanguage":"en","extensionTelemetryLogResource":fileuri("/tmp/rscode-logs/telemetry.log"),"isExtensionTelemetryLoggingOnly":False,"extensionTestsLocationURI":None,"useHostProxy":False,"skipWorkspaceStorageLock":True,"appRoot":fileuri(approot),"globalStorageHome":fileuri("/tmp/rscode-global-storage"),"workspaceStorageHome":fileuri("/tmp/rscode-workspace-storage")},
      "telemetryInfo":{"sessionId":"test","machineId":"test","sqmId":"test","devDeviceId":"test","firstSessionDate":"2026-01-01T00:00:00.000Z","msftInternal":False},
      "extensions":{"version":1,"allExtensions":[ext],"myExtensions":[eid],"activationEvents":{"visualjj.visualjj":pkg.get("activationEvents",[])}},
      "nlsBaseUrl":fileuri(approot+"/out/nls"), "products":{},
      "workspace":{"id":"testws","name":"bos","isUnix":True,"configuration":None,"transient":False,"isUntitled":False,"folders":[{"uri":fileuri("/Users/gaosg/Projects/bos"),"name":"bos","index":0}]}
    }

def send_init_workspace_config():
    ws={"id":"testws","name":"bos","configuration":None,"transient":False,"isUntitled":False,"folders":[{"uri":fileuri("/Users/gaosg/Projects/bos"),"name":"bos","index":0}]}
    rpc_call("ExtHostWorkspace","$initializeWorkspace",[ws,1,True])
    def model(contents={}): return {"contents":contents,"keys":list(contents.keys()),"overrides":[],"raw":None}
    config={"defaults":model({"extensions":{"experimental":{"deferredStartupFinishedActivation":False}},"search":{"experimental":{"useIgnoreFilesInFindFiles":False},"useIgnoreFiles":True}}),"policy":model(),"application":model(),"userLocal":model(),"userRemote":model(),"workspace":model(),"folders":[],"configurationScopes":[["default",1],["application",2],["user",3],["workspace",4]]}
    rpc_call("ExtHostConfiguration","$initializeConfiguration",[config])
    rpc_call("ExtHostExtensionService","$activate",[{"value":"visualjj.visualjj","_lower":"visualjj.visualjj"},{"startup":True,"extensionId":{"value":"visualjj.visualjj","_lower":"visualjj.visualjj"},"activationEvent":"onStartupFinished"}])

buf=b""
def handle_message(t,i,a,data):
    global buf, ack
    if t==8: print("RESUME"); return
    if t==9: return
    if t==3: return
    if t==1 and len(data)==1:
        print("HOST SIGNAL",data[0])
        if data[0]==2:
            send_msg(json.dumps(build_init()).encode())
        elif data[0]==1:
            global init_time
            init_time=time.time()
            print("INITIALIZED")
        return
    if t!=1: print("FRAME",t,i,a,data[:50]); return
    typ=data[0]; req=struct.unpack(">I",data[1:5])[0]
    if typ in (1,2,3,4):
        rpcid=data[5]; off=6
        mlen=data[off]; off+=1
        
        try: method=data[off:off+mlen].decode()
        except Exception as e:
            print('DECODEFAIL', data[:120].hex(), 'off', off, 'mlen', mlen, 'rpcid', rpcid); method='BAD'
        off+=mlen
        if typ in (1,2):
            alen=struct.unpack(">I",data[off:off+4])[0]; off+=4
            args=json.loads(data[off:off+alen].decode())
        else:
            args='mixed'
        key=byid.get(rpcid,str(rpcid)); sid=ids.get(key,('','?'))[1]
        print("REQ",req,key,method,str(args)[:400])
        rpc_ack(req)
        if method=="$getInitialState": rpc_reply(req,{"isFocused":True,"isActive":True})
        elif method=="$initializeExtensionStorage": rpc_reply(req,None)
        elif method=="$stat":
            rpc_reply(req,{"type":2,"ctime":0,"mtime":0,"size":4096,"permissions":0o755})
        elif method=="$getConfiguration": rpc_reply(req,{"defaults":{},"user":{}})
        elif method in ("$registerLogger",): rpc_reply(req,None)
        else: rpc_reply(req,None)
    elif typ==5: print("ACK",req)
    elif typ==7: print("REPLY empty",req,pending.pop(req,None))
    elif typ==9:
        l=struct.unpack(">I",data[5:9])[0]; val=json.loads(data[9:9+l]); print("REPLY json",req,pending.pop(req,None),str(val)[:500])
    elif typ==10: print("REPLY buffers",req)
    elif typ==11:
        l=struct.unpack(">I",data[5:9])[0]; err=json.loads(data[9:9+l]); print("REPLY err",req,pending.pop(req,None),str(err)[:1000])
    elif typ==12: print("REPLY err empty",req,pending.pop(req,None))
    elif typ==6: print("CANCEL",req)
    else: print("RPC?",typ,req,data[:100])

start=time.time(); sent_init=False; init_time=None
while time.time()-start < 12:
    try:
        chunk=conn.recv(65536)
    except socket.timeout:
        continue
    if not chunk: print("EOF"); break
    buf+=chunk
    while len(buf)>=13:
        t,i,a,l=struct.unpack(">BIII",buf[:13])
        if len(buf)<13+l: break
        data=buf[13:13+l]; buf=buf[13+l:]
        handle_message(t,i,a,data)
    if not sent_init and init_time and time.time()-init_time>0.6:
        sent_init=True; send_init_workspace_config()
    if init_time and 'cmd_sent' not in globals() and time.time() - init_time > 3 and not pending:
        cmd_sent=True
        rpc_call('ExtHostCommands', '$executeContributedCommand', ['visualjj.open-isl'])
print("poll",p.poll())
p.kill()
out,err=p.communicate(timeout=2)
print("STDOUTTAIL",out[-6000:]); print("STDERRTAIL",err[-3000:])
