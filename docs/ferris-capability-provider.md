# Ferris Capability Providers

Ferris extensions can contribute executable capability providers for any
modality (image, video, audio, vision, embeddings, 3D and future operations)
through the existing Capability System. There are no modality-specific runtime
kinds and no second provider registry.

## Manifest

Declare a `capability-provider` contribution in a Manifest 2.0 package:

```toml
schema_version = "2.0"

[[contribution]]
kind = "capability-provider"
id = "image"

[contribution.payload]
descriptor = "providers/image.json"
handler = "image"
protocol = "1"
```

- `id` is the provider id inside this extension.
- `descriptor` is a package-relative JSON document, bounded and confined to the
  package root.
- `handler` is the runtime-exposed handler id.
- `protocol` is capability protocol version `1`.

The descriptor document uses the shared capability schema:

```json
{
  "provider": "image",
  "display_name": "Image provider",
  "description": "Local image generation",
  "capabilities": [
    {
      "id": { "provider": "image", "name": "ai.image.generate" },
      "version": "1.0.0",
      "version_source": "declared",
      "kind": "tool",
      "display_name": "Generate image",
      "description": "Generate an image artifact",
      "input_schema": {
        "type": "object",
        "properties": { "prompt": { "type": "string" } },
        "required": ["prompt"],
        "additionalProperties": false
      },
      "output": { "content_types": ["image/png"], "schema": null },
      "permissions": ["network.http"],
      "side_effects": ["network"],
      "risk": "medium",
      "limits": {
        "timeout_ms": 30000,
        "max_input_bytes": 4096,
        "max_output_bytes": 67108864
      },
      "supports": {
        "streaming": false,
        "cancellation": true,
        "progress": true,
        "jobs": true
      },
      "surface": "generate_image",
      "visibility": "granted"
    }
  ]
}
```

Every permission base (before an optional `:scope`) must be declared in the
package's `capabilities.required` or `capabilities.optional`. The host validates
the descriptor document and performs a runtime handshake that must return
exactly the declared descriptors; undeclared handlers and any schema, limit,
permission or feature broadening fail before publication.

Large binary results use the host-managed `ArtifactRef` contract, never
unbounded Base64 in the final output. Inline content is bounded.

## Rust

Use `ferris_sdk::capability_provider`:

```rust
use ferris_sdk::prelude::*;
use ferris_sdk::{CapabilityHandler, CapabilityInvocation, ExtensionInvocationContext,
                 CapabilityEventSink, NamedCapabilityHandler};
use capability::{ArtifactUploadMeta, CapabilityOutput};

struct Images {
    descriptor: capability::CapabilityDescriptor,
}

#[async_trait]
impl CapabilityHandler for Images {
    fn descriptors(&self) -> Vec<capability::CapabilityDescriptor> {
        vec![self.descriptor.clone()]
    }

    async fn invoke(
        &self,
        call: CapabilityInvocation,
        context: ExtensionInvocationContext,
        events: CapabilityEventSink,
    ) -> std::result::Result<CapabilityOutput, ferris_sdk::ExtensionCapabilityError> {
        events.started().ok();
        events.progress(Some(0.5), Some(1), Some(2), Some("rendering")).ok();
        let artifact = context
            .upload_artifact(ArtifactUploadMeta::new("image/png"), &[/* png bytes */])
            .map_err(|error| ferris_sdk::ExtensionCapabilityError::failed(error.to_string()))?;
        events.artifact(artifact.clone()).ok();
        let output = CapabilityOutput::artifact(artifact);
        events.completed(output.clone()).ok();
        Ok(output)
    }
}

struct ImagesExtension { handler: std::sync::Arc<Images> }

#[async_trait]
impl Extension for ImagesExtension {
    fn manifest(&self) -> ExtensionManifest {
        ManifestBuilder::new("com.example.images", "Images", "1.0.0", "Image provider")
            .runtime("builtin")
            .capability("network.http")
            .contribution(ContributionSpec::capability_provider(
                "image", "image", "providers/image.json"))
            .build()
            .expect("manifest")
    }

    async fn start(&self, _ctx: &ExtensionContext) -> Result<Vec<Contribution>> {
        Ok(Vec::new())
    }

    async fn invoke(&self, call: &Call, _ctx: &InvokeContext) -> Result<Value> {
        Ok(call.input.clone())
    }

    fn capability_handlers(&self) -> Vec<NamedCapabilityHandler> {
        vec![NamedCapabilityHandler::new("image", self.handler.clone())]
    }
}
```

The host lowers the handler into `capability::CapabilityProvider`, publishes it
with the same generation snapshot as every other contribution, and dispatches
invocations through `WorkspaceRuntime`. Events are ordered, bounded and carry
one terminal outcome. Cancellation reaches the exact invocation and deadlines
trigger bounded cancellation.

## Using providers from the agent

BSH projects each published capability-provider descriptor into a model-facing
tool named after its `surface` (for example `nvidia_image` and `nvidia_video`
in `examples/extensions/nvidia-nim`). Calls go through the same
generation-owned `FerrisCapabilityProvider`, policy checks, descriptor schema
validation, event sink, cancellation/deadline path and host Artifact Service as
workspace invocation. Small image artifacts are rendered inline in the
transcript; large image/video outputs remain `ArtifactRef`s and can be saved
under the workspace when the extension declares and is granted
`workspace.write`.

A complete NVIDIA NIM example with HTTP client, configuration schema and
Process tests lives under `examples/extensions/nvidia-nim` in this repository.
See `examples/extensions/nvidia-nim/README.md` for install, grant, config and
usage.

## Python (Process)

`sdk/python/ferris_capability.py` implements the Process protocol client:

```python
import json, sys, pathlib
sys.path.insert(0, str(pathlib.Path("sdk/python").resolve()))
from ferris_capability import CapabilityProvider, run_process_provider

DESCRIPTOR = json.loads(pathlib.Path("providers/image.json").read_text())["capabilities"][0]

class Images(CapabilityProvider):
    def descriptors(self, handler):
        return [DESCRIPTOR]

    def invoke(self, handler, capability, operation, input, context, events):
        events.started()
        ref = events.artifact_upload("image/png", b"\x89PNG\r\n\x1a\n...")
        events.completed({"content": [{"type": "artifact", "artifact": ref}],
                          "structured": None, "usage": None})
        return {"content": [{"type": "artifact", "artifact": ref}],
                "structured": None, "usage": None}

    def cancel(self, invocation_id):
        return True

run_process_provider(Images())
```

Logs must go to stderr; stdout is reserved for newline-delimited JSON-RPC 2.0.
Capability calls use `capability/describe`, `capability/invoke`,
`$/capability.event`, `$/capability.cancel`, and host artifact calls
`host/artifact_upload` / `host/artifact_read`.

## TypeScript / Node (Process)

`sdk/typescript/ferris_capability.mjs` exposes the same semantic contract:

```js
import { CapabilityProvider, runProcessProvider } from '../../sdk/typescript/ferris_capability.mjs';

const DESCRIPTOR = /* shared capability descriptor JSON */;

class Images extends CapabilityProvider {
  descriptors() { return [DESCRIPTOR]; }

  async invoke(handler, capability, operation, input, context, events) {
    events.started();
    const ref = await events.artifactUpload('image/png', pngBytes);
    const output = { content: [{ type: 'artifact', artifact: ref }], structured: null, usage: null };
    events.completed(output);
    return output;
  }

  async cancel(invocationId) { return true; }
}

runProcessProvider(new Images());
```

## WASM Component

Capability components use the versioned WIT world `bsh-extension-capability`
from `crates/ferris-runtime/wit/extension.wit`. It imports the existing `host`
interface plus `capability-host` (`capability-event`, `artifact-upload`,
`artifact-read`) and exports both `extension` and `capability-provider`
(`describe`, `invoke`, `cancel`). Descriptor JSON, call/context JSON, output and
event JSON use the same shared capability shapes as Process. Older components
keep using `bsh-extension` unchanged; the host chooses the capability world only
when the component exports `capability-provider`.

## Jobs and artifacts

- Unary, streaming and long-running job semantics are explicit in
  `supports`; `JobManager` provides status, event subscription after a sequence
  cursor, terminal result and idempotent cancel with bounded in-memory state.
- Jobs are not durable across host restart; durability is not claimed.
- Artifact upload/download is streamed, integrity-checked with SHA-256, MIME
  validated independently of the filename, quota-limited, expiry-collected and
  authorized on every read. Federation retrieval requires a trusted peer and
  an explicit per-node artifact grant.
