---
name: eliteforge-agent-framework-integration
description: 使用 EliteForge Agent Framework 构建 Rust Agent 应用、插件、工具与能力包。新建 Tron 能力包时调用同级技能 eliteforge-agent-capability-pack-development 中的生成器创建完整骨架，再填写业务内容；提供模型、上下文、Skills、MCP、OAuth2 内置引擎、三层能力包（声明式/WASM/原生）、Tron 原生组件插槽、专属 Agent、头像、审批、持久化、流式输出教程，以及 Tron 菜单编码与导航校验。
metadata:
  version: 1.9.0
---

# EliteForge Agent Framework 使用手册

本技能由 Framework 的 `eliteforge.agent-development` 能力包统一维护和分发；更新 Framework 接口时，同步此目录的说明、references 和模板。

本技能的 API 基线为携带此技能能力包的 Framework 提交，以宿主 Cargo.lock 锁定版本为准。正文和随附章节包含实现所需的代码，无需先取得 Framework 仓库或阅读 `docs/`。仅在目标项目使用其他版本、接口不匹配或需要修改/核对内部实现时，查阅下方 GitHub 源码仓库（以实际锁定版本或 tag 为准）。

## 上游源码仓库（GitHub）

| 仓库 | 地址 | 用途 |
| --- | --- | --- |
| `eliteforge-agent-framework` | https://github.com/PersonAI-Official/eliteforge-agent-framework | Framework 运行时、插件、三层能力包 manifest/WASM SDK 与本 `development` 能力包源码 |
| `Tron-Harness` | https://github.com/PersonAI-Official/Tron-Harness | Tron 宿主实现（`tron/surfaces.json`、`tron/agents.json`、`tron/avatars.json`、`tron/navigation.json` 与能力包生命周期） |
| `eliteforge-agent-ui` | https://github.com/PersonAI-Official/eliteforge-agent-ui | React/Vue Agent UI 组件包与公共主题变量 |
| `eliteforge-capability-google` | https://github.com/PersonAI-Official/eliteforge-capability-google | 官方声明式（Tier 2a）MCP + 外部账号能力包参考实现 |
| `eliteforge-capability-computer-use` | https://github.com/PersonAI-Official/eliteforge-capability-computer-use | 官方原生（Tier 3）能力包参考实现 |

执行任务时，先读目标项目的 Cargo 清单与装配入口，再按下方教程实现。已有应用沿用其配置、目录和身份体系，不照搬示例的数据和全局作用域。

## 新建 Tron 能力包：先生成骨架，再填内容

内部开发者、外部开发者和 Tron 中的 Agent 均使用本技能。接到新建 Tron 能力包的任务后，执行以下流程；修改已有包时沿用原项目，不重新生成。

1. 从任务确定包 ID、名称、版本和输出目录；缺少业务需求时先澄清。检查 Node.js 22+ 是否可用。
2. 以 `eliteforge-agent-capability-pack-development` 技能所在目录替换下方 `<pack-skill-dir>`（即与本技能目录同级的 `../eliteforge-agent-capability-pack-development`），用命令工具执行生成器。无需先读取全部模板文件或逐个编写基础文件。

   ```sh
   node "<pack-skill-dir>/assets/tron-harness-cap-template/scripts/tron-cap.mjs" create --id com.example.assistant --name "示例助手" --version 0.1.0 --runtime native --out "<用户工作目录>/example-assistant"
   ```

   支持 `--runtime native|wasm|declarative`（默认 `native` Tier 3 原生包）、`--category <分类>`、`--with-agent`（生成 `tron/agents.json`）与 `--with-avatars`（生成 `tron/avatars.json` 与 `avatars/default.svg`）。

3. 生成器一次建立 `skills/`、`ui/`、`tron/`、`mcp/`、`resources/`、`scripts/` 及对应运行层目录（`native/` 或 `wasm-src/`），以及清单、Makefile 和开发说明。不再生成旧的 `tron/pages.json`，不覆盖已有目录。若生成器文件缺失，说明技能资源不完整并修复分发，不能悄悄改成让模型重写模板。
4. 读取生成项目的 `AGENTS.md`、`README.md` 和需求相关文件，填写业务工具、插槽界面、技能、导航、MCP 配置和资源。根据实际贡献调整清单，保留完整目录结构。示例 echo 工具与概览插槽仅是骨架，不代表任务完成。
5. 按项目命令执行 `make install`、`make lint`、`make build`；原生构建另需 Rust 2024 工具链。核对业务行为与最终 ZIP，说明未验证的安装或外部服务环节。是否写测试遵循用户要求。

```mermaid
flowchart LR
    A[能力需求] --> B[本技能]
    B --> C[执行生成器]
    C --> D[完整项目骨架]
    D --> E[Agent 填写业务内容]
    E --> F[校验与构建]
```

模板与打包契约见[能力包约定](../eliteforge-agent-capability-pack-development/assets/tron-harness-cap-template/docs/pack-contract.md)。只按需读取；普通 Framework 应用仍使用下方入门程序或订单助手模板。

## 1.8.0 新增能力入口

- **Tron 原生组件插槽**：`tron/surfaces.json`（version 1）声明 11 个标准插槽，`ui/client.js` 是单个 ES module，`export function apply(ctx)` 后通过 `ctx.slots.register(surfaceId, Component)` 注册组件；React 复用宿主 `window.__TRON_UI_RUNTIME__.React`，不打包第二份。支持 `ctx.api.request/stream`、SSE 订阅、`ctx.chat.*`、`context.setPageContext`、`onDispose`；可选整页 `iframe` 沙箱（允许无 `action` 的普通 `<form>`）。详见[Tron 原生插槽与能力包界面声明](references/tron-surfaces.md)。
- **能力包专属内部 Agent**：可选 `tron/agents.json`（最多 8 个、`code` 规则 `^[a-z0-9_-]{1,32}$`、最终编码 `pack-<sanitized-packId>-<code>`，包 ID 中的 `.` 等字符替换为 `-`）；不要手写最终编码，从 `ctx.packAgents[].code` 读取实际值。`isolatePackCapabilities` 默认 `true`，本包工具与技能不自动进入其他通用 Agent。详见[Tron 原生插槽与能力包界面声明](references/tron-surfaces.md#4-可选-tronagentsjson)。
- **能力包可选智能体头像**：可选 `tron/avatars.json`（最多 64 个、`id` 规则 `^[a-z0-9][a-z0-9_-]{0,31}$`、持久化 ID 为 `pack:<packId>/<id>`、`file` 支持 png/jpg/jpeg/gif/webp/svg/ico 且 ≤ 2 MiB，`tron/avatars.json` 与图片文件均须列入 `manifest.resources`）。详见[Tron 原生插槽与能力包界面声明](references/tron-surfaces.md#5-可选-tronavatarsjson)。
- **权限语法**：`manifest.permissions` 与 `surfaces.json.permissions` 由 crate 根 `validate_permission_entry` 统一校验（非空、≤128 字节、无空白/控制字符与 `*` 通配符；`wasm::validate_permission_entry` 旧路径已移除）。WASM 权限：`http.request`、`http.host:<bare-host>`、`variable.use:<key>`、`external_account.list` / `external_account.acquire`、`storage.read` / `storage.write`、`log.write`；界面标准权限：`tools.call`、`backend.call`、`agent.read`；宿主 RPC 权限（manifest 精确声明）：`tools.list`、`tools.invoke`、`agent.spawn_child`、`thread.create` / `thread.wait` / `thread.close`、`context.identity`、`estimator.message`、`model.invoke`、`conversation.snapshot` / `conversation.append`、`extension.invoke`、`output`、`interaction.publish` / `interaction.get`、`state.load` / `state.create` / `state.claim` / `state.commit` / `state.release` / `state.renew`。合法 `host.<segment>(.<segment>)*`（段仅小写 ASCII 字母、数字、`_`、`-`）为开放扩展命名空间，`host.*` 可随时在能力包详情页授权/撤销；已知命名空间中的未知条目或拼写错误会被拒绝，未知命名空间仍按兼容性接受。`runtime: wasm` 的 manifest 若声明 `implementations` 会在 `validate()` 阶段被拒绝。
- **宿主侧能力插槽原语**：`CapabilityInstanceDirectory::from_services(&ServiceRegistry)` / `find_by_pack_id(&str)`、`CapabilityInstanceService::find_by_pack_id(&str)`、`invoke_tool_for_host(...)`（位于 crate 根与 `wasm::`，与 `BackendInstance::wasm_call_tool` 共用入口，复刻 fuel/epoch/内存/HttpGuardPolicy 沙箱；可用 `wasm::set_wasm_log_sink` 或 `RunContext.extensions` 覆盖单次运行日志 sink）、`PageSession::new_for_pack(instance, PageDescriptor, PageContext, grants, host)`（默认 `PageSessionOptions::for_descriptor`：空 `topics` → `AnyNonEmpty`，非空 → `DeclaredOnly`；`new_for_pack_with_options` 接受 `PageSessionOptions { topic_policy: TopicPolicy::{DeclaredOnly, AnyNonEmpty, Custom(...)}}`）。详见[三层能力包](references/capability-tiers.md#6-宿主侧能力插槽原语)。

## 1.7.0 新增能力入口

- **OAuth2 默认引擎**：Framework 内置 `eliteforge-agent-official-plugin-oauth2`（`OAuth2DefaultPlugin`，ID `framework.oauth2.default`），`LocalFirstCapabilityPack` 默认装配；提供 RFC 9728 / RFC 8414 / OIDC 发现、CIMD / DCR / preconfigured 客户端选择与 RFC 8707 `resource`。详见[外部账号与 OAuth2 引擎](references/extensions.md#7-外部账号与-oauth2-引擎)。
- **三层 capability manifest**：`platform` / `runtime`（`declarative` / `wasm` / `native`）与 `BackendEntrypoint::{Native, Wasm}`；Tier 2a 纯声明、Tier 2b WASI Preview 2（`wasm32-wasip2` + `wasm-runtime` feature）、Tier 3 原生。旧 manifest 仍合法。详见[三层能力包、声明式 HTTP 与 MCP 声明](references/capability-tiers.md)。
- **声明式 HTTP 工具**：manifest 顶层 `http_tools` 由 `HttpDeclarationFactoryPlugin` 物化为进程内工具（`LocalFirstCapabilityPack` 默认装配 `http_tools_pack()`），模型不能选择目标主机。
- **MCP 新配置**：`McpConfig` 的 `auth_provider` / `elicitation` / `headless` + `fallback_url` / `skills_enabled` / `mrtr_mode`；`McpHttpAuthProvider`、`McpElicitationHandler`、`McpSkillProvider` 与 `RunSkillProviders` 运行级技能注入。manifest 的 `mcp[].auth / fallback_url / elicitation / skills` 说明见[三层能力包](references/capability-tiers.md#4-mcp-声明的新字段)，装配细节见[官方工具与技能](references/tools.md#3-接入-mcp)。

## Tron 能力包菜单编码（强制）

为 Tron 创建、修改、打包或发布带菜单的能力包时，必须先读取[Tron 导航契约](references/tron-navigation.md)，并遵守以下规则；这些是 Tron 宿主约束，不是所有 Framework 宿主的通用限制。

- `tron/navigation.json` 的 `domains[].code`、`menus[].code` 必须原样匹配 `^[A-Z0-9_]{1,64}$`：仅 ASCII 大写字母、数字和下划线，长度 1–64。禁止小写、点、连字符、空白、中文及其他符号；不能依赖导入时自动 trim 或转大写。
- `layouts` 的键必须精确引用本包声明的领域编码，`menuCode` 必须精确引用本包声明的菜单编码；非空 `parentMenuCode` 必须引用同一布局中的 `Group` 菜单。修改编码时必须同步全部引用。
- 领域编码和菜单编码分别在各自全局空间内唯一；不能覆盖内置、用户自建或其他包的同类编码。生成时使用稳定的包专属大写下划线前缀，包内也不得重复。正常升级保持编码稳定，不把版本号加入编码。
- 不混淆包 ID、菜单编码与页面 ID：包 `example.page-demo` 的菜单可为 `EXAMPLE_PAGE_DEMO_OVERVIEW`，`PackPage.pageCode` 则填写本包 `tron/surfaces.json` 中某个 `page` 插槽 surface 的 `id`（如 `overview`），不得改成菜单编码、URL 或手工拼上包 ID。旧的 `tron/pages.json` 已不再解析。
- 打包、上传或声称可安装前，必须核对最终 ZIP 中的编码、引用、资源声明与宿主校验结果。仅 JSON 可解析或 Framework 通用 ZIP 校验通过，不代表 Tron 菜单可安装。失败时先修复，不能通过删除菜单或改包 ID 绕过问题；未执行实际导入/升级时明确说明未验证。

## 1. 五个核心对象

| 对象 | 用途 | 创建时机 |
| --- | --- | --- |
| `Framework` | 持有已安装插件资源并管理 Agent 运行时 | 应用启动，按隔离范围创建 |
| `Plugin` | 注册服务，管理初始化和关闭 | 加入 `FrameworkBuilder` |
| `CapabilityPack` | 组合插件、声明式实现和 Skills | 加入 `FrameworkBuilder` |
| `Agent` | 选择已安装的模型、工具、上下文 | 创建角色或配置不同权限时 |
| `RunRequest` | 在某个会话下发起一轮执行 | 每次提交输入时 |

```mermaid
flowchart LR
    P[Plugin / CapabilityPack] --> B[FrameworkBuilder]
    B --> F[Framework：共享资源]
    F --> A[AgentSelection：选择能力]
    A --> G[Agent]
    G --> R[RunRequest：session_id + input]
    R --> O[RunResult / 事件流 / 等待交互]
```

安装提供候选，选择决定 Agent 能用什么。默认 Agent 没有工具、技能和额外上下文。`agent.close()` 关闭单个 Agent；应用退出时调用 `framework.close().await` 释放共享资源。

## 2. 第一个能对话的 Agent

准备支持 edition 2024 的 Rust 工具链，以及一个 OpenAI Chat Completions 兼容服务的端点、模型名和凭据。其他协议见[模型接入](references/models.md)。

以下示例假定项目与包含 Local First 的 `eliteforge-agent-framework` 仓库同级。新项目 `Cargo.toml`：

```toml
[package]
name = "my-agent"
version = "0.1.0"
edition = "2024"

[dependencies]
eliteforge-agent-framework = { path = "../eliteforge-agent-framework/crates/framework/eliteforge-agent-framework", default-features = false }
eliteforge-agent-capability-official-local-first = { path = "../eliteforge-agent-framework/crates/capability/eliteforge-agent-capability-official-local-first" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

`src/main.rs` 完整内容：

```rust
use eliteforge_agent_framework::{AgentSelection, FrameworkBuilder, RunRequest};
use eliteforge_agent_capability_official_local_first::{
    LocalFirstCapabilityPack,
    model::{AdapterKind, AuthData, GenaiPlugin},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = std::env::var("ELITEFORGE_SKILL_AGENT_FRAMEWORK_MODEL")?;
    let endpoint = std::env::var("ELITEFORGE_SKILL_AGENT_FRAMEWORK_ENDPOINT")?;
    std::fs::create_dir_all("agent-data/artifacts")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            "agent-data/artifacts", std::fs::Permissions::from_mode(0o700),
        )?;
    }
    let framework = FrameworkBuilder::new()
        .capability_pack(
            LocalFirstCapabilityPack::new(
                "agent-data/state.sqlite", "agent-data/artifacts",
            ).model(
                GenaiPlugin::new(model)
                    .adapter(AdapterKind::OpenAI)
                    .endpoint(endpoint)
                    .auth(AuthData::from_env("ELITEFORGE_SKILL_AGENT_FRAMEWORK_API_KEY")),
            ),
        )
        .build().await?;
    let outcome = async {
        let agent = framework.agent(AgentSelection::default()).build().await?;
        agent.run(RunRequest::new("chat-1", "用中文介绍你的用途")).await
    }.await;
    // 创建 Agent 或运行失败时，也要执行关闭路径。
    let shutdown = framework.close().await;
    let result = outcome?;
    if !shutdown.is_success() {
        return Err(format!("关闭失败：{shutdown:?}").into());
    }
    println!("状态：{:?}\n{}", result.status, result.output);
    Ok(())
}
```

通过用户的配置或秘密管理方式设置下方三个环境变量，再执行 `cargo run`。`ENDPOINT` 是服务根地址，例如服务商给出的 `/v1/` 地址，不是完整 `/chat/completions` URL；`MODEL` 填实际型号。程序会请求真实模型、打印结果，在 `agent-data/` 保存状态和工件。

下一次输入沿用 `chat-1` 就能延续会话；换 `session_id` 会使用另一份历史。服务端复用 Framework 和 Agent，不要每个 HTTP 请求都重新安装插件。

## 3. 从对话到业务操作

要让模型查询订单，使用随技能分发的[订单助手模板](assets/order-agent/Cargo.toml)。目录含完整 `Cargo.toml`、`src/main.rs`、`src/orders.rs`，可以复制为新项目，也可以合入现有应用。

模板包含真实模型配置、声明式能力包、查询工具、系统指令、Agent 选择和关闭路径。演示订单为 `A100 → 已发货`；把 `orders.rs` 中的内存查询替换成宿主已授权的订单服务。逐步讲解见[扩展开发](references/extensions.md)。

创建或扩展独立、可复用的 Framework 能力包 crate，或设计 pack ID、配置类型、声明式能力与内置 Skills 时，使用 `eliteforge-agent-capability-pack-development` 技能。下面的内容仍是应用内能力包的最小示例。

| 要实现什么 | 教程 | 章内内容 |
| --- | --- | --- |
| 多 Agent、装配和权限选择 | [装配与配置](references/integration.md) | 默认项、选择字段、共享范围、重配置 |
| 模型端点、多连接、Embedding、自定义模型 | [模型接入](references/models.md) | 配置、ModelRef、策略、直接调用 |
| 自定义工具、插件、业务能力包、外部账号与 OAuth2 | [扩展开发](references/extensions.md) | 订单实现、宏、配置、服务与生命周期、默认 OAuth2 引擎、发现 API、`host.external_account.*` |
| 三层能力包、WASM SDK、`http_tools`、MCP 声明 | [三层能力包与声明](references/capability-tiers.md) | `platform`/`runtime` 校验、Wasm 沙箱与权限、声明式 HTTP、MCP auth/elicitation/skills |
| Tron 原生组件插槽、iframe、专属 Agent、头像 | [Tron 原生插槽与能力包界面声明](references/tron-surfaces.md) | `tron/surfaces.json` 11 个插槽、`ui/client.js` 的 `apply(ctx)`、`window.__TRON_UI_RUNTIME__`、`ctx.api`、`tron/agents.json`、`tron/avatars.json` |
| 文件/命令、MCP、Skills、Web/Media | [官方工具与技能](references/tools.md) | 启用代码、MCP 认证/Elicitation/Skills、Provider ID、调用参数 |
| 系统指令、RAG、历史预算、记忆 | [上下文与存储](references/context.md) | Contributor、布局、SQLite、记忆接法 |
| SSE、取消、问答审批、恢复 | [运行与交互](references/runtime.md) | 请求处理、状态流转、恢复与排错 |
| Workflow/DAG、协作、PersonAI、动态包 | [进阶能力](references/capabilities.md) | 接入步骤、API、输入输出、宿主职责 |
| 国际化、错误提示和模型工具说明 | [国际化契约](references/internationalization.md) | locale 传递、稳定 key、模型侧说明资源、日志边界 |

按任务读取相关章节即可。章节是技能内的完整教程；代码片段会说明所需依赖和已有变量，标有文件名的完整文件可直接复制。

## 4. 编写应用时的规则

- Framework crate 使用同一 checkout 或同一已包含 Local First 的 Git 提交；内部 path 依赖由 Cargo 在同一 checkout 解析。业务 crate 可以使用本项目的 path 依赖。
- 替换官方包中的模型或存储用 `.model(...)` / `.storage(...)`；重复安装同 ID 插件或第二套唯一存储会失败。
- `LocalFirstCapabilityPack` 已默认包含 `OAuth2DefaultPlugin`（`framework.oauth2.default`）以及 MCP / HTTP 声明工厂；自行 `FrameworkBuilder` 装配时按需显式 `.plugin(...)`，不要与默认组合重复安装同 ID 插件。可用 `.without_oauth2()` 去掉内置 OAuth2 引擎。
- `tool_providers` 填插件 ID，`tools` 填工具内部 ID，`skills` 填技能名，`context_sources` 填来源插件 ID。`call_name` 是模型调用名，不能替代内部 ID。
- 宿主从已认证身份绑定会话、工作目录、数据范围和凭据。模型参数不能授予新权限；文件目录限制和工具审批不是 OS 沙箱。
- `AwaitingInput` 表示正常等待问答或审批，不暂停所属目标。恢复沿用保存的 run/interaction，不重新执行原始请求；用户主动暂停的目标不因提交答案而重新激活。结果不明的写操作先核对外部状态。
- 无人值守运行由宿主向 `RunRequest.extensions` 插入 `NonInteractive`。子运行自动继承；新审批直接拒绝，工具输入请求变为工具错误，sudo 缺少密码时终止对应命令，不请求用户输入。此限制不扩大权限，也不代答已有交互；宿主仍应隐藏提问和交互式界面工具，并提供自主决策指令。
- 完成后运行目标项目已有编译检查。真实模型、外部服务调用遵循任务授权；编译通过不能证明供应商运行兼容。是否写测试遵循用户要求。

## Environment Variables

以下变量用于入门程序和订单模板；Tron 骨架生成命令不需要这些变量。合入现有应用时可改用宿主配置对象。

- `ELITEFORGE_SKILL_AGENT_FRAMEWORK_MODEL` [required] 服务实际提供的 Chat 模型 ID。
- `ELITEFORGE_SKILL_AGENT_FRAMEWORK_ENDPOINT` [required] 模型协议基础 URL，包含服务所需的版本前缀。
- `ELITEFORGE_SKILL_AGENT_FRAMEWORK_API_KEY` [required] 模型服务凭据；从秘密管理或环境读取，不写入代码或日志。

## Output Path

依次采用：用户指定的项目与文件 → 当前项目已有 Cargo 清单、配置入口和 Agent 装配模块。需要新项目时才复制 `assets/order-agent/`；目录参数视为项目根，不覆盖已有同名文件。现有项目按其模块布局合入示例，不修改 Cargo 依赖缓存。

新建 Tron 能力包优先采用用户指定的目录，否则在当前已授权工作目录下创建独立子目录；将完整新目录传给生成器的 `--out`。构建归档写入生成项目的 `output/`。不能在技能的 `assets/` 中生成业务项目或构建产物。
