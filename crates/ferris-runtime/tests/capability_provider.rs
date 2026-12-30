//! Process capability protocol: handshake, events, cancellation and failures.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ferris_core::manifest::Manifest;
use ferris_core::manifest_v2::load_package_manifest;
use ferris_runtime::contract::{
    CapabilityEventObserver, CapabilityRuntimeCall, CapabilityRuntimeContext, Runtime,
};
use ferris_runtime::process::ProcessRuntime;

fn load_manifest(root: &Path) -> Manifest {
    std::fs::create_dir_all(root.join("tools")).expect("tools dir");
    std::fs::write(
        root.join("extension.toml"),
        r#"
schema_version = "2.0"
[extension]
id = "com.example.images"
name = "Images"
version = "1.0.0"
description = "Image provider"
[compatibility]
host = ">=3.0.0"
extension_api = ">=1.0.0"
[runtime]
kind = "process"
config = { entry = "python3", args = ["server.py"] }
[[contribution]]
kind = "capability-provider"
id = "image"
[contribution.payload]
descriptor = "providers/image.json"
handler = "image"
protocol = "1"
"#,
    )
    .expect("manifest");
    load_package_manifest(root).expect("load manifest")
}

fn descriptor_json() -> serde_json::Value {
    serde_json::json!({
        "id": { "provider": "image", "name": "ai.image.generate" },
        "version": "1.0.0",
        "version_source": "declared",
        "kind": "tool",
        "display_name": "Generate image",
        "description": "Generate an image",
        "input_schema": {
            "type": "object",
            "properties": { "prompt": { "type": "string" } },
            "required": ["prompt"],
            "additionalProperties": false
        },
        "output": { "content_types": ["text/plain"], "schema": null },
        "permissions": [],
        "side_effects": [],
        "risk": "medium",
        "limits": {},
        "supports": { "streaming": true, "cancellation": true, "progress": true, "jobs": false },
        "surface": "generate_image",
        "visibility": "granted"
    })
}

fn call(invocation: &str, prompt: &str) -> CapabilityRuntimeCall {
    CapabilityRuntimeCall {
        provider: "image".to_string(),
        handler: "image".to_string(),
        capability: "ai.image.generate".to_string(),
        operation: None,
        input: serde_json::json!({ "prompt": prompt }),
        context: CapabilityRuntimeContext {
            invocation_id: invocation.to_string(),
            workspace: "ws:test".to_string(),
            principal: "local:s:p".to_string(),
            deadline_ms: None,
            trace_id: "trace".to_string(),
            span_id: "span".to_string(),
            turn: None,
            task: None,
        },
    }
}

#[derive(Default)]
struct CollectEvents {
    events: Mutex<Vec<(String, u64, serde_json::Value)>>,
}

impl CapabilityEventObserver for CollectEvents {
    fn observe(&self, invocation_id: &str, sequence: u64, event: serde_json::Value) {
        self.events
            .lock()
            .unwrap()
            .push((invocation_id.to_string(), sequence, event));
    }
}

fn server_ok(root: &Path) {
    let descriptor = descriptor_json().to_string();
    let script = format!(
        r#"import json, sys
DESCRIPTOR = json.loads(r'''{descriptor}''')
for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    request_id = request.get("id")
    params = request.get("params", {{}})
    if method is None:
        continue
    if method == "initialize":
        result = {{"protocolVersion": "1.0", "capabilityProtocol": "1", "token": params.get("token")}}
    elif method == "capability/describe":
        result = {{"descriptors": [DESCRIPTOR]}}
    elif method == "capability/invoke":
        invocation = params["context"]["invocation_id"]
        def emit(seq, event):
            print(json.dumps({{"jsonrpc": "2.0", "method": "$/capability.event", "params": {{"invocationId": invocation, "sequence": seq, "event": event}}}}), flush=True)
        emit(1, {{"type": "started"}})
        emit(2, {{"type": "progress", "fraction": 0.5, "completed": 1, "total": 2}})
        emit(3, {{"type": "progress", "fraction": 1.0, "completed": 2, "total": 2}})
        result = {{"content": [{{"type": "text", "text": params["capability"]}}], "structured": None, "usage": None}}
    elif method == "shutdown":
        result = {{}}
    else:
        result = {{}}
    print(json.dumps({{"jsonrpc": "2.0", "id": request_id, "result": result}}), flush=True)
"#
    );
    std::fs::write(root.join("server.py"), script).expect("server");
}

fn server_for_mode(root: &Path, mode: &str) {
    let script = match mode {
        "malformed_event" => {
            r#"import json, sys
for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    request_id = request.get("id")
    params = request.get("params", {})
    if method == "initialize":
        result = {"protocolVersion": "1.0", "capabilityProtocol": "1", "token": params.get("token")}
    elif method == "capability/invoke":
        invocation = params["context"]["invocation_id"]
        for seq in (1, 1):
            print(json.dumps({"jsonrpc": "2.0", "method": "$/capability.event", "params": {"invocationId": invocation, "sequence": seq, "event": {"type": "started"}}}), flush=True)
        result = {"content": [{"type": "text", "text": "done"}], "structured": None, "usage": None}
    elif method == "shutdown":
        result = {}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": result}), flush=True)
"#
        }
        "stdout_noise" => {
            r#"import json, sys
for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    request_id = request.get("id")
    params = request.get("params", {})
    if method == "initialize":
        result = {"protocolVersion": "1.0", "token": params.get("token")}
    elif method == "capability/invoke":
        print("this is not json", flush=True)
        result = {"content": [{"type": "text", "text": "done"}], "structured": None, "usage": None}
    elif method == "shutdown":
        result = {}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": result}), flush=True)
"#
        }
        "crash" => {
            r#"import json, sys
for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    request_id = request.get("id")
    params = request.get("params", {})
    if method == "initialize":
        result = {"protocolVersion": "1.0", "token": params.get("token")}
    elif method == "capability/invoke":
        sys.exit(7)
    elif method == "shutdown":
        result = {}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": result}), flush=True)
"#
        }
        "cancel" => {
            r#"import json, sys, threading, time
MARKER = "cancel.log"
def invoke(request_id, params):
    time.sleep(10)
    print(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": {"content": [{"type": "text", "text": "done"}], "structured": None, "usage": None}}), flush=True)
for line in sys.stdin:
    request = json.loads(line)
    method = request.get("method")
    request_id = request.get("id")
    params = request.get("params", {})
    if method is None:
        if request.get("method_placeholder"):
            pass
    if method == "initialize":
        result = {"protocolVersion": "1.0", "capabilityProtocol": "1", "token": params.get("token")}
        print(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": result}), flush=True)
    elif method == "capability/invoke":
        threading.Thread(target=invoke, args=(request_id, params), daemon=True).start()
    elif method == "$/capability.cancel":
        with open(MARKER, "a") as f:
            f.write(params.get("invocationId", "") + "\n")
    elif method == "shutdown":
        print(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": {}}), flush=True)
    elif method is not None and request_id is not None:
        print(json.dumps({"jsonrpc": "2.0", "id": request_id, "result": {}}), flush=True)
"#
        }
        _ => unreachable!(),
    };
    std::fs::write(root.join("server.py"), script).expect("server");
}

#[tokio::test]
async fn process_capability_handshake_events_and_output() {
    let temp = tempfile::tempdir().expect("tempdir");
    server_ok(temp.path());
    let manifest = load_manifest(temp.path());
    let runtime = ProcessRuntime::new(&manifest, temp.path()).expect("runtime");
    let descriptors = runtime
        .describe_capability_handler("image")
        .await
        .expect("describe");
    assert_eq!(descriptors.len(), 1);
    assert_eq!(descriptors[0], descriptor_json());

    let observer = Arc::new(CollectEvents::default());
    let output = runtime
        .invoke_capability(call("inv:process", "a cat"), Some(observer.clone()))
        .await
        .expect("invoke");
    assert_eq!(
        output
            .get("content")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    let events = observer.events.lock().unwrap().clone();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].0, "inv:process");
    assert_eq!(events[0].1, 1);
    assert_eq!(
        events[0].2.get("type").and_then(serde_json::Value::as_str),
        Some("started")
    );
    assert!(events.windows(2).all(|pair| pair[0].1 < pair[1].1));
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn process_capability_cancellation_sends_the_exact_invocation_notification() {
    let temp = tempfile::tempdir().expect("tempdir");
    server_for_mode(temp.path(), "cancel");
    let manifest = load_manifest(temp.path());
    let runtime = Arc::new(ProcessRuntime::new(&manifest, temp.path()).expect("runtime"));
    let caller = Arc::clone(&runtime);
    let task = tokio::spawn(async move {
        caller
            .invoke_capability(call("inv:cancel", "slow"), None)
            .await
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        runtime
            .cancel_capability("inv:cancel")
            .await
            .expect("cancel")
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    let marker = std::fs::read_to_string(temp.path().join("cancel.log")).expect("marker");
    assert!(marker.contains("inv:cancel"), "{marker}");
    task.abort();
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn process_capability_protocol_failures_are_classified() {
    for (mode, expected) in [
        ("malformed_event", "sequence is not increasing"),
        ("stdout_noise", "response is not JSON"),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        server_for_mode(temp.path(), mode);
        let manifest = load_manifest(temp.path());
        let runtime = ProcessRuntime::new(&manifest, temp.path()).expect("runtime");
        let error = runtime
            .invoke_capability(call("inv:bad", "x"), None)
            .await
            .expect_err("must fail");
        assert!(error.to_string().contains(expected), "{mode}: {error}");
        let _ = runtime.shutdown().await;
    }

    let temp = tempfile::tempdir().expect("tempdir");
    server_for_mode(temp.path(), "crash");
    let manifest = load_manifest(temp.path());
    let runtime = ProcessRuntime::new(&manifest, temp.path()).expect("runtime");
    let error = runtime
        .invoke_capability(call("inv:crash", "x"), None)
        .await
        .expect_err("must fail");
    assert!(
        matches!(error, ferris_core::types::ExtensionError::Protocol { .. }),
        "crash must be a protocol failure: {error}"
    );
    let _ = runtime.shutdown().await;

    // An already-expired deadline is refused without spawning the process.
    let temp = tempfile::tempdir().expect("tempdir");
    let manifest = load_manifest(temp.path());
    let runtime = ProcessRuntime::new(&manifest, temp.path()).expect("runtime");
    let mut expired = call("inv:expired", "x");
    expired.context.deadline_ms = Some(1);
    let error = runtime
        .invoke_capability(expired, None)
        .await
        .expect_err("expired deadline");
    assert!(matches!(
        error,
        ferris_core::types::ExtensionError::Timeout { .. }
    ));
}

fn sdk_path(relative: &str) -> String {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(relative)
        .canonicalize()
        .expect("sdk path")
        .display()
        .to_string()
}

fn sdk_manifest(root: &Path, entry: &str, script: &str) {
    std::fs::create_dir_all(root).expect("root");
    std::fs::write(
        root.join("extension.toml"),
        format!(
            r#"
schema_version = "2.0"
[extension]
id = "com.example.images"
name = "Images"
version = "1.0.0"
description = "Image provider"
[compatibility]
host = ">=3.0.0"
extension_api = ">=1.0.0"
[runtime]
kind = "process"
config = {{ entry = "{entry}", args = ["{script}"] }}
[[contribution]]
kind = "capability-provider"
id = "image"
[contribution.payload]
descriptor = "providers/image.json"
handler = "image"
protocol = "1"
"#
        ),
    )
    .expect("manifest");
}

#[tokio::test]
async fn python_sdk_process_provider_uploads_artifacts_and_emits_events() {
    let temp = tempfile::tempdir().expect("tempdir");
    let sdk = sdk_path("sdk/python");
    let descriptor = descriptor_json().to_string();
    let script = format!(
        r#"import json, sys
sys.path.insert(0, {sdk:?})
from ferris_capability import CapabilityProvider, run_process_provider
DESCRIPTOR = json.loads({descriptor:?})
class Images(CapabilityProvider):
    def descriptors(self, handler):
        return [DESCRIPTOR]
    def invoke(self, handler, capability, operation, input, context, events):
        events.started()
        ref = events.artifact_upload("image/png", b"\x89PNG\r\n\x1a\npython-sdk")
        events.artifact_available(ref)
        output = {{"content": [{{"type": "artifact", "artifact": ref}}], "structured": None, "usage": None}}
        events.completed(output)
        return output
run_process_provider(Images())
"#
    );
    std::fs::write(temp.path().join("server.py"), script).expect("server");
    sdk_manifest(temp.path(), "python3", "server.py");
    let manifest = load_package_manifest(temp.path()).expect("manifest");
    let artifacts = capability::ArtifactService::new();
    let runtime = ProcessRuntime::new(&manifest, temp.path())
        .expect("runtime")
        .with_artifacts(artifacts.clone());
    let observer = Arc::new(CollectEvents::default());
    let output = runtime
        .invoke_capability(call("inv:python", "a cat"), Some(observer.clone()))
        .await
        .expect("python sdk invoke");
    let output: capability::CapabilityOutput =
        serde_json::from_value(output).expect("capability output");
    let artifact = match &output.content[0] {
        capability::CapabilityContent::Artifact { artifact } => artifact.clone(),
        other => panic!("expected artifact, got {other:?}"),
    };
    let context = capability::InvocationContext::local(
        capability::InvocationId::new("inv:read"),
        capability::Principal::Local {
            session: "local:s:p".to_string(),
            preset: "process".to_string(),
        },
        capability::WorkspaceId::new("ws:test").expect("workspace"),
    );
    let bytes = artifacts.read_bytes(&artifact.id, &context).expect("read");
    assert_eq!(bytes, b"\x89PNG\r\n\x1a\npython-sdk");
    let events = observer.events.lock().unwrap().clone();
    assert!(events.len() >= 3, "{events:?}");
    assert!(
        events
            .iter()
            .any(|(_, _, event)| event["type"] == "started")
    );
    assert_eq!(
        events
            .iter()
            .filter(|(_, _, event)| matches!(
                event["type"].as_str(),
                Some("completed" | "failed" | "cancelled" | "timed_out")
            ))
            .count(),
        1
    );
    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn typescript_sdk_process_provider_uploads_artifacts_and_emits_events() {
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let temp = tempfile::tempdir().expect("tempdir");
    let sdk = sdk_path("sdk/typescript/ferris_capability.mjs");
    let descriptor = serde_json::to_string(&descriptor_json()).unwrap();
    let script = format!(
        r#"import {{ CapabilityProvider, runProcessProvider }} from 'file://{sdk}';
const DESCRIPTOR = JSON.parse({descriptor:?});
class Images extends CapabilityProvider {{
  descriptors() {{ return [DESCRIPTOR]; }}
  async invoke(handler, capability, operation, input, context, events) {{
    events.started();
    const ref = await events.artifactUpload('image/png', Buffer.from([0x89,0x50,0x4e,0x47,0x0d,0x0a,0x1a,0x0a, ...Buffer.from('ts-sdk')]));
    events.artifactAvailable(ref);
    const output = {{ content: [{{ type: 'artifact', artifact: ref }}], structured: null, usage: null }};
    events.completed(output);
    return output;
  }}
}}
runProcessProvider(new Images());
"#
    );
    std::fs::write(temp.path().join("server.mjs"), script).expect("server");
    sdk_manifest(temp.path(), "node", "server.mjs");
    let manifest = load_package_manifest(temp.path()).expect("manifest");
    let artifacts = capability::ArtifactService::new();
    let runtime = ProcessRuntime::new(&manifest, temp.path())
        .expect("runtime")
        .with_artifacts(artifacts.clone());
    let output = runtime
        .invoke_capability(call("inv:node", "a cat"), None)
        .await
        .expect("typescript sdk invoke");
    let output: capability::CapabilityOutput =
        serde_json::from_value(output).expect("capability output");
    let artifact = match &output.content[0] {
        capability::CapabilityContent::Artifact { artifact } => artifact.clone(),
        other => panic!("expected artifact, got {other:?}"),
    };
    let context = capability::InvocationContext::local(
        capability::InvocationId::new("inv:read"),
        capability::Principal::Local {
            session: "local:s:p".to_string(),
            preset: "process".to_string(),
        },
        capability::WorkspaceId::new("ws:test").expect("workspace"),
    );
    let bytes = artifacts.read_bytes(&artifact.id, &context).expect("read");
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    assert!(bytes.ends_with(b"ts-sdk"));
    runtime.shutdown().await.expect("shutdown");
}
