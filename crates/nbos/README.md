# nbos — v4.1.40

[![PyPI](https://img.shields.io/pypi/v/nbos?label=pypi&logo=pypi&color=3776AB)](https://pypi.org/project/nbos)
[![License](https://img.shields.io/github/license/open1s/bos?color=blue)](https://github.com/open1s/bos/blob/main/LICENSE)

> The Python surface of BOS — AI agents with tools, skills, memory, MCP and a multi-agent bus.

`nbos` is the Python binding for [BOS (BrainOS)](https://github.com/open1s/bos), a Rust-based
agent runtime implementing the ReAct (Reason + Act) paradigm. It is the same engine the
[BSH desktop harness](https://github.com/open1s/bos#bsh-platform) runs on, exposed to
Python through [PyO3](https://pyo3.rs/) — so a tool you write here behaves the same in Rust,
JavaScript and the app. This release tracks BSH 4.1.1; the binding API is unchanged, and the
[changelog](https://github.com/open1s/bos/blob/main/CHANGELOG.md) lists the desktop-side work.

## Features

- **ReAct Agent** — Async agent with tool-calling capabilities, streaming responses, and automatic reasoning
- **Multimodal Content** — Support for images, audio, and other binary content via unified `Binary` type
- **Message Bus** — Publish/subscribe message bus for inter-agent communication
- **Lifecycle Hooks** — Intercept and modify agent behavior at key points
- **Plugin System** — Extend LLM requests/responses and tool execution
- **MCP Client** — Connect to [Model Context Protocol](https://modelcontextprotocol.io/) servers
- **Python Tools** — Register Python functions as agent tools
- **Skills** — Register capabilities from directory files or inline
- **Live Tool and Skill Updates** — Add tools/skills to a running turn without rebuilding the agent
- **Compaction** — Every request is compacted before it is sent, so a long session stops paying twice for the same content: a repeated tool result folds into its newest copy, and an unused discovered schema or idle skill body ages out of the request. Mechanical history compaction and model-written checkpoints remain available via `compact_now`
- **Plans and Goals** — A shared working plan, durable goals, and the `update_plan`/`get_goal` tools
- **Background Jobs** — A `JobRegistry` plus `job_output`/`job_kill` for detached processes
- **Steering** — Queue a message into the running turn's next step
- **Prompt Templates** — `render_template`, `with_memory` and `estimate_tokens` from the Rust core
- **Ferris Extensions** — Implement the Ferris SDK Extension interface in Python with `FerrisHarness`, or install and run packages with `FerrisHost`

## Installation

### From PyPI

```bash
pip install nbos

poetry add nbos
```

### Development

```bash
# Build and install in development mode
maturin develop -m crates/nbos/Cargo.toml

# Or with specific Python environment
maturin develop -m crates/nbos/Cargo.toml --venv .venv
```

### Requirements

- Python >= 3.9
- Rust toolchain (for building from source)

## Quick Start

### Using BrainOS (recommended)

```python
import asyncio
from nbos import BrainOS, tool

@tool("Add two numbers")
def add(a: int, b: int) -> int:
    return a + b

async def main():
    async with BrainOS() as brain:
        agent = (
            brain.agent("assistant")
            .register(add)
            .with_prompt("You are a helpful math assistant.")
        )
        result = await agent.ask("What is 15 + 23?")
        print(result)

asyncio.run(main())
```

### Using Agent directly (low-level)

```python
import asyncio
from nbos import Agent, AgentConfig, PythonTool

async def main():
    config = AgentConfig(
        name="assistant",
        model="gpt-4",
        api_key="your-api-key",
        base_url="https://api.openai.com/v1",
        system_prompt="You are a helpful assistant.",
        temperature=0.7,
    )

    agent = Agent.from_config(config)

    def calculator(args: dict) -> str:
        return str(eval(args.get("expression", "0")))

    tool = PythonTool(
        name="calculator",
        description="Evaluate a mathematical expression",
        parameters='{"expression": {"type": "string"}}',
        schema='{"type": "object", "properties": {"expression": {"type": "string"}}}',
        callback=calculator,
    )
    await agent.add_tool(tool)

    result = await agent.run_simple("What is 15 * 23?")
    print(result)

asyncio.run(main())
```

## API Reference

### BrainOS (High-level API)

The recommended way to use nbos — manages bus lifecycle, config loading, and tool registry.

#### `BrainOS()` — Create a BrainOS instance

```python
from nbos import BrainOS

async with BrainOS() as brain:
    # brain is ready — config auto-discovered from ~/.bos/conf/config.toml
    pass
```

#### `brain.agent(name, **options)` — Create an agent builder

```python
agent = (
    brain.agent("assistant", model="gpt-4", system_prompt="Be helpful.")
    .register(add_tool)           # Register a ToolDef
    .hook("BeforeLlmCall", my_hook)
    .plugin("my-plugin", on_llm_request=my_handler)
    .with_skills_dir("./skills")
)
result = await agent.ask("What is 2+2?")
```

#### `brain.register_global(*tools)` — Register global tools

Tools registered here are available to all agents created from this BrainOS instance.

```python
brain.register_global(add_tool, multiply_tool)
```

#### Agent methods (from builder or started agent)

| Method | Description |
|--------|-------------|
| `agent.ask(prompt)` | Ask a question (alias: `run_simple`, `chat`) |
| `agent.react(task)` | Run with ReAct reasoning |
| `agent.stream(task)` | Stream responses (async iterator) |

#### `agent.session` — Session management

```python
session = agent.session
session.save_full("./session.json")
session.restore_full("./session.json")
session.compact(2, 500)  # keep 2 messages, max 500 chars summary
session.clear()
messages = session.get_messages()
```

### ToolDef / @tool decorator

Define tools with a clean declarative API.

```python
from nbos import tool, ToolDef

# Using decorator (recommended)
@tool("Add two numbers")
def add(a: int, b: int) -> int:
    return a + b

# Using ToolDef class
multiply = ToolDef(
    name="multiply",
    description="Multiply two numbers",
    callback=lambda args: args["a"] * args["b"],
    parameters={"a": {"type": "number"}, "b": {"type": "number"}},
)
```

### Tool Cancellation

Cancelable tools can be interrupted mid-execution — useful for long-running operations (HTTP servers, file processing, batch jobs).

#### Making a tool cancelable

Use `PythonTool.cancelable()` and `.set_cancel_callback()`:

```python
from nbos import PythonTool

def cancel_handler(call_id: str):
    """Terminate the running background operation."""
    print(f"Cancelling tool call: {call_id}")

tool = (
    PythonTool(
        name="bash_op",
        description="A slow operation. Cancelable.",
        parameters='{}',
        schema='{"type": "object", "properties": {}}',
        callback=run_background_op,
    )
    .cancelable()                         # Mark as cancelable
    .set_cancel_callback(cancel_handler)  # Register cancel handler
)
```

> **Note:** The `@tool` decorator does not support cancel callbacks directly. Use the `PythonTool` class for cancelable tools.

#### How cancellation works end-to-end

1. Agent publishes `tool_call_started` events on bus topic `agent/{name}/tool/events`
2. External watcher subscribes to events, observes a running tool
3. Watcher publishes cancel on bus topic `agent/{name}/tool/cancel` with `{ "call_id": "..." }`
4. Engine receives the cancel signal and calls the cancel callback
5. Cancel callback terminates the operation

#### Timeout

Agents have a per-LLM-call timeout. If the timeout fires while a tool is running, the tool execution is interrupted:

```python
agent = (
    brain.agent("assistant")
    .with_tools(my_tool)
    .with_timeout(180)  # 180s per LLM call
)
```

See the [full cancel demo](./examples/05_cancel_demo.py) for two complete scenarios (external watcher + controller-worker).

### Multimodal Content

BrainOS supports images, audio, and other binary content through `Content`, `ContentPart`, and `Binary` classes.

#### Creating Content

```python
from nbos.content import Content, ContentPart

# Text only
text_content = Content.text("What is Python?")

# Single image (URL)
image_content = Content.image("https://example.com/photo.jpg")

# Audio from base64 data or bytes
audio_content = Content.audio(base64_data, "mp3")
audio_content = Content.audio(b"raw_bytes", "wav")

# Audio from URL
audio_url_content = Content.audio_url("https://example.com/audio.mp3", "mp3")

# Multi-part content (text + image + audio)
multi_content = Content.parts([
    ContentPart.text("Describe this image and audio"),
    ContentPart.image("https://example.com/photo.jpg"),
    ContentPart.audio(base64_data, "mp3"),
])
```

#### Using Content with Agent

```python
# Text
result = await agent.ask("What is Python?")

# Text with image
content = Content.parts([
    ContentPart.text("What is in this image?"),
    ContentPart.image("https://example.com/photo.jpg"),
])
result = await agent.ask(content)

# Text with audio
audio_content = Content.parts([
    ContentPart.text("Transcribe this audio"),
    ContentPart.audio(base64_data, "wav"),
])
result = await agent.ask(audio_content)
```

#### Content API

| Method | Description |
|--------|-------------|
| `Content.text(text)` | Simple text content |
| `Content.image(url)` | Single image (URL) |
| `Content.audio(data, format)` | Single audio (base64 or bytes) |
| `Content.audio_url(url, format)` | Single audio (URL) |
| `Content.parts([...])` | Multi-part content |

#### ContentPart API

| Method | Description |
|--------|-------------|
| `ContentPart.text(text)` | Create text part |
| `ContentPart.image(url)` | Create image part (URL) |
| `ContentPart.audio(data, format)` | Create audio part (base64 or bytes) |
| `ContentPart.audio_url(url, format)` | Create audio part (URL) |

### AgentConfig

Configuration for creating an agent.

```python
from nbos import AgentConfig

config = AgentConfig(
    name="my-agent",           # Agent name
    model="gpt-4",             # LLM model identifier
    base_url="https://api.openai.com/v1",
    api_key="your-api-key",
    system_prompt="You are helpful.",
    temperature=0.7,           # Sampling temperature (0-2)
    max_tokens=4096,           # Max tokens in response
    timeout_secs=120,          # Request timeout
)
```

### Agent

The core AI agent class.

#### `Agent.from_config(config)` — Create agent from config

```python
agent = Agent.from_config(config)
```

#### `Agent.create(config, bus)` — Create with a message bus

```python
from nbos import Bus, BusConfig

bus = await Bus.create(BusConfig())
agent = await Agent.create(config, bus)
```

#### `agent.run_simple(task)` — Run a simple task

Execute a task with automatic tool calling.

```python
result = await agent.run_simple("What is 100 * 100?")
```

#### `agent.react(task)` — Run with ReAct reasoning

Execute using explicit ReAct reasoning loop.

```python
result = await agent.react("Find files modified in the last hour")
```

#### `agent.stream(task)` — Stream responses

Returns an async iterator for streaming token support.

```python
async for token in agent.stream("Write a story"):
    if token.startswith('{"type":'):
        import json
        data = json.loads(token)
        if data["type"] == "text":
            print(data["text"], end="")
        elif data["type"] == "tool_call":
            print(f"\n[Tool: {data['name']}]")
    else:
        print(token, end="")
```

#### `agent.add_tool(tool)` — Register a Python tool

```python
from nbos import PythonTool

def weather(args: dict) -> str:
    return '{"temperature": 22, "condition": "sunny"}'

tool = PythonTool(
    name="weather",
    description="Get weather for a city",
    parameters='{"city": {"type": "string"}}',
    schema='{"type": "object", "properties": {"city": {"type": "string"}}}',
    callback=weather,
)
await agent.add_tool(tool)
```

#### MCP Integration

```python
# Add MCP server (process-based)
await agent.add_mcp_server(
    "filesystem",           # namespace
    "npx",                  # command
    ["-y", "@modelcontextprotocol/server-filesystem", "/path"]  # args
)

# Add MCP server (HTTP)
await agent.add_mcp_server_http("mcp-server", "https://mcp.example.com/sse")

# List MCP tools
tools = await agent.list_mcp_tools()
resources = await agent.list_mcp_resources("namespace")
```

#### Skills

```python
await agent.register_skills_from_dir("./skills")
```

#### Hooks

```python
# Register a hook
async def my_hook(ctx: HookContext) -> str:
    print(f"Before tool: {ctx.agent_id}")
    return "continue"

await agent.register_hook(HookEvent.BeforeToolCall, my_hook)
```

#### Message Management

```python
# Add message to conversation
await agent.add_message({"role": "user", "content": "Hello"})

# Get all messages
messages = agent.get_messages()

# Save/restore conversation
agent.save_message_log("./conversation.json")
agent.restore_message_log("./conversation.json")

# Session context
agent.set_session_context({"key": "value"})
context = agent.session_context()
agent.clear_session_context()

# Full session
agent.save_session("./session.json")
agent.restore_session("./session.json")

# Compact for long conversations
agent.compact_message_log()
```

### PythonTool

A Python function wrapped as an agent tool.

```python
from nbos import PythonTool

tool = PythonTool(
    name="tool_name",
    description="What the tool does",
    parameters='{"arg1": {"type": "string"}}',  # JSON Schema
    schema='{"type": "object", "properties": {...}}',
    callback=my_function,
)
```

### Bus (Message Bus)

Distributed message bus for inter-agent communication.

#### `Bus.create(config?)` — Create a bus

```python
from nbos import Bus, BusConfig

bus = await Bus.create(BusConfig(mode="peer"))
```

#### Publishing

```python
await bus.publish_text("topic", "message")
await bus.publish_json("topic", {"data": "value"})
```

#### Publisher

```python
pub = await Publisher.create(bus, "my-topic")
await pub.publish_text("hello")
await pub.publish_json({"event": "data"})
```

#### Subscriber

```python
sub = await Subscriber.create(bus, "my-topic")

# Blocking receive
msg = await sub.recv()
msg = await sub.recv_with_timeout_ms(5000)

# Or process JSON
data = await sub.recv_json_with_timeout_ms(5000)

# Run a handler
await sub.run(lambda err, msg: print(msg))
await sub.stop()
```

### Query / Queryable

Request/response pattern.

```python
from nbos import Query, Queryable

# Server side
def handler(text: str) -> str:
    return text.upper()

queryable = await Queryable.create(bus, "svc/upper", handler)
await queryable.start()

# Client side
query = await Query.create(bus, "svc/upper")
result = await query.query_text("hello")  # "HELLO"
result = await query.query_text_timeout_ms("hello", 5000)
```

### Caller / Callable

RPC pattern.

```python
from nbos import Caller, Callable

# Server side
def echo_handler(text: str) -> str:
    return f"echo:{text}"

callable_srv = await Callable.create(bus, "svc/echo", echo_handler)
await callable_srv.start()

# Client side
caller = await Caller.create(bus, "svc/echo")
result = await caller.call_text("ping")  # "echo:ping"
```

### HookEvent / HookContext

Lifecycle hook system.

```python
from nbos import HookEvent, HookContext

# Hook events
HookEvent.BeforeToolCall
HookEvent.AfterToolCall
HookEvent.BeforeLlmCall
HookEvent.AfterLlmCall
HookEvent.OnMessage
HookEvent.OnComplete
HookEvent.OnError

# Context data
context.agent_id   # Agent identifier
context.data       # Dict[str, str] with event data
```

#### Hook Example — Logging tool calls

```python
import asyncio
from nbos import Agent, AgentConfig, PythonTool, HookEvent, HookDecision, HookContext

async def main():
    config = AgentConfig(
        name="assistant",
        model="gpt-4",
        api_key="your-api-key",
        base_url="https://api.openai.com/v1",
    )
    agent = Agent.from_config(config)

    # Register a hook for before tool calls
    def before_tool_hook(event: HookEvent, ctx: HookContext) -> HookDecision:
        print(f"[HOOK] {event.value} - Agent: {ctx.agent_id}")
        for key, value in ctx.data.items():
            print(f"  {key}: {value}")
        # Return decision: "Continue", "Abort", or HookDecision("Error", "message")
        return HookDecision("Continue", None)

    # Register for multiple events
    agent.register_hook(HookEvent("BeforeToolCall"), before_tool_hook)
    agent.register_hook(HookEvent("AfterToolCall"), before_tool_hook)
    agent.register_hook(HookEvent("BeforeLlmCall"), before_tool_hook)
    agent.register_hook(HookEvent("AfterLlmCall"), before_tool_hook)

    # Define a simple tool
    def calculator(args: dict) -> str:
        return str(eval(args.get("expression", "0")))

    tool = PythonTool(
        name="calc",
        description="Calculate math",
        parameters='{"expression": {"type": "string"}}',
        schema='{"type": "object", "properties": {"expression": {"type": "string"}}}',
        callback=calculator,
    )
    await agent.add_tool(tool)

    # Run — hooks will fire during execution
    result = await agent.run_simple("What is 5 + 3?")
    print(f"Result: {result}")

asyncio.run(main())
```

#### Hook Example — Blocking dangerous operations

```python
def security_hook(event: HookEvent, ctx: HookContext) -> HookDecision:
    if event.value == "BeforeToolCall":
        tool_name = ctx.data.get("tool_name", "")
        # Block certain tools
        if tool_name in ["delete_file", "drop_database"]:
            return HookDecision("Error", f"Blocked: {tool_name} is not allowed")
    return HookDecision("Continue", None)

agent.register_hook(HookEvent("BeforeToolCall"), security_hook)
```

### AgentPlugin

Plugin system for intercepting LLM requests/responses and tool execution.

```python
from nbos import AgentPlugin, LlmRequestWrapper, LlmResponseWrapper, ToolCallWrapper, ToolResultWrapper

# Create a plugin with callbacks
plugin = AgentPlugin(
    name="my-plugin",
    on_llm_request=handle_request,      # Called before LLM request
    on_llm_response=handle_response,    # Called after LLM response
    on_tool_call=handle_tool_call,      # Called before tool execution
    on_tool_result=handle_tool_result,  # Called after tool execution
)

# Register the plugin
agent.register_plugin(plugin)
```

#### Plugin Example — Logging and modifying requests

```python
import asyncio
from nbos import (
    Agent, AgentConfig, PythonTool, AgentPlugin,
    LlmRequestWrapper, LlmResponseWrapper, ToolCallWrapper, ToolResultWrapper
)

async def log_llm_request(req: LlmRequestWrapper) -> LlmRequestWrapper:
    """Log and optionally modify LLM request."""
    print(f"[PLUGIN] LLM Request: model={req.model}, temp={req.temperature}")
    # Optionally modify the request
    req.temperature = 0.5  # Override temperature
    return req

async def log_llm_response(resp: LlmResponseWrapper) -> LlmResponseWrapper:
    """Log LLM response."""
    print(f"[PLUGIN] LLM Response: type={resp.response_type}")
    if resp.content:
        print(f"  Content: {resp.content[:100]}...")
    return resp

async def log_tool_call(tool_call: ToolCallWrapper) -> ToolCallWrapper:
    """Log tool call before execution."""
    print(f"[PLUGIN] Tool call: {tool_call.name}({tool_call.id})")
    return tool_call

async def log_tool_result(tool_result: ToolResultWrapper) -> ToolResultWrapper:
    """Log tool result after execution."""
    print(f"[PLUGIN] Tool result: success={tool_result.success}")
    return tool_result

# Create agent with plugins
config = AgentConfig(
    name="assistant",
    model="gpt-4",
    api_key="your-api-key",
    base_url="https://api.openai.com/v1",
)
agent = Agent.from_config(config)

# Create and register plugin
plugin = AgentPlugin(
    name="logging-plugin",
    on_llm_request=log_llm_request,
    on_llm_response=log_llm_response,
    on_tool_call=log_tool_call,
    on_tool_result=log_tool_result,
)
agent.register_plugin(plugin)

# Add a tool and run
def echo(args: dict) -> str:
    return args.get("message", "")

tool = PythonTool(
    name="echo",
    description="Echo a message",
    parameters='{"message": {"type": "string"}}',
    schema='{"type": "object", "properties": {"message": {"type": "string"}}}',
    callback=echo,
)
await agent.add_tool(tool)

result = await agent.run_simple("Say hello")
print(result)

asyncio.run(main())
```

#### Plugin Example — Custom tool filtering

```python
async def filter_tool_calls(tool_call: ToolCallWrapper) -> ToolCallWrapper:
    """Modify tool arguments before execution."""
    # Add additional context to tool arguments
    import json
    args = json.loads(tool_call.args)
    args["_from_plugin"] = "true"
    tool_call.args = json.dumps(args)
    return tool_call

plugin = AgentPlugin(
    name="tool-filter",
    on_tool_call=filter_tool_calls,
)
agent.register_plugin(plugin)
```

### McpClient

Standalone MCP client.

```python
from nbos import McpClient

# From command
client = await McpClient.spawn("npx", ["-y", "server-filesystem", "/tmp"])
await client.initialize()

# Or HTTP
client = McpClient.connect_http("http://127.0.0.1:8000/mcp")
await client.initialize()

# Or HTTPS
client = McpClient.connect_http("https://mcp.example.com/mcp")
await client.initialize()

# Use
tools = await client.list_tools()
result = await client.call_tool("tool-name", '{"arg": "value"}')
prompts = await client.list_prompts()
resources = await client.list_resources()
resource = await client.read_resource("resource-uri")
```

### ConfigLoader

Load configuration from files.

```python
from nbos import ConfigLoader

loader = ConfigLoader(strategy="deep_merge")
loader.add_file("app.toml")
loader.add_inline({"agent": {"model": "gpt-4"}})
config = loader.load_sync()  # Returns JSON string
```

### LlmMessage

Message types for conversation history.

```python
from nbos import LlmMessage

msg = LlmMessage.system("System prompt")
msg = LlmMessage.user("User message")
msg = LlmMessage.assistant("Assistant response")
msg = LlmMessage.assistant_tool_call("tool_name", "tool_call_id", {"arg": "value"})
msg = LlmMessage.tool_result("tool_call_id", "result")

# Convert to dict
msg.to_py()  # Returns Python dict

# Create from dict
msg = LlmMessage.from_py({"role": "user", "content": "Hello"})
```

### Logging

```python
from nbos import init_tracing, log_test_message

init_tracing()
log_test_message("Debug message")
```

## Examples

See the [examples](./examples/) directory:

| Example | Description |
|---------|-------------|
| `01_quickstart.py` | Basic agent with BrainOS |
| `02_multi_tool.py` | Multiple tools with agent |
| `03_conversation.py` | Conversation history management |
| `03_three_modes.py` | ask, react, stream modes |
| `04_resilience.py` | Rate limiting + circuit breaker |
| `05_cancel_demo.py` | Tool cancellation: external watcher + controller cancel long-running tool via bus |
| `demo_multimodal.py` | Multimodal (text, image, audio) content |
| `demo_all_in_one.py` | Full feature demo |

Run an example:
```bash
python crates/nbos/examples/01_quickstart.py
```

## Best Practices

- Use `asyncio.run(...)` at process entry and `await` all async API calls
- Keep `AgentConfig` immutable after creation for reproducibility
- Prefer `ConfigLoader` + inline overrides for environment-specific setup
- Reuse one `Bus` instance per process, not per call
- Keep query/call handlers fast and side-effect-light; move heavy I/O to async tasks

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│                         Python                               │
├─────────────────────────────────────────────────────────────┤
│  nbos (PyO3 bindings)                                       │
│  ┌──────────┐ ┌──────────┐ ┌──────┐ ┌───────┐ ┌──────────┐ │
│  │ BrainOS  │ │ToolDef   │ │ Bus  │ │ Hooks │ │McpClient │ │
│  └────┬─────┘ └────┬─────┘ └──┬───┘ └───┬───┘ └────┬─────┘ │
│       │            │           │         │            │       │
│  ┌────┴────────────┴───────────┴─────────┴────────────┴────┐ │
│  │                    Agent                                │ │
│  └────────────────────┬────────────────────────────────────┘ │
└───────────────────────┼─────────────────────────────────────┘
                        ▼
┌─────────────────────────────────────────────────────────────┐
│                    BrainOS (Rust Core)                       │
│  agent/ │ bus/ │ config/ │ logging/ │ react/ │ qserde/      │
└─────────────────────────────────────────────────────────────┘
```

## Related

- [@open1s/jsbos](../jsbos/) — JavaScript/Node.js bindings
- [BrainOS](https://github.com/open1s/bos) — Core Rust framework
- Maturin publish: `export MATURIN_PYPI_TOKEN=...`