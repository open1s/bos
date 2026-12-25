# RFC: ACP Integration on the Shared BSH Runtime

- **Status:** Accepted — the ACP Agent role is implemented in `crates/bsh/src/acp` and
  launched by `bsh acp` ([user documentation](../acp.md)); the ACP Client role
  (phase P2) is partly implemented: ACP-11 (launch policy, version
  negotiation, `bsh acp connect`) and ACP-12 (the delegation backend seam) are
  in, and ACP-13 … ACP-16 are still proposed.
- **Decision class:** Architecture / Protocol / Security
- **Target:** `open1s/bos`
- **Baseline branch:** `main`
- **Baseline commit:** `e0d167afa393495afe9186029e7fcf17922972d8` (2026-12-05)
- **Primary implementation crate:** `crates/bsh`
- **Initial protocol target:** ACP v1 (stable)
- **Future protocol target:** ACP v2 after it leaves Draft and receives a separate compatibility review
- **Scope:** BSH acts as both an ACP Agent (server-side role) and an ACP Client (client-side role), while GUI, TUI and both ACP roles use the existing BSH Runtime Host and its domain model.
- **Non-goal at proposal time:** this RFC argued for a design, not code. The
  Agent-role sections below (§8, ACP-05 … ACP-09) are now implemented and
  covered by `acp::server::tests` and `acp::updates`; §9's launch and
  negotiation half (ACP-11) is covered by `acp::launch` and `acp::client`, and
  the delegation seam (ACP-12) by `subagent::SubagentBinding`. The rest of §9
  and P2 is not.

## 1. Abstract

This RFC defines bidirectional Agent Client Protocol (ACP) integration for BSH.

The central invariant is:

> One BSH Runtime Host, one authoritative execution and domain model, multiple interface and protocol adapters.

BSH must not introduce an ACP-specific Runtime, Agent loop, Session Store, Event Journal, Task model, Tool Registry or authorization system.

The ACP Agent role exposes the existing BSH Agent through ACP to external clients such as IDEs. The ACP Client role connects BSH to external ACP Agents. Both roles are adapters around the existing Runtime and must preserve its execution ownership, persistence, authorization, audit, recovery and workspace boundaries.

The RFC is based on the repository structure at the baseline commit. It identifies concrete integration gaps, particularly Runtime Host lifetime, the current local-only authorization model, the synchronous RuntimeClient API, the non-generic built-in subagent implementation, and the absence of a generic externally-originated approval request.

## 2. Motivation

BSH already has a shared Runtime architecture for its interfaces. Adding ACP by creating another runtime or by invoking the Agent implementation directly would undermine that architecture.

The two ACP roles are different:

- **BSH as ACP Agent:** an external ACP Client asks BSH to create a session and run the BSH Agent.
- **BSH as ACP Client:** BSH connects to an external ACP Agent and presents that remote execution as a managed BSH capability.

They must share Runtime authority, but they do not share the same execution engine. In the client role, the external Agent remains responsible for its own internal execution. BSH owns the local connection, policy boundary, external execution record, user-facing projection and lifecycle decisions that it can actually enforce.

## 3. Repository baseline and observed implementation

The baseline is commit `e0d167afa393495afe9186029e7fcf17922972d8`. The following observations are based on the current source tree, not on the earlier conceptual RFC.

### 3.1 Relevant source layout

```text
crates/bsh/src/
├── runtime/
│   ├── agent_exec.rs
│   ├── authz.rs
│   ├── client.rs
│   ├── cli.rs
│   ├── config.rs
│   ├── contract.rs
│   ├── embed.rs
│   ├── endpoint.rs
│   ├── executor.rs
│   ├── host.rs
│   ├── ids.rs
│   ├── journal.rs
│   ├── projection.rs
│   ├── server.rs
│   ├── session_repo.rs
│   ├── transcript.rs
│   ├── turn_core.rs
│   └── ...
├── tui/
│   ├── app.rs
│   ├── ...
│   └── mod.rs
├── caps.rs
├── subagent.rs
└── ...
```

The repository also has the existing multi-interface design documents:

- `docs/bsh-multi-interface-architecture.md`
- `docs/rfc/multi-interface-runtime.md`
- `docs/tui/rfc.md`

The ACP RFC extends those decisions. It does not replace them.

### 3.2 Existing Runtime capabilities

| Existing source | Observed responsibility | ACP relevance |
|---|---|---|
| `runtime/host.rs` | RuntimeHost, request dispatch, command/query/control handling, recovery and lifecycle | Single authority for both ACP roles |
| `runtime/client.rs` | RuntimeClient over local IPC; command/query/control; event frame receiver | Adapter-to-Runtime boundary |
| `runtime/server.rs` | Local IPC server and connection handling | Existing local transport; ACP stdio is a separate protocol transport |
| `runtime/contract.rs` | Versioned Command, Query, Control, Event, projection and identity contracts | Reuse domain operations; add only proven gaps |
| `runtime/journal.rs` | Durable append, publish, subscription and cursor replay | Source of committed BSH facts |
| `runtime/projection.rs` | Read models folded from Runtime state | ACP session and history projection |
| `runtime/session_repo.rs` | Shared session persistence | No ACP-specific transcript store |
| `runtime/executor.rs` | `TurnExecutor`, `TurnContext`, `TurnProgress` | Existing BSH turn execution seam |
| `runtime/agent_exec.rs` | Existing AgentExecutor implementation | BSH Agent execution stays here |
| `runtime/authz.rs` | Host-side authorization | Must remain authoritative |
| `runtime/turn_core.rs` | Shared turn orchestration | Must not be bypassed by ACP Server |
| `runtime/embed.rs` | Embedded Host startup/attach/stop for TUI | Critical lifecycle constraint |
| `caps.rs`, `subagent.rs` | Built-in capability assembly and local BSH child-agent implementation | Extension point for external delegation, not a ready-made generic ACP provider |

The existing contract already includes session creation, message submission, execution cancellation, session queries, timeline queries, pending approvals and approval decisions. It also has durable events for tool-call start/finish, turn request/success/failure, cancellation and approval transitions.

### 3.3 Important gaps and constraints found in source

1. **Runtime is crate-private.** `runtime/mod.rs` exposes crate-private modules and the Runtime entry points. ACP code should initially live inside `crates/bsh`; extracting a separate Workspace crate now would force premature public API expansion.

2. **RuntimeClient is synchronous.** Requests block on a response channel. Its event reader is separate. ACP JSON-RPC is naturally asynchronous and bidirectional, so the adapter must isolate blocking Runtime calls and must not block its protocol writer or notification reader.

3. **RuntimeClient already has unknown-outcome semantics.** A timed-out mutation can return `OutcomeUnknown` with its command ID. ACP must not translate this into a definite failure or blindly submit a new command. The adapter must reconcile using the same command identity or query authoritative session state.

4. **Authorization is local-only today.** `runtime/authz.rs` allows the Host's local OS user and explicitly rejects Remote and Device principals. The initial stdio ACP adapter can operate as a local interface, but this does not authorize a future network ACP transport. Remote ACP access requires a separate identity and authorization design.

5. **TUI can own an embedded Host.** `runtime/embed.rs` starts a Host in the TUI process when no owner exists and stops it when that TUI exits. When a Host already exists, TUI attaches. An ACP stdio process must not become the lifetime owner of the Runtime: IDE shutdown must not implicitly stop unrelated BSH execution.

6. **One session does not currently accept arbitrary concurrent turns.** The `SendMessage` path refuses when it cannot acquire the session turn lock. This is a conflict, not a prompt queue. The first ACP version must preserve this behavior and map it honestly; queued prompts require a separate Runtime design decision.

7. **The built-in subagent is not a generic backend interface.** The current subagent implementation constructs a child BSH Agent with inherited BSH configuration, policy and tools. `SubagentRegistry` and `SubagentRun` are not currently a generic remote-agent provider abstraction. ACP Client integration therefore needs a narrow backend seam; it cannot merely register an ACP process in the existing registry and claim the work is done.

8. **External approval ingress is missing.** The Runtime exposes approval decisions and records approvals raised by BSH turns. It does not yet expose a generic operation for an external ACP Agent to request a BSH-owned approval. This must be added to the existing Runtime contract before BSH can safely act as an ACP Client for agents that request permission.

9. **No ACP dependency or module exists in the current BSH crate.** The current `crates/bsh/Cargo.toml` does not declare an ACP SDK. SDK selection must be an explicit dependency review, not an assumed existing capability.

## 4. Terminology and role mapping

ACP defines two protocol roles: **Client** and **Agent**. "ACP Server" in this RFC means BSH running the ACP Agent role over a server transport, normally stdio. "ACP Client" means BSH running the ACP Client role and connecting to an external Agent.

| BSH role | ACP role | Execution owner |
|---|---|---|
| BSH ACP Server | Agent | BSH Runtime Host / BSH AgentExecutor |
| BSH ACP Client | Client | External ACP Agent for its own model/tool loop; BSH Runtime for BSH-side lifecycle, authorization, persistence and presentation |
| BSH GUI | Not an ACP role | BSH Runtime Host |
| BSH TUI | Not an ACP role | BSH Runtime Host |

An external ACP Agent is never represented as if its internal model loop were executed by BSH's `AgentExecutor`.

## 5. Architectural invariants

The following are mandatory:

1. **One Runtime authority.** GUI, TUI, ACP Agent adapter and ACP Client adapter use the same Runtime Host and shared Application Contract.
2. **No parallel domain model.** Session, execution, approval, event, workspace and audit facts remain in existing BSH domains. ACP identifiers and negotiated capabilities are integration metadata only.
3. **No direct Agent loop in adapters.** ACP Server must submit work through Runtime commands. It must not instantiate `AgentExecutor`, `Agent`, or call `TurnExecutor::execute` directly.
4. **No adapter-owned persistence.** ACP adapters may keep connection-local routing state, but durable BSH facts must be recorded by the Runtime.
5. **Host-side authorization.** ACP messages and client-provided metadata are untrusted. All state-changing operations pass through Host authorization and validation.
6. **No privilege inheritance by assertion.** A workspace path or ACP `cwd` is not a sandbox. A subprocess with the Host user's OS privileges can access more than that path unless a sandbox actually enforces the boundary.
7. **Disconnect is not cancellation.** An ACP connection closing must not automatically cancel a BSH execution unless the protocol operation or explicit policy says so.
8. **Capability honesty.** BSH advertises only ACP capabilities it can fully implement, including replay, cancellation, permissions and workspace semantics.
9. **Protocol version isolation.** ACP v1 and v2 schemas and lifecycle rules must not be mixed in one unversioned mapping layer.
10. **No stdout contamination.** In stdio mode stdout is protocol data only; logs and diagnostics go to stderr or the existing file-only logging path.

## 6. Target architecture

```text
                   External IDE / ACP Client
                              |
                         ACP / stdio
                              |
                    +-------------------+
                    | BSH ACP Agent     |
                    | adapter           |
                    +-------------------+
                              |
                         RuntimeClient
                              |
GUI Client -----------+       |       +----------- TUI Client
                      |       |       |
                      +-------+-------+
                              |
                    Existing Runtime IPC
                              |
                 +---------------------------+
                 | Existing RuntimeHost      |
                 |                           |
                 | Application Contract      |
                 | Session Repository        |
                 | AgentExecutor / Turn Core |
                 | Event Journal / Projection|
                 | AuthZ / Approval / Audit  |
                 | Workspace / Tasks / Jobs  |
                 +---------------------------+
                              |
                    Existing BSH facilities
                              |
                  Agent / Capabilities / Store


 BSH RuntimeHost / orchestration
              |
       ACP Client adapter
              |
        ACP / stdio
              |
       External ACP Agent
       (its own execution loop)
```

The diagram shows two adapter paths to the same Host. It does not imply that ACP Client and ACP Server must share one protocol connection or one process.

### 6.1 Placement

Initial implementation belongs in `crates/bsh/src/acp/`:

```text
crates/bsh/src/acp/
├── mod.rs
├── protocol/
│   ├── mod.rs
│   ├── v1/
│   └── mapping/
├── agent/
│   ├── mod.rs
│   ├── handler.rs
│   ├── session.rs
│   └── updates.rs
├── client/
│   ├── mod.rs
│   ├── connection.rs
│   ├── process.rs
│   └── requests.rs
├── bridge/
│   ├── mod.rs
│   ├── runtime.rs
│   ├── approvals.rs
│   └── subagent.rs
├── transport/
│   └── stdio.rs
└── testing/
    ├── fixtures.rs
    └── conformance.rs
```

These are logical boundaries. Do not create empty modules or split files before the first implementation stories require them. Do not create `crates/acp` in phase 1.

## 7. Runtime integration boundary

### 7.1 ACP adapters use RuntimeClient

Both ACP roles must interact with the Runtime through a narrow internal facade backed by `RuntimeClient`. The facade may provide async wrappers, event multiplexing and ACP-specific correlation, but it must not implement domain rules.

Proposed conceptual interface (not existing source code):

```rust
trait AcpRuntimePort {
    async fn create_session(...);
    async fn load_session_projection(...);
    async fn submit_turn(...);
    async fn cancel_execution(...);
    async fn query_session(...);
    async fn subscribe(...);
    async fn request_external_approval(...);
    async fn decide_approval(...);
}
```

The implementation should delegate to existing RuntimeClient operations wherever possible. Only `request_external_approval` is a known missing Runtime operation; other gaps must be proven by contract tests before adding APIs.

### 7.2 Blocking and async boundary

- Do not call blocking RuntimeClient methods directly on the ACP protocol event loop.
- Use a bounded blocking worker pool or a dedicated Runtime bridge thread.
- Keep exactly one ACP writer task per stdio connection to serialize JSON-RPC frames.
- Keep request/response correlation independent in each direction.
- Bound pending requests, queued notifications, frame size and event buffers.
- If a slow ACP peer cannot keep up, coalesce ephemeral progress where allowed; never silently drop durable approval or lifecycle facts.
- When the Runtime connection is lost, report the operation outcome as unknown until reconciled from Host state.

### 7.3 Runtime lifecycle and TUI coexistence

Phase 1 requires an independently owned `bsh host` for ACP server operation. The ACP stdio process attaches to that Host and must never own or stop it.

The TUI attaches to the same Host when it is running. If TUI started an embedded Host, that Host remains owned by the TUI process under the current implementation; therefore concurrent long-lived ACP use must not rely on a TUI-owned embedded Host. The operator must start `bsh host` as the independent authority for concurrent GUI/TUI/ACP usage.

A later Host supervisor/service-manager feature may provide auto-start. It must preserve the invariant that the ACP stdio process lifetime is not the Host lifetime.

## 8. BSH as ACP Agent (ACP Server)

### 8.1 Responsibility

The ACP Agent adapter exposes BSH's existing Agent capability. It is not an Agent runtime.

Request path:

1. ACP peer initializes and negotiates a supported ACP version.
2. Adapter validates request state, capabilities, frame limits and workspace policy.
3. Adapter maps `session/new` to Runtime `CreateSession`.
4. Adapter stores or retrieves the protocol-to-domain binding using BSH-owned session metadata.
5. `session/prompt` maps to Runtime `SendMessage`.
6. Runtime accepts or rejects the command and owns execution.
7. Adapter consumes Runtime events and projections, then emits ACP `session/update`.
8. Completion is determined from authoritative Runtime execution state, not from an adapter-local timer.
9. `session/cancel` maps to `CancelExecution` for the matching active execution.

### 8.2 Session identity

- BSH `SessionId` remains the canonical session identity inside BSH.
- ACP `sessionId` is an opaque protocol identifier.
- Binding metadata is stored with the BSH session or a Runtime-owned integration metadata facility.
- Do not add an ACP-owned durable session database.
- Do not advertise session loading/resume until the binding survives process restart and the complete history can be replayed correctly.

### 8.3 Initial ACP v1 capability profile

Advertise only the baseline operations that pass conformance tests:

- `initialize`
- `session/new`
- `session/prompt`
- `session/cancel`
- `session/update`

Optional methods such as `session/list`, `session/load`, `session/resume`, `session/close`, modes, config options, slash commands, terminal and filesystem capabilities remain unadvertised until fully supported.

In particular, do not advertise `loadSession` merely because BSH stores transcripts. ACP load requires correct replay semantics and stable ACP-to-BSH session binding.

> **Status (2026-12).** The profile has grown since this section was written, one
> method at a time and only with the conformance test that proves it:
> `session/load`, `session/resume`, `session/list`, `session/delete`,
> `session/close`, `session/set_mode`, `session/set_config_option`,
> `$/cancel_request`, `authenticate`/`logout` (refused by name, because a stdio
> adapter has no login method), `resource_link` and `image` prompt blocks, and the
> `current_mode_update` / `config_option_update` / `session_info_update` updates.
> Each is a command to the Host or a fact the Host journalled; none is adapter
> state. What remains unadvertised is unchanged in kind - `fs/*`, `terminal/*`,
> `elicitation/*`, and the methods the schema gates behind `unstable_*`
> (`session/fork`, `session/status`, `providers/*`, proxy chains). The
> authoritative support table is `docs/acp.md`; a capability is its presence in
> `initialize`'s answer, and a test fails when the advertisement and the dispatch
> drift apart.

### 8.4 Prompt and update semantics

ACP v1 prompt completion and BSH's accepted-background-execution model are not identical. The adapter must:

- Submit one Runtime command and retain its command and execution correlation.
- Emit supported progress updates from live Runtime frames.
- Map committed messages and tool events from the Runtime projection.
- Complete the ACP prompt request only when the corresponding BSH execution reaches a terminal state.
- Return a protocol error only when the prompt was not accepted; a post-acceptance execution failure is reported as an execution result/update according to the ACP v1 schema.
- Reconcile timeouts and disconnects against Runtime state rather than resubmitting a new prompt.
- Reject a second prompt for a session while BSH reports an active conflicting execution; do not claim queue semantics that the Runtime does not provide.

The event mapper must distinguish durable facts from ephemeral stream fragments. A live assistant token fragment may be forwarded as a transient ACP update, but replay must be reconstructed from committed BSH messages. Tool start/finish, approval and terminal execution transitions must preserve their causal order.

### 8.5 Permission bridge

When BSH's own Agent requests an approval, the Runtime remains the authority and the ACP Client peer may be asked to present/answer the approval through the ACP permission method.

The adapter must preserve the Runtime approval ID, action digest, target, requesting tool/agent, risk and expiry. The response is submitted through the existing Runtime approval-decision operation. If another BSH interface decides first, the ACP response is stale and must not overwrite the Host decision.

The adapter must not synthesize an approval result or bypass the Host's audit trail.

## 9. BSH as ACP Client

### 9.1 Responsibility

The ACP Client adapter connects BSH to an external ACP Agent. The external Agent owns its model loop, internal tool execution and remote session state. BSH owns:

- connection and subprocess lifecycle;
- negotiated protocol version and capabilities;
- the BSH-side parent session and delegation context;
- permission presentation and Host-side decision recording;
- the external execution's BSH-visible status and transcript projection;
- cancellation requests and their observed outcomes;
- redaction and audit of integration metadata.

### 9.2 Do not treat current SubagentRegistry as a ready-made ACP backend

The current built-in subagent path creates another BSH Agent using the parent's model configuration, policy and tools. It is not a pluggable external Agent interface.

Introduce a narrow backend seam inside the existing delegation domain before ACP Client is attached. Conceptually:

```rust
enum SubagentBackendKind {
    Builtin,
    Acp,
}

trait SubagentBackend {
    async fn start(...);
    async fn send(...);
    async fn cancel(...);
    async fn observe(...);
}
```

This is a design sketch, not a request to add a generic plugin framework. Keep the existing built-in path as the default backend. The ACP backend should be one concrete implementation.

Persist ACP connection/session identifiers and backend kind as metadata on the existing BSH subagent/delegation record. Do not create a parallel ACP task board or session history store.

### 9.3 Workspace and process security

This is a P0 security gate.

An ACP `cwd` only identifies the working directory; it does not constrain a process. The ACP v1 specification explicitly notes that workspace roots constrain shell access only when a sandbox enforces them.

Therefore:

- Do not launch an external ACP Agent with unrestricted Host-user privileges and assume `cwd` confines it.
- Before enabling local stdio ACP agents with workspace write access, prove that the existing sandbox facilities can confine the entire external Agent process tree and its descendants.
- If that proof is unavailable, disable writable local ACP process execution by default. Provide a read-only or explicitly user-approved execution mode only if its actual security boundary is demonstrable.
- Do not pass the BSH vault, provider API keys, arbitrary environment variables or unrelated workspace credentials to the child process.
- Launch commands without a shell; validate executable path, arguments, environment allowlist and working directory.
- Treat ACP-provided MCP server commands and environment values as untrusted executable configuration. Require explicit approval of the exact command, arguments and environment variable names before launch.
- Do not log secrets or include credential values in ACP updates, errors or persisted metadata.

The initial client must not advertise optional ACP Client filesystem or terminal capabilities until BSH can enforce their authorization and sandbox semantics. An external Agent may use its own tools, but BSH must not misrepresent those tools as BSH-mediated operations.

### 9.4 External permission requests

An external Agent may call the ACP Client permission method. BSH must route this into a Runtime-owned approval request so that GUI and TUI can display it and the decision is durable and auditable.

The current Runtime contract exposes approval decisions but lacks a generic externally-originated approval request. Add the smallest contract extension necessary:

- a command to request an external approval, scoped to workspace/session/external execution;
- a durable approval event containing a sanitized action description, requesting Agent identity, capability/scope, risk, expiry and action digest;
- an existing approval projection visible to GUI/TUI;
- a response path that resolves the pending request and returns the exact ACP permission outcome;
- rejection on expired, duplicate, mismatched or already-decided requests.

The remote Agent's statement that an action is safe is not authorization. BSH policy and user approval remain authoritative.

### 9.5 Mapping external updates

Map ACP updates into the existing BSH delegation/subagent presentation model without claiming remote operations were executed by local BSH tools.

Preserve source identity and update kind. At minimum, distinguish:

- remote assistant text;
- remote tool call and result;
- remote plan/progress;
- permission request and decision;
- remote execution state;
- remote terminal or file-diff content when supported;
- connection loss, cancellation requested and cancellation confirmed.

If the current subagent transcript model cannot represent a required ACP update without loss, extend that existing model with typed update variants. Do not serialize arbitrary ACP JSON blobs as the only durable record.

## 10. Protocol version and transport strategy

### 10.1 ACP version policy

- **Phase 1:** ACP v1 stable only.
- **Future:** ACP v2 only after it is stable and after a separate schema, lifecycle, migration and SDK review.
- Negotiate the version during `initialize`; never infer it from a peer name or SDK version.
- Keep version-specific wire types under `protocol/v1` and future `protocol/v2`.
- Normalize into a small internal adapter model only where semantics are genuinely shared.
- Unknown enum values must be handled according to the negotiated version's forward-compatibility rules.
- Do not mix v1 `session/load` with v2 `session/resume`, or v1 Client filesystem/terminal methods with v2's MCP-oriented model.

ACP v2 is currently documented as Draft and contains breaking lifecycle and capability changes. It is not the phase-1 implementation target.

### 10.2 Transport

- Initial transport: stdio.
- ACP Server: stdout is exclusively ACP JSON-RPC frames; stderr/file-only logging for diagnostics.
- ACP Client: launch configured local Agent processes without a shell and manage stdin/stdout/stderr separately.
- HTTP or remote ACP transport is deferred. It requires explicit authentication, authorization, TLS, endpoint allowlists, credential storage, timeouts and SSRF controls.
- Do not add a network listener as a side effect of enabling stdio ACP.

### 10.3 SDK decision

Select an ACP Rust SDK only after a short spike verifies:

1. stable v1 schema coverage;
2. bidirectional JSON-RPC request handling;
3. stdio process lifecycle and cancellation;
4. protocol version negotiation;
5. forward-compatible enum handling;
6. dependency/MSRV/platform compatibility with the BSH workspace;
7. license and maintenance status.

If the SDK cannot meet these requirements, use generated protocol types from the official schema plus a small transport adapter. Do not hand-maintain a second copy of the complete ACP schema.

## 11. Runtime Contract Gap Analysis

| Capability | Current status | Required action |
|---|---|---|
| Create BSH session | Existing `CreateSession` / RuntimeClient helper | Direct mapping |
| Submit BSH turn | Existing `SendMessage` | Direct mapping plus ACP lifecycle bridge |
| Cancel BSH execution | Existing `CancelExecution` | Resolve active execution ID, then map |
| Read session/timeline | Existing queries and projections | Direct mapping; define replay policy |
| Durable BSH events | Existing Journal append/publish/subscribe | Adapter event mapping and cursor recovery |
| Approval decision | Existing `DecideApproval` | Direct mapping with digest validation |
| External approval ingress | Not present as generic Runtime operation | Add narrowly scoped command/event/projection |
| Generic remote subagent backend | Not present; built-in child is a local BSH Agent | Add backend seam to existing delegation domain |
| ACP session binding persistence | No ACP-specific binding currently exists | Add Runtime-owned session integration metadata |
| Concurrent prompt queue | Not supported by current SendMessage path | Preserve conflict behavior in v1; separate future RFC if needed |
| Runtime-independent ACP process lifetime | Current TUI embedded ownership is TUI-scoped | Require standalone Host for phase 1 ACP |
| Remote principal authorization | Explicitly disabled in current Authz | No remote ACP transport in phase 1 |
| Whole-process sandbox for ACP Agent | Not established by the reviewed ACP path | P0 proof before writable local ACP execution |
| Async Runtime bridge | RuntimeClient is blocking | Bounded bridge worker and protocol writer |
| ACP v1 schema and SDK | No ACP dependency in BSH crate | Version/SDK spike and conformance tests |

## 12. Proposed ADRs

### ADR-ACP-001 — ACP is an adapter, not a Runtime

**Decision:** Both ACP roles are protocol adapters over the existing BSH Runtime. No ACP-specific execution authority or core domain model is allowed.

### ADR-ACP-002 — One Runtime Host for GUI, TUI and ACP

**Decision:** GUI, TUI, ACP Agent and ACP Client all use the same Host and Application Contract. The ACP stdio process never owns or shuts down the Host.

### ADR-ACP-003 — ACP Agent uses RuntimeClient

**Decision:** BSH's ACP Agent role submits commands, queries state and consumes events through RuntimeClient or a thin facade backed by it. It never calls AgentExecutor or TurnExecutor directly.

### ADR-ACP-004 — ACP Client is an external delegation backend

**Decision:** BSH's ACP Client role is integrated through a narrow backend seam in the existing delegation/subagent domain. The existing built-in BSH subagent remains the default backend.

### ADR-ACP-005 — BSH identifiers remain canonical

**Decision:** BSH SessionId, ExecutionId and approval identifiers remain canonical internally. ACP identifiers are opaque bindings stored as integration metadata under Runtime ownership.

### ADR-ACP-006 — Journal-backed updates

**Decision:** Durable Runtime events and projections are the source of truth. Live fragments are transient. Replay and live delivery must not duplicate or omit committed facts.

### ADR-ACP-007 — Runtime owns all approvals

**Decision:** ACP permission requests become Runtime-owned approvals. All decisions use the existing approval decision and audit path. External approval ingress is a required contract extension.

### ADR-ACP-008 — stdio first; no implicit network service

**Decision:** Phase 1 uses stdio only. Remote transport is a separate security and identity project.

### ADR-ACP-009 — ACP modules stay inside crates/bsh initially

**Decision:** Implement under `crates/bsh/src/acp`. Extract a standalone crate only after the adapter API is stable and a second consumer justifies it.

### ADR-ACP-010 — ACP v1 stable first

**Decision:** Phase 1 targets ACP v1 stable. ACP v2 Draft is excluded until stable and separately reviewed.

### ADR-ACP-011 — Standalone Host required for concurrent ACP use

**Decision:** Phase 1 ACP server attaches to an independently owned `bsh host`. It cannot start an embedded Host whose lifetime is tied to the ACP stdio process.

### ADR-ACP-012 — Sandbox is a release gate for local ACP agents

**Decision:** Do not enable writable local external ACP Agent processes until the complete child process tree is proven to run under an enforceable workspace/permission sandbox.

## 13. Implementation plan and user stories

Each story is sized at no more than three working days. Estimates exclude review wait time and are planning estimates, not commitments.

### P0 — Protocol and security feasibility

| ID | User story | Estimate | Acceptance |
|---|---|---:|---|
| ACP-01 | As a maintainer, I can pin and document the stable ACP v1 schema/SDK decision. | 2d | Version negotiation and representative messages pass schema tests; dependency/MSRV/license reviewed |
| ACP-02 | As a maintainer, I can prove whether the existing sandbox can confine an ACP child process tree. | 3d | Positive and negative filesystem/process/network boundary tests; fail closed if unsupported |
| ACP-03 | As a maintainer, I can specify the Runtime Host ownership requirement for ACP. | 1d | ACP process attaches to standalone Host and cannot stop it |

### P1 — Shared Runtime bridge and ACP Agent

| ID | User story | Estimate | Acceptance |
|---|---|---:|---|
| ACP-04 | As a maintainer, I can bridge blocking RuntimeClient calls without blocking ACP protocol I/O. | 3d | Bounded workers, cancellation, timeout and unknown-outcome tests |
| ACP-05 | As an IDE, I can initialize a BSH ACP Agent and negotiate v1 capabilities. | 2d | Strict initialize state machine and capability conformance |
| ACP-06 | As an IDE, I can create a BSH-backed ACP session. | 2d | Session binding points to one existing BSH Session; no parallel store |
| ACP-07 | As an IDE, I can prompt BSH and receive progress and terminal result updates. | 3d | Updates correlate to one Runtime execution; failure and cancellation are distinct |
| ACP-08 | As an IDE, I can cancel an active BSH execution. | 2d | Cancellation maps to Host and reports confirmed terminal state |
| ACP-09 | As an IDE, I can receive BSH approval requests through ACP. | 3d | Runtime approval digest and decision are preserved; stale decisions rejected |
| ACP-10 | As an IDE, I can reconnect without corrupting or duplicating session history. | 3d | Only advertise replay/load if full history and binding recovery pass tests |

### P2 — ACP Client and external delegation

| ID | User story | Estimate | Acceptance |
|---|---|---:|---|
| ACP-11 | As BSH, I can launch and negotiate a configured local ACP Agent. | 3d | No shell invocation; strict executable/args/env policy; bounded stdio |
| ACP-12 | As BSH, I can represent an ACP Agent as a backend in the existing delegation domain. | 3d | Built-in backend remains unchanged; backend kind and remote binding persist |
| ACP-13 | As a user, I can see external Agent updates in the existing BSH subagent presentation. | 3d | Typed source-aware updates; no false attribution to local tools |
| ACP-14 | As a user, I can approve or reject an external Agent permission request in GUI/TUI. | 3d | Runtime-owned approval event, UI projection and auditable decision |
| ACP-15 | As a user, I can cancel external work and see whether cancellation was confirmed. | 2d | Request, acknowledged cancellation and unknown/disconnected outcomes are distinct |
| ACP-16 | As a user, I can inspect the external Agent transcript and final result. | 2d | Result is stored through existing delegation/session persistence |

### P3 — Conformance and release

| ID | User story | Estimate | Acceptance |
|---|---|---:|---|
| ACP-17 | As a maintainer, I can run ACP v1 Agent-role conformance tests. | 3d | Initialize, session, prompt, updates, cancellation and error cases covered |
| ACP-18 | As a maintainer, I can run ACP v1 Client-role conformance tests against test Agents. | 3d | Bidirectional requests, permission, cancellation and disconnect cases covered |
| ACP-19 | As a maintainer, I can verify cross-platform stdio behavior. | 3d | Windows, macOS and Linux process/pipe tests pass |
| ACP-20 | As an operator, I can diagnose ACP connections without leaking protocol data or secrets. | 2d | stdout purity, redaction, structured stderr/file logs and useful failure codes |

## 14. Testing strategy

### 14.1 Contract tests

- ACP initialize before any session method; reject requests before initialization.
- Version mismatch and unsupported capability behavior.
- Request ID correlation in both directions.
- Malformed JSON-RPC, oversized frames and invalid content blocks.
- Unknown method and unsupported capability errors.
- No JSON-RPC batch support unless the negotiated ACP version explicitly defines it.

### 14.2 Runtime integration tests

- Create session through ACP, then read the same session through TUI RuntimeClient.
- Create session through TUI, then expose it through ACP only when binding/replay support is enabled.
- Prompt from ACP and observe the same execution in GUI/TUI.
- Cancel from ACP and verify the Host's terminal execution state.
- Approval decided from TUI while ACP is waiting; ACP must observe the already-decided state.
- Runtime restart during prompt; reconcile rather than duplicate.
- Two ACP connections race on the same session; preserve Host conflict semantics.

### 14.3 Security tests

- Unapproved executable, changed executable path and argument injection.
- Secret environment leakage to child process, logs and session metadata.
- Symlink/path traversal and workspace-root escape.
- Child process spawning descendants outside the sandbox.
- External Agent permission forgery and stale action digest.
- ACP disconnect while an operation is active.
- Unauthorized attempt to stop Host or access another workspace.
- Slow/malicious peer flooding frames or withholding reads.

### 14.4 Cross-platform tests

Stdio framing, process termination, pipe closure, child reaping, environment handling and path canonicalization must be tested on Windows, macOS and Linux. Platform-specific sandbox capability must be reported honestly; do not silently downgrade a requested restricted mode to unrestricted execution.

## 15. Risks and mitigations

| Risk | Severity | Mitigation |
|---|---|---|
| ACP stdio process accidentally owns Host lifetime | Critical | Require independently owned Host in phase 1 |
| External ACP process escapes workspace boundary | Critical | Whole-process sandbox proof before writable mode |
| External permission bypasses BSH approval | Critical | Runtime-owned approval ingress and digest-bound decision |
| ACP event mapping loses or duplicates history | High | Journal cursor, projection reconciliation and conformance tests |
| RuntimeClient blocking stalls protocol | High | Bounded bridge workers and one protocol writer |
| ACP v1/v2 semantic mixing | High | Versioned wire modules and stable-v1 phase 1 |
| Built-in subagent assumptions leak into remote backend | High | Narrow backend seam; preserve remote source identity |
| Concurrent prompt conflict is misreported as queued | Medium | Preserve current conflict behavior; do not advertise queue |
| SDK adds incompatible dependency/MSRV | Medium | P0 dependency spike before implementation |

## 16. Rollout and exit criteria

1. Complete P0 protocol, SDK and sandbox feasibility.
2. Implement ACP Agent role first; it exercises the existing Runtime Contract with the least new execution machinery.
3. Verify the same session and execution are visible from GUI and TUI.
4. Implement the generic external approval ingress and delegation backend seam.
5. Add ACP Client role behind an explicit feature/configuration gate.
6. Enable writable local ACP Agents only on platforms where the sandbox proof passes.
7. Keep remote/network ACP transport disabled until remote identity and authorization are implemented.

Phase 1 is complete only when:

- ACP Agent and ACP Client both use the existing Runtime Host;
- GUI, TUI and ACP observe the same BSH session/execution/approval facts;
- no duplicate Runtime or parallel core store exists;
- ACP disconnect does not stop the Host or silently cancel unrelated work;
- all permissions are Host-owned and auditable;
- local external Agent execution cannot exceed the configured sandbox boundary;
- ACP v1 conformance tests pass on supported platforms.

## 17. References

- [ACP v1 Overview](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/overview.mdx)
- [ACP v1 Session Setup](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v1/session-setup.mdx)
- [ACP v2 Draft Overview](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v2/overview.mdx)
- [ACP v2 Migration Guide](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v2/migration.mdx)
- [BSH Multi-Interface Architecture](../bsh-multi-interface-architecture.md)
- [Multi-Interface Runtime RFC](./multi-interface-runtime.md)
- [TUI RFC](../tui/rfc.md)
- [BSH Subagents](../bsh-subagents.md)

---

## Review questions

1. Should phase 1 ACP Server require an already-running `bsh host`, or should a separate Host supervisor be delivered first?
2. Which sandbox implementation can enforce the entire ACP child process tree on each supported platform?
3. Should ACP Client external delegation initially be exposed only through the existing `spawn_agent` tool, or also through a user-visible explicit Agent selector?
4. Which ACP v1 optional capabilities are required by the first target IDE, beyond the baseline profile in this RFC?

This document described a design first; the Agent role now exists in
`crates/bsh/src/acp`, is launched by `bsh acp`, and is documented for editors in
[`docs/acp.md`](../acp.md).

The delegation backend seam of §9.2 also exists (ACP-12): a run records a
`SubagentBackend` - the built-in child by default, `acp` for an external Agent
with its connection and remote session id - and that binding is persisted with
the run's metadata and honoured on restore. `docs/bsh-subagents.md` documents the
seam as it stands.

The ACP-11 connection now also drives turns: `acp::client` opens a session in the
approved directory, sends one `session/prompt` and follows it to its answer,
recording the streamed text and tool-call ids and answering every request the
external Agent makes while the turn is outstanding - `cancelled` for a
permission request, `method not found` for anything this client does not
implement. `bsh acp connect --prompt <text>` is the end-to-end path. What is
still missing is the projection half of P2: the external Agent's run is not yet
created by BSH delegation, so its turn is not yet visible in the GUI/TUI
subagent presentation (ACP-13), its permission requests cannot reach a user for
a real decision (ACP-14), and cancellation is sent but not confirmed (ACP-15).
