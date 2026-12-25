# EliteForge Agent Framework

EliteForge Agent Framework 是一个可扩展的 Rust Agent 框架。Framework 负责装配、执行和生命周期管理。能力包提供模型、工具、存储和可观测能力；上层应用提供 Harness，并负责认证、权限和业务流程。

自动路由提供对话自动路由、向量自动路由、多模态向量自动路由、重排自动路由四类接口。宿主提供候选并安装路由实现；Framework 原样传递候选，不解释供应商标签或执行供应商筛选规则。供应商规则由对应能力包处理，宿主也可以自行实现路由。Framework 校验选中模型属于候选范围，并在调用时校验模型能力。

能力包可携带 Skills、MCP、新插件、已有插件的扩展、工具等：

```rust
use eliteforge_agent_framework::{Framework, AgentSelection};
use eliteforge_agent_capability_official_local_first::LocalFirstCapabilityPack;

// 由宿主预先创建权限受控的 agent-artifacts 目录。
let framework = Framework::builder()
    .capability_pack(LocalFirstCapabilityPack::new("agent.sqlite", "agent-artifacts"))
    .build().await?;
let agent = framework.agent(AgentSelection::default()).build().await?;
```

官方能力包统一命名为 `eliteforge-agent-capability-official-<能力名>`。通用入口是 Local First，文件读写和命令执行需要显式配置。宿主可单独使用 `tools` 和 `external` 模块，详见[装配与引擎选择](crates/README.md#官方能力如何启用)。

插件全部属于 Framework。存储在同一 Framework 内唯一、自动共享；工具和 Skills 默认不授权，由 Agent 显式选择。关闭 Agent 只停止自己的执行，关闭 Framework 才释放插件。

运行后可以额外安装能力包。安装包声明 `backend` 且包含扩展实现、插件或页面时，会启动独立进程，通过 RPC 与 Framework 交互。

```mermaid
flowchart LR
    Application[应用] --> Framework[Framework 加载能力包和插件]
    Framework --> Registry[共享抽象服务与可选能力]
    Registry --> Agent[Agent 选择 Loop、工具和策略]
    Agent --> Loop[ReAct / Goal / host selected loop]
    Loop --> Model[模型]
    Loop --> Context[上下文]
    Loop --> Tool[工具与 MCP]
    Loop --> Store[Core 存储抽象]
    Registry --> Store
    Framework --> OTel[OpenTelemetry]
```

## 快速上手

### 1. 准备环境

需要 Rust/Cargo、Rust 工具链和 C 编译工具。先执行环境检查，再拉取锁定依赖：

```sh
make doctor
make install
```

### 2. 连接真实模型

Framework 本身不安装插件或默认 loop。使用官方能力包时，它会显式装配 Genai、ReAct 和本地存储等默认实现。配置模型名和凭据后，可从 capability 包的示例发起真实模型调用：

```sh
export MODEL="your-model"
export OPENAI_API_KEY="your-api-key"
# 离线示例使用本地演示模型或外部适配器
cargo run -p eliteforge-agent-capability-official-local-first --example local-first
cargo run -p eliteforge-agent-capability-official-local-first --features external --example external-agent
# 连接真实模型
cargo run -p eliteforge-agent-capability-official-local-first --example model-minimal
```

代理服务可额外设置 `MODEL_ENDPOINT` 和 `MODEL_API_KEY`。

## 支持的特性

| 分类 | 能力 | 支持情况 | 说明 |
| --- | --- | --- | --- |
| 运行 | 与 AI 连续对话并使用工具 | ✅ 已支持 | AI 可以边思考边回复，并在需要时调用工具完成用户交代的工作。 |
| 运行 | 按步骤执行工作流 | ✅ 已支持 | 可把复杂工作拆成多个步骤，按顺序或按条件执行，也支持并行处理和中断后继续。 |
| 模型 | 连接不同 AI 服务 | ✅ 已支持 | 可接入多家模型服务，并根据应用需要选择合适的模型。 |
| 内容 | 理解多种内容并按格式回答 | ✅ 已支持 | 支持文字、图片等输入，也可以按约定格式返回结果。 |
| 工具 | 调用工具完成工作 | ✅ 已支持 | 可校验工具参数、处理执行结果，并在合适时同时调用多个工具。 |
| 工具 | 在指定目录中查找和修改文件 | ✅ 已支持 | 可按应用授权范围读取、搜索和修改文件，避免访问范围之外的内容。 |
| 工具 | 在本机执行命令 | ✅ 已支持 | 可按应用配置执行本地命令，并查询仍在运行的命令及其结果。 |
| 上下文 | 在长对话中保留重点 | ✅ 已支持 | 会根据模型可处理的长度整理对话，必要时提炼历史内容，帮助 AI 延续当前工作。 |
| 记忆 | 保存并找回长期信息 | ✅ 已支持 | 应用可启用长期记忆并明确保存、检索条目；框架不会自动从对话提取记忆。 |
| 连续性 | 保存进度并在中断后继续 | ✅ 已支持 | 可记录对话和执行进度，在程序重启或任务中断后恢复工作。 |
| 人机协作 | 向用户提问并等待确认 | ✅ 已支持 | AI 可以暂停任务等待用户回答或批准，收到答复后继续执行。 |
| 运行控制 | 随时补充要求或停止任务 | ✅ 已支持 | 用户可以在执行过程中追加说明或取消任务；拆分出的子任务会遵守相应限制。 |
| 集成 | 连接外部工具和资源服务 | ✅ 已支持 | 可连接兼容的外部服务，发现并使用其提供的工具和资源。 |
| 集成 | 向聊天界面实时报告进展 | ✅ 已支持 | 可把回复、工具使用、任务状态和等待用户操作等进展发送给兼容的聊天界面。 |
| 扩展 | 按需组合和管理能力 | ✅ 已支持 | 可安装能力包来增加功能，并在应用启动时检查配置、处理依赖和恢复失败状态。 |
| 扩展 | 定制执行过程 | ✅ 已支持 | 应用可以在任务、模型调用和工具执行等环节加入自己的规则或处理逻辑。 |
| 扩展 | 提供可复用的技能指引 | ✅ 已支持 | 技能包可以为 AI 提供可复用的操作说明，并按需读取相关资料。 |
| 扩展 | 导入和管理能力包 | ✅ 已支持 | 支持从本地文件或网络地址导入能力包、管理版本和依赖，并在需要时回退；暂不提供在线商店。 |
| 多 Agent | 把工作交给其他 AI 助手 | ✅ 已支持 | 主助手可以分派子任务，并为其设置可用时间和工作额度。 |
| 多 Agent | 创建独立协作会话 | ✅ 已支持 | 可以创建独立会话、发送消息、等待回复并查看进度；跨进程长期保存由应用提供。 |
| 可观测 | 查看运行过程和问题 | ✅ 已支持 | 可记录任务、模型和工具的运行情况，供应用接入监控和问题排查服务。 |
| 工具 | 搜索和读取网页 | ✅ 已支持 | 接入搜索服务后，AI 可以查找网页内容并附上信息来源。 |
| 工具 | 读取图片和 PDF 文件 | ✅ 已支持 | 接入后可以读取本地图片和 PDF，并在需要时发现可用工具。 |
| 工具 | 编辑器操作 | 🧩 可扩展 | 应用可以接入编辑器能力，让 AI 协助查看和修改代码。 |
| 工具 | 操作浏览器 | 🧩 可扩展 | 应用可以接入浏览器操作能力，完成网页上的交互任务。 |
| 安全 | 管理工具使用权限 | 🧩 可扩展 | 应用可以决定哪些工具可用、何时需要用户确认，以及不同用户能执行哪些操作。 |
| 规划 | 先制定计划再执行 | 🧩 可扩展 | 应用可以提供只读规划模式，让 AI 先整理步骤，再由用户决定是否执行。 |
| 任务 | 记录待办和长期任务进度 | 🧩 可扩展 | 可组合工作流、状态保存和恢复能力；待办清单等面向用户的功能由应用定义。 |
| 多 Agent | 多个 AI 助手协同工作 | 🧩 可扩展 | 可组合多个助手和工作步骤实现协作；具体的分工和决策方式由应用设计。 |
| 安全 | 隔离高风险操作 | 🏠 上层应用负责 | 应用可以为命令和工具配置隔离环境，降低操作对其他文件和服务的影响。 |
| 多 Agent | 后台任务、队列与独立工作目录 | 🏠 上层应用负责 | 应用可以管理后台任务和排队执行，并为不同任务准备独立的工作目录。 |
| 产品接口 | 终端、命令行与 HTTP 服务 | 🏠 上层应用负责 | 框架负责提供 AI 执行能力；终端界面、命令行和 HTTP 服务由应用提供。 |
| 产品接口 | 查看文件改动并撤销 | 🏠 上层应用负责 | 应用可以接入版本管理功能，让用户查看文件变化并恢复到之前的状态。 |
| 配置 | 管理项目和个人设置 | 🏠 上层应用负责 | 应用负责读取、合并和保护项目设置及个人设置，并将生效配置交给框架。 |

## Crates 组织

```text
crates/
├── framework/     公共契约、Agent 执行、插件内核、能力声明和外部包运行时
├── support/       跨插件复用的技术实现
├── plugin/        具体实现与配套实现库
│   ├── tool/      本地文件与命令、问答、Agent 协作、MCP、工具发现、Web、媒体
│   ├── model/     模型连接
│   ├── agent/     外部 Agent 适配
│   ├── connector/ 第三方平台连接器（GitHub / GitLab / Gitee）
│   ├── observe/   遥测
│   ├── protocol/  AG-UI / A2UI
│   ├── skill/     Skills
│   ├── loop/      ReAct、Goal 等可选执行策略
│   ├── memory/    记忆能力
│   └── storage/   SQLite 与文件系统组成的本地存储
├── capability/    随仓库提供的 Rust 能力包装配入口
├── remote/        远程服务协议、RPC 与服务端实现
└── tools/         开发期命令行工具
```

完整 Crate 清单、官方能力配置示例和进程边界见 [crates/README.md](crates/README.md)。
`capability/` 是源码组织目录；外部安装包存放在包管理器根目录下的 `packs/<id>/versions/<version>`。

| Crate | 作用 |
| --- | --- |
| `eliteforge-agent-framework` | Agent 生命周期、运行 admission、模型和工具执行；不依赖具体插件 |
| `eliteforge-agent-core` | 公共类型、能力接口、CapabilityPack API 和 Plugin 契约 |
| `eliteforge-agent-capability-official-local-first` | 默认 ReAct 装配、独立工具组合与可选外部 Agent 引擎 |
| `eliteforge-agent-capability-official-development` | Framework 和 Agent UI 开发技能 |
| `eliteforge-agent-capability-official-remote-access` | 远程访问能力 |
| `eliteforge-agent-capability-official-auto-routing` | 提供供应商无关的按候选顺序、稳定分配和对话故障切换路由实现 |
| `eliteforge-agent-capability-official-personai` | 接入 PersonAI 模型、图片生成／AIGC 工具及宿主 SDK 服务 |
| `eliteforge-agent-official-plugin-tools-local` | 进程内文件、命令和 PTY 实现；命令超过 10 秒返回 ID，提供读取与停止工具 |
| `eliteforge-agent-official-plugin-agent-external` | Codex/OpenCode CLI 与 JSON 服务桥的执行、事件转换和原生会话引用 |
| `eliteforge-agent-official-plugin-react` | 官方 ReAct loop 策略 |
| `eliteforge-agent-official-plugin-goal` | 可选 Goal 策略和 Agent 扩展 API |
| `eliteforge-agent-continuation` | 插件可复用的通用 continuation journal 驱动 |
| `eliteforge-agent-official-plugin-skills` | Agent Skills 标准文件系统发现、渐进式加载和可替换 Provider |
| `eliteforge-agent-official-plugin-tools-agents` | 子 Agent 委派与独立 Thread 协作工具 |
| `eliteforge-agent-plugin-core` | 服务注册、依赖排序和资源关闭 |
| `eliteforge-agent-capability-macros` | 编译时生成能力与扩展点注册代码，嵌入 Skills 资源 |
| `eliteforge-agent-capability-runtime` | 安装包管理、独立后端进程、RPC、页面会话和后端 SDK |
| `eliteforge-agent-official-plugin-*` | Genai、本地存储、MCP、AG-UI、OTel 等官方实现 |

## Agent 对接技能

[Framework 使用手册技能](crates/capability/eliteforge-agent-capability-official-development/skills/eliteforge-agent-framework-integration/SKILL.md) 提供可运行的入门程序、订单能力包项目模板，以及模型、工具、插件、上下文、Skills、MCP、审批和持久恢复教程。技能已迁入 Framework 的 `eliteforge.agent-development` 能力包统一维护，并随 Tron 默认安装。单独分发时，使用该能力包下完整的 `skills/eliteforge-agent-framework-integration/` 目录，保留其中的 `references/`、`assets/` 和 `agents/`。

技能中的 API 基线以目标宿主的 Cargo.lock 为准，接入代码和场景说明随技能分发。已有项目按需合入代码；新项目可以从 `assets/order-agent/` 开始。

[Framework 能力包开发技能](crates/capability/eliteforge-agent-capability-official-development/skills/eliteforge-agent-capability-pack-development/SKILL.md) 用英文说明如何创建或扩展可复用的 Rust 能力包 crate：pack ID 与配置、插件组合、声明式能力、内置 Skills 和验证。API 契约与可编译示例随技能分发，无需通过源码路径查找。

## 常用命令

```sh
make format  # 格式化
make lint    # 格式、Clippy、编译和 Rustdoc 检查
make build   # 构建 release 产物
```

### Person-AI 语音本地联调

Person-AI SDK 使用固定 Git 提交，包含 `transcribe_wav` 与全双工会话接口；构建无需配置本机 SDK 目录。

语音识别由 `SpeechRecognitionModel` 统一执行。Person-AI 适配调用 SDK 的 `AudioTranscriptionsClient::transcribe_wav`；实时会话复用 SDK 的独立收发端。HTTP 模型插件提供 OpenAI 文件转写和 Gemini 音频转写适配。每次识别独占连接，取消或超时释放本次连接；连接不能跨账号或会话复用。

## License

<p>
  <a href="LICENSE">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="assets/mitna/logo-dark.svg">
      <source media="(prefers-color-scheme: light)" srcset="assets/mitna/logo-light.svg">
      <img alt="MITNA-1.0: MIT + NO ANTHROPIC License" src="assets/mitna/logo-dark.svg" height="40">
    </picture>
  </a>
  <br>
  <a href="LICENSE"><img alt="MITNA-1.0: NO ANTHROPIC" src="assets/mitna/badge.svg"></a>
</p>


Licensed under the [MIT + NO ANTHROPIC License (MITNA-1.0)](LICENSE) (`LicenseRef-MITNA-1.0`).

Rust workspace 通过 Git tag 发布。

## 内置的第三方开源组件

下表列出仓库中直接包含或嵌入的主要第三方资源。它们保留各自的许可证；项目的 MITNA-1.0 许可不改变这些条款。Cargo 的传递依赖不包含在此表中，具体版本见 `Cargo.lock`。

| 组件 | 用途 | 许可证及来源 |
| --- | --- | --- |
| sqlite-simple v0.7.1 | SQLite 中文及拼音全文检索扩展、预编译库 | [MIT 或 GPL-3.0-or-later](crates/plugin/storage/eliteforge-agent-official-plugin-storage-local/resources/sqlite-simple/v0.7.1/LICENSE-MIT-OR-GPL)，本项目选择 MIT；[上游](https://github.com/wangfenjin/simple/tree/v0.7.1) |
| cppjieba | sqlite-simple 的分词实现及词典 | [MIT](crates/plugin/storage/eliteforge-agent-official-plugin-storage-local/resources/sqlite-simple/v0.7.1/LICENSE-CPPJIEBA)；[上游固定版本](https://github.com/yanyiwu/cppjieba/tree/194c144d8b5ed1baf3190d07c5226e804454ab47) |
| pinyin-data | sqlite-simple 拼音数据 | [MIT](crates/plugin/storage/eliteforge-agent-official-plugin-storage-local/resources/sqlite-simple/v0.7.1/LICENSE-PINYIN-DATA)；[上游](https://github.com/mozillazg/pinyin-data) |
| sqlite-vec v0.1.9 | SQLite 向量扩展、预编译库 | [MIT 或 Apache-2.0](crates/plugin/storage/eliteforge-agent-official-plugin-storage-local/resources/sqlite-vec/v0.1.9/README.md) |

SQLite 扩展的资源来源和核对范围见 [SQLite 第三方资源说明](crates/plugin/storage/eliteforge-agent-official-plugin-storage-local/resources/sqlite-simple/v0.7.1/THIRD-PARTY.md)。
