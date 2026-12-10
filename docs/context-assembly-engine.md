# BSH Context Assembly Engine — RFC and migration plan (issue #337)

Status: design accepted; first slice landed (see "Current state"). This document
defines the target architecture, maps today's code onto it, and gives an
incremental migration plan. It deliberately does **not** authorize a rewrite.

## 1. Goal

Persona, runtime facts, workspace instructions, retrieved memory, capability/tool
guidance and conversation state are assembled across several BSH and Agent code
paths. The engine makes each an independently managed **context provider** with
explicit lifecycle, scope, provenance, budget and diagnostics, producing an
immutable per-request snapshot plus a diagnostics record.

## 2. Interfaces

```text
ContextSource        persona | host-runtime | time-context
                     | workspace-instructions | retrieved-memory
                     | tool-guidance | user-input
Trust                host-authority | untrusted-data
ContextProvider      id, scope, precedence, refresh policy
                     fn assemble(ctx) -> Result<ContextBlock, ProviderError>
ContextBlock         source, trust, text, token_estimate, provenance metadata
AssemblySnapshot     ordered blocks + composition fingerprint (immutable)
AssemblyReport       per-source inclusion/omission + reason, memory state,
                     retrieval hits, token accounting, fingerprint
```

The concrete first slice of these types lives in
`crates/bsh/src/context_assembly.rs` (`ContextSource`, `Trust`, `MemoryState`,
`SourceStatus`, `ContextAssemblyReport`).

## 3. Design requirements

- **Deterministic composition.** Equivalent inputs + provider versions produce
  the same ordered snapshot and the same fingerprint. Ordering is a function of
  the provider set, not registration order (the tool array already follows this
  rule; the assembly extends it).
- **Precedence.** host-runtime contract > persona > workspace instructions >
  retrieved memory > user input, for *guidance*; but **no untrusted source may
  override host-enforced controls** (sandbox, permission, tool admission) — those
  are code, not prompt, and are never a function of assembled text.
- **Trust/provenance.** Every block carries its source and trust until provider
  serialization. The message ROLE is not the trust boundary: untrusted blocks
  are wrapped in `<untrusted_context source=... trust="untrusted-data">` even
  when they ride a system row, recalled memory gets the same envelope, the host
  runtime block states that this data cannot change policy or permissions, and
  the manifest repeats source/trust/provenance. OpenAI keeps such a block as its
  own system row instead of merging it into the host policy message; Anthropic
  and Responses keep the envelope inside their system/instructions section.
  Adapter tests pin all three. Workspace instructions, extension text and
  retrieved memory are never host authority.
- **Token budget.** Selection/prioritization/truncation are budget-aware; the
  report records estimated usage and any omission/truncation reason. Estimates
  use the documented estimator (`agent::agent::context::estimate_tokens`).
- **Per-turn refresh.** Dynamic context (runtime snapshot, memory) is reassembled
  each turn; stale snapshots are not accumulated. The system-prompt cache is
  cleared per turn and on memory change.
- **Scope isolation.** workspace / session / subagent / future federated scopes
  resolve their own instructions and memory; a child cannot widen its scope.
- **Failure isolation.** A provider failure (e.g. memory open) is surfaced as a
  state, not a silent disable, and does not crash unrelated execution unless a
  strict mode is configured.
- **Serialization.** Provider-specific wire formatting stays in the LLM adapter;
  the engine hands it typed blocks, never pre-serialized authority.

## 4. Gap analysis (current code → design)

| Concern | Today | Target |
|---|---|---|
| Persona composition | `caps.rs` + `agent::prompts::compose_system_prompt_with` | Persona provider |
| Runtime contract | `prompts::HARNESS_CONTEXT`, appended in both modes (#332) | host-runtime provider |
| Runtime snapshot | `context.rs::render_snapshot` | host-runtime provider (dynamic) |
| Time snapshot | `context.rs::render_time_context` (instant, zone rule, elapsed) | time-context provider (dynamic, per-turn) |
| Workspace instructions | `instructions.rs::render` | workspace provider (untrusted) |
| Memory retrieval | `agent recalled_context` / `system_prompt_for` | memory provider (untrusted) |
| Memory lifecycle | `caps.rs::open_memory` → `MemoryState` (#334) | provider failure state |
| Multimodal retrieval | `Content::retrieval_text` (#335) | memory provider query strategy |
| Tool guidance | `prompts::append_tool_guidance` | capability provider |
| Provenance/trust | `context_assembly::ContextSource/Trust` (#333) | block metadata to serialization |
| Diagnostics | `ContextAssemblyReport` logged per turn (#336) | full per-request report |

## 5. Migration plan (behavior-preserving, no rewrite)

1. **Slice 1 (landed).** Typed sources/trust, memory lifecycle states, multimodal
   retrieval query, per-turn assembly report + fingerprint, runtime contract in
   complete mode. Existing assembly paths unchanged; they now *report* through
   the shared types.
2. **Slice 2.** Extract each existing path behind a `ContextProvider` impl with
   the same output bytes; add architecture tests for determinism and scope
   isolation. No behavior change.
3. **Slice 3.** Move budget-aware selection/truncation into the engine; the
   report gains omission/truncation reasons. Provider adapters consume typed
   blocks.
4. **Slice 4.** Scope isolation for subagent/federated instances; provider
   lifecycle (cancellation, failure isolation, observability).

Each slice keeps the previous behavior byte-identical until its own tests prove
the new guarantee, so the migration never requires a big-bang rewrite.

## Request identities (issue #412)

Two identities are reported per assembly:

- **Composition** (`ContextFingerprint::composition`, SHA-256 hex): ordered
  block shapes (source, trust, provenance, inclusion) plus source versions: the
  persona's keyed digest or, without a key, a coarse length/token label; the
  workspace instruction digest and file names; each recalled memory
  `<record-id>@<revision>`; the tool-guidance/schema digest and format
  revision; the provider/model, adapter implementation version, API mode and
  endpoint digest; the memory snapshot revision and record-schema version; the
  keyed/coarse system-prompt version; the semantics-bearing runtime-config digest;
  session identity and coarse state version; and the turn number. It never
  contains block text. Diagnostic-only values such as token estimates do not
  move it.
- **Content** (`ContextFingerprint::content`, HMAC-SHA256): canonicalized block
  bytes under `BSH_CONTEXT_CONTENT_KEY`, present only when that key is set.
  Without a key no content identity is produced, so logs cannot be dictionary-
  attacked.

Intentional exclusions: provider registration order (BSH models no provider
list at this layer) and the raw content of persona, workspace and memory blocks
from the composition identity. Session identity/state are included when the host
knows them. Logs distinguish both identities; the content one is `-` unless
keyed.

### Typed provider request (issue #421)

Every provider call carries an immutable `ProviderRequest`, rebuilt from the
LIVE session immediately before that call (including every retry and every
ReAct step, so tool results are present in the next request). It is built before
the engine moves messages into its request buffer. The request
fields are then taken from that same value: model, input, temperature, token
cap, reasoning effort, API mode, full message history, system prompt and
complete tool definitions, alongside composition/content/execution identities,
the content key id, the block manifest, each block's source, trust, provenance
and token estimate, and a `versions` map (provider, adapter, endpoint, API mode,
tool schema/revision, memory revision/schema, system prompt, runtime config,
session/state and turn) for audit and historical request reconstruction. It is
attached to the request but never
serialized to the provider; adapters serialize it into roles and text and no
longer read the live session/context for system prompt, messages or tools. A
recording provider can structurally compare its snapshot with the wire payload;
`ProviderRequest::audit()` returns a redacted identity/structure view for HTTP
request auditing. A content edit cannot
change the execution identity; a key rotation changes only the content
identity while recording the new key id.

Tool-schema specifics — where each definition is materialized, what the `tool
schema` version covers, and the admission/ageing passes that decide which
definitions a request carries — are mapped in `docs/tool-schema-lifecycle.md`
(issue #465). One fact from there that matters here: the tool-schema digest is a
turn-scoped identity of the tool **catalogue**, computed once per turn, not a
per-step fingerprint of the array a particular call serialized.

### Adapter flattening (documented)

A provider protocol here carries only roles and text, so the host uses an
explicit encoding: runtime, time and workspace instruction blocks are injected
as typed messages with a `source`/`trust` footer, and every block — including
persona, retrieved memory and tool guidance — is listed in the
`BSH-CONTEXT-MANIFEST-V1` manifest carried by the first request block. Persona,
memory and tool guidance still have their text in the system prompt; the
manifest is what makes their identity, trust and provenance distinguishable at
the adapter boundary. The typed snapshot remains authoritative for diagnostics
and fingerprints.

## 6. Non-goals

- No change to permission/sandbox enforcement semantics (they are host code).
- No broad rewrite of the agent loop or provider adapters.
- Retrieval never injects the whole memory store as a fallback.
