# RFC: VS Code Workbench Bridge and Editor Synchronization

- **Status:** Draft
- **Parent:** [Extension Platform Integration](extension-platform-integration.md)
- **Decision class:** Protocol / GUI / Editor / Consistency

## 1. Purpose

Define the boundary between a VS Code Extension Host and BSH interfaces.

The Extension Host may request Workbench behavior, but MUST NOT create GPUI entities, manipulate windows, access GUI-thread state or depend on GPUI types. BSH owns presentation and routes requests to the client capable of fulfilling them.

The bridge is an adapter boundary, not a replacement for the VS Code RPC protocol or BSH Runtime Application Contract.

## 2. Protocol boundaries

There are three separate protocols:

1. **VS Code Extension Host RPC:** private, upstream-compatible messages between Extension Host and its main-thread counterpart.
2. **Workbench Bridge:** typed internal requests translating a subset of VS Code main-thread operations into BSH presentation/editor operations.
3. **BSH Application Contract:** the existing client-to-Runtime-Host contract used by GUI, TUI and other clients.

The bridge MUST NOT expose VS Code RPC payloads as public BSH commands. It SHOULD translate at the narrowest boundary and retain original method identity for diagnostics.

## 3. Routing model

RSCode's implementation provides a useful threading reference: the GPUI main thread owns the Workbench, while a dedicated session thread pumps Extension Host messages. Requests are either handled on the session thread when no window state is needed, handled synchronously by the Workbench when an operation depends on current document state, or forwarded asynchronously to Workbench services.

BSH should preserve this separation. No host-process wait or protocol pump belongs on the GPUI main thread.

```mermaid
sequenceDiagram
  participant EXT as VS Code extension
  participant EH as Extension Host
  participant RT as BSH Runtime Host
  participant WB as Workbench Bridge
  participant GUI as GPUI GUI
  EXT->>EH: vscode.window.showQuickPick()
  EH->>RT: upstream-compatible RPC
  RT->>WB: typed Workbench request
  WB->>GUI: route to owning workspace/window
  GUI->>GUI: render native picker
  GUI-->>WB: selection or cancellation
  WB-->>RT: typed result
  RT-->>EH: upstream RPC response
  EH-->>EXT: Promise settles
```

Runtime Host owns extension execution and request correlation. GUI owns interaction. If no capable GUI is connected, return an explicit no-client/unsupported result or route to a supported TUI interaction. Never block indefinitely.

## 4. Request envelope

Illustrative internal contract:

```rust
struct WorkbenchRequest {
    request_id: RequestId,
    host_session_id: HostSessionId,
    extension_id: ExtensionId,
    workspace_id: WorkspaceId,
    target_client: Option<ClientInstanceId>,
    method: WorkbenchMethod,
    payload: BoundedPayload,
    deadline: Timestamp,
    cancellation: CancellationId,
}

struct WorkbenchResponse {
    request_id: RequestId,
    outcome: WorkbenchOutcome,
}
```

The implementation must reuse BSH ID, timestamp, error and envelope types where appropriate. Payloads should be method-specific typed structures, not arbitrary JSON propagated through the application. JSON may remain at the protocol translation edge where upstream requires it.

Every request is bound to host session and extension identity, workspace scope, authenticated client identity (derived by Runtime Host), deadline/cancellation, policy decision and correlation/audit metadata.

## 5. Routing and concurrency

The audited RSCode implementation uses one ordered outbound queue per Extension Host session for document/editor/tab state changes, requests and activation events. This prevents a request from overtaking the document-open or edit notification it depends on. BSH should adopt the same ordering invariant; a second ad-hoc channel to the host is not permitted.

RSCode also converts character offsets to UTF-16 units at the protocol boundary. BSH should centralize the equivalent conversion in the bridge rather than allowing UTF-16 offsets to leak into the native editor model.

- Editor/window requests route to the client/window owning the relevant document or UI surface.

- Editor/window requests route to the client/window owning the relevant document or UI surface.
- Workspace-scoped requests may be served by any authorized client for that workspace.
- GUI disconnect cancels pending UI requests for that client; it does not stop the extension host.
- TUI may implement fewer interaction methods. Unsupported methods return a stable typed result.
- Concurrent QuickPick/InputBox requests remain distinct and correlated.
- Late responses after timeout/cancellation are discarded and logged.
- Every pending request has a bounded deadline and is cleaned up on client disconnect, extension deactivation and host shutdown.

## 6. HostSync and editor authority

TextDocument/TextEditor compatibility depends on an authoritative BSH document model. The visible GUI buffer, on-disk workspace file and Extension Host mirror are not interchangeable.

Before implementing editor APIs, BSH must establish:
- Canonical document identity and workspace ownership.
- Monotonic document version/revision.
- A change stream for insert/delete/replace, save and revert.
- Dirty/unsaved state and save conflict behavior.
- Snapshot and incremental synchronization semantics.
- Language ID, URI normalization and encoding rules.
- Atomic edit application and version checks.

Illustrative barrier:

```rust
struct DocumentSyncBarrier {
    document_id: DocumentId,
    document_version: u64,
    workspace_revision: u64,
}
```

An editor RPC must identify the minimum document version it requires. The bridge waits until the Extension Host mirror reaches that version or returns a typed stale/not-synchronized error. It must not silently read an older disk copy.

Audit the current editor before deciding whether this requires a new document service or an adapter over an existing model. This RFC does not claim that complete document authority already exists.

## 7. Workbench API capability groups

### 7.1 Initial UI requests

Notifications/message dialogs, QuickPick, InputBox, progress, StatusBar and TreeView. These are asynchronous, cancellable and extension-owned, rendered with native GPUI controls.

### 7.2 Editor requests

Open/show document, document snapshot, version-checked edits, selection/visible range, diagnostics, code actions, completion, hover and definition providers.

Editor requests are gated on the document synchronization model in §6.

### 7.3 Advanced requests

Webview, custom editors, notebooks, debug UI and testing UI require separate capability and isolation designs. They are not implied by the initial bridge.

## 8. Mapping to Ferris UI and Surface

Ferris declarative UI and Surface are native BSH capability contracts. VS Code Workbench APIs preserve VS Code semantics. They may share host-owned layout slots, theme tokens, focus/accessibility infrastructure, lifecycle cleanup, permission checks and common GPUI widgets where semantics match.

They MUST NOT be collapsed into one schema if their state, event or lifecycle semantics differ. A Webview is not a Ferris Surface document; a TreeView is not automatically a generic panel.

## 9. Security

- Check every request at the service boundary, not only at activation.
- Validate extension membership and workspace scope on every request.
- Treat UI content as untrusted; escape text and validate icons, URIs and resource references.
- File and terminal operations require separate policy decisions.
- A UI prompt does not grant additional filesystem or process authority.
- Do not log secrets or private editor contents by default.
- A request cannot target another workspace/window by supplying an arbitrary identifier.

## 10. Error model

Stable categories: unsupported API/method, no capable client, client disconnected, request expired/cancelled, stale document version, workspace mismatch, permission denied, extension inactive, host unavailable, invalid payload and internal adapter failure.

Translate errors to upstream API rejection behavior without leaking internal BSH details.

## 11. Acceptance tests

- QuickPick resolves only the originating extension request.
- Concurrent prompts do not cross-resolve.
- Client disconnect cancels its pending prompts.
- TUI returns explicit unsupported for unsupported UI methods.
- Extension cannot route a prompt to an unauthorized workspace.
- TextDocument reads wait for required synchronized version.
- Stale edits are rejected without overwriting newer user edits.
- Deactivation releases status bar/tree/notification resources.
- UI strings and URIs are validated and safely rendered.

## 12. Implementation gates

Do not implement TextDocument/TextEditor until the source audit proves canonical buffer authority and version/change stream. Do not implement Webview until process, origin, CSP, navigation and resource isolation are reviewed. Begin with non-editor UI APIs and commands.
