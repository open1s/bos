# Ferris TypeScript Extension SDK and Authoring Contract

- **Status:** RFC — proposed contract, not implemented
- **Tracking:** [Issue #511](https://github.com/open1s/bos/issues/511)
- **Parent roadmap:** [Ferris Extension Platform Gap Analysis](../ferris-extension-platform-gap-analysis.md), story 5
- **Scope:** Native Ferris TypeScript extensions. This is not the VS Code Extension API.

## 1. Decision summary

1. Publish a pure-TypeScript authoring/runtime package, provisionally named `@open1s/ferris-sdk`. Confirm the npm namespace before publishing.
2. Run native TypeScript extensions through the existing Ferris `process` runtime and its JSON-RPC 2.0 protocol. Do not add a `RuntimeKind`, a second package manager, or a second lifecycle authority.
3. Keep `extension.toml` and Ferris contribution files as the package contract. TypeScript handler declarations are checked against the manifest and generate the runtime descriptors; they do not replace the manifest.
4. Keep `@open1s/jsbos` as the Node native binding for embedding a Ferris host. It is not the extension-author SDK.
5. Keep Cordis/DSH integration and the future VS Code Extension Host as separate runtime adapters. A native Ferris TypeScript extension does not gain `vscode` APIs.
6. V1 supports process tools, commands, declared event subscriptions, and static declarative contributions. It does not expose host filesystem, network, secrets, terminal, subprocess, dynamic-panel, or editor APIs.

The goal is a typed authoring experience over a protocol Ferris already owns, not a new extension platform.

## 2. Why the process runtime

The existing `ProcessRuntime` already provides the correct cross-language boundary:

- `runtime.kind = "process"` and `runtime.protocol = "jsonrpc-2.0"`.
- A package-relative executable or an allowlisted interpreter such as `node`.
- JSON-RPC 2.0 over newline-delimited stdin/stdout.
- A versioned `initialize` handshake with an extension id, host version, configuration and one-time token.
- Tool calls, command execution, host-to-extension event notifications, progress notifications and shutdown.
- Host-enforced request deadlines, output limits, response-depth checks, process-tree ownership and bounded shutdown.

A TypeScript package can therefore run as `node dist/index.js` with `runtime.entry = "node"` and `runtime.args = ["dist/index.js"]`. The existing `process.execute` policy check still applies.

Do not use the Cordis runtime as a shortcut. `CordisRuntime` is a specific Cordis/DSH bridge with its own registration and host-call contract; it is not the generic Ferris process protocol. Do not use `@open1s/jsbos` inside the extension process: that package embeds a Rust host and is a different product boundary.

## 3. Runtime protocol contract

The SDK implements the host's existing Process Runtime protocol version 1.0. The manifest protocol label remains `jsonrpc-2.0`; the handshake's `protocolVersion` is the Ferris process protocol generation. These are distinct identifiers.

| Direction | Method | Parameters / result | SDK behavior |
|---|---|---|---|
| Host → extension | `initialize` | `protocolVersion`, `extensionId`, `host{name,version}`, `config`, `token` | Validate the supported protocol, parse the JSON configuration string, call `activate`, return the same protocol version and token. |
| Host → extension | `tools/call` | `name`, `arguments`, `correlationId` | Dispatch to the declared tool handler and return one JSON result or JSON-RPC error. |
| Host → extension | `commands/execute` | `name`, `arguments` | Dispatch to the declared command handler. |
| Host → extension | `events/event` notification | `{ event }` | Dispatch only to a topic declared by the package. No response. |
| Extension → host | `$/progress` notification | Progress payload | Emit during an active tool call; the host forwards it to the caller's progress channel. |
| Host → extension | `shutdown` | Empty params | Call `deactivate`, respond, flush stdout and exit. |

Protocol requirements:

- Every request response is JSON-RPC 2.0 and contains exactly one of `result` or `error`.
- The host supplies monotonically increasing numeric request ids. The SDK must echo the id unchanged.
- The initialize response must echo the token. A missing or mismatched token fails activation.
- A JSON-RPC application error is a normal response and does not require the host to kill the process. A malformed frame, invalid protocol response, timeout, stdout EOF or transport failure causes the host to discard the session.
- The SDK must not write logs or diagnostics to stdout. Stdout is exclusively the protocol stream; logs go to stderr.
- One JSON message per line. Respect the host's 4 MiB line ceiling, JSON depth limit and manifest output ceiling (1 MiB by default).
- Progress is a notification, not a second response. A handler must still return exactly one final result or error.
- The host serializes process exchanges per runtime. V1 does not promise concurrent handler execution.
- The host sends declared events to the process. V1 does not provide a child-to-host event-publish request.

### Current context limits

The current Process Runtime does **not** send workspace, data-directory, session, or timeout fields to the child. The tool call sends a correlation id; command execution does not. The SDK must not invent `ctx.workspace`, `ctx.dataDir`, `ctx.session`, or command correlation metadata. Adding these fields requires a separately reviewed, backward-compatible protocol change and tests.

## 4. Proposed TypeScript API

The public API should be small, typed and runtime-neutral. Exact names can be finalized during the scaffold prototype; the contract is:

- `defineExtension`: binds declared tool/command handlers, lifecycle callbacks and event handlers.
- `defineTool`: pairs a JSON Schema input contract with a typed handler.
- `defineCommand`: pairs command metadata with a typed handler.
- `serve`: starts the stdio JSON-RPC server and owns protocol framing.
- `ExtensionContext`: exposes only data actually delivered by the current protocol.
- `ToolContext`: adds the request correlation id and a progress reporter.
- `Logger`: writes structured diagnostics to stderr.

Proposed shape:

~~~ts
import {
  defineCommand,
  defineExtension,
  defineTool,
  serve,
} from "@open1s/ferris-sdk";

const extension = defineExtension({
  activate: async (context) => {
    context.logger.info("extension activated", {
      extensionId: context.extensionId,
      hostVersion: context.host.version,
    });
  },

  tools: {
    echo: defineTool<{ text: string }>({
      description: "Echo text",
      inputSchema: {
        type: "object",
        properties: { text: { type: "string" } },
        required: ["text"],
        additionalProperties: false,
      },
      handler: async (input, context) => {
        context.progress.report({ message: "Echoing" });
        return { text: input.text };
      },
    }),
  },

  commands: {
    refresh: defineCommand({
      handler: async (_arguments, context) => {
        context.logger.info("refresh command invoked");
        return { refreshed: true };
      },
    }),
  },

  events: {
    "workspace.opened": async (event, context) => {
      context.logger.debug("workspace opened", event);
    },
  },

  deactivate: async () => {
    // Release process-local resources. The host will terminate this process.
  },
});

await serve(extension);
~~~

The sample is illustrative, not a shipped API. The implementation must make the JSON Schema and TypeScript input type one checked contract; it must not permit a handler type that silently diverges from its on-disk descriptor.

### Context surface in V1

| Context | Available fields |
|---|---|
| Extension | `extensionId`, parsed `config`, `host.name`, `host.version`, stderr logger |
| Tool handler | Extension context, `correlationId`, `progress.report(payload)` |
| Command handler | Extension context |
| Event handler | Extension context and the received event payload |

There is no host service broker in V1. The SDK must not expose convenience wrappers that imply Ferris authorization for direct Node `fs`, `net`, `fetch`, child-process or OS APIs.

## 5. Package layout and descriptor ownership

A TypeScript project uses the existing Ferris package layout:

~~~text
my-extension/
  extension.toml
  package.json
  package-lock.json
  tsconfig.json
  src/
    index.ts
  tools/
    echo.json
  commands/
    refresh.md
  panels/
    status.json
  prompts/
  skills/
  dist/
    index.js                 # generated
  README.md
~~~

Ownership rules:

- `extension.toml` remains the authoritative package identity, compatibility, runtime, capability and contribution declaration.
- `tools/<id>.json` remains the host-readable tool descriptor (description, JSON Schema and required capabilities).
- `commands/<id>.md` remains the host-readable command description/template.
- Panels, prompts, contexts, skills, workflows, themes and other declarative contributions remain in their existing Ferris file formats.
- The TypeScript build derives tool and command metadata from the SDK definitions and emits/validates the matching descriptor files. Event handlers must be a subset of the event topics declared by the manifest. It must reject missing handlers, undeclared handlers, duplicate ids, undeclared event topics and schema drift.
- `dist/index.js` is generated output and the process entry argument. `node_modules` is never packaged.
- The package hash/signature covers the compiled entry and all runtime descriptors that affect behavior. Source maps and TypeScript sources may be included for debugging/provenance, but are not loaded by the host.

V1 panels are declarative. Panel actions may reference declared tools or commands. Dynamic panel rendering is not part of the current Process Runtime contract and must not be simulated by a TypeScript-only private protocol.

## 6. Manifest profile

A TypeScript project uses the existing process runtime, not a new runtime kind. The generated manifest profile is conceptually:

~~~toml
schema_version = "2.0"

[extension]
id = "com.example.echo"
name = "Echo"
version = "0.1.0"
description = "A TypeScript Ferris extension"

[compatibility]
host = ">=3.0.0, <4.0.0"
extension_api = "^1.0"

[runtime]
kind = "process"
entry = "node"
args = ["dist/index.js"]
protocol = "jsonrpc-2.0"

[capabilities]
required = ["process.execute", "agent.tools.register"]

[[contribution]]
kind = "tool"
id = "echo"

[[contribution]]
kind = "command"
id = "refresh"
~~~

The exact Manifest V2 mapping for event subscriptions and any generated metadata must follow the existing schema implementation. Do not add new TOML keys solely for the TypeScript SDK.

## 7. CLI and developer workflow contract

Keep the current declarative scaffold as the default. Add an explicit TypeScript template:

- `bsh ext new <id> --template typescript`: create the manifest, npm project, SDK entry point, sample tool/command and tests.
- `npm ci`: install the locked development dependencies. The BSH CLI must not silently install packages or access the network.
- `bsh ext build <path>`: run the declared local build step, validate generated descriptors and package the compiled extension. Execute commands with an argument vector (not shell interpolation), a bounded timeout and captured diagnostics.
- `bsh ext validate <path>`: validate the manifest, runtime protocol, descriptors, handler/manifest parity and compiled entry without activating untrusted code.
- `bsh ext test <path>`: run SDK unit tests and a process-protocol integration test using an ephemeral local host/policy.
- `bsh ext dev <path>`: later story; watch source/descriptor changes, rebuild, and atomically reload the package generation through Ferris.
- `bsh ext debug <path>`: later story; attach a standard Node inspector/DAP client in a local development profile. Do not build a parallel debugger.

Build/test execution is an explicit developer action. No dependency installation or remote script execution occurs as a side effect of `validate` or `install`.

## 8. Security and trust boundary

The current Process Runtime is **not an OS sandbox**. A Node process can use the filesystem, network and subprocess APIs permitted by the operating system. Ferris capability checks authorize host-mediated operations; they do not intercept arbitrary Node APIs.

Consequences:

- `process.execute` is required and is a trust decision about running the package's code.
- The SDK must not claim that `agent.tools.register`, `network.http` or other Ferris capabilities sandbox direct Node API access.
- V1 exposes no privileged host broker. A future filesystem, storage, secret, network or terminal API must be a separately authorized host service with scoped capability checks, audit, deadlines and tests.
- Untrusted third-party code must not be marketed as sandboxed merely because it uses the TypeScript SDK. OS-enforced sandbox profiles remain a separate critical platform requirement.
- Build scripts execute developer-controlled code locally; the CLI must not auto-run them during package validation or installation.

## 9. Versioning and compatibility

Keep four versions separate:

1. BSH host compatibility range (`compatibility.host`).
2. Ferris extension API range (`compatibility.extension_api`).
3. Process wire protocol generation (`protocolVersion`, currently `1.0`).
4. npm SDK package semver.

The npm SDK version does not replace the manifest compatibility fields. Adding a field to the process protocol requires backward-compatibility tests against the prior SDK and host. Removing or changing a method requires a new protocol generation or an explicit negotiated capability.

The TypeScript SDK is native Ferris authoring. VS Code-compatible extensions continue to use the pinned upstream VS Code Extension Host and its `vscode` API. A package must not claim both contracts unless it ships two separately declared entry points and passes both compatibility suites.

## 10. V1 acceptance tests

The scaffold/implementation story is not complete until these are executable:

- A generated TypeScript package validates and builds on macOS, Linux and Windows.
- The package starts through `ProcessRuntime`, completes the token handshake and returns a valid tool result.
- Command execution, declared event delivery, progress notifications and graceful shutdown work.
- Handler exceptions become JSON-RPC errors without corrupting the next request.
- Stdout logging, malformed JSON, oversized lines/results, unknown methods and protocol-version mismatch fail deterministically.
- Descriptor ids and JSON Schemas match the manifest and handler map.
- Repeated builds with the same lockfile/source produce the same runtime payload hash.
- The package contains no `node_modules` and can be installed from the built archive.
- Tests verify that the SDK does not expose unsupported workspace, storage, secret, network or subprocess APIs.

## 11. Delivery sequence

| Story | Estimate | Deliverable |
|---|---:|---|
| #511 — this RFC | 2d | Stable TypeScript authoring and process protocol contract |
| Next — TypeScript scaffold and CLI prototype | 3d | `new --template typescript`, build, validate and run a minimal extension |
| Next — local development/debug workflow | 3d | Watch/reload, deterministic test host and Node inspector attach |
| Separate — VS Code Extension Host PoC | 3d | Unmodified VSIX compatibility runtime; no API conflation |

Do not begin the VS Code Host Pool or broad Workbench API implementation as a substitute for this native authoring path. They are separate deliverables.
