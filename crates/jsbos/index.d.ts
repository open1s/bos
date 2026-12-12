/* Low-level native bindings (NAPI-RS auto-generated) */
export declare class ExternalObject<T> {
  readonly '': {
    readonly '': unique symbol
    [K: symbol]: T
  }
}
/** A JavaScript-facing agent. */
export declare class Agent {
  /** Create an agent from `config`. */
  static create(config: AgentConfig): Promise<Agent>
  /** Create an agent from `config`, using `bus`. */
  static createWithBus(config: AgentConfig, bus: ExternalObject<Session>): Promise<Agent>
  /** Run a single task and return the answer. */
  runSimple(task: string | Array<JsContent>): Promise<string>
  /** Run the ReAct loop for `task`. */
  react(task: string | Array<JsContent>): Promise<string>
  /** Return the effective agent configuration. */
  config(): any
  /** List registered tool names. */
  listTools(): Array<string>
  /** Every registered tool as a full definition, including live and MCP tools. */
  toolDefinitions(): any
  /** The tool array the model is actually offered, as full definitions. */
  modelToolDefinitions(): any
  /** List registered async tool names. */
  listAsyncTools(): Array<string>
  /** Snapshot the agent's working plan as `{ text, status }` items. */
  planItems(): any
  /** Replace the working plan; an empty list clears it. */
  setPlan(items: any): void
  /** Forget the whole working plan. */
  clearPlan(): void
  /**
   * Register the `update_plan` tool against this agent's plan store.
   *
   * Returns false when the tool was already registered.
   */
  addPlanTool(): boolean
  /** Queue a message for the running turn's next step, tagged with `ticket`. */
  steer(content: string, ticket: number): boolean
  /** Number of steered messages waiting for the running turn. */
  steerDepth(): number
  /** Take back every steered message no step ever delivered. */
  takeUndeliveredSteers(): Array<number>
  /** Keep `name` out of the advertised tool array; it stays callable. */
  deferTool(name: string): void
  /** Keep every tool whose name starts with `prefix` out of the advertised array. */
  deferToolPrefix(prefix: string): void
  /** Whether a tool is withheld from the advertised array. */
  isDeferredTool(name: string): boolean
  /** Whether any registered tool is withheld from the advertised array. */
  hasDeferredTools(): boolean
  /** Remove asynchronous tools by name; returns how many were removed. */
  removeTools(names: Array<string>): number
  /** Remove live extension tools by name. */
  removeLiveTools(names: Array<string>): number
  /** Append a live extension prompt fragment. */
  addLivePromptSection(section: string): void
  /** Remove one live extension prompt fragment. */
  removeLivePromptSection(section: string): boolean
  /** Register an inline skill (no `SKILL.md` file needed). */
  registerSkill(name: string, description: string, instructions: string, path?: string | undefined | null): void
  /** Remove skills by name from the build's list and the live overlay. */
  removeSkillsByNames(names: Array<string>): number
  /** Snapshot every registered skill as JSON. */
  listSkills(): any
  /** The send-side context budget in tokens (0 disables mid-turn compaction). */
  contextBudget(): number
  /** Set the send-side context budget; refusals leave the agent unchanged. */
  setContextBudget(tokens: number): void
  /** Whether skills are advertised as a catalogue instead of searched. */
  skillCatalogue(): boolean
  /** Choose between the skill catalogue and on-demand `find_skill`. */
  setSkillCatalogue(enabled: boolean): void
  /**
   * Register the `get_goal` and `update_goal` tools against `store`.
   *
   * Returns how many tools were registered: 0 when both already exist.
   */
  addGoalTools(store: GoalStore): number
  /**
   * Register the `job_output` and `job_kill` tools against `jobs`.
   *
   * Returns how many tools were registered: 0 when both already exist.
   */
  addJobTools(jobs: JobRegistry, session: string): number
  /** Register `hook` for `event`. */
  registerHook(event: HookEvent, callback: ((err: Error | null, arg: HookContextData) => unknown)): void
  /** Register `plugin` with the agent. */
  registerPlugin(name: string, onLlmRequest?: (((err: Error | null, arg: JSAny) => unknown)) | undefined | null, onLlmResponse?: (((err: Error | null, arg: JSAny) => unknown)) | undefined | null, onToolCall?: (((err: Error | null, arg: JSAny) => unknown)) | undefined | null, onToolResult?: (((err: Error | null, arg: JSAny) => unknown)) | undefined | null, onStreamToken?: (((err: Error | null, arg: JSAny) => unknown)) | undefined | null, onTurnStart?: (((err: Error | null, arg: JSAny) => unknown)) | undefined | null, onTurnEnd?: (((err: Error | null, arg: JSAny) => unknown)) | undefined | null): void
  /** Close the agent and release resources. */
  close(): void
  /** Stop the running agent. */
  stop(options?: StopOptions | undefined | null): any
  /** Whether the agent is running. */
  isRunning(): boolean
  /** Register a tool implemented in JavaScript. */
  addTool(name: string, description: string, parameters: string, schema: string, callback: ((err: Error | null, arg: JSAny) => unknown), cancelable: boolean, cancelCallback?: (((err: Error | null, arg: string) => unknown)) | undefined | null, metadata?: string | undefined | null): Promise<string>
  /** Register a tool that a running turn can see immediately. */
  addLiveTool(name: string, description: string, parameters: string, schema: string, callback: ((err: Error | null, arg: JSAny) => unknown), cancelable: boolean, cancelCallback?: (((err: Error | null, arg: string) => unknown)) | undefined | null, metadata?: string | undefined | null): Promise<string>
  /**
   * Register a sandboxed bash tool.
   *
   * Pass `jobs` and `session` to enable `run_in_background` and route the
   * resulting jobs into that registry.
   */
  addBashTool(name: string, workspaceRoot?: string | undefined | null, jobs?: JobRegistry | undefined | null, session?: string | undefined | null): Promise<void>
  /** Register skills discovered in `dir_path`. */
  registerSkillsFromDir(dirPath: string): Promise<void>
  /** Register an inline skill that a running turn can see immediately. */
  addLiveSkill(name: string, description: string, instructions: string, path?: string | undefined | null): void
  /** Load every skill in dirPath into the live extension overlay. */
  addLiveSkillsFromDir(dirPath: string): number
  /** Remove live skills whose directory is one of the given paths. */
  removeLiveSkillsByPaths(paths: Array<string>): number
  /** Every skill in the live extension overlay. */
  liveSkills(): any
  /** Add a stdio MCP server. */
  addMcpServer(namespace: string, command: string, args: Array<string>): Promise<void>
  /** Add an HTTP MCP server under `namespace`. */
  addMcpServerHttp(namespace: string, url: string): Promise<void>
  /** List tools across all MCP servers. */
  listMcpTools(): Promise<Array<any>>
  /** List resources for an MCP namespace. */
  listMcpResources(namespace: string): Promise<Array<any>>
  /** List prompts across all MCP servers. */
  listMcpPrompts(): Promise<Array<any>>
  /** Register a tool that calls a remote agent endpoint over the bus. */
  addRemoteAgentTool(toolName: string, endpoint: string): Promise<void>
  /** Build an RPC client for this agent. */
  rpcClient(endpoint: string, bus: ExternalObject<Session>): Promise<AgentRpcClient>
  /** Serve this agent as a callable server. */
  asCallableServer(endpoint: string, bus: ExternalObject<Session>): Promise<AgentCallableServer>
  /** Run `task` and stream tokens to `callback`. */
  stream(task: string | Array<JsContent>, callback: ((err: Error | null, arg: any) => unknown)): Promise<string>
  /** Return the session history as JSON. */
  getSessionJson(): string
  /** Export the session as JSON. */
  exportSession(): string
  /** Restore the session from JSON. */
  restoreSessionJson(json: string): void
  /** Save the session to `path`. */
  saveSession(path: string): void
  /** Restore the session from `path`. */
  restoreSessionFromFile(path: string): void
  /** Clear the session history. */
  clearSession(): void
  /** Return the opaque session context value. */
  sessionContext(): any
  /** Replace the opaque session context value. */
  setSessionContext(context: any): void
  /** Reset the opaque session context to null. */
  clearSessionContext(): void
  /**
   * Ask the model to compact the session into a checkpoint now.
   *
   * Resolves to null when there is nothing worth folding, or to an object
   * with replaced/before_tokens/after_tokens/summary when a checkpoint landed.
   */
  compactNow(retainTokens: number): Promise<any | null>
  /** Compact the session mechanically without a model call. */
  compactSession(keepRecent: number, maxSummaryChars: number): void
  /** Persist the agent's conversation to a file path. */
  saveMessageLog(path: string): void
  /** Load a previously saved conversation from a file path. */
  restoreMessageLog(path: string): void
  /** The conversation messages, serialized as JSON. */
  getMessages(): any
  /** Append a role/content message to the conversation. */
  addMessage(message: any): void
  /** Return a snapshot of performance metrics. */
  getPerfMetrics(): PerfSnapshot
  /** Reset all performance metrics. */
  resetPerfMetrics(): void
}

/** Serves calls for a JavaScript agent. */
export declare class AgentCallableServer {
  /** The server endpoint. */
  get endpoint(): string
  /** Whether the server has started. */
  isStarted(): boolean
}

/** Client for calling a remote agent. */
export declare class AgentRpcClient {
  /** The RPC endpoint. */
  get endpoint(): string
  /** List the remote tools. */
  list(): Promise<any>
  /** Call a remote tool. */
  call(toolName: string, argsJson: string): Promise<any>
}

/** A handle to the message bus. */
export declare class Bus {
  /** Create a bus from an optional configuration. */
  static create(config?: BusConfig | undefined | null): Promise<Bus>
  /** Return a handle to the bus session. */
  session(): Promise<ExternalObject<Session>>
  /** Return the session identifier. */
  sessionId(): string
  /** Publish a text payload to `topic`. */
  publishText(topic: string, payload: string): Promise<void>
  /** Publish a JSON payload to `topic`. */
  publishJson(topic: string, data: any): Promise<void>
  /** Create a publisher bound to the bus session. */
  createPublisher(topic: string): Promise<Publisher>
  /** Create a subscriber bound to the bus session. */
  createSubscriber(topic: string): Promise<Subscriber>
  /** Create a query bound to the bus session. */
  createQuery(topic: string): Promise<Query>
  /** Create a queryable bound to the bus session. */
  createQueryable(topic: string): Promise<Queryable>
  /** Create a caller bound to the bus session. */
  createCaller(name: string): Promise<Caller>
  /** Create a callable bound to the bus session. */
  createCallable(uri: string): Promise<Callable>
  /**
   * Close the bus, aborting all running tasks and releasing resources.
   * Closes the underlying Zenoh session, allowing the process to exit cleanly.
   */
  close(): Promise<void>
}

/** Serves callable requests over the bus. */
export declare class Callable {
  /** Set the handler invoked for each call. */
  setHandler(handler: ((err: Error | null, arg: string) => unknown)): void
  /** Whether the callable has started. */
  isStarted(): boolean
  /** Start serving with the configured handler. */
  start(): Promise<void>
  /** Set `handler` and start serving. */
  run(handler: ((err: Error | null, arg: string) => unknown)): Promise<void>
  /** Set `handler` and start serving JSON. */
  runJson(handler: ((err: Error | null, arg: string) => unknown)): Promise<void>
  /** Stop the callable, aborting the handler task and dropping the subscription. */
  stop(): Promise<void>
}

/** Issues request/response calls over the bus. */
export declare class Caller {
  /** Create a caller without a session. */
  static new(name: string): Promise<Caller>
  /** Create a caller bound to `session`. */
  static withSession(name: string, session: ExternalObject<Session>): Promise<Caller>
  /** Call the handler and return its text result. */
  callText(payload: string): Promise<string>
}

/** Loads layered configuration. */
export declare class ConfigLoader {
  /** Create a loader with default discovery. */
  constructor()
  /** Discover configuration files. */
  discover(): void
  /** Add a configuration file. */
  addFile(path: string): void
  /** Add a configuration directory. */
  addDirectory(path: string): void
  /** Merge an inline JSON object. */
  addInline(data: any): void
  /** Reset the loader to an empty state. */
  reset(): void
  /** Load and return the merged config as JSON. */
  loadSync(): string
  /** Reload sources and return the merged config as JSON. */
  reloadSync(): string
}

/** A parsed, validated schema-2.0 extension manifest. */
export declare class FerrisManifest {
  /** Parse and validate a `extension.toml` document. */
  static parse(text: string): FerrisManifest
  /** The canonical TOML document. */
  toToml(): string
  /** The manifest as a plain JSON object. */
  toJSON(): any
  /** The extension id. */
  get id(): string
  /** The runtime kind the manifest asks for. */
  get runtimeKind(): string
}

/**
 * A chainable builder for a schema-2.0 manifest.
 *
 * Every method returns a new builder, so calls compose in JavaScript and
 * Python without a second native object per step.
 */
export declare class FerrisManifestBuilder {
  /** Start a manifest with the required identity fields. */
  constructor(id: string, name: string, version: string, description: string)
  /** Set the host version range. */
  host(requirement: string): FerrisManifestBuilder
  /** Set the extension API range. */
  extensionApi(requirement: string): FerrisManifestBuilder
  /** Set the runtime kind. */
  runtime(kind: string): FerrisManifestBuilder
  /** Set one opaque runtime configuration value. */
  runtimeConfig(key: string, value: any): FerrisManifestBuilder
  /** Require one capability. */
  capability(capability: string): FerrisManifestBuilder
  /** Declare one contribution with an optional JSON payload. */
  contribution(kind: string, id: string, payload?: any | undefined | null): FerrisManifestBuilder
  /** Add one author. */
  author(author: string): FerrisManifestBuilder
  /** Set the SPDX license expression. */
  license(license: string): FerrisManifestBuilder
  /** Set the source repository URL. */
  repository(repository: string): FerrisManifestBuilder
  /** Set the project homepage URL. */
  homepage(homepage: string): FerrisManifestBuilder
  /** Add one dependency requirement. */
  dependency(id: string, requirement: string): FerrisManifestBuilder
  /** Declare one provided service from a JSON spec. */
  provide(spec: any): FerrisManifestBuilder
  /** Declare one required service from a JSON spec. */
  require(spec: any): FerrisManifestBuilder
  /** Set the memory ceiling in MiB. */
  maxMemoryMb(value: number): FerrisManifestBuilder
  /** Set the one-call wall-clock ceiling in milliseconds. */
  maxExecutionMs(value: number): FerrisManifestBuilder
  /** Set the concurrent-call ceiling. */
  maxConcurrentCalls(value: number): FerrisManifestBuilder
  /** Set the per-result output ceiling in bytes. */
  maxOutputBytes(value: number): FerrisManifestBuilder
  /** Set the WASM table element ceiling. */
  maxTableElements(value: number): FerrisManifestBuilder
  /** Set the package-relative configuration schema path. */
  configurationSchema(path: string): FerrisManifestBuilder
  /** Set the default configuration values. */
  configurationDefaults(value: any): FerrisManifestBuilder
  /** Set the startup policy: on-startup, on-demand, on-workspace-open, manual. */
  startup(policy: string): FerrisManifestBuilder
  /** Validate and build the manifest. */
  build(): FerrisManifest
}

/**
 * A durable working goal.
 *
 * Every field is sanitized on construction, so a host can pass whatever a
 * person typed and still get a value every other host can render.
 */
export declare class Goal {
  /** Create an active, armed goal. Throws when the objective is blank. */
  static create(objective: string, maxRounds?: number | undefined | null): Goal
  /** Restore a goal from its JSON snapshot. */
  static fromJSON(json: string): Goal
  /** The goal as a plain JSON object. */
  toJSON(): any
  /** What the work is for, as one statement. */
  get objective(): string
  /** One of `active`, `paused`, `completed` or `blocked`. */
  get state(): string
  /** Rounds spent pursuing the goal. */
  get rounds(): number
  /** The round cap. */
  get maxRounds(): number
  /** `armed` or `disarmed`. */
  get activation(): string
  /** The blocker, only while the goal is blocked. */
  get blockedReason(): GoalBlockedReason | null
  /** Rounds left before the cap. */
  get remaining(): number
  /** Whether another round may be counted right now. */
  get canAdvance(): boolean
  /** Whether every round has been spent. */
  get exhausted(): boolean
  /** The largest objective this binding accepts, in characters. */
  get maxObjective(): number
  /** The largest blocked explanation this binding accepts, in characters. */
  get maxReason(): number
  /** Count one round; false when the goal may not advance. */
  advance(): boolean
  /** Stop pursuing, keeping the option to resume. */
  pause(): boolean
  /** Take up a stopped goal again. */
  resume(): boolean
  /** Mark the objective achieved. */
  complete(): boolean
  /** Stop on a concrete condition; the code must be lower-kebab-case. */
  block(code: string, message: string): boolean
  /** Allow automatic continuation without changing the phase. */
  arm(): boolean
  /** Drop continuation authority without changing the phase. */
  disarm(): void
  /** Re-apply the field bounds and consistency rules in place. */
  sanitize(): void
}

/**
 * The goal handle one running turn's tools write to.
 *
 * A host seeds it with the session's current goal, hands it to
 * `Agent.addGoalTools`, and applies `takeSettle` when the turn ends.
 */
export declare class GoalStore {
  /** Seed a store from `goal`. */
  constructor(goal: Goal)
  /** The goal as the model sees it now. */
  snapshot(): Goal | null
  /** Mark the objective achieved. */
  complete(): boolean
  /** Record a blocker; the code must be lower-kebab-case. */
  block(code: string, message: string): boolean
  /** Take the transition the model recorded, if any. */
  takeSettle(): any | null
  /** Whether a settle transition is still waiting for the host. */
  hasSettle(): boolean
}

/** Registry of agent hooks. */
export declare class HookRegistry {
  /** Create an empty registry. */
  constructor()
  /** Register `callback` for `event`. */
  register(event: HookEvent, callback: ((err: Error | null, arg: HookContextData) => unknown)): Promise<void>
}

/**
 * The live roster of background jobs.
 *
 * Share one instance between the bash tool that spawns jobs, the job tools
 * that read them, and the host that draws the list.
 */
export declare class JobRegistry {
  /** Create a roster with bounded job and output capacities. */
  constructor(jobCap?: number | undefined | null, outputCap?: number | undefined | null)
  /** Every job started by `session`, oldest first. */
  list(session: string): Array<any>
  /** One job's metadata, or null when the roster no longer holds it. */
  get(id: string): any | null
  /** The captured output of one job, or null when it is not on the roster. */
  output(id: string, maxBytes?: number | undefined | null): any | null
  /** Stop a running job; false when it already settled or is unknown. */
  kill(id: string): boolean
  /** Wait up to `timeout_ms` for a job to settle, then return its metadata. */
  wait(id: string, timeoutMs: number): Promise<any | null>
  /** Number of jobs from `session` that are still running. */
  runningCount(session: string): number
  /** Number of settled jobs from `session`. */
  settledCount(session: string): number
  /** Drop every settled job from `session`; returns how many were dropped. */
  clearSettled(session: string): number
  /** A counter that changes whenever the roster changes. */
  version(): number
}

/** A client for a Model Context Protocol server. */
export declare class McpClient {
  /** Spawn a stdio MCP server. */
  static spawn(command: string, args: Array<string>): Promise<McpClient>
  /** Create a client for an HTTP MCP endpoint. */
  static connectHttp(url: string): McpClient
  /** Initialize the session and return server capabilities. */
  initialize(): Promise<any>
  /** List the tools the server exposes. */
  listTools(): Promise<Array<any>>
  /** Call a tool by name. */
  callTool(name: string, argsJson: string): Promise<any>
  /** List the prompts the server exposes. */
  listPrompts(): Promise<Array<any>>
  /** List the resources the server exposes. */
  listResources(): Promise<Array<any>>
  /** Read a resource by URI. */
  readResource(uri: string): Promise<any>
  /** Fetch one prompt by name, with optional JSON arguments. */
  getPrompt(name: string, arguments?: string | undefined | null): Promise<any>
  /** The capabilities the server reported during initialization. */
  getCapabilities(): Promise<any | null>
  /** Restart the MCP connection and return the new server capabilities. */
  restart(): Promise<any>
  /** Detailed health status of the MCP connection. */
  healthStatus(): any
}

/**
 * An in-process Ferris extension harness.
 *
 * This is the JavaScript equivalent of the SDK's `TestHarness`: it starts the
 * extension, returns its contributions, and forwards `invoke` calls. It does
 * not install or activate packages; that is the host runtime surface.
 */
export declare class NativeFerrisHarness {
  /**
   * Build a harness around JavaScript extension callbacks.
   *
   * `start(ctx)` receives the start context and returns an array of
   * `{ kind, id, payload }` contributions. `invoke(call)` receives
   * `{ contribution, input, context }` and returns the call result.
   */
  constructor(manifest: string, root: string, start: JsCall, invoke: JsCall, shutdown?: JsCall | undefined | null)
  /** Start the extension and return its contributions. */
  start(): Promise<any>
  /** Invoke a contribution id as a tool. */
  invoke(id: string, input: any): Promise<any>
  /** Invoke a contribution with an explicit kind. */
  invokeContribution(kind: string, id: string, input: any): Promise<any>
  /** Shut the extension down. */
  shutdown(): Promise<void>
  /** The manifest as a plain JSON object. */
  manifest(): any
  /** The runtime kind the manifest asks for. */
  get runtimeKind(): string
  /** The package root handed to the extension. */
  get root(): string
}

/**
 * A Ferris package store and runtime host.
 *
 * The host owns one canonical store rooted at `root`, installs packages into
 * it, plans them in dependency order, and activates the standard runtimes.
 * Contributions are exposed as JSON and invocations are forwarded to the
 * owning runtime.
 */
export declare class NativeFerrisHost {
  /** Open a host over `root`. */
  constructor(root: string, workspace?: string | undefined | null, trust?: string | undefined | null, policyMode?: string | undefined | null, onContributions?: JsCall | undefined | null, onRevoke?: JsCall | undefined | null, processSandbox?: boolean | undefined | null)
  /** The canonical store root. */
  get root(): string
  /** Installed id/version pairs, sorted by id and version. */
  installed(): Array<any>
  /** Install one package tree and return its identity. */
  install(source: string): any
  /** Install one package tree with an explicit source label. */
  installPackage(source: string, origin?: string | undefined | null): any
  /** Remove one installed extension, optionally purging its data. */
  uninstall(id: string, purgeData?: boolean | undefined | null): void
  /** Enable or disable one installed extension. */
  setEnabled(id: string, enabled: boolean): void
  /** Every installed version of one extension, ascending. */
  versions(id: string): Array<string>
  /** The active version of one extension. */
  activeVersion(id: string): string | null
  /** Activate one installed version. */
  activate(id: string, version: string): void
  /** Activate the version before the current one. */
  rollback(id: string): string
  /** Clear a persisted failure for one extension. */
  clearFailure(id: string): void
  /** Move one extension's code to quarantine. */
  quarantine(id: string, reason: string): string
  /** The canonical package root for one installed version. */
  packageRoot(id: string, version: string): string
  /** Resolve installed packages into an activation order. */
  plan(): Array<string>
  /** Start every planned package and return the applied contributions. */
  apply(): Promise<any>
  /** Re-apply the current plan (unload, then start again). */
  reload(): Promise<any>
  /** Shut down every activation and revoke its contributions. */
  unload(): Promise<void>
  /**
   * Register an in-process JavaScript extension as a linked package.
   *
   * The extension starts immediately and its contributions are recorded. It
   * is not part of the installed store or the dependency plan.
   */
  registerExtension(manifest: string, root: string, start: JsCall, invoke: JsCall, shutdown?: JsCall | undefined | null): Promise<any>
  /** Invoke one contribution on a started extension. */
  invoke(extension: string, kind: string, id: string, input: any): Promise<any>
  /** Every applied contribution, keyed by extension id. */
  contributions(): any
  /** Grant one capability to an extension. */
  grant(extension: string, capability: string, scope?: string | undefined | null, note?: string | undefined | null): void
  /** Revoke one capability grant. */
  revokeGrant(extension: string, capability: string): boolean
  /** Every grant for one extension, as JSON. */
  grants(extension: string): any
  /** The first audit persistence failure, if any. */
  auditDegraded(): string | null
  /** Subscribe to host events. The callback receives one event object. */
  subscribeEvents(topics: Array<string>, callback: JsCall): number
  /** Cancel one event subscription. */
  unsubscribeEvents(id: number): boolean
  /** Publish one host event to subscribed extensions. */
  publishEvent(topic: string, payload: any): any
}

/** Registry of agent plugins. */
export declare class PluginRegistry {
  /** Create an empty registry. */
  constructor()
  /** Remove all registered plugins. */
  clear(): void
}

export declare class PluginToolCallInfo {
  id: string
  name: string
  arguments: string
}

/** Publishes messages to a topic. */
export declare class Publisher {
  /** Create a publisher for `topic`. */
  static new(topic: string): Promise<Publisher>
  /** Create a publisher bound to `session`. */
  static withSession(topic: string, session: ExternalObject<Session>): Promise<Publisher>
  /** The published topic. */
  get topic(): string
  /** Publish a text payload. */
  publishText(payload: string): Promise<void>
  /** Publish a JSON payload. */
  publishJson(data: any): Promise<void>
}

/** Runs queries against a queryable. */
export declare class Query {
  /** Create a query for `topic`. */
  static new(topic: string): Promise<Query>
  /** Create a query bound to `session`. */
  static withSession(topic: string, session: ExternalObject<Session>): Promise<Query>
  /** The queried topic. */
  get topic(): string
  /** Query the handler and return its text result. */
  queryText(payload: string): Promise<string>
  /** Query the handler, waiting up to `timeout_ms`. */
  queryTextTimeoutMs(payload: string, timeoutMs: number): Promise<string>
}

/** Serves queries over the bus. */
export declare class Queryable {
  /** Create a queryable for `topic`. */
  static new(topic: string): Promise<Queryable>
  /** Set the handler invoked for each query. */
  setHandler(handler: ((err: Error | null, arg: string) => unknown)): void
  /** Start serving with the configured handler. */
  start(): Promise<void>
  /** Set `handler` and start serving. */
  run(handler: ((err: Error | null, arg: string) => unknown)): Promise<void>
  /** Set `handler` and start serving JSON. */
  runJson(handler: ((err: Error | null, arg: string) => unknown)): Promise<void>
  /** Stop the queryable, aborting the handler task and dropping the subscription. */
  stop(): Promise<void>
  /** Set `handler` and start serving streaming results. */
  runStream(handler: ((err: Error | null, arg: string) => unknown)): Promise<void>
}

/** Subscribes to a topic. */
export declare class Subscriber {
  /** Create a subscriber for `topic`. */
  static new(topic: string): Promise<Subscriber>
  /** Create a subscriber bound to `session`. */
  static withSession(topic: string, session: ExternalObject<Session>): Promise<Subscriber>
  /** The subscribed topic. */
  get topic(): string
  /** Receive the next message. */
  recv(): Promise<string | null>
  /** Receive the next message, waiting up to `timeout_ms`. */
  recvWithTimeoutMs(timeoutMs: number): Promise<string | null>
  /** Receive the next message parsed as JSON. */
  recvJsonWithTimeoutMs(timeoutMs: number): Promise<any | null>
  /** Deliver messages to `handler` until stopped. */
  run(handler: ((err: Error | null, arg: JSAny) => any)): Promise<void>
  /** Deliver messages parsed as JSON to `handler`. */
  runJson(handler: ((err: Error | null, arg: JSAny) => any)): Promise<void>
  /** Stop the delivery loop. */
  stop(): Promise<void>
}

/** Configuration for an agent. */
export interface AgentConfig {
  /** Agent name. */
  name: string
  /** Model identifier. */
  model: string
  /** LLM API base URL. */
  baseUrl: string
  /** LLM API key. */
  apiKey: string
  /** System prompt. */
  systemPrompt: string
  /** Sampling temperature. */
  temperature: number
  /** Completion token cap. */
  maxTokens?: number
  /** Per-request timeout in seconds. */
  timeoutSecs: number
  /** Retries after the first attempt on a transient provider failure. */
  maxRetries?: number
  /** Maximum ReAct steps. */
  maxSteps?: number
  /** API protocol. */
  apiMode?: string
  /** Reasoning effort, if any. */
  reasoningEffort?: string
  /** Circuit breaker failure threshold. */
  circuitBreakerMaxFailures?: number
  /** Circuit breaker cooldown in seconds. */
  circuitBreakerCooldownSecs?: number
  /** Rate limiter burst capacity. */
  rateLimitCapacity?: number
  /** Rate limiter window in seconds. */
  rateLimitWindowSecs?: number
  /** Maximum retries when rate limited. */
  rateLimitMaxRetries?: number
  /** Retry backoff in seconds. */
  rateLimitRetryBackoffSecs?: number
  /** Whether to wait automatically when rate limited. */
  rateLimitAutoWait?: boolean
  /** Whether `systemPrompt` is the whole prompt (no appended guidance). */
  personaComplete?: boolean
  /** Token ceiling for one compaction (summarizer) request. */
  compactionInputTokens?: number
  /** The most text one tool result may add to the model context (0 = default). */
  toolOutputCap?: number
  /** Run one response's tool calls concurrently. */
  parallelToolCalls?: boolean
  /** Offer the model the provider's hosted web-search tool. */
  webSearch?: boolean
  /** Alternate endpoints tried in order when the primary fails. */
  fallbacks?: Array<JsFallbackProvider>
  /** Send-side history ceiling for mid-turn compaction (0 disables it). */
  contextBudget?: number
  /** Advertise skills as a catalogue instead of searching them. */
  skillCatalogue?: boolean
  /**
   * Workspace root whose `MODEL.md` tune applies to this agent's sampling.
   *
   * The repository's own answer, written over the settings for this build: a
   * temperature the work wants, a smaller token cap. Only sampling is tuned -
   * a `MODEL.md` never picks a model or an endpoint. Omit it and the settings
   * alone decide; a workspace with no file is given a commented-out template,
   * so nothing changes until a line is uncommented.
   */
  workspaceRoot?: string
}

/** Status of a token budget. */
export declare const enum BudgetStatus {
  /** Within budget. */
  Normal = 0,
  /** Nearing the budget. */
  Warning = 1,
  /** Over the budget. */
  Exceeded = 2,
  /** Critically over the budget. */
  Critical = 3
}

/** JavaScript-facing bus configuration. */
export interface BusConfig {
  /** Transport mode. */
  mode: string
  /** Endpoints to connect to. */
  connect?: Array<string>
  /** Endpoints to listen on. */
  listen?: Array<string>
  /** Peer endpoint for peer mode. */
  peer?: string
}

/** Estimate the token count of `text` with the agent's own heuristic. */
export declare function estimateTokens(text: string): number

/** Why a blocked goal stopped: a stable policy code plus an explanation. */
export interface GoalBlockedReason {
  /** The policy-owned lower-kebab-case code. */
  code: string
  /** The human-readable explanation. */
  message: string
}

/** Context passed to a hook. */
export interface HookContextData {
  /** Agent the hook is running for. */
  agentId: string
  /** Arbitrary string data. */
  data: Record<string, string>
}

/** A hook verdict. */
export declare const enum HookDecision {
  /** Continue the run. */
  Continue = 0,
  /** Abort the run. */
  Abort = 1,
  /** Fail the run. */
  Error = 2
}

/** Agent lifecycle events hooks can observe. */
export declare const enum HookEvent {
  /** Before a tool call. */
  BeforeToolCall = 0,
  /** After a tool call. */
  AfterToolCall = 1,
  /** Before an LLM call. */
  BeforeLlmCall = 2,
  /** After an LLM call. */
  AfterLlmCall = 3,
  /** When a message is added. */
  OnMessage = 4,
  /** When a run completes. */
  OnComplete = 5,
  /** When an error occurs. */
  OnError = 6
}

/** Initialize tracing for the process. */
export declare function initTracing(): void

export interface JsContent {
  type: string
  text?: string
  contentType?: string
  url?: string
  base64?: string
  name?: string
}

/** One alternate LLM endpoint a run falls back to. */
export interface JsFallbackProvider {
  /** LLM API base URL of the fallback endpoint. */
  baseUrl: string
  /** API key for the fallback endpoint (empty when it needs none). */
  apiKey: string
  /** Model identifier in `vendor/model` form. */
  model: string
}

/** Token usage reported by an LLM provider. */
export interface LlmUsage {
  /** Prompt tokens. */
  promptTokens: number
  /** Completion tokens. */
  completionTokens: number
  /** Total tokens. */
  totalTokens: number
  /** Optional prompt token breakdown. */
  promptTokensDetails?: PromptTokensDetails
}

/** Emit a test log message. */
export declare function logTestMessage(message: string): void

/**
 * Performance metrics collected across LLM calls.
 * All timing values are in microseconds.
 */
export interface PerfSnapshot {
  /** Number of LLM API calls completed */
  llmCallCount: number
  /** Total wall-clock time across calls. */
  totalWallTimeUs: number
  /** Average wall-clock time per call. */
  avgWallTimeUs: number
  /** Minimum wall-clock time. */
  minWallTimeUs: number
  /** Maximum wall-clock time. */
  maxWallTimeUs: number
  /** Total engine time. */
  totalEngineTimeUs: number
  /** Total time spent in resilience layers. */
  totalResilienceTimeUs: number
  /** Number of rate-limit waits. */
  rateLimitWaits: number
  /** Total time spent waiting on rate limits. */
  totalRateLimitWaitUs: number
  /** Number of circuit breaker trips. */
  circuitTrips: number
  /** Number of LLM errors. */
  llmErrors: number
  /** Number of tool invocations (not LLM calls) */
  toolInvocationCount: number
  /** Total tool execution time. */
  totalToolTimeUs: number
  /** Total input tokens. */
  totalInputTokens: number
  /** Total output tokens. */
  totalOutputTokens: number
}

/** View of an outgoing LLM request. */
export interface PluginLlmRequest {
  /** Prompt input. */
  input: string
  /** Model identifier. */
  model: string
  /** Sampling temperature. */
  temperature?: number
  /** Completion token cap. */
  maxTokens?: number
  /** Nucleus sampling probability. */
  topP?: number
  /** Top-k sampling cutoff. */
  topK?: number
  /** Reasoning effort, if any. */
  reasoningEffort?: string
  /** API protocol. */
  apiMode: string
  /** Arbitrary metadata. */
  metadata: Record<string, string>
}

/** An LLM response seen by a plugin. */
export type PluginLlmResponse =
  | { type: 'OpenAI', /** Response id. */
  id: string, /** Model identifier. */
  model: string, /** Text content, if any. */
  content?: string, /** Response kind. */
responseType?: string }
| { type: 'Responses', /** Response id. */
id: string, /** Model identifier. */
model: string, /** Text content, if any. */
content?: string, /** Response kind. */
responseType?: string }

/** The stage at which a plugin runs. */
export declare const enum PluginStage {
  /** Before a request is sent. */
  PreRequest = 0,
  /** After a response is received. */
  PostResponse = 1,
  /** Before a tool executes. */
  PreExecute = 2,
  /** After a tool executes. */
  PostExecute = 3
}

/** View of a tool call. */
export interface PluginToolCall {
  /** Tool name. */
  name: string
  /** JSON-encoded arguments. */
  args: string
  /** Provider call id. */
  id?: string
  /** Arbitrary metadata. */
  metadata: Record<string, string>
}

/** View of a tool result. */
export interface PluginToolResult {
  /** Serialized tool result. */
  result: string
  /** Whether the call succeeded. */
  success: boolean
  /** Error message, if the call failed. */
  error?: string
  /** Arbitrary metadata. */
  metadata: Record<string, string>
}

/** Token details for the prompt portion of a call. */
export interface PromptTokensDetails {
  /** Audio tokens in the prompt. */
  audioTokens?: number
  /** Cached tokens in the prompt. */
  cachedTokens?: number
}

/**
 * Substitute `{{name}}` placeholders in `template`.
 *
 * Whitespace inside the braces is ignored. An unknown variable or an
 * unclosed `{{` is an error, so a typo is reported instead of shipped
 * literally into a prompt.
 */
export declare function renderTemplate(template: string, variables: any): string

export interface StopOptions {
  clearSession?: boolean
}

/** A token budget report. */
export interface TokenBudgetReport {
  /** Token usage included in the report. */
  usage: TokenUsage
  /** Budget status. */
  status: BudgetStatus
  /** Fraction of the budget used. */
  usagePercent: number
  /** Tokens left in the budget. */
  remainingTokens: number
}

/** Token usage for a single agent run. */
export interface TokenUsage {
  /** Prompt tokens. */
  promptTokens: number
  /** Completion tokens. */
  completionTokens: number
  /** Total tokens. */
  totalTokens: number
}

/** Return the binding version. */
export declare function version(): string

/**
 * Place a recalled-memory block into a system prompt.
 *
 * `{{memory}}` is replaced in place when present; otherwise the block is
 * appended after a blank line. A null or empty block leaves the prompt alone.
 */
export declare function withMemory(template: string, memory?: string | undefined | null): string

/* High-level API types (tsc auto-generated from index.js) */
export * from "./jsbos.js";
import * as jsbos from './jsbos.js';
export class BrainOS {
    static create(options?: {}): Promise<BrainOS>;
    constructor(options?: {});
    _options: {};
    _bus: BusManager | null;
    _registry: ToolRegistry;
    _started: boolean;
    _config: Config | null;
    start(): Promise<this>;
    _apiKey: any;
    _baseUrl: any;
    _model: any;
    stop(): Promise<void>;
    get isStarted(): boolean;
    agent(name?: string, options?: {}): AgentBuilder;
    get bus(): BusManager | null;
    get config(): Config | null;
    get registry(): ToolRegistry;
    registerGlobal(...tools: any[]): this;
    tools(...tools: any[]): this;
    createBus(options?: {}): Promise<BusManager>;
}
export class AgentBuilder {
    constructor(bus: any, options?: {});
    _bus: any;
    _inner: jsbos.Agent | null;
    _tools: ToolRegistry;
    _hooks: any[];
    _plugins: any[];
    _skills: any[];
    _mcpServers: any[];
    _memory: any;
    _recallLimit: any;
    _memoryMetadata: any;
    _autoRemember: any;
    _deferredTools: any[];
    _deferredPrefixes: any[];
    _planTool: boolean;
    _promptSections: any[];
    _config: {
        name: any;
        model: any;
        baseUrl: any;
        apiKey: any;
        systemPrompt: any;
        temperature: any;
        timeoutSecs: any;
        maxRetries: any;
        maxTokens: any;
        maxSteps: any;
        apiMode: any;
        reasoningEffort: any;
        personaComplete: any;
        compactionInputTokens: any;
        toolOutputCap: any;
        parallelToolCalls: any;
        webSearch: any;
        contextBudget: any;
        skillCatalogue: any;
        workspaceRoot: any;
        fallbacks: any[];
    };
    name(name: any): this;
    withConfig(config: any): this;
    model(model: any): this;
    baseUrl(url: any): this;
    apiKey(key: any): this;
    system(prompt: any): this;
    prompt(prompt: any): this;
    temperature(temp: any): this;
    timeout(secs: any): this;
    maxRetries(retries: any): this;
    maxTokens(tokens: any): this;
    apiMode(mode: any): this;
    reasoningEffort(effort: any): this;
    maxSteps(steps: any): this;
    personaComplete(complete?: boolean): this;
    compactionInputTokens(tokens: any): this;
    toolOutputCap(bytes: any): this;
    parallelToolCalls(enabled?: boolean): this;
    webSearch(enabled?: boolean): this;
    contextBudget(tokens: any): any;
    setContextBudget(tokens: any): any;
    skillCatalogue(enabled: any): boolean | this;
    setSkillCatalogue(enabled?: boolean): boolean | this;
    workspaceRoot(root: any): this;
    fallback(baseUrl: any, model: any, apiKey?: string): this;
    deferTool(name: any): this;
    deferToolPrefix(prefix: any): this;
    isDeferredTool(name: any): boolean;
    hasDeferredTools(): boolean;
    planTool(enabled?: boolean): this;
    withMemory(memory: any, limit?: number, metadata?: null, autoRemember?: boolean): this;
    remember(content: any, metadata?: null): any;
    forget(id: any): any;
    forgetAll(): boolean;
    recall(query: any, limit?: number): any;
    recalledContext(query: any, limit?: number): any;
    tools(...tools: any[]): this;
    register(...tools: any[]): this;
    withTools(...tools: any[]): this;
    bash(name?: string, workspaceRoot?: null, jobs?: null, session?: null): this;
    circuitBreaker(maxFailures: any, cooldownSecs?: number): this;
    rateLimit(capacity: any, windowSecs?: number, maxRetries?: number): this;
    resilience(config: any): this;
    hook(event: any, callback: any): this;
    hooks(hooks: any): this;
    plugin(nameOrObj: any, handlers?: {}): this;
    plugins(...plugins: any[]): this;
    skill(name: any, content: any, description?: any, path?: null): this;
    skillsDir(dirPath: any): this;
    mcp(namespace: any, command: any, args: any): this;
    mcpHttp(namespace: any, url: any): this;
    start(): Promise<this>;
    _contentPartsToJsContentArray(input: any): any;
    _resolveContent(input: any): any;
    _withMemory(prompt: any, content: any): any;
    _rememberExchange(prompt: any, reply: any): void;
    ask(prompt: any): Promise<string>;
    chat(message: any): Promise<string>;
    runSimple(prompt: any): Promise<string>;
    react(task: any): Promise<string>;
    stream(task: any, onToken: any): Promise<string>;
    streamCollect(task: any): Promise<any[]>;
    stop(options?: {}): any;
    isRunning(): boolean;
    close(): this;
    compactNow(retainTokens?: number): Promise<any>;
    get session(): SessionManager;
    get config(): any;
    get toolNames(): any[];
    get metrics(): jsbos.PerfSnapshot | null;
    resetMetrics(): this;
    listMcpTools(): Promise<any[]>;
    listMcpResources(namespace: any): Promise<any[]>;
    listMcpPrompts(): Promise<any[]>;
    _requireAgent(action: any): jsbos.Agent;
    planItems(): any;
    setPlan(items: any): this;
    clearPlan(): this;
    addPlanTool(): boolean;
    steer(content: any, ticket: any): boolean;
    steerDepth(): number;
    takeUndeliveredSteers(): number[];
    removeTools(names: any): number;
    addLiveTool(toolDef: any): Promise<this>;
    removeLiveTools(names: any): number;
    toolDefinitions(): any;
    modelToolDefinitions(): any;
    addLivePromptSection(section: any): this;
    removeLivePromptSection(section: any): boolean;
    registerSkill(name: any, description: any, content: any, path?: null): this;
    addLiveSkill(name: any, description: any, content: any, path?: null): this;
    addLiveSkillsFromDir(dirPath: any): number;
    removeLiveSkillsByPaths(paths: any): number;
    liveSkills(): any;
    removeSkillsByNames(names: any): number;
    listSkills(): any;
    addGoalTools(store: any): number;
    addJobTools(jobs: any, session?: string): number;
    addBashTool(name?: string, workspaceRoot?: null, jobs?: null, session?: null): Promise<this>;
}
export function tool(descriptionOrOptions: any, maybeOptions?: {}): (target: any, propertyKey: any, descriptor: any) => any;
export class ToolDef {
    constructor(name: any, description: any, callback: any, parameters?: {}, schema?: {}, cancelCallback?: null, metadata?: null);
    name: any;
    description: any;
    callback: any;
    parameters: {};
    schema: {};
    cancelCallback: any;
    metadata: any;
}
export class ToolResult {
    static success(data: any, metadata?: {}): ToolResult;
    static error(message: any, metadata?: {}): ToolResult;
    static fromResult(result: any): ToolResult;
    constructor(success: any, data?: null, error?: null, metadata?: {});
    success: any;
    data: any;
    error: any;
    metadata: {};
}
export const ToolCategory: Readonly<{
    FILE: "file";
    SHELL: "shell";
    SEARCH: "search";
    NETWORK: "network";
    CUSTOM: "custom";
}>;
export class BaseTool {
    static fromFunction(fn: any, name: any, description: any, schema?: {}): FunctionTool;
    constructor(metadata: any);
    metadata: any;
    execute(args: any): Promise<void>;
    validate(args: any): boolean;
    success(data: any, metadata?: {}): ToolResult;
    failure(error: any, metadata?: {}): ToolResult;
    toToolDef(): ToolDef;
}
export class FunctionTool extends BaseTool {
    constructor(fn: any, name: any, description: any, schema?: {});
    _fn: any;
    execute(args: any): Promise<ToolResult>;
}
export class ToolRegistry {
    constructor(tools?: any[]);
    _tools: Map<any, any>;
    add(tool: any): this;
    register(tool: any): this;
    remove(name: any): this;
    unregister(name: any): this;
    get(name: any): any;
    has(name: any): boolean;
    list(): any[];
    listTools(): any[];
    listToolDefs(): any[];
    listByCategory(category: any): any[];
    filter(predicate: any): ToolRegistry;
    merge(other: any): this;
    size(): number;
    clear(): this;
    toJSON(): any[];
}
export class BusManager {
    static create(options?: {}): Promise<BusManager>;
    constructor(options?: {});
    _mode: any;
    _connect: any;
    _listen: any;
    _peer: any;
    _bus: jsbos.Bus | null;
    start(): Promise<this>;
    stop(): Promise<void>;
    mode(mode: any): this;
    connect(addresses: any): this;
    listen(addresses: any): this;
    peer(id: any): this;
    publish(topic: any, payload: any, isJson?: boolean): Promise<void>;
    publisher(topic: any): Promise<PublisherWrapper>;
    subscriber(topic: any): Promise<SubscriberWrapper>;
    query(topic: any): Promise<QueryClient>;
    queryable(topic: any, handler: any): Promise<QueryableServer>;
    caller(name: any): Promise<CallerClient>;
    callable(uri: any, handler: any): Promise<CallableServer>;
    get bus(): jsbos.Bus;
    get sessionId(): string;
}
export class PublisherWrapper {
    constructor(inner: any);
    _inner: any;
    get topic(): any;
    publish(payload: any, isJson?: boolean): Promise<any>;
    /** @deprecated Use publishText. */
    text(payload: any): Promise<any>;
    /** @deprecated Use publishJson. */
    json(data: any): Promise<any>;
    publishText(payload: any): Promise<any>;
    publishJson(data: any): Promise<any>;
}
export class SubscriberWrapper {
    constructor(inner: any);
    _inner: any;
    get topic(): any;
    recv(timeoutMs: any): Promise<any>;
    recvJson(timeoutMs: any): Promise<any>;
    run(callback: any): Promise<any>;
    runJson(callback: any): Promise<any>;
    next(): Promise<{
        done: boolean;
        value?: undefined;
    } | {
        done: boolean;
        value: any;
    }>;
    [Symbol.asyncIterator](): this;
}
export class QueryClient {
    constructor(inner: any);
    _inner: any;
    get topic(): any;
    ask(payload: any, timeoutMs: any): Promise<any>;
    askJson(payload: any, timeoutMs: any): Promise<any>;
}
export class QueryableServer {
    constructor(inner: any);
    _inner: any;
    handle(handler: any): this;
    start(): Promise<this>;
    run(handler: any): Promise<void>;
    runJson(handler: any): Promise<void>;
}
export class CallerClient {
    constructor(inner: any);
    _inner: any;
    call(payload: any): Promise<any>;
    callJson(payload: any): Promise<any>;
}
export class CallableServer {
    constructor(inner: any);
    _inner: any;
    handle(handler: any): this;
    get isStarted(): any;
    start(): Promise<this>;
    run(handler: any): Promise<void>;
    runJson(handler: any): Promise<void>;
}
export class SessionManager {
    constructor(inner: any);
    _inner: any;
    save(path: any): Promise<this>;
    restore(path: any): Promise<this>;
    saveFull(path: any): Promise<this>;
    restoreFull(path: any): Promise<this>;
    compact(keepRecent?: number, maxSummaryChars?: number): this;
    clear(): this;
    getMessages(): any;
    addMessage(role: any, content: any): this;
    export(): any;
    exportJson(): any;
    importSession(data: any): this;
    import(data: any): this;
    get context(): any;
    setContext(context: any): this;
    clearContext(): this;
}
export class Config {
    static load(options?: {}): Config;
    static fromFile(path: any): Config;
    static fromDirectory(path: any): Config;
    static fromInline(data: any): Config;
    constructor(options?: {});
    _loader: jsbos.ConfigLoader;
    _loaded: boolean;
    _config: any;
    _options: {};
    file(path: any): this;
    directory(path: any): this;
    inline(data: any): this;
    discover(): this;
    reset(): this;
    load(): this;
    reload(): this;
    get(key: any, defaultValue?: null): any;
    get globalModel(): any;
    get model(): any;
    get baseUrl(): any;
    get apiKey(): any;
    get bus(): any;
    toJSON(): any;
    isLoaded(): boolean;
}
export function extractTools(instance: any): ToolDef[];
export function defineTool(name: any, description: any): (paramSchema: any) => {
    (callback: any): ToolDef;
    returns(returnSchema: any): (callback: any) => ToolDef;
};
export function defineTools(toolDefs: any): {};
export function createTool(name: any, description: any): (paramSchema: any) => {
    (callback: any): ToolDef;
    returns(returnSchema: any): (callback: any) => ToolDef;
};
export class Binary {
    static fromBase64(contentType: any, data: any, name?: null): Binary;
    static fromUrl(contentType: any, url: any, name?: null): Binary;
    constructor(contentType: any, source: any, name?: null);
    contentType: any;
    source: any;
    name: any;
    isImage(): any;
    isAudio(): any;
    url(): any;
    toJSON(): {
        content_type: any;
        source: {
            url: any;
            base64: any;
        };
    };
}
export class Content {
    static text(text: any): Content;
    static parts(parts: any): Content;
    static image(url: any, name?: null): Content;
    static audio(data: any, format?: string): Content;
    static audioUrl(url: any, format?: string): Content;
    constructor(parts?: null, text?: null);
    _parts: any;
    _text: any;
    toJSON(): any;
    toString(): string;
    isMultimodal(): boolean;
}
export class ContentPart {
    static text(text: any): ContentPart;
    static binary(contentType: any, data: any, name?: null): ContentPart;
    static binaryUrl(contentType: any, url: any, name?: null): ContentPart;
    static image(url: any, name?: null): ContentPart;
    static audio(data: any, format?: string): ContentPart;
    static audioUrl(url: any, format?: string): ContentPart;
    constructor(type: any, data?: {});
    type: any;
    text: any;
    binary: any;
    toJSON(): {
        type: any;
    };
}
export class Memory {
    static load(path: any): Memory;
    constructor(maxItems?: null);
    _items: any[];
    _maxItems: any;
    withMaxItems(maxItems: any): this;
    get maxItems(): any;
    add(content: any, metadata?: null): {
        id: any;
        content: string;
        metadata: null;
        created_at_ms: number;
    };
    all(): any[];
    search(query: any, limit?: number, metadata?: null): any[];
    remove(id: any): boolean;
    clear(): void;
    save(path: any): number;
    len(): number;
    isEmpty(): boolean;
    recallBlock(query: any, limit?: number, metadata?: null): string;
    toJSON(): any[];
}
export const Goal: typeof jsbos.Goal;
export const GoalStore: typeof jsbos.GoalStore;
export const JobRegistry: typeof jsbos.JobRegistry;
export class FerrisHarness {
    constructor(manifest: any, root: any, start: any, invoke: any, shutdown?: null);
    _inner: jsbos.NativeFerrisHarness;
    start(): Promise<any>;
    invoke(id: any, input: any): Promise<any>;
    invokeContribution(kind: any, id: any, input: any): Promise<any>;
    shutdown(): Promise<void>;
    manifest(): any;
    get runtimeKind(): string;
    get root(): string;
}
export const FerrisManifest: typeof jsbos.FerrisManifest;
export const FerrisManifestBuilder: typeof jsbos.FerrisManifestBuilder;
export class FerrisHost {
    constructor(root: any, options?: {});
    _inner: jsbos.NativeFerrisHost;
    get root(): string;
    registerExtension(manifest: any, root: any, start: any, invoke: any, shutdown?: null): Promise<any>;
    installed(): any[];
    install(source: any): any;
    installPackage(source: any, origin?: null): any;
    uninstall(id: any, purgeData?: boolean): void;
    setEnabled(id: any, enabled: any): void;
    versions(id: any): string[];
    activeVersion(id: any): string | null;
    activate(id: any, version: any): void;
    rollback(id: any): string;
    clearFailure(id: any): void;
    quarantine(id: any, reason: any): string;
    packageRoot(id: any, version: any): string;
    plan(): string[];
    apply(): Promise<any>;
    reload(): Promise<any>;
    unload(): Promise<void>;
    invoke(extension: any, kind: any, id: any, input: any): Promise<any>;
    contributions(): any;
    grant(extension: any, capability: any, scope?: null, note?: null): void;
    revokeGrant(extension: any, capability: any): boolean;
    grants(extension: any): any;
    auditDegraded(): string | null;
    subscribeEvents(topics: any, callback: any): number;
    unsubscribeEvents(id: any): boolean;
    publishEvent(topic: any, payload: any): any;
    /**
     * Register every applied tool contribution on an AgentBuilder or started
     * Agent. The tool callback forwards to the owning extension runtime.
     */
    registerAgentTools(agent: any): Promise<{
        extension: string;
        name: any;
    }[]>;
}
export const renderTemplate: typeof jsbos.renderTemplate;
export const withMemory: typeof jsbos.withMemory;
export const estimateTokens: typeof jsbos.estimateTokens;
export { jsbos };