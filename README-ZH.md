<p align="right">
  <a href="README.md">English</a> · <b>中文</b>
</p>

<p align="center">
  <img src="docs/assets/bos-logo.png" alt="BOS — Rust 原生 Agent Runtime 与分布式平台" width="400">
</p>

<h1 align="center">BOS — Brain Operating System</h1>

<p align="center">
  <strong>分布式、可组合的 Agent 与 Capability 平台</strong>
</p>

<p align="center">
  将 Agent、工具、运行时与资源组合成面向任务的工作空间。<br>
  连接独立的 BSH 节点，让 Agent 跨机器、跨信任边界协同工作。<br>
  <strong>只为真正的工作付费，不为重复付费。</strong>
</p>

<p align="center">
  <img src="docs/assets/diagrams/bsh-product-hero.svg" alt="BSH 概念主视觉：面向任务的工作空间组合受限能力，并与保持独立治理的远程节点协作。此图并非应用截图。" width="100%">
</p>

<p align="center">
  <a href="https://pypi.org/project/nbos"><img src="https://img.shields.io/pypi/v/nbos?label=Python%20SDK&logo=pypi&color=3776AB" alt="Python SDK"></a>
  <a href="https://www.npmjs.com/package/@open1s/jsbos"><img src="https://img.shields.io/npm/v/@open1s/jsbos?label=JavaScript%20SDK&logo=npm&color=CB3837" alt="JavaScript SDK"></a>
  <a href="https://github.com/open1s/bos/actions/workflows/rust.yml"><img src="https://github.com/open1s/bos/actions/workflows/rust.yml/badge.svg" alt="Rust CI"></a>
  <a href="https://github.com/open1s/bos/actions/workflows/binding-parity.yml"><img src="https://github.com/open1s/bos/actions/workflows/binding-parity.yml/badge.svg" alt="Binding parity"></a>
  <a href="https://img.shields.io/github/license/open1s/bos"><img src="https://img.shields.io/github/license/open1s/bos" alt="License"></a>
</p>

<p align="center">
  <a href="#bos-是什么">BOS 是什么</a> ·
  <a href="#bsh-平台定位">BSH 平台定位</a> ·
  <a href="#总体架构">总体架构</a> ·
  <a href="#只为真正的工作付费">只为工作付费</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#文档">文档</a>
</p>

---

> **4.1.57 版本 —— 决策智能现已支持 Python 与 JavaScript。** 有限候选决策（工具排序、模型路由、工具调用前安全判断）可通过 **设置 > 决策智能** 接入可插拔决策模型，并已通过 `nbos.DecisionRuntime` 与 `@open1s/jsbos` 的 `DecisionRuntime` 暴露。默认关闭；支持 shadow/flagged 模式、校准与阈值评估、脱敏决策日志和离线基准测试。详见[更新日志](CHANGELOG.md) 与[决策智能](docs/decision-intelligence.md)。

## BOS 是什么？

**BOS 是一个以 Rust 为核心，用于构建、组合和运行分布式 AI Agent 系统的平台基础。**

BSH 是 BOS 面向用户和 Agent 系统运营者的核心产品，也是**分布式、可组合的 Agent 与 Capability 平台**这一产品方向的承载者。它不只是一个桌面 Agent 工作空间；BSH 正在演进为 AI 原生的能力容器，将 Agent、工具、扩展、模型、上下文和资源组合成面向特定任务的工作空间。

单个 BSH 节点首先是一个 Capability Container：可以将 Agent、工具、扩展、模型、上下文和资源按需装配为面向特定任务的工作空间。多个独立 BSH 节点进一步组成 Federation，使 Agent 和 Capability 能够跨机器发现、委派和组合，同时保留各节点独立的 Runtime 与安全边界。

BOS 提供统一执行基础和多语言开发接口；BSH 则把这些能力组织成可组合、可运营、可分布式协作的 Agent 平台。

| 层次 | 职责 |
|---|---|
| **BOS Runtime** | Rust 原生 Agent 执行、工具分发、模型集成、消息通信与运行时治理 |
| **BSH Node** | 承载工作空间、Agent、扩展和本地资源的桌面与运行时宿主；完整可组合容器是 BSH 2.0 的目标 |
| **Composition Engine** | 目标子系统：独立于 Agent 推理，解析、校验并激活面向任务的 Capability 组合 |
| **Ferris Extension Framework** | 管理扩展包、加载、生命周期和多种执行 Provider |
| **Federation** | 目标子系统：连接自治节点，并提供经过明确授权的远程能力与 Agent 服务 |
| **Rust / NBOS / JSBOS** | 访问同一套 BOS 实现的 Rust、Python 和 JavaScript 接口 |

### 一句话理解平台

**One Runtime. Composable Workspaces. Collaborative Agents. Federated Capabilities. Independent Trust Boundaries.**

一个 Runtime、可组合的工作空间、协同工作的 Agent、联邦化的能力，以及相互独立的信任边界。

以及关于花费的一个承诺：**长对话不应该因为长而更贵。** BSH 发送的每一个请求只携带下一步真正需要的工作，而不是把对话读过的一切再重放一遍。

## BSH 平台定位

BSH 有两个相互补充的核心角色。

<p align="center"><img src="docs/assets/diagrams/bsh-platform-value.svg" alt="BOS 与 BSH 的价值：Rust 原生基础、可组合工作空间和自治节点联邦协作。" width="100%"></p>

BSH 正在将 BOS 的底层能力演进为可运营的工作环境：按任务装配能力，在受治理的 Workspace 中执行，通过扩展持续增强，并在需要协作时连接独立节点。

### 1. 可组合的 Capability Container

在 BSH 2.0 目标架构中，一个节点只装配当前用途真正需要的能力。每个 Workspace 都将获得经过裁剪的 Capability View，而不是把节点上安装的全部工具暴露给每一个 Agent。

一个 Composition 可以包含：

- **Agents** —— 面向任务的 Agent、专业角色和受委派的工作者。
- **Tools & Skills** —— 内置工具、自定义工具、Skills 和 MCP 集成。
- **Extensions** —— 由 Ferris 管理的宿主扩展与隔离扩展包。
- **Models & Policies** —— 模型 Provider、路由选择、权限和执行约束。
- **Context & Resources** —— 项目文件、记忆、服务以及显式授权的资源。
- **Workflows** —— 可复用的任务组合与协同 Agent 活动。

Composition 是平台的一等能力，不是 Agent Prompt 的附属行为。Composition Engine 独立于 ReAct/Agent 推理引擎。AI 可以提出装配方案，但最终由 Runtime 确定性地校验兼容性、依赖、权限和资源限制，再决定是否激活。

<p align="center"><img src="docs/assets/diagrams/bsh-composable-workspace-visual.svg" alt="BSH 将 Agent、模型、工具、扩展、上下文和资源组合为经过验证的任务专属工作空间。" width="100%"></p>

### 2. 分布式 Agent 与 Capability 平台

每个 BSH 安装都是一个自治节点。多个节点可以组成 Federation，在保留各自身份、Runtime、策略、密钥、文件和审计记录的前提下进行协作。

目标 Federation 能力包括：

- **节点与能力发现** —— 发现 Peer 以及它们主动发布的能力。
- **远程 Capability 调用** —— 通过本地、受策略约束的接口调用远程能力。
- **Agent 任务委派** —— 将边界明确的任务委派给其他节点上的 Agent，并接收结果。
- **多 Agent 协作** —— 当任务需要分布式专业能力或资源时，跨节点协调多个 Agent。
- **资源协作** —— 请求访问经过选择的服务或资源，而不是复制整个节点环境。
- **独立治理** —— 请求方和提供方双端授权；任何一端都可以拒绝或撤销访问。

Federation 不是把多个节点合并成一个超级进程。协调器可以辅助节点会合、发现或调度，但不取得 Peer 的执行控制权。远程 Capability 始终由远程节点提供，发现不代表信任。

<p align="center"><img src="docs/assets/diagrams/bsh-federation-value.svg" alt="Federation 通过有边界的请求和双端独立授权连接自治 BSH 节点。" width="100%"></p>

> **实现状态说明：** BOS 已具备 Rust Runtime、Agent/Tool 执行、消息通信基础、BSH 桌面宿主、Ferris 扩展框架和 MCP 集成。完整的 BSH Composition 与 Federation 模型是平台的目标架构，将分阶段实现。上面列出的目标 Federation 能力不代表所有功能已经正式可用。

## BSH 可以组合出什么？

BSH 面向的是**按任务装配的工作空间**，而不是一个默认拥有全部工具权限的万能 Agent。下面三个场景展示同一套 BOS 基础如何组合成不同用途的工作环境。它们是组合蓝图示例，不代表这些预置方案已经开箱交付。

### Research Workspace · 研究工作空间

<p align="center"><img src="docs/assets/diagrams/scenario-research-workspace.svg" alt="研究工作空间蓝图：组合研究 Agent、项目资料、文档工具、分析能力和证据驱动的输出。" width="100%"></p>

将研究目标、项目文档和选定的信息源集成，与研究 Agent 及分析工具组合起来。Workspace 可以围绕证据收集、信息提取、结果比较和结构化报告进行配置。信息源检索和专业分析能力由该 Workspace 配置的工具与扩展提供。

### Software Engineering Workspace · 软件工程工作空间

<p align="center"><img src="docs/assets/diagrams/scenario-software-engineering-workspace.svg" alt="软件工程工作空间蓝图：组合代码仓库上下文、工程 Agent、文件工具、终端、浏览器和扩展。" width="100%"></p>

为 Coding Agent 提供代码仓库上下文和聚焦的工具集合：文件发现与批量读取、结构化编辑、终端操作、浏览器访问以及相关扩展。BSH 桌面端已经提供编辑器、Diff、终端和浏览器等操作界面；专用工具和执行策略则约束 Agent 的实际操作。开发者仍需审查代码变更和测试结果。

### Distributed Multi-Agent Workspace · 分布式多 Agent 工作空间

<p align="center"><img src="docs/assets/diagrams/scenario-distributed-multi-agent.svg" alt="分布式多 Agent 目标场景：请求节点向自治的研究和工程 Provider 节点委派有边界的任务。" width="100%"></p>

协调 Workspace 可以将有明确边界的研究或工程任务委派给其他 BSH 节点上的专业 Agent，再汇总结果。每个节点保留自己的 Runtime、Secrets、Policy 和 Audit；远程任务必须经过调用方和提供方的双端授权。

> **路线图状态：** 分布式场景展示的是 BSH Federation 的目标架构。节点注册、发现、远程 Capability 调用和跨节点任务委派将分阶段实现；这不代表完整工作流当前已经可用。

## 总体架构

BOS 将共享执行基础、本地组合和跨节点协作分离。

<p align="center">
  <img src="docs/assets/diagrams/bsh-distributed-platform.svg" alt="BSH 分布式平台：自治节点承载可组合工作空间，并通过 Federation 协作且保留独立信任边界。" width="100%">
</p>

### 单节点架构

在一个 BSH 节点内部，各子系统有明确的职责边界：

<p align="center"><img src="docs/assets/diagrams/bsh-composable-node.svg" alt="单个 BSH 可组合节点的内部架构，从组合引擎、Workspace Runtime 到能力视图和 Provider。" width="100%"></p>

| 子系统 | 职责 |
|---|---|
| **Agent Runtime** | 运行 Agent 和推理循环，管理 Session，协调工具调用 |
| **Capability System** | 描述可用操作，并管理对 Capability Provider 的访问 |
| **Composition Engine** | 目标：解析面向任务的组合方案，生成 Workspace Capability View |
| **Workspace Runtime** | 目标：激活并治理 Composition，管理其上下文、资源与生命周期 |
| **Ferris** | 管理扩展包、Provider、生命周期和执行边界 |
| **Policy & Audit** | 执行现有授权与运行控制；统一的组合级策略和审计模型仍是目标 |
| **Bus & Adapters** | 为本地组件和外部系统提供消息通信与集成边界 |

### Agent Intelligence Runtime

BSH 将 **Skill Intelligence** 与 **Tool Intelligence** 作为 Agent Runtime 下两个平级、协同工作的智能子系统。它们解决不同问题，应通过统一的任务意图和治理机制协作，而不是合并成一个大目录：

- **Skill Intelligence —— 当前任务需要什么专业知识和操作方法？** 负责发现与排序 Skill、解析依赖、验证来源和信任、按需加载选中的指令、在 Task/Session 范围内激活，并将指令组合进有预算约束的模型上下文。
- **Tool Intelligence —— 哪些操作能力可以安全地推进任务？** 负责发现与排序 Tool/Capability、依据当前 Workspace Capability View 过滤候选项、规划能力使用、按需暴露 Schema、通过受授权的 Runtime 调用，并评估执行结果。
- **统一任务意图 —— 为什么执行，以及有哪些约束？** 任务意图、对话上下文、Workspace、约束条件和上下文预算共同指导两个子系统。两个子系统都必须能够判断当前任务不需要 Skill 或 Tool。
- **统一 Capability 与 Security Runtime —— 哪些操作真正被允许？** Composition、Authorization、Provider Resolution、Lifecycle、Cancellation 和 Audit 仍由权威 Runtime 负责。发现结果的相关性和 Skill 激活都不能授予执行权限。
- **Execution Layer —— 操作在哪里执行？** 本地工具、MCP Adapter、Ferris Provider、WASM Component 和远程 BSH 节点都必须处于明确的 Provider 与信任边界之后。

<p align="center"><img src="docs/assets/diagrams/bsh-agent-intelligence-runtime.svg" alt="BSH Agent Intelligence Runtime：统一任务意图协调 Skill Intelligence 和 Tool Intelligence 两个平级子系统，经统一 Capability 与 Security Runtime 后进入执行层。" width="100%"></p>

目标生命周期为：**Task Intent → Discover → Plan → Validate → Load / Expose → Activate / Invoke → Observe → Evaluate → Cleanup**。Skill 指令和 Tool Schema 应渐进式、按需加载；不应在每次模型请求中注入完整 Skill 与 Tool 目录。并发任务和委派 Agent 之间必须隔离任务级状态、上下文预算和来源信息。

**实现状态：** BOS 已有 `find_skill` / `load_skill` 和 `find_tool` 发现原语、Deferred Tool Schema 暴露机制，以及重要的 Capability Runtime 基础。上图描述的是目标集成架构；端到端编排、以 Workspace 为权威的工具发现、累计 Schema 上下文预算，以及统一效果评估仍在持续演进。需求跟踪见 [Skill Intelligence Issues #273–#283](https://github.com/open1s/bos/issues?q=is%3Aissue+is%3Aopen+Skill+Intelligence) 和 [Tool Intelligence Issues #284–#287](https://github.com/open1s/bos/issues?q=is%3Aissue+is%3Aopen+Tool+Intelligence)。

### Federation 架构

Federation 连接节点，但不合并节点。

| 平面 | 职责 |
|---|---|
| **Identity & Trust** | 节点身份、注册、信任建立、撤销和 Peer 认证 |
| **Discovery & Control** | Peer 发现、Capability 公告、策略元数据和协调 |
| **Delegation & Collaboration** | 有边界的任务委派、远程 Agent 交互、租约和任务状态 |
| **Data & Execution** | 经授权的远程调用，以及最小化的任务输入和结果交换 |

Federation Protocol 与底层传输解耦。Zenoh 等传输可以作为实现基础，但仅仅建立传输连接并不代表身份可信、访问已授权或双方已建立信任。

### BSH 扩展框架与 Agent 模型

<p align="center">
  <img src="docs/assets/diagrams/bsh-extension-agent-model.svg" alt="BSH 扩展框架与 Agent 执行模型：宿主服务、扩展运行时、Agent Engine、上下文、工具、运行环境和治理能力。" width="100%">
</p>

扩展框架是集成在 BSH 中的子系统，通过明确契约向宿主提供能力，而不是另建一套 Agent Runtime。MCP 是集成协议和 Adapter，不是平台的标准 Capability 模型。

## 为什么选择 BOS？

- **账单跟着工作量走，而不是跟着对话长度走。** 重复的工具结果、久未使用的已发现 Schema、闲置的 Skill 正文和重复的宿主上下文块会在每一步从请求中移除，而对话历史本身从不被改写。
- **自治，但不失控。** Capability 授权、Sandbox、资源限制和审计属于 Runtime 的职责；可选的采样策略轮经过校验、留下记录，且默认关闭。
- **为组合而设计。** 把 Agent、工具、扩展、模型、上下文和资源装配成面向任务的工作空间，而不是给每个 Agent 打开全部工具。
- **今天一个节点，明天一支队伍。** 现在一个节点就能运行一个工作空间；独立节点日后可以组成 Federation，而无需合并各自的 Runtime 与安全边界。
- **面向 Agent 的 Runtime。** ReAct 执行协调模型响应、工具调用、结果观察和生命周期 Hooks。
- **面向 LLM 的工具设计。** 通过工具契约、Schema 和有界输出，帮助模型更准确地选择和使用能力。
- **可扩展执行。** Ferris 支持 Declarative、Process、WASM Component、Extism、MCP 和 Built-in 等 Provider。
- **自带消息基础。** Bus 为系统组件提供 Pub/Sub、Query/Response 和 RPC 模式。
- **一套栈，三种生态。** Rust、Python 和 JavaScript 接口使用同一套底层实现，原型不必为了上线而重写。
- **Rust 原生执行。** 原生应用和语言绑定共享同一套底层实现。

## 只为真正的工作付费

长对话过去会把同样的内容反复发送：`find_tool` 曾经暴露过的每一个 Schema、每一次重复的工具结果、每一段加载过的 Skill 正文，都会在之后的每一步里重新发送，而每一步都要为携带的内容付费。对话越长，你为「模型早已读过的东西」付的钱就越多。

BSH 会在每一步对**即将发送的请求**做压缩，而不是等到最后才做一次。只重复已有内容的 token 不再计费，下一步真正需要的工作仍然保留，你看到的转写不会被改写。

| 机制 | 从请求中移除的内容，也就是不再计费的部分 |
|---|---|
| **重复的工具结果** | 最新一份字节完全相同的结果原样保留，较早的每一份变成一行，指明是哪个工具、由哪一轮持有。每步都执行——重复内容无论请求长短都会在每一步计费。被折叠的只是工具结果，绝不是消息，因此每个 `tool_call_id` 仍然成对且有序。 |
| **对话已经离开的 Schema** | 超过 mid-turn 上限时，`find_tool` 交付过、但对话已连续 8 轮未使用的名字会被暂时剔除。它仍处于注册状态、仍可按名调用，一旦被调用立即回到请求中——这份节省绝不以牺牲模型的能力为代价。能装下的请求保留全部定义。 |
| **被发现但从未被调用的 Schema** | 它没有可计数的闲置轮次，因此也按时间老化：300 秒后离开在线上下文，把字节还给本步预算。宿主准入的工具数组不会进入该记录，所以 `read_file`、`bash` 等核心工具面永不老化。 |
| **闲置的 Skill 正文** | 当请求超过 mid-turn 上限时，连续 8 个用户轮次未被使用的 Skill 保留其框架与位置，内部变为指向该 Skill 以及可恢复它的 `load_skill` 调用的引用。 |
| **宿主上下文块** | 运行时快照、时间上下文和指令块每个槽位只注入一次，而不是每轮一份；长会话因此各只有一份，而不是每轮各一份。 |

重复正是长会话成本的来源，所以节省也长在这里：第二次出现的工具结果只占一行，没人调用的 Schema 不再随行，宿主上下文块不再按轮翻倍。

每一趟处理都是确定且幂等的，替换的是重复的正文而不是消息：没有任何消息被移动，没有调用失去它的结果，完整正文仍保留在读者看到的转写里，同一段对话永远产生同一个请求——省下的每一份都可以复现、可以复核。

### 把模型预算花在刀刃上

采样参数决定这一步向模型买多少推理。**生成策略**（[#466](https://github.com/open1s/bos/issues/466)）是一个可选的轮次，可以为一次发送塑造这些参数，让简单的步骤不必按难题的强度付费。它默认关闭，在 `<root>/.bsh/settings/settings.toml` 中按工作空间配置一个键：

```toml
[agent]
generation_policy = "off"   # off | observe | adaptive
```

- `off` —— 默认值：线上请求与未启用该功能的构建逐字节一致，账单也一样。
- `observe` —— 记录策略本会做出的决策，发送内容不做任何改变。
- `adaptive` —— 采样建议值（`temperature`、`reasoning_effort`），经有界的协调器与校验器处理，只写回通过校验的值。策略 panic、超出 5 毫秒预算，或建议了被锁定的值、模型未声明的推理强度、越界值，都不会改变任何东西；读者自己配置的值永远不会被覆盖。

策略轮运行时，会以 `request_id` 关联一条决策记录，其中不含提示词正文，也不含任何凭据。**设置 → Agent loop → Generation policy round** 与 `/set generation-policy <mode>` 会写入该键；无法识别为任何模式的值会被拒绝并保持关闭，因为笔误绝不应该开启一个会改写请求、进而改写花费的模式。

细节见[生成策略 ADR](docs/rfc/generation-policy.md)、[工具 Schema 生命周期](docs/tool-schema-lifecycle.md)与[上下文组装引擎](docs/context-assembly-engine.md)。

## BOS 开发者基础

BOS 将核心实现集中在 Rust 中，并通过 Rust、Python 和 JavaScript 接口向不同技术栈开放。BSH 则是构建在同一基础之上的操作与管理工作空间。

<p align="center"><img src="docs/assets/diagrams/bos-developer-foundation.svg" alt="BOS 共享 Rust 原生基础，为 Rust、Python、JavaScript 集成和 BSH 应用提供能力。" width="100%"></p>

## 快速开始

根据应用场景选择开发接口。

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

指南：[Python 使用指南](docs/python-user-guide.md)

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

指南：[JavaScript 使用指南](docs/javascript-user-guide.md)

### Rust

从 workspace 中引入所需 Crate，直接使用 Rust Runtime：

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

指南：[Rust 使用指南](docs/rust-user-guide.md)

### 运行 BSH

```bash
git clone https://github.com/open1s/bos
cd bos
cargo build --release -p bsh
./target/release/bsh
```

BSH 需要 Rust 1.97+ 和 Zig 0.16（用于构建 Ghostty 终端集成）。
macOS 也可以使用 `./crates/bsh/make-dev-app.sh` 打包开发版本。
Linux 构建依赖见 [Rust workflow](.github/workflows/rust.yml)。

### 在编辑器中运行 BSH（ACP）

`bsh acp` 通过 stdin/stdout 讲 [Agent Client Protocol](https://agentclientprotocol.com)，因此任何宿主 ACP Agent 的编辑器都能驱动 BSH。它不需要端口、不需要 Token、也不需要发现文件——由编辑器把它作为子进程启动。Zed 的 `settings.json`：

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

在编辑器里打开的对话，就是窗口和 `bsh tui` 列出的同一个 Session：它由第一条提示词命名，审批以权限请求的形式到达编辑器，模型通过会话的模型选项选择，Host 自动上下文（运行时快照、`AGENTS.md`、计划、记忆召回）在每一轮编辑器对话中同样注入。在编辑器里删除该对话会发送 `session/delete`，这里也随之删除。

反方向是 `bsh acp connect --program <path>`：BSH 启动一个外部 ACP Agent——启动前要求整条命令按摘要（digest）批准——并通过它驱动一轮对话。

支持的方法、拒绝码以及有意不提供的部分见 [BSH 作为 ACP Agent](docs/acp.md)；设计与范围见 [ACP on the shared runtime](docs/rfc/acp-shared-runtime.md)。

### 安装 BSH

预编译安装包发布在 [Releases](https://github.com/open1s/bos/releases)。
各版本支持的平台和安装格式以 Release 说明为准，每个版本均附带
`SHA256SUMS` 校验文件。

Linux 每个架构只发布一个 AppImage：

```bash
chmod +x bsh-<version>-linux-x86_64.AppImage
./bsh-<version>-linux-x86_64.AppImage
```

镜像里带的是 bsh 以及发行版不保证提供的库；运行需要 glibc 2.35 以上和
WebKitGTK 4.1，缺失时会直接给出要装的包名。宿主机没有 FUSE 2 时用
`--appimage-extract-and-run` 运行；`--integrate` 安装菜单项，`--uninstall` 卸载。

Windows 提供当前用户 MSI 安装包和免安装便携包：

```powershell
# 便携版：解压即用，不安装、不需要管理员权限
Expand-Archive bsh-<version>-windows-x64-portable.zip -DestinationPath bsh
.\bsh\bsh.exe

# 或只为当前用户安装
msiexec /i bsh-<version>-windows-x64.msi
```

便携包里除了 Windows 自带的 DLL，还打进了 `bsh.exe` 实际依赖的全部 DLL，
所以在一台什么都没装的机器上也能直接运行——打包脚本用 `dumpbin` 读取真实
导入表，而不是靠固定清单猜。新版可以直接解压覆盖旧目录：配置和会话保存在
用户目录（`%USERPROFILE%\.bos`），不在程序目录里。

Tag 驱动的构建、签名和公证流程见
[docs/bsh-release.md](docs/bsh-release.md)。

## BSH 桌面环境

BSH 提供基于 GPUI 的原生环境，用于开发、使用和运营 Agent。它也是本地工作空间以及未来分布式工作空间的操作界面。

- **Workspace 与 Session** —— 组织项目和持久化对话。
- **Agent 交互** —— 流式响应、任务计划、消息队列和可见的子 Agent 活动。
- **执行安全** —— 每次运行都有模型轮次、工具调用、实际耗时与恢复次数的有限预算；常见循环类型（重复调用、重复对话、来回摆动、停滞，以及反复重复自身而不作答的回复）由确定性检测识别，并按「提示 → 阻止 → 终止」有限恢复，同时说明终止原因。
- **集成终端** —— Ghostty 终端界面，并在命令执行前进行策略检查。
- **浏览器面板** —— 在 Agent 工作空间中使用嵌入式 WebView。
- **代码编辑器** —— 文件树、标签页、Diff 和 tree-sitter 语言语法。
- **设置与凭据** —— Provider 配置和加密 Vault。
- **主题与字体** —— BSH 浅色/深色主题、四个内置 VS Code 配色，以及任意扩展提供的主题，作用于整个窗口；可配置界面字体与代码字体，内容字号同步作用于包括审计、审查与运行轨迹在内的所有视图。
- **双语界面** —— 中文与英文。
- **扩展能力** —— 增加工具、命令、面板、提示词、上下文、技能、主题、语言服务、Agent 角色、工作流、存储和 Hooks。
- **审查与审计** —— 文件变更集、结构化 Diff、发现项与决策，并与工具调用审计时间线互通。
- **编辑器协议** —— `bsh acp` 把同一个 Host 提供给任意 ACP 客户端，每个对话共享一份历史与一条审批记录；`bsh acp connect` 驱动外部 Agent。
- **运行轨迹** —— 每轮运行的导航、步骤时间线与进度，以及每个步骤的详情检查器。

### BSH 界面预览

> **以下均为界面占位图，并非真实应用截图。** 在将其作为产品界面证据使用前，请替换为实际运行的 BSH 截图。

| 主工作空间 | Agent 会话 |
|---|---|
| ![BSH 工作空间占位图](docs/assets/bsh-showcase/workspace.png) | ![BSH Agent 会话占位图](docs/assets/bsh-showcase/agent-session.png) |

| 扩展管理器 | 模型与设置 |
|---|---|
| ![BSH 扩展管理器占位图](docs/assets/bsh-showcase/extensions.png) | ![BSH 设置占位图](docs/assets/bsh-showcase/settings.png) |

替换要求：[BSH 截图替换指南](docs/assets/bsh-showcase/README.md)。

### 内置主题

四个 VS Code 配色内置在 BSH 中，与扩展提供的主题并列显示在 **设置 → 外观** 中，无需安装扩展包即可切换。每张卡片以提供该配色的市场扩展命名，选择结果保存在 `~/.bos/bsh/settings.toml` 的 `extension_theme`：

| 主题 | 扩展主题 ID |
|---|---|
| Moonlight II | `ext.atomiks.moonlight.moonlight-ii` |
| Tomorrow Night Blue | `ext.vscode.theme-tomorrow-night-blue.tomorrow-night-blue` |
| Dark (Visual Studio) | `ext.vscode.theme-defaults.visual-studio-dark` |
| Light (Visual Studio) | `ext.vscode.theme-defaults.visual-studio-light` |

主题根据自己的页面颜色决定浅色或深色模式，并且同时作用于 kit 组件与视图：Diff、输入框、弹层和代码块都使用所选配色，不会出现主题已换色而某个界面仍保留 kit 自身配色的情况。强调色控件按对比度选择文字颜色，浅色主题不会再在白底上出现白色文字。选择 kit 卡片会清除扩展主题，回到当前模式下的 BSH 主题。

## Ferris 扩展框架

[Ferris](crates/ferris-core/) 是 BSH 使用的扩展框架。它将扩展包和生命周期管理与宿主 Agent 推理引擎分离。BSH 通过明确的契约和权限检查，将扩展提供的功能适配为宿主 Capability。

| Provider | 适用场景 |
|---|---|
| **Declarative** | JSON 定义的工具、面板、提示词和主题 |
| **Process** | 通过 JSON-RPC 通信的现有程序和服务 |
| **WASM Component** | 使用 WebAssembly Component Model 与 WIT 的可移植组件 |
| **Extism** | 接入现有 Extism 插件 |
| **MCP** | 通过 Adapter 复用 MCP Server |
| **VS Code** | 在基于 Bun 的扩展宿主上运行 VS Code 扩展 |
| **Built-in** | 集成到宿主的第一方 Rust 能力 |

创建并验证扩展：

```bash
bsh ext new com.acme.hello --dir hello
bsh ext validate hello
bsh ext mock hello echo '{"text":"hi"}'
bsh ext install hello
bsh ext list
bsh ext doctor
```

从以下资料开始：
- [BSH 扩展平台](docs/bsh-extension.md)
- [WIT 接口](crates/bsh/wit/extension.wit)
- [扩展示例](examples/extensions/)

**安全说明：**扩展能力授权与操作系统级隔离是不同的控制层。实际执行能力因操作系统和扩展运行时而异。当前契约与限制请参阅 [BSH 扩展平台](docs/bsh-extension.md) 和 [安全策略](SECURITY.md)。

### VS Code 扩展支持

BSH 通过 Ferris 框架运行 VS Code 扩展。扩展宿主在 Bun 上启动，通过 Unix Socket
回连，并使用上游 `PersistentProtocol` 握手和 RPC 消息通信。VS Code 扩展可从
VS Code 市场或本地 VSIX 文件安装，其贡献与原生 Ferris 扩展并列出现在 BSH 中。

| 能力 | 说明 |
|---|---|
| **市场** | 扩展管理器的 Market 标签页搜索 VS Code 市场并安装 VSIX 包，与原生 Ferris 扩展并列 |
| **命令** | 扩展贡献的命令出现在 BSH 命令面板中，通过 `ExtHostCommands.$executeContributedCommand` 调用；它们只是界面操作，不作为工具提供给 Agent |
| **面板与视图** | 扩展贡献的视图和面板渲染在 BSH 侧边栏和编辑区中 |
| **Webview** | 扩展 Webview 通过本地 HTTP 服务渲染，支持 `acquireVsCodeApi()`、`postMessage` 中继和 SSE 流 |
| **工作区** | `vscode.workspace` API 映射到 BSH 工作区：文件系统、配置、任务、终端和调试 |
| **Secrets** | `vscode.secrets` 将扩展密钥存储在 BSH 加密 Vault 中 |
| **When 子句** | `when` 子句表达式根据 BSH 上下文键求值，控制可见性和启用状态 |
| **主题** | 扩展主题作用于整个窗口，另有四个市场配色内置提供（见[内置主题](#内置主题)） |

贡献发布根是原子且按代际隔离的：Ferris 扩展的命令、面板、工具和其他贡献作为
一个不可变修订版发布，Agent Runtime 和 BSH 宿主同时消费，因此半激活的扩展不会
让 UI 处于不一致状态。

设计文档：
[VS Code 扩展兼容架构](docs/rfc/vscode-extension-compatibility.md) ·
[RSCode 验证](docs/rfc/vscode-host-rscode-validation.md) ·
[Workbench 桥接](docs/rfc/vscode-workbench-bridge.md) ·
[包安全](docs/rfc/vscode-package-security.md)

## 模型配置

BOS 支持 OpenAI 兼容接口、Anthropic、NVIDIA NIM、Google AI 和 OpenRouter。
在 `~/.bos/conf/config.toml` 中配置默认模型：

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

如果调用参数和配置文件都没有提供 key，绑定接口会读取
`OPENAI_API_KEY`。BSH 可在 **设置 → 模型** 中管理 Provider，
敏感凭据存储在加密 Vault 中。

## 文档

| 资料 | 内容 |
|---|---|
| [BOS / BSH 实战手册](docs/BOS-BSH-Textbook.md) | Runtime、桌面宿主与扩展框架的深入指南 |
| [总体架构](ARCHITECTURE.md) | 当前组件职责与架构说明 |
| [BSH 2.0 Workspace 验收规范](docs/bsh-2.0-e2e-acceptance.md) | 基于现有代码的差距分析、端到端演示场景与安全验收标准 |
| [决策智能](docs/decision-intelligence.md) · [RFC](docs/rfc/decision-intelligence.md) | 可选有限决策运行时、Provider 适配器与“设置 > 决策智能”配置 |
| [Rust 使用指南](docs/rust-user-guide.md) | 在 Rust 中嵌入和使用 BOS |
| [Python 使用指南](docs/python-user-guide.md) | 在 Python 中使用 BOS |
| [JavaScript 使用指南](docs/javascript-user-guide.md) | 在 Node.js / JavaScript 中使用 BOS |
| [BSH 扩展平台](docs/bsh-extension.md) | Manifest、Provider、生命周期、Capability、CLI 与安全 |
| [VS Code 扩展支持](docs/rfc/vscode-extension-compatibility.md) | 在 Ferris 扩展宿主上运行 VS Code 扩展 |
| [ACP 集成](docs/acp.md) · [RFC](docs/rfc/acp-shared-runtime.md) | 在编辑器内把 BSH 作为 Agent 运行，以及把 BSH 作为外部 Agent 的客户端 |
| [BSH 内置工具 2.0](docs/bsh-built-in-tools-2.0.md) | 面向 LLM 的工具契约、批量文件操作、输出预算与基准测试计划 |
| [生成策略 ADR](docs/rfc/generation-policy.md) | 可选策略轮如何影响采样参数：校验、审计字段与当前限制 |
| [工具 Schema 生命周期](docs/tool-schema-lifecycle.md) · [上下文组装](docs/context-assembly-engine.md) | 请求如何逐步精简，以及上下文 Provider、来源与预算的目标架构 |
| [贡献者上手指南](ONBOARDING.md) | 配置开发环境 |
| [设置](docs/bsh-settings-spec.md) · [终端策略](docs/bsh-terminal-policy.md) · [Hooks](docs/bsh-hook-system.md) | 子系统规范 |
| [BSH 发布流程](docs/bsh-release.md) | 安装包、签名与发布工作流 |
| [REX 指南](docs/rex-user-guide.md) · [诊断](docs/diagnostics.md) | 资源工具与故障排查 |
| [Wiki](https://github.com/open1s/bos/wiki) · [更新日志](CHANGELOG.md) | 使用指南与版本记录 |

## 构建、测试与贡献

```bash
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps
```

Python 和 JavaScript 绑定测试：

```bash
cd crates/nbos  && maturin develop && pytest -m "not llm"
cd crates/jsbos && npm install && npx ava
```

- [贡献指南](CONTRIBUTING.md)
- [安全策略](SECURITY.md)
- [GitHub Issues](https://github.com/open1s/bos/issues)
- [Good first issues](https://github.com/open1s/bos/labels/good%20first%20issue)

如果 BOS 对你有帮助，欢迎给仓库点一个 Star，也欢迎分享你的项目和使用案例。真实反馈能帮助更多开发者发现 BOS，也能帮助平台确定后续方向。

## License

MIT OR Apache-2.0 · [Releases](https://github.com/open1s/bos/releases)
