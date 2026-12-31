<p align="right">
  <b>English</b> · <a href="README-ZH.md">中文</a>
</p>

<p align="center">
  <img src="docs/assets/bos-logo.png" alt="BOS — Rust-Native Agent Runtime and Distributed Platform" width="400">
</p>

<h1 align="center">BOS — Brain Operating System</h1>

<p align="center">
  <strong>Distributed Composable Agent &amp; Capability Platform</strong>
</p>

<p align="center">
  Compose agents, tools, runtimes and resources into purpose-built workspaces.<br>
  Connect independent BSH nodes to collaborate across machines and trust boundaries.<br>
  <strong>Pay for the work, not for the repetition.</strong>
</p>

<p align="center">
  <img src="docs/assets/diagrams/bsh-product-hero.svg" alt="Conceptual BSH product visual: a task-specific workspace composes scoped capabilities and collaborates with independently governed remote nodes. Not an application screenshot." width="100%">
</p>

<p align="center">
  <a href="https://pypi.org/project/nbos"><img src="https://img.shields.io/pypi/v/nbos?label=Python%20SDK&logo=pypi&color=3776AB" alt="Python SDK"></a>
  <a href="https://www.npmjs.com/package/@open1s/jsbos"><img src="https://img.shields.io/npm/v/@open1s/jsbos?label=JavaScript%20SDK&logo=npm&color=CB3837" alt="JavaScript SDK"></a>
  <a href="https://github.com/open1s/bos/actions/workflows/rust.yml"><img src="https://github.com/open1s/bos/actions/workflows/rust.yml/badge.svg" alt="Rust CI"></a>
  <a href="https://github.com/open1s/bos/actions/workflows/binding-parity.yml"><img src="https://github.com/open1s/bos/actions/workflows/binding-parity.yml/badge.svg" alt="Binding parity"></a>
  <a href="https://img.shields.io/github/license/open1s/bos"><img src="https://img.shields.io/github/license/open1s/bos" alt="License"></a>
</p>

<p align="center">
  <a href="#what-is-bos">What is BOS?</a> ·
  <a href="#bsh-platform">BSH platform</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#pay-for-the-work-not-for-the-repetition">Frugal by default</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#documentation">Documentation</a>
</p>

---

> **Release 4.1.57 — Decision Intelligence for Python and JavaScript too.**
> Finite decisions — tool ranking, model routing and pre-tool action safety —
> use pluggable decision models configured in **Settings > Decision**, and the
> runtime is now exposed through `nbos.DecisionRuntime` and
> `@open1s/jsbos` `DecisionRuntime`. Disabled by default, with shadow/flagged
> modes, calibration-aware evaluation, a redacted journal and offline
> benchmarks. See the [changelog](CHANGELOG.md) and
> [Decision Intelligence](docs/decision-intelligence.md).

## What is BOS?

**BOS is a Rust-native foundation for building, composing and operating AI agents as a distributed system.**

At its center is **BSH**: not merely a desktop agent workspace, but the product direction for a **Distributed Composable Agent & Capability Platform**. A BSH node is being evolved into an AI-native capability container that assembles agents, tools, extensions, models, context and resources into purpose-built workspaces. Multiple independent BSH nodes can then be connected as a federation, allowing agents and capabilities to be discovered, delegated to and composed across machines—without collapsing their runtime or security boundaries.

BOS provides the shared execution foundation and developer interfaces. BSH turns that foundation into an environment for composing and operating local and distributed agent systems.

| Layer | Responsibility |
|---|---|
| **BOS Runtime** | Rust-native agent execution, tool dispatch, model integration, messaging and runtime controls |
| **BSH Node** | The desktop/runtime host for workspaces, agents, extensions and local resources; the full composable container is the BSH 2.0 target |
| **Composition Engine** | Target subsystem: resolves, validates and activates task-specific capability sets independently of agent reasoning |
| **Ferris Extension Framework** | Packages, loads and governs extensions across supported execution providers |
| **Federation** | Target subsystem: connects independent nodes and exposes explicitly authorized remote capabilities and agent services |
| **Rust / NBOS / JSBOS** | Native, Python and JavaScript interfaces to the shared BOS implementation |

### The platform in one sentence

**One Runtime. Composable Workspaces. Collaborative Agents. Federated Capabilities. Independent Trust Boundaries.**

And one promise about the bill: **a long conversation should not cost more
because it is long.** Every request BSH sends carries the work the next step
needs, not a replay of everything the conversation has already read.

## BSH platform

BSH has two complementary roles.

<p align="center"><img src="docs/assets/diagrams/bsh-platform-value.svg" alt="BOS and BSH value proposition: Rust-native foundation, composable workspaces and federated autonomous nodes." width="100%"></p>

BSH is evolving the BOS foundation into a practical operating environment: compose capabilities for a task, run them in a governed workspace, extend the platform, and connect independent nodes when collaboration requires it.

### 1. A composable capability container

In the BSH 2.0 target model, a node assembles only the capabilities needed for a particular purpose. Each workspace receives a tailored capability view instead of exposing every installed tool to every agent.

A composition may include:

- **Agents** — task-focused agents, specialist roles and delegated workers.
- **Tools and skills** — built-in tools, user-defined tools, skills and MCP integrations.
- **Extensions** — host contributions and isolated extension packages managed through Ferris.
- **Models and policies** — model providers, routing choices, permissions and execution constraints.
- **Context and resources** — project files, memory, services and other explicitly granted resources.
- **Workflows** — reusable task compositions and coordinated agent activities.

Composition is a first-class platform concern, not a side effect of agent prompting. The Composition Engine is designed to remain independent of the ReAct/agent reasoning engine. AI can propose a composition; the runtime validates compatibility, dependencies, permissions and resource limits before activation.

<p align="center"><img src="docs/assets/diagrams/bsh-composable-workspace-visual.svg" alt="How BSH composes agents, models, tools, extensions, context and resources into a validated task-specific workspace." width="100%"></p>

### 2. A distributed agent and capability platform

A BSH installation is an autonomous node. Multiple nodes can form a federation and collaborate while retaining their own identity, runtime, policies, secrets, files and audit records.

The intended federation model supports:

- **Node and capability discovery** — discover peers and the capabilities they advertise.
- **Remote capability invocation** — use a remote capability through a local, policy-aware interface.
- **Agent delegation** — assign a bounded task to an agent on another node and receive its result.
- **Multi-agent collaboration** — coordinate specialists across nodes when a task benefits from distributed expertise or resources.
- **Resource-aware collaboration** — request access to selected services or resources without copying an entire node's environment.
- **Independent governance** — authorize at both the requesting node and the provider node; either side can deny or revoke access.

Federation is not a shared super-process. A coordinator may help with rendezvous, discovery or scheduling, but it does not become the execution authority for peer nodes. Remote capabilities remain remote, and discovery never implies trust.

<p align="center"><img src="docs/assets/diagrams/bsh-federation-value.svg" alt="Federation connects autonomous BSH nodes through bounded requests and independent authorization at both ends." width="100%"></p>

> **Implementation status:** BOS already provides the Rust runtime, agent/tool execution, messaging foundations, BSH desktop host, Ferris extension framework and MCP integration. The full BSH composition and federation model is the platform's architectural direction and is being developed in stages. Do not interpret the target federation capabilities above as a claim that every feature is already generally available.

## What can you build with BSH?

BSH is designed around **purpose-built workspaces**, not one universal agent with every tool enabled. The following scenarios show how the same BOS foundation can be composed for different jobs. They are illustrative composition blueprints, not claims that these exact presets ship out of the box.

### Research Workspace

<p align="center"><img src="docs/assets/diagrams/scenario-research-workspace.svg" alt="Research workspace blueprint combining a research agent, project sources, document tools, analysis capabilities and evidence-led outputs." width="100%"></p>

Bring a research brief, project documents and selected source integrations together with an agent and analysis tools. The workspace can be configured to collect evidence, extract information, compare findings and produce a structured report. Source search and specialist analysis integrations are supplied by the tools and extensions configured for that workspace.

### Software Engineering Workspace

<p align="center"><img src="docs/assets/diagrams/scenario-software-engineering-workspace.svg" alt="Software engineering workspace blueprint combining repository context, an engineering agent, file tools, terminal, browser and extensions." width="100%"></p>

Give a coding agent the repository context and a focused toolset: file discovery and batch reads, structured edits, terminal operations, browser access and relevant extensions. BSH's desktop already provides the operator surfaces — editor, diffs, terminal and browser — while dedicated tools and execution policies govern what the agent can do. A developer remains responsible for reviewing changes and test results.

### Distributed Multi-Agent Workspace

<p align="center"><img src="docs/assets/diagrams/scenario-distributed-multi-agent.svg" alt="Target distributed multi-agent scenario with a requester node delegating bounded tasks to autonomous research and engineering provider nodes." width="100%"></p>

A coordinating workspace can delegate bounded research or engineering tasks to specialist agents hosted by other BSH nodes, then combine their results. Each node keeps its own runtime, secrets, policies and audit trail; remote work requires explicit authorization at both ends.

<blockquote>
  **Roadmap status:** the distributed scenario illustrates the BSH Federation target architecture. Node enrollment, discovery, remote capability invocation and cross-node delegation are being developed in stages; this is not a claim that the complete workflow is currently available.
</blockquote>

### Multi-Interface Runtime (GUI / TUI / Web / Mobile)

BSH is evolving toward one standalone Runtime Host with independent desktop, terminal, browser and native mobile clients. See the [Multi-Interface Architecture](docs/bsh-multi-interface-architecture.md), [Runtime RFC](docs/rfc/multi-interface-runtime.md) and [architecture diagram](docs/assets/diagrams/bsh-multi-interface.svg). This is a target architecture; implementation is staged and the documents distinguish current evidence from future requirements.

Editors are one of those clients already: `bsh acp` serves an ACP-speaking
editor as its agent, and `bsh acp connect` runs BSH as the client of an external
ACP agent. Both are turns on the Host the window and `bsh tui` use, not a second
runtime. See [BSH as an ACP agent](docs/acp.md).

## Architecture

BOS separates the shared execution foundation, local composition and cross-node collaboration.

<p align="center">
  <img src="docs/assets/diagrams/bsh-distributed-platform.svg" alt="BSH distributed platform: autonomous nodes contain composable workspaces and collaborate through federation while retaining independent trust boundaries." width="100%">
</p>

### Local node architecture

Within one BSH node, the platform is organized around distinct responsibilities:

<p align="center"><img src="docs/assets/diagrams/bsh-composable-node.svg" alt="Internal architecture of one composable BSH node, from composition and workspace runtime to scoped capabilities and providers." width="100%"></p>

| Subsystem | Responsibility |
|---|---|
| **Agent Runtime** | Runs agents and reasoning loops, manages sessions and coordinates tool calls |
| **Capability System** | Describes available operations and mediates access to providers |
| **Composition Engine** | Target: resolves a task-specific composition and produces a workspace capability view |
| **Workspace Runtime** | Target: activates and governs a composition with its context, resources and lifecycle |
| **Ferris** | Manages extension packages, providers, lifecycle and execution boundaries |
| **Policy and Audit** | Applies current authorization and execution controls; the unified composition-wide policy/audit model is a target |
| **Bus and Adapters** | Provides messaging and integration seams for local and external systems |

### Agent Intelligence Runtime

BSH treats **Skill Intelligence** and **Tool Intelligence** as sibling subsystems under the Agent Runtime. They solve different problems and should coordinate through shared task intent and governance rather than being collapsed into one catalogue:

- **Skill Intelligence — what expertise and procedures should guide the task?** It discovers and ranks Skills, resolves dependencies, validates provenance and trust, loads selected instructions on demand, activates them within the task/session scope, and composes their instructions into bounded model context.
- **Tool Intelligence — what operations can safely advance the task?** It discovers and ranks tools/capabilities, filters candidates against the current workspace view, plans capability use, exposes only the necessary schemas, invokes through the authorized runtime, and evaluates results.
- **Shared task intent — why and under what constraints?** Intent, conversation context, workspace, constraints and context budget guide both subsystems. Either subsystem must be able to decide that no Skill or no Tool is needed.
- **Unified Capability & Security Runtime — what is actually allowed to happen?** Composition, authorization, provider resolution, lifecycle, cancellation and audit remain authoritative runtime responsibilities. Discovery relevance or Skill activation never grants execution permission.
- **Execution Layer — where does the operation run?** Local tools, MCP adapters, Ferris providers, WASM components and remote BSH nodes execute behind explicit provider and trust boundaries.

<p align="center"><img src="docs/assets/diagrams/bsh-agent-intelligence-runtime.svg" alt="BSH Agent Intelligence Runtime: shared task intent coordinates sibling Skill Intelligence and Tool Intelligence subsystems, which use a unified capability and security runtime before execution." width="100%"></p>

The intended lifecycle is **Task Intent → Discover → Plan → Validate → Load / Expose → Activate / Invoke → Observe → Evaluate → Cleanup**. Skill instructions and tool schemas are loaded progressively and only when needed; the full Skill and Tool catalogues should not be injected into every model request. Task-scoped state, context budgets and provenance must remain isolated across concurrent tasks and delegated agents.

**Implementation status:** BOS already has the `find_skill` / `load_skill` and `find_tool` discovery primitives, deferred tool-schema exposure, and important capability-runtime foundations. The diagram describes the target integrated architecture; end-to-end orchestration, workspace-authoritative tool discovery, bounded cumulative schema composition and unified effectiveness evaluation are still being evolved. Track the requirements in [Skill Intelligence issues #273–#283](https://github.com/open1s/bos/issues?q=is%3Aissue+is%3Aopen+Skill+Intelligence) and [Tool Intelligence issues #284–#287](https://github.com/open1s/bos/issues?q=is%3Aissue+is%3Aopen+Tool+Intelligence).

### Federation architecture

Federation connects nodes; it does not merge them.

| Plane | Responsibility |
|---|---|
| **Identity and Trust** | Node identity, enrollment, trust establishment, revocation and peer authentication |
| **Discovery and Control** | Peer discovery, capability advertisements, policy metadata and coordination |
| **Delegation and Collaboration** | Bounded task delegation, remote agent interaction, leases and task state |
| **Data and Execution** | Authorized remote invocation and minimal exchange of task inputs and results |

The federation protocol is transport-agnostic. Transports such as Zenoh may be used as implementation substrates, but transport connectivity alone does not establish identity, authorization or trust.

### BSH extension and agent model

<p align="center">
  <img src="docs/assets/diagrams/bsh-extension-agent-model.svg" alt="BSH extension framework and agent execution model, showing host services, extension runtimes, agent engine, context, tools, runtime environment and governance." width="100%">
</p>

The extension framework is a host-integrated subsystem. It supplies capabilities to BSH through explicit contracts; it is not a second agent runtime. MCP is an integration protocol and adapter, not the canonical capability model of the platform.

## Why teams choose BOS

- **A bill that follows the work, not the length of the chat.** Repeated tool results, unused discovered schemas, idle skill bodies and duplicate host blocks leave the request on every step, while the conversation history itself is never rewritten.
- **Control that survives autonomy.** Capability authorization, sandboxing, limits and audit are runtime responsibilities; the optional sampling round is validated, recorded and off by default.
- **Composable by design.** Assemble task-specific workspaces from agents, tools, extensions, models, context and resources, instead of enabling every tool for every agent.
- **Ready for the fleet you have not built yet.** One node runs a workspace today; independent nodes can join as a federation tomorrow without merging their runtime or security boundaries.
- **Agent-oriented runtime.** ReAct execution coordinates model responses, tool calls, observations and lifecycle hooks.
- **LLM-aware tools.** Tool contracts, schemas and bounded outputs help models select and use capabilities effectively.
- **Extensible execution.** Ferris supports multiple extension providers, including declarative, process, WebAssembly Component, Extism, MCP and built-in integrations.
- **One stack, three ecosystems.** Rust, Python and JavaScript interfaces use the same underlying implementation, so a prototype does not get rewritten to ship.
- **Messaging without extra infrastructure.** The bus provides publish/subscribe, query/response and RPC patterns for system components.
- **Rust-native execution.** A shared implementation underpins native applications and language bindings.

## Pay for the work, not for the repetition

A long conversation used to send the same content again and again: every schema
`find_tool` had ever revealed, every repeated tool result and every loaded skill
body rode every later step, and every step is billed for what it carries. The
longer the conversation ran, the more you paid for what the model had already
read.

BSH compacts the request it is about to send - on every step, not once at the
end. A token that only repeats what the request already holds stops being billed,
the work the next step needs stays, and the transcript you read is not rewritten.

| Mechanism | What leaves the request, and the bill |
|---|---|
| **Repeated tool result** | The newest identical body stays verbatim; each older copy becomes one line naming the tool and the turn that holds it. Runs on every step, because a duplicate is billed on every step whether or not the request is long. A folded body is never a message, so every `tool_call_id` stays paired and in order. |
| **Schema the conversation left behind** | Over the mid-turn ceiling, a name `find_tool` handed over and the conversation has not used for 8 turns is withheld. It stays registered, stays callable by name, and returns the moment it is called again, so the saving never costs the model a capability. A request that fits keeps every definition. |
| **Schema discovered but never called** | It has no call to count idle turns from, so it ages on a clock as well: after 300 s it leaves the live context and its bytes return to the step's budget. The array the host admitted is never recorded, so `read_file`, `bash` and the rest of the core surface cannot age out. |
| **Idle skill body** | When the request is over its mid-turn ceiling, a skill untouched for 8 user turns keeps its framing and its place, and its interior names the skill and the `load_skill` call that restores it. |
| **Host context block** | A runtime snapshot, time context or instructions block is injected once per slot instead of once per turn, so a long session carries one of each rather than one per turn. |

Repetition is where a long session's cost comes from, so this is where the saving
grows: the second copy of a tool result costs one line, a schema nobody calls
stops riding along, and a host block stops multiplying per turn.

Every pass is deterministic and idempotent, and it replaces a duplicate body
rather than a message: no message moves, no call loses its answer, the full text
stays in the transcript the reader sees, and the same conversation always
produces the same request - so what a session saves is reproducible and
reviewable.

### Spend the model budget where it pays

Sampling parameters decide how much reasoning the model buys on a step.
**Generation policy** ([#466](https://github.com/open1s/bos/issues/466)) is an
optional round that may shape them for a send, so an easy step is not paid for at
the effort of a hard one. It is off by default: one key per workspace in
`<root>/.bsh/settings/settings.toml`.

```toml
[agent]
generation_policy = "off"   # off | observe | adaptive
```

- `off` — the default: the wire request is byte-identical to a build without the feature, and so is the bill.
- `observe` — records the decision a policy would have made and sends nothing different.
- `adaptive` — samples advice (`temperature`, `reasoning_effort`), runs it through a bounded coordinator and a validator, and writes back only a value that passed. A policy that panics, runs past its 5 ms budget, or advises a locked value, a reasoning effort the model does not advertise, or an out-of-range value changes nothing; a value the reader configured is never overwritten.

When a round runs it joins the send by `request_id` as a decision record that
carries no prompt text and no credential. **Settings → Agent loop → Generation
policy round** and `/set generation-policy <mode>` write the key, and a value that
names no mode is refused and stays off, because a typo must never enable a mode
that rewrites a request, or what it costs.

Details: [Generation policy ADR](docs/rfc/generation-policy.md) ·
[Tool schema lifecycle](docs/tool-schema-lifecycle.md) ·
[Context assembly engine](docs/context-assembly-engine.md).

## BOS developer foundation

BOS keeps the core implementation in Rust and exposes it through native Rust, Python and JavaScript interfaces. BSH is the operator workspace built on the same foundation.

<p align="center"><img src="docs/assets/diagrams/bos-developer-foundation.svg" alt="BOS shared Rust-native foundation powering Rust, Python and JavaScript integrations and the BSH application." width="100%"></p>

## Quick start

Choose the interface that fits your application.

### Python

```bash
pip install nbos
```

```python
from nbos import BrainOS, tool

@tool("Add two numbers")
def add(a: int, b: int) -> int:
    return a + b

async with BrainOS() as brain:
    agent = brain.agent("assistant").register(add)
    print(await agent.ask("What is 2 + 2?"))
```

Guide: [Python user guide](docs/python-user-guide.md)

### JavaScript / Node.js

```bash
npm install @open1s/jsbos
```

```javascript
import { BrainOS, ToolDef } from "@open1s/jsbos";

const add = new ToolDef(
  "add",
  "Add two numbers",
  (args) => args.a + args.b,
  { type: "object", properties: { a: { type: "number" }, b: { type: "number" } }, required: ["a", "b"] },
);

const brain = new BrainOS();
await brain.start();
const agent = await brain.agent("assistant").register(add).start();
console.log(await agent.runSimple("What is 2 + 2?"));
await brain.stop();
```

Guide: [JavaScript user guide](docs/javascript-user-guide.md)

### Rust

Use the runtime crates directly from the workspace:

```rust
use agent::{Agent, AgentConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = AgentConfig::default()
        .name("assistant")
        .model("gpt-4o")
        .base_url("https://api.openai.com/v1")
        .api_key(std::env::var("OPENAI_API_KEY")?);

    let agent = Agent::from_config(config);
    println!("{}", agent.run_simple("Hello").await?);
    Ok(())
}
```

Guide: [Rust user guide](docs/rust-user-guide.md)

### Run BSH

```bash
git clone https://github.com/open1s/bos
cd bos
cargo build --release -p bsh
./target/release/bsh
```

BSH requires Rust 1.97+ and Zig 0.16 to build its Ghostty terminal integration.
On macOS, a development app can also be packaged with
`./crates/bsh/make-dev-app.sh`. See the
[Rust workflow](.github/workflows/rust.yml) for Linux build dependencies.

### Use BSH from your editor (ACP)

`bsh acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com)
over stdin/stdout, so an editor that hosts ACP agents can drive BSH. The agent
needs no port, no token and no discovery file; the editor starts it as a child
process. In Zed, `settings.json`:

```json
{
  "agent_servers": {
    "bsh": {
      "command": "bsh",
      "args": ["acp", "--workspace", "/absolute/path/to/project"]
    }
  }
}
```

A chat opened from the editor is the same session the window and `bsh tui`
list: it is named by its first prompt, its approvals arrive as permission
requests, its model is selectable through the session's model option, and the
Host's automatic context (runtime snapshot, `AGENTS.md`, `MODEL.md`, plan, memory
recall)
rides every editor turn. Deleting it in the editor sends `session/delete` and
removes it here too.

The other direction is `bsh acp connect --program <path>`: BSH launches one
external ACP agent, with the exact command approved by digest before anything
starts, and drives one turn through it.

Supported methods, refusals, and what is deliberately not offered:
[BSH as an ACP agent](docs/acp.md). Design and scope:
[ACP on the shared runtime](docs/rfc/acp-shared-runtime.md).

### Install BSH

Prebuilt installers are published on the
[releases page](https://github.com/open1s/bos/releases). Available formats and
platform coverage are listed with each release. Each release carries
`SHA256SUMS`.

Linux ships one AppImage per architecture:

```bash
chmod +x bsh-<version>-linux-x86_64.AppImage
./bsh-<version>-linux-x86_64.AppImage
```

The image carries bsh and the libraries your distribution is not guaranteed to
have. It needs glibc 2.35 or newer and WebKitGTK 4.1, and names the package to
install when that is missing. On a host without FUSE 2, run it with
`--appimage-extract-and-run`; `--integrate` adds a menu entry and `--uninstall`
removes it.

Windows ships a per-user MSI and a portable zip:

```powershell
# Portable: unzip and run. No installation, no administrator rights.
Expand-Archive bsh-<version>-windows-x64-portable.zip -DestinationPath bsh
.\bsh\bsh.exe

# Or install for the current user only
msiexec /i bsh-<version>-windows-x64.msi
```

The portable zip carries every DLL `bsh.exe` imports besides the ones Windows
already has, so it starts on a machine that installed nothing - its packager
reads the imports with `dumpbin` rather than assuming them. Newer builds can be
unzipped over the old folder: configuration and chats live in your user profile
(`%USERPROFILE%\.bos`), not next to the binary.

`Install CLI command` in the app's account menu makes `bsh` run from a terminal.
On Windows the command is `bsh.exe` itself, in the folder it already runs from -
the MSI's `%LOCALAPPDATA%\Programs\BOS\BSH`, or where the zip was unpacked - and
the install adds that folder to your own `PATH` (`HKCU\Environment`), so no
administrator and no Environment Variables dialog is involved. Open a new
terminal afterwards: one already open keeps the `PATH` it started with. On macOS
and Linux the install links `bsh` into `/opt/homebrew/bin`, `/usr/local/bin` or
`~/.local/bin`, whichever is writable, and says so when the chosen directory is
not on `PATH` yet.

The tag-driven build, signing and notarization setup is documented in
[docs/bsh-release.md](docs/bsh-release.md).

## BSH desktop environment

BSH provides a native GPUI environment for developing, using and operating agents. It is also the operator interface for local and, as federation capabilities mature, distributed workspaces.

- **Workspaces and sessions** — organize projects and persistent conversations.
- **Agent-first interaction** — streaming responses, task plans, queued messages and visible subagent activity.
- **Execution safety** — every run carries a finite budget of model turns, tool
  calls, wall time and recovery attempts; the common loop types — repeated
  calls, repeated exchanges, oscillation, stagnation and a reply that repeats
  itself instead of answering — are detected deterministically, and the run
  recovers by nudging, blocking or terminating with a stated reason.
- **Agent mail** — every agent has an address: `send_agent_message` writes to a parent, a sibling or a child and `poll_inbox` reads the inbox. Mail crosses processes on the bus, an answer can be waited for in the same call or read later, and a child's result arrives as mail from the agent that produced it.
- **Integrated terminal** — Ghostty terminal surface with command-policy checks.
- **Browser pane** — embedded WebView for browsing alongside an agent.
- **Code editor** — file tree, tabs, diffs and tree-sitter language grammars.
- **Settings and credentials** — provider configuration and an encrypted vault.
- **Themes and fonts** — the BSH light and dark themes, four built-in VS Code
  palettes, and any extension-contributed theme, applied to the whole window;
  interface and code font families and a content font size that every view,
  including Audit, Review and Run trajectory, follows.
- **Bilingual interface** — English and Chinese.
- **Extensions** — add tools, commands, panels, prompts, contexts, skills, themes, language services, agent roles, workflows, storage and hooks.
- **Review and audit** — file changesets with structural diffs, findings and
  decisions, plus an audit timeline over the same tool calls.
- **Editor protocol** — `bsh acp` serves the same Host to any ACP client, with
  one history and one approval record per chat; `bsh acp connect` drives an
  external agent.
- **Run trajectory** — a run navigator, step timeline, progress and a
  per-step inspector for every turn.

### BSH interface preview

> **Screenshot placeholders — not real application captures.** Replace these assets with screenshots from a running BSH build before using them as product evidence.

| Main workspace | Agent session |
|---|---|
| ![BSH workspace placeholder](docs/assets/bsh-showcase/workspace.png) | ![BSH agent session placeholder](docs/assets/bsh-showcase/agent-session.png) |

| Extension manager | Model and settings |
|---|---|
| ![BSH extension manager placeholder](docs/assets/bsh-showcase/extensions.png) | ![BSH settings placeholder](docs/assets/bsh-showcase/settings.png) |

Replacement instructions: [BSH screenshot guide](docs/assets/bsh-showcase/README.md).

### Built-in themes

Four VS Code palettes are compiled into BSH and listed in **Settings →
Appearance** beside extension-contributed themes, so a theme is one click away
without installing a package. Each card names the marketplace extension that
ships the palette, and the choice is kept as `extension_theme` in
`~/.bos/bsh/settings.toml`:

| Theme | Extension theme id |
|---|---|
| Moonlight II | `ext.atomiks.moonlight.moonlight-ii` |
| Tomorrow Night Blue | `ext.vscode.theme-tomorrow-night-blue.tomorrow-night-blue` |
| Dark (Visual Studio) | `ext.vscode.theme-defaults.visual-studio-dark` |
| Light (Visual Studio) | `ext.vscode.theme-defaults.visual-studio-light` |

A theme chooses its own light or dark mode from its page colour, and it is
applied to the kit as well as to the views: diffs, inputs, popovers and code
blocks take the palette too, so no surface keeps the kit's own colour behind a
theme that chose another. Emphasis controls pick the ink that contrasts with
their fill, so a light theme no longer paints a white label on a white chip.
Selecting the kit card clears the selection and returns to the BSH theme of the
current mode.

## Ferris Extension Framework

[Ferris](crates/ferris-core/) is the extension framework used by BSH. It separates extension package and lifecycle management from the host's agent reasoning engine. BSH adapts extension-provided functionality into host capabilities through explicit contracts and permission checks.

| Provider | Intended use |
|---|---|
| **Declarative** | JSON-defined tools, panels, prompts and themes |
| **Process** | Existing programs and services communicating through JSON-RPC |
| **WASM Component** | Portable components using the WebAssembly Component Model and WIT |
| **Extism** | Existing Extism plugins |
| **MCP** | Reuse an MCP server through an adapter |
| **VS Code** | Run VS Code extensions on a Bun-based extension host |
| **Built-in** | First-party Rust functionality linked into the host |

Create and validate a package:

```bash
bsh ext new com.acme.hello --dir hello
bsh ext validate hello
bsh ext mock hello echo '{"text":"hi"}'
bsh ext install hello
bsh ext list
bsh ext doctor
```

Start here:
- [BSH extension platform](docs/bsh-extension.md)
- [WIT interface](crates/bsh/wit/extension.wit)
- [Extension examples](examples/extensions/)

**Security note:** extension capability authorization and operating-system isolation are separate controls. Enforcement differs by operating system and runtime. Consult the [BSH extension platform](docs/bsh-extension.md) and [security policy](SECURITY.md) for the current contract and limitations.

### VS Code extension support

BSH runs VS Code extensions through the Ferris framework. The extension host
starts on Bun, connects back over a Unix socket, and speaks the upstream
`PersistentProtocol` handshake and RPC messages. VS Code extensions are
installed from the VS Code marketplace or from a local VSIX file, and their
contributions appear in BSH alongside native Ferris extensions.

| Capability | What it does |
|---|---|
| **Marketplace** | The extension manager's Market tab searches the VS Code gallery and installs VSIX packages beside native Ferris extensions |
| **Commands** | Contributed commands appear in the BSH command palette and are invoked through `ExtHostCommands.$executeContributedCommand`; they are UI actions and are not offered to the agent as tools |
| **Panels and views** | Contributed views and panels render in the BSH sidebar and editor area |
| **Webviews** | Extension webviews render through a local HTTP surface with `acquireVsCodeApi()`, `postMessage` relay and SSE streaming |
| **Workspace** | `vscode.workspace` APIs map to the BSH workspace: file system, configuration, tasks, terminals and debug |
| **Secrets** | `vscode.secrets` stores extension secrets in the BSH encrypted vault |
| **When clauses** | `when` clause expressions evaluate against BSH context keys to control visibility and enablement |
| **Themes** | Extension themes apply to the whole window, and four marketplace palettes ship built in (see [Built-in themes](#built-in-themes)) |

The contribution publication root is atomic and generation-scoped: a Ferris
extension's commands, panels, tools and other contributions publish as one
immutable revision that both the agent runtime and the BSH host consume, so a
half-activated extension never leaves the UI in an inconsistent state.

Design documents:
[VS Code extension compatibility architecture](docs/rfc/vscode-extension-compatibility.md) ·
[RSCode validation](docs/rfc/vscode-host-rscode-validation.md) ·
[Workbench bridge](docs/rfc/vscode-workbench-bridge.md) ·
[Package security](docs/rfc/vscode-package-security.md)

## Model configuration

BOS supports OpenAI-compatible endpoints, Anthropic, NVIDIA NIM, Google AI
and OpenRouter. Configure a default model in `~/.bos/conf/config.toml`:

```toml
[global_model]
api_key = "your-api-key"
base_url = "https://api.openai.com/v1"
model = "gpt-4"

[llm.nvidia]
api_key = "nv-..."
base_url = "https://integrate.api.nvidia.com/v1"
model = "nvidia/your-model"
```

If the call and configuration file do not provide a key, the bindings read
`OPENAI_API_KEY`. BSH manages providers in **Settings → Models** and stores
sensitive credentials in its encrypted vault.

### Tune the model from the workspace

A workspace can change how its model is sampled without editing a settings
file. `MODEL.md` in the workspace root carries the tune in its frontmatter and,
below it, prose the model reads on every turn the way it reads `AGENTS.md`:

```markdown
---
temperature: 0.2
max_tokens: 8192
reasoning_effort: high          # `off`/`none` disable it
api_mode: chat                  # chat | responses
---

Prefer the smallest diff that passes the tests.
```

The vocabulary is sampling only, so the tune applies to whichever model the
workspace runs and switching models never invalidates the file: `temperature`,
`max_tokens`, `reasoning_effort` and `api_mode`. A file that names `model`,
`base_url` or `api_key` is refused with that reason, because those belong to the
settings file and the session. The ladder, lowest to highest, is built-in
defaults, the settings files, `MODEL.md`, then a skill invoked by the turn - a
`SKILL.md` `model:` block written in the same four keys wins for the turn that
invokes it. A value no request may carry is refused rather than clamped, and the
layer below stays in force with the reason logged.

An existing `MODEL.md` is never overwritten, and a workspace without one is given
a commented template whose every field is off, so the vocabulary arrives without
changing behaviour. The desktop app writes that template when it opens a
workspace; a host embedding the [JavaScript](docs/javascript-user-guide.md) or
[Python](docs/python-user-guide.md) binding names the root with `workspaceRoot` /
`workspace_root`, and a run that names no root reads no `MODEL.md`. The full
contract is in the [settings spec](docs/bsh-settings-spec.md).

## Documentation

| Resource | Description |
|---|---|
| [BOS / BSH textbook](docs/BOS-BSH-Textbook.md) | In-depth guide to the runtime, desktop host and extension framework |
| [Architecture](ARCHITECTURE.md) | Current component responsibilities and architecture |
| [BSH 2.0 workspace acceptance](docs/bsh-2.0-e2e-acceptance.md) | Code-backed implementation gap, golden-path demo and end-to-end security acceptance |
| [Decision Intelligence](docs/decision-intelligence.md) · [RFC](docs/rfc/decision-intelligence.md) | Optional finite-decision runtime, provider adapters and Settings > Decision configuration |
| [Rust user guide](docs/rust-user-guide.md) | Embed and use BOS from Rust |
| [Python user guide](docs/python-user-guide.md) | Use BOS from Python |
| [JavaScript user guide](docs/javascript-user-guide.md) | Use BOS from Node.js and JavaScript |
| [BSH extension platform](docs/bsh-extension.md) | Manifest, providers, lifecycle, capabilities, CLI and security |
| [VS Code extension support](docs/rfc/vscode-extension-compatibility.md) | Run VS Code extensions on the Ferris extension host |
| [ACP integration](docs/acp.md) · [RFC](docs/rfc/acp-shared-runtime.md) | Run BSH as an agent inside an editor, and as a client of an external agent |
| [Ferris Cordis-inspired evolution RFC](docs/ferris-cordis-evolution-rfc.md) | Target composition, activation generations, services, events, effects, provider lifecycle and migration plan |
| [BSH Built-in Tools 2.0](docs/bsh-built-in-tools-2.0.md) | LLM-oriented tool contracts, batch file operations, output budgets and benchmark plan |
| [Generation policy ADR](docs/rfc/generation-policy.md) | Optional policy round that may shape sampling parameters, with its validation, audit fields and limits |
| [Tool schema lifecycle](docs/tool-schema-lifecycle.md) · [Context assembly](docs/context-assembly-engine.md) | How a request is compacted step by step, and the target architecture for context providers, provenance and budgets |
| [Model capability discovery](docs/model-capabilities.md) | Provider-independent context-limit evidence, resolution, typed overrides, cache and request budgets |
| [Contributor onboarding](ONBOARDING.md) | Set up a development environment |
| [Settings](docs/bsh-settings-spec.md) · [Terminal policy](docs/bsh-terminal-policy.md) · [Hooks](docs/bsh-hook-system.md) | Subsystem specifications |
| [BSH release pipeline](docs/bsh-release.md) | Installer artifacts, signing and release workflow |
| [REX guide](docs/rex-user-guide.md) · [Diagnostics](docs/diagnostics.md) | Resource tooling and troubleshooting |
| [Wiki](https://github.com/open1s/bos/wiki) · [Changelog](CHANGELOG.md) | Guides and release history |

## Build, test and contribute

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
```

Python and JavaScript binding tests:

```bash
cd crates/nbos  && maturin develop && pytest -m "not llm"
cd crates/jsbos && npm install && npx ava
```

- [Contributing guide](CONTRIBUTING.md)
- [Security policy](SECURITY.md)
- [GitHub issues](https://github.com/open1s/bos/issues)
- [Good first issues](https://github.com/open1s/bos/labels/good%20first%20issue)

If BOS is useful to you, consider starring the repository and sharing what you
build with it. Feedback and real-world examples help guide the platform.

## License

MIT OR Apache-2.0 · [Releases](https://github.com/open1s/bos/releases)
