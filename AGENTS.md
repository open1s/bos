# BOS Agent Instructions

High-signal facts for working in this repo.

---

## agent-desktop
Use `agent-desktop` to see and operate desktop apps. Before the first use, run
`agent-desktop skills get desktop` and `agent-desktop skills get platform`, and follow them.


## Workspace Structure

```
crates/
├── agent/          # Core agent: tools, skills, hooks, plugins, sessions, memory
├── bus/            # Pub/sub, queryable, caller/callable
├── config/         # TOML/YAML config loading
├── jsbos/          # Node.js bindings (NAPI-RS)
├── logging/        # Tracing, instrumentation
├── nbos/           # Python bindings (cdylib, maturin)
├── qserde/         # rkyv archive support used by the bus wire format
├── qserde_derive/  # Derive macros for qserde
├── react/          # ReAct engine, LLM integration
├── ferris-bindings/# Host-neutral helpers shared by the Python/JS Ferris bindings
└── resource/       # Standalone resource subsystem + `rex` CLI (no dependents)
```
---
## Version Control
This repo use jj(jujutsu) for version management
Core Concepts
- change_id: Unique identifier for a change (use this, NOT commit hash)
- stack: Ordered list of changes (your working history)
- working copy: Always attached to a change

Key difference from Git:
jj is stack-based, not branch-based. You are expected to edit, reorder, and clean history before pushing.
```bash
# Status
jj status

# Create new change
jj new

# Describe change
jj describe -m "<crate>: <title>"

# View stack
jj log

# Edit change
jj edit <change_id>

# Split change
jj split

# Squash into parent
jj squash

# Reorder changes
jj rebase -r <change_id> -d <destination>
```
---

## Essential Commands

```bash
# Build the workspace
cargo build --workspace

# Test single crate / whole workspace
cargo test -p <crate>
cargo test --workspace

# Lint (warnings are errors) and format
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all

# API docs (fails on any missing-docs warning)
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps

# Standalone resource CLI
cargo run -p rex -- --help

# Python binding (crates/nbos)
cd crates/nbos && maturin develop

# Node.js binding (crates/jsbos)
cd crates/jsbos && npm install && npm run build
```

---

## Crate Dependencies

Each layer depends only on the layers to its right:

```
nbos / jsbos  →  agent  →  react  →  bus  →  logging  →  config
```

- `qserde` / `qserde_derive` provide the rkyv-backed wire format that `bus`
  serializes payloads with.
- `resource` is an independent subsystem; nothing in the agent stack depends on
  it (it pulls `bus`/`config`/`logging` only for its optional `cli` feature).

**Key**: Agent-to-agent messaging and pub/sub flow through `bus`. Direct
request/response work (LLM calls, tool execution) flows through the trait seams
in `react` (`LlmClient`, `Tool`/`AsyncTool`), not the bus.

---

## Python/JS Bindings

| Bindings | Entry | Build |
|----------|-------|-------|
| Python | `crates/nbos/` | `maturin develop` |
| JS | `crates/jsbos/index.js` | `npm run build` |

**User guides**: `docs/python-user-guide.md`, `docs/javascript-user-guide.md`, `docs/rust-user-guide.md`

---

## Unified API (Python ↔ JS)

Python and JavaScript APIs are designed to be consistent:

```python
# Python
from nbos import BrainOS, tool

@tool("Add")
def add(a, b): return a + b

async with BrainOS() as brain:
    agent = brain.agent("assistant").register(add)
    result = await agent.ask("What is 2+2?")
```

```javascript
// JavaScript
const { BrainOS, ToolDef } = require('brainos');

const addTool = new ToolDef('add', 'Add', (args) => args.a + args.b, ...);
const brain = new BrainOS();
await brain.start();
const agent = brain.agent('assistant').register(addTool);
const result = await agent.ask('What is 2+2?');
```

---

## Testing Notes

- Use `#[tokio::test]` for async tests
- Run with: `cargo test -p <crate> name -- --nocapture`
- Set `RUST_LOG=debug` for tracing output
- Current green baselines (2026-11-15, durable-record-kernel + ferris memory work):
  - Rust: hostkit 36; agent 579 lib + integration suites; federation 262;
    ferris-core 246, ferris-sdk 64, ferris-runtime 4; bsh 1906 lib
    (9 ignored; the browser drag-selection test is load-sensitive and green
    in isolation) - all 0 failed
  - Python (`cd crates/nbos && pytest -m "not llm"`): 277 passed, 4 deselected,
    1 pre-existing failure (`test_agent_builder_with_reasoning_methods`,
    stale installed native build; unrelated to the memory kernel)
  - JS (`cd crates/jsbos && npx ava`): 140 tests passed

---

## Code Comments and Documentation

Follow **no code comment but meaningful comments**: default to no comment. Add one only
when it carries information the code, names, types, and structure do not
already communicate - non-obvious intent, an invariant, a constraint, or a
safety contract. Prefer self-explanatory code over narration.

- **No code comments, No code comments.** Code comment only allow less than code 1%.

- **Do not narrate code.** Do not add line-by-line comments for assignments,
  loops, conditionals, straightforward transformations, or obvious function
  calls. Do not restate a function or variable name in prose.
- **Do not add boilerplate comments.** Avoid comments that merely announce the
  next operation, repeat a section heading, or claim what the immediately
  following statement plainly does.
- **Explain intent and constraints.** Add comments where they preserve
  non-obvious design rationale, trade-offs, domain rules, invariants,
  assumptions, compatibility requirements, or reasons a seemingly simpler
  alternative is incorrect.
- **Explain complex algorithms selectively.** Document the key idea, important
  boundary conditions, and non-obvious complexity or ordering requirements;
  do not paraphrase every implementation step.
- **Make safety contracts explicit.** Unsafe Rust must have an accurate
  `// SAFETY:` explanation covering the actual preconditions that make the
  operation sound. Concurrency and shared-state code should document
  non-obvious synchronization requirements, ownership/lifetime assumptions,
  and invariants where the types alone do not make them clear.
- **Document public APIs.** Keep Rust public API documentation (`///`) accurate
  and useful, including behavior, parameters, return values, errors, and
  examples where they materially help. Keep the workspace's
  `#![warn(missing_docs)]` requirement satisfied. API docs are not a reason to
  add redundant inline comments inside the implementation.
- **Keep comments truthful.** Update or remove comments when behavior changes.
  Never leave speculative, stale, misleading, or unverified explanations.
  TODO/FIXME comments must identify a concrete unresolved task; link an issue
  when one exists.
- **Do not optimize for comment count.** There is no required comment density
  or coverage target. Do not remove a necessary explanation merely to reduce
  comments, and do not add comments merely to make generated code look
  thorough.

During AI-assisted implementation and review, check for redundant, misleading,
stale, and missing high-value comments. Prefer improving names, types, function
boundaries, and module structure over using comments to compensate for unclear
code.

---
## Key Patterns

- **Tools**: Wrap a closure with `FunctionTool` (sync) or `AsyncFunctionTool`
  (async, may await I/O), or implement `Tool`/`AsyncTool` directly; register
  with `ToolRegistry::register`/`register_async`; the agent
  invokes them through the `react` seam (`LlmClient`, `Tool`), never the bus.
- **Bus**: Build a primitive and attach a session.
  - Publisher: `Publisher::new(topic).with_session(session)?.publish(&payload)`
  - Subscriber: `Subscriber::new(topic).with_session(session)` then
    `recv()` / `recv_with_timeout(d)` / `run(handler)`
  - Query: `Query::new(topic).with_session(session)?.query(&req)` against a
    `Queryable::new(topic).with_handler(..)` or `with_stream_handler(..)`
  - RPC: `Caller::new(name, session).call(&req)` against a
    `Callable::new(uri, session).with_handler(..)` then `start()`
  - Raw topic access: `session.publish(topic, &payload)` /
    `session.subscribe(topic, handler)`
- **Memory**: `agent::memory::MemoryStore` stores and recalls text across
  turns; `InMemoryMemory` ranks items by keyword overlap and breaks ties
  toward recency. The trait is object-safe, so a vector or file backend
  implements the same seam. `FileMemory` persists the same ranking to a
  JSON-lines file so memories survive a restart. Attach one with
  `Agent::with_memory` and
  matching items are appended to the system prompt on each run;
  `Agent::recalled_context` exposes the block on its own, and
  `Agent::remember`/`forget`/`recall` are the ergonomic path to the store.
  `MetadataFilter` scopes recall to a metadata key/value and
  `FileMemory::with_max_items` caps a file store. Python and JS
  expose the same store as a `Memory` class, pinned to the Rust ranking
  by the shared `memory_ranking.json` fixture; `AgentBuilder.with_memory`
  (Python) / `withMemory` (JS) prepends recalled matches to each text run,
  bounded by a recall limit. `Memory.search` accepts a metadata filter and
  `with_max_items`/`withMaxItems` caps the store. `Memory.save`/`Memory.load`
  read and write the same JSON-lines format as the Rust `FileMemory`.
  Since the durable-record-kernel work (issues #338-#346, see
  `docs/durable-record-kernel.md`): `FileMemory` stores schema-2
  `MemoryRecord`s (kind, scope, provenance, confidence, lifecycle, relations)
  and migrates legacy lines on read; every handle to one canonical path shares
  one coordinated store, and commits go through `hostkit::durable::commit`
  (staged, typed errors, `CommitGate` fault injection) under a cross-process
  `hostkit::coord::FileLock`. The fallible surface is `MemoryRepository` /
  `MemoryStore::try_*` / `Agent::try_remember`; the legacy infallible methods
  stay best-effort adapters. Recall has two seams: legacy `search`
  (fixture-pinned) and hybrid `recall` (BM25 + CJK n-grams, scope filtering
  before ranking, token budget, explanations). BSH resolves storage identity
  and access scope through `bsh::memory_scope::MemoryScopeResolver`
  (workspace store + legacy user store, composed by `ScopedMemory`), captures
  knowledge at completed turns via `bsh::memory_capture::CaptureHandle`
  (opt-in `memory_capture` setting), and derives context diagnostics from the
  typed `Agent::assemble_prompt` snapshot, never from rendered strings.
  Federation rotation and knowledge publication follow the same
  clone-commit-publish rule under one write guard. Extensions reach the
  kernel through the ferris contract `ferris_sdk::memory` (capability
  `memory.read`/`memory.write`, service `bos.memory-records`, provided
  per activation and bound to the session scope; see
  `docs/ferris-memory-records.md`); the first-party
  `com.bos.bsh.memory-tools` builtin is the worked example. The reader
  manages records in the right panel's Memory pane (`ui/memory_pane.rs`,
  deep link `--panel memory`), which shares the same coordinated stores.
- **Templates**: `react::template` renders `{{name}}` prompts with
  `PromptTemplate`/`render_template` and places recall with `with_memory`;
  the agent substitutes a `{{memory}}` placeholder in the system prompt and
  appends the block when there is none.
- **Bindings**: Python and JS share one canonical vocabulary — `publish_text`/
  `publish_json`, `ask`/`ask_json`, `call`/`call_json`, `handle`/`start`/`run`/
  `run_json`, `recv`/`recv_json`. Python keeps the legacy `create_*`/`publish_*`
  names as deprecated aliases for backward compatibility; never remove them.
  Three static guards in `crates/jsbos/test/` keep the surfaces honest:
  `parity.test.js` compares the wrapper classes across languages,
  `native-bindings.test.js` checks that every wrapper call on a native object
  resolves to a real member of the generated interface, and `api-docs.test.js`
  checks that every public binding member is documented in `docs/api-reference/`.
- **Config**: Use `ConfigLoader.discover()` for auto-loading `~/.bos/conf/config.toml`
- **Documentation**: Every crate carries `#![warn(missing_docs)]` at its root, so
  the workspace must stay at zero missing docs. Document new public items in the
  same change. The sole exception is `resource/src/action.rs`, which suppresses
  the lint for the rkyv-generated resolver enum.
- **Solutions**: `docs/solutions/` — documented solutions (bugs, best practices, patterns), organized by category with YAML frontmatter (`module`, `tags`, `problem_type`)

---

## Last Updated: 2026-12-12
