# 进阶能力接入

以下各节按独立场景使用。`builder`、`official`、`framework`、`agent` 分别表示入门程序中的构建器、官方包、Framework 和 Agent。额外 crate 均来自同一个 Framework checkout。

## 1. 持续执行一个目标

一次 `run` 执行一轮任务。Goal 是可选的策略插件，不属于 Framework 默认策略。将 `eliteforge-agent-official-plugin-goal` 加入应用依赖后安装：

```rust
use eliteforge_agent_framework::AgentSelection;
use eliteforge_agent_official_plugin_goal::{GoalAgentExt, GoalPlugin, ModelGoalPolicy};

let framework = builder.plugin(GoalPlugin).build().await?;
// Official defaults already install ReAct. Since Goal adds a second loop,
// choose the worker loop explicitly.
let agent = framework.agent(AgentSelection {
    agent_loop: Some("official.loop.react".into()),
    ..Default::default()
}).build().await?;
```

官方包启用 `goal` feature 时也可直接用 `LocalFirstCapabilityPack::goal_loop(true)` 安装 `GoalPlugin`；多 loop 并存，仍要为 Agent 显式选择执行 loop（如 `official.loop.react`）。

构建后创建真实 Session/Goal，再启动目标执行：

```rust
use eliteforge_agent_official_plugin_goal::{GoalAgentExt, GoalFrameworkExt, ModelGoalPolicy};
use std::sync::Arc;

let session = framework.sessions()?.create(SessionRecord::new("订单审查")).await?;
let goal = framework.goals()?.set(GoalRecord::new(
    &session.id, "核对订单信息并给出有依据的处理结论",
)).await?;
let mut request = RunRequest::new(&session.id, "开始核对");
request.limits.max_model_calls_per_step = Some(3);
request.limits.max_total_tokens = 60_000;
request.limits.max_steps = 20;
let last_run = agent.run_to_goal(
    request, &goal.id, Arc::new(ModelGoalPolicy::default()),
).await?;
let goal = framework.goals()?.get(&goal.id).await?;
println!("goal={:?}, last_run={:?}", goal.status, last_run.status);
```

Goal 续跑不占用子代理运行次数；自定义 `eliteforge_agent_official_plugin_goal::GoalPolicy` 由 Goal 插件的 continuation driver 管理。目标默认不限制轮次（`max_runs = 0`）；正数设置显式上限。`max_model_calls_per_step = None` 表示模型调用次数不设上限。目标是否完成看持久化 Goal 状态，不只看最后一轮输出。多轮共享原始预算和截止时间；等待用户、失败或预算耗尽会暂停。宿主如需自定义完成条件，实现该插件 trait，不要用看到某个关键词就无限重跑的外层循环。

## 2. 固定流程与自定义 Loop

ReAct 和 Goal loop 由独立插件提供。External Agent 的 loop 与 transport adapter 一起由 `eliteforge-agent-official-plugin-agent-external` 提供。Framework 只定义并调度 `AgentLoop` 契约；没有内置默认 loop，也没有 `WorkflowAgentLoop` / `DagAgentLoop`。

简单的两阶段流程可以由宿主明确编排：

```rust
let analysis = agent.run(RunRequest::new("review-1", "分析订单异常，列出证据")).await?;
// 仅在 analysis 已正常完成时继续；等待交互/错误由“运行与交互”章处理。
println!("分析状态：{:?}", analysis.status);
```

宿主在校验状态后再提交下一阶段输入，同一 Session 保留前一阶段历史。这只是串行编排，没有自动 DAG 检查点、节点调度或分支恢复承诺。复杂任务应实现并安装自定义 `AgentLoop`，或使用宿主已有的工作流引擎。

只由业务服务执行、不调用模型/工具的 Loop 完整形状：

```rust
use async_trait::async_trait;
use eliteforge_agent_framework::*;

struct HostLoop;
#[async_trait]
impl AgentLoop for HostLoop {
    async fn run(
        &self, _: &RunRequest, context: &RunContext, _: &AgentServices,
    ) -> Result<RunResult, AgentError> {
        context.check_cancelled()?;
        // 此处替换成宿主实际的执行与结果映射，不伪造已完成状态。
        Err(AgentError::Run("尚未配置业务执行器".into()))
    }
}
```

安装 `.plugin(AgentLoopPlugin::named("host.loop", HostLoop))`，Agent 设置 `agent_loop: Some("host.loop".into())`。要在自定义 Loop 中调用模型、工具或支持持久恢复，需显式实现对应执行能力、预算、策略和检查点，不直接绕过运行服务调用工具。

## 3. 子 Agent 与独立协作会话

官方包默认安装 `tools.agents`，在 Agent 中选择才可使用：

```rust
let selection = AgentSelection {
    tool_providers: Some(vec!["tools.agents".into()]),
    ..Default::default()
};
let mut request = RunRequest::new("research-1", "请委派一个子任务检查订单约束");
request.limits.max_child_runs = 4;
request.limits.max_delegation_depth = 2;
```

| 工具/方式 | 使用情境 | 生命周期 |
| --- | --- | --- |
| `agent_spawn`，如 `{"task":"核对退款规则"}` | 当前任务需要一个子结论 | 等待返回，继承父取消/预算/深度 |
| `thread_create` | 独立可继续会话 | 返回 session_id，独立运行 |
| `thread_wait` / `thread_read` | 等待或查看协作结果 | 由 session_id 定位 |
| `thread_send` | 对已结束一轮的会话继续输入 | 不替代回答待处理交互 |
| `thread_answer` | 协作任务正在 AwaitingInput | 校验答案后恢复原 run |
| `thread_close` | 完成或暂停后释放容量 | 不应关闭仍活动的任务 |

默认运行时支持当前 Agent 的进程内协作，不含业务命名 Agent 目录。`agentCode` 需要宿主 `AgentCollaborationRuntime` 解析并校验授权；派发前清除已解析的 `request.agent_code`，通过目标 Agent 的公开 `run_child(request, parent)` 保留子执行关系；需要运行 ID、事件或取消控制时，使用 `start_child_owned(request, parent)`，持有返回的句柄并完成 `wait`。独立 Thread 默认 registry 不跨进程恢复；需要队列/恢复时由宿主实现持久任务管理。

`RunRequest.host_context` 可携带宿主身份/任务归属，但不自动转为提示词，也不是无需校验的授权凭据。自定义协作桥保留原始宿主上下文并收紧目标权限。

## 4. PersonAI

增加 `eliteforge-agent-capability-official-personai`。宿主负责登录、设备绑定、账号授权和凭据更新；能力包不替用户自动登录。

下面函数展示完整连接创建入口，参数类型明确：

```rust
use eliteforge_agent_capability_official_personai::{
    PersonAiConfig, PersonAiConnection, PersonAiContextProvider,
};
use std::sync::Arc;

async fn connect_personai(
    base_url: &str, account: Arc<dyn PersonAiContextProvider>,
) -> Result<Arc<PersonAiConnection>, String> {
    PersonAiConnection::connect(PersonAiConfig::new(base_url), account, None).await
}
```

`account.current()` 必须已有已认证的 `AccountContext`，`subscribe()` 提供账号变化。可用 `PersonAiContextHandle` 承载宿主登录结果，凭据变更发布更高 revision。`None` 表示不提供持久模型目录缓存；要缓存，传宿主的 `Arc<dyn ModelCatalogStore>`。

连接成功后，替换默认模型来源并安装包：

```rust
use eliteforge_agent_capability_official_personai::PersonAiCapabilityPack;
let builder = builder
    .capability_pack(official.without_model())
    .capability_pack(PersonAiCapabilityPack::new(connection.clone()));
```

此处 builder 尚未安装 official；不要重复安装。选择已同步的真实模型 `ModelRef::new("personai", model_id)`；若用包内工具，选择 `framework.tools.discovery`，模型先调用 `tool_search` 查找 PersonAI 工具，再用 `tool_schema` 取得精确 schema。

包支持 Chat、向量、重排、多媒体、语音、检测等绑定，具体目录取决于服务器和授权。默认工具为 `personai_generate_image`（生成图片）与 `personai_query_image`（查询图片任务），由包内的 Discovery 提供；旧的搜索与文本/图片检测工具已移除。登录、签到、账户等客户端从 `connection.services()` 给宿主使用，不自动成为 Agent 工具。

首次 connect 必须联网同步成功。多个 Framework 可共享同账号的 Arc 连接，不能跨账号共享；先关闭 Framework，最后 `connection.close().await`。关闭单个 Agent 不关闭共享连接。已有统一 Discovery 时使用 `pack.tools()` 加入它，并安装 `pack.without_tools()`，避免重复发现。

## 5. 自动模型路由

官方包导出 `auto_routing`（底层策略实现位于 `eliteforge-agent-official-plugin-auto-routing`，基于标准 `#[extension_point]` 插件注册，可在宿主容器内被后续启用的能力包覆盖并在禁用后自动回退）。以下函数要求宿主提供授权候选数据源：

```rust
use eliteforge_agent_framework::{AutoRouteDataSource, AutoRouters};
use eliteforge_agent_capability_official_local_first::auto_routing::{AutoRoutingCapabilityPack, OrderedAutoRouter};
use std::sync::Arc;

fn routing_pack(source: Arc<dyn AutoRouteDataSource>) -> AutoRoutingCapabilityPack {
    AutoRoutingCapabilityPack(AutoRouters {
        source: Some(source),
        chat: Some(Arc::new(OrderedAutoRouter)),
        text_generation: Some(Arc::new(OrderedAutoRouter)),
        embedding: Some(Arc::new(OrderedAutoRouter)),
        multimodal_embedding: Some(Arc::new(OrderedAutoRouter)),
        rerank: Some(Arc::new(OrderedAutoRouter)),
        ..Default::default()
    })
}
```

安装 `builder.capability_pack(routing_pack(source))` 或直接安装 `.plugin(AutoRoutingPlugin::default())`。source 的候选必须已注册且在当前用户授权范围内；算法不负责生成账号凭据。`NeutralChatAutoRouter`、`StableAutoRouter`、`RoundRobinAutoRouter` 和 `RunScopedFailoverAutoRouter` 均为供应商中立策略；PersonAI 的质量筛选仅作用于 Person-AI 自身候选，不排斥其他供应商。

显式模型、阶段规则和已有向量索引约束优先；向量路由不能悄悄改变已有 EmbeddingSpace。

## 6. 文档切片

官方包的 `chunking` 模块可独立使用，无需先运行 Agent：

```rust
use eliteforge_agent_framework::*;
use eliteforge_agent_capability_official_local_first::chunking::built_in_chunk_strategies;

let document = ChunkDocument {
    id: "returns-policy-v1".into(),
    title: "售后政策".into(),
    blocks: vec![ChunkBlock {
        id: "p1".into(), text: "签收后七天内可以申请退款。".into(),
        kind: ChunkBlockKind::Paragraph, heading_path: vec!["退款".into()],
        boundary: None, table: None, location: serde_json::json!({"page": 1}),
    }],
};
let strategies = built_in_chunk_strategies();
let strategy_id = strategies.descriptors()[0].id.clone();
let plan = strategies.split(&strategy_id, &document, &ChunkingOptions::default())?;
for chunk in plan.chunks { println!("{}: {}", chunk.id, chunk.text); }
```

示例取目录第一项以展示调用；生产通过 descriptors 给用户选择并持久化策略 ID/版本。输入是宿主解析后的结构块；输出含 chunks、上下文、来源 spans 和 warnings。先处理 warnings，再发布索引。切片不会下载 PDF 或自动选择知识库。

## 7. 接入外部 Agent 引擎

在已有 Local First 依赖上启用 `features = ["external"]`。适合宿主已安装并授权的外部 CLI，不会自动下载安装程序：

```rust
use eliteforge_agent_capability_official_local_first::external::{
    EXTERNAL_AGENT_ID, CliExternalAgent, ExternalCli, ExternalCliKind,
};
let adapter = CliExternalAgent::new(
    ExternalCli::new(ExternalCliKind::Dsh, "dsh", None), None,
);
let builder = builder.capability_pack(official.external_agent(adapter));
let selection = AgentSelection {
    external_agent: Some(EXTERNAL_AGENT_ID.into()),
    ..Default::default()
};
```

`external_agent` 替换 ReAct 并关闭本地模型。多引擎宿主可改用 `external::external_agent_pack_with_loop(adapter, "host.external-loop")` 单独装配，按 Agent 显式指定 `agent_loop`。CLI 命令、参数、工作区、登录状态由宿主配置；保留外部原生会话 ID 与取消协议。Framework 不能重建外部引擎未暴露的内部工具状态，也不能把原生历史删除当作已支持功能。

## 8. 动态安装能力包

Rust 原生包编译进宿主；运行时 ZIP 包通过 `CapabilityPackManager` 选择和适配，不是 `dlopen` 一个 Rust 动态库。Framework 重导出相关类型。

```rust
use eliteforge_agent_framework::{CapabilityPackManager, InstallPolicy};

let manager = CapabilityPackManager::new("./agent-data/capabilities")?;
// public_key: 宿主已核验发布者的 Ed25519 公钥，类型 [u8; 32]。
manager.trust_key("publisher", public_key)?;
manager.install_file("./order-pack.zip", InstallPolicy::Signed)?;
let selected = manager.select(
    "company.orders", &"=1.0.0".parse()?, "customer-support",
    "config-v1", serde_json::json!({}),
)?;
let builder = builder.capability_pack(selected);
```

ZIP、包 ID、配置 schema 必须与实际发行包一致。`Signed` 验证来源，不自动授予贡献权限。可用 `contributions(CapabilityContributionSelection)` 限定插件/实现/页面/MCP/Skills；再按安装后的 ID 配置 AgentSelection。不要为了加载失败自动降成 Development。

1.1.0 起安装包按 `platform` / `runtime` 分三层：`declarative`（`platform: "any"`、无 backend，仅 manifest + skills/界面声明）、`wasm`（`platform: "any"`、`backend.kind = "wasm"`，由启用 `wasm-runtime` feature 的 WASI Preview 2 沙箱执行）与 `native`（`platform: "<os>-<arch>"`、`backend.kind = "native"`，选中需要它的贡献时启动独立后端）。旧的不带这两个字段的 manifest 仍合法。`http_tools`、声明的 `mcp` 集合分别由宿主安装的 HTTP 声明工厂、MCP 声明工厂物化为工具；`LocalFirstCapabilityPack` 默认包含两者。字段、校验和沙箱权限见[三层能力包与 MCP 声明](capability-tiers.md)。

纯 Skills/静态资源不必有后端。Tron 能力包界面通过 `tron/surfaces.json` 声明原生插槽或整页 iframe，经受权限约束的 `ctx.api.request/stream`（或 iframe 的 `window.tronPage`）访问白名单业务路由；不能把宿主密钥放进界面。详见 [Tron 原生插槽与能力包界面声明](tron-surfaces.md)。

```mermaid
flowchart LR
    Z[签名 ZIP] --> M[Manager 安装与版本校验]
    M --> S[select 具体版本与贡献]
    S --> F[Framework 安装适配器]
    F <-->|版本化 RPC| B[包后端进程]
    P[能力包插槽界面] <-->|ctx.api / 白名单路由| H[宿主 UI]
```

安装新版本不会修改当前 Framework。切换时构建候选 Framework、验证 Agent、排空旧执行后发布，再关闭旧 Framework。恢复任务需要旧包版本/pin 时保留它；代码回滚不自动回滚业务数据。

面向 Tron 提供菜单或插槽页面时，必须遵守主技能的菜单编码硬约束，并读取 [Tron 导航契约](tron-navigation.md) 与 [Tron 原生插槽声明](tron-surfaces.md)。通用能力包校验不会替代 Tron 对大写下划线编码、布局引用及资源重名的校验。

## 9. 可观测与界面

官方包的 OTel 默认使用宿主全局 provider；需要指定 provider 时：

```rust
use eliteforge_agent_capability_official_local_first::telemetry::{TelemetryConfig, TelemetryPlugin};
// traces / metrics 分别是宿主初始化的 TracerProvider / MeterProvider。
let telemetry = TelemetryPlugin::new("app.telemetry", &traces, &metrics, TelemetryConfig::default())?;
let official = official.telemetry(telemetry);
```

exporter、采样和 SDK provider 生命周期由宿主负责；先关 Framework，再 flush/shutdown provider。不要记录密钥或未经授权的完整模型输入。需要采集/查询服务时另配 `official-plugin-otel-collector`，不是仅安装 TelemetryPlugin 就自动部署 collector。

需要查询已持久化的遥测时，可安装 `eliteforge_agent_official_plugin_storage_local::TelemetryStoragePlugin`（或直接用 `SqliteTelemetryStore`）；它从 `framework.services()?.get::<TelemetryStoreService>()` 暴露 `TelemetryStore`。`query_trace_records` / `query_root_spans` 按 `TelemetryRecordQuery`（属性、排除项、谓词、关键词、`contains_span`、排序与分页）返回带 `TelemetryRollup` 的记录，另有 `distinct_span_attributes` 与 `ancestor_spans`。tenant、workspace 等归属属性由宿主写入并在查询前做授权过滤。

A2UI 需增加 `eliteforge-agent-official-plugin-a2ui`。客户端确认支持对应版本和 catalog 后，装配和请求如下：

```rust
use eliteforge_agent_official_plugin_a2ui::{
    A2uiPack, A2uiRunOptions, A2uiClientCapabilities,
    A2UI_SKILL_NAME, VERSION, MINIMAL_CATALOG_ID,
};
let builder = builder.capability_pack(A2uiPack::new()?);
let selection = AgentSelection {
    tool_providers: Some(vec!["agent.a2ui".into(), "skills.default".into()]),
    context_sources: Some(vec!["agent.a2ui".into(), "skills.default".into()]),
    skills: Some(vec![A2UI_SKILL_NAME.into()]),
    ..Default::default()
};
let mut request = RunRequest::new("chat-1", "用表单收集订单反馈");
request.extensions.insert(A2uiRunOptions {
    capabilities: A2uiClientCapabilities {
        version: VERSION.into(), catalog_ids: vec![MINIMAL_CATALOG_ID.into()],
    },
    owner_agent_id: "support-agent".into(),
});
```

不要同时安装 A2uiPack 与同一 A2uiPlugin。上述能力声明必须来自真实客户端支持情况，不能为了让工具出现而伪造协商结果。前端通过宿主 API 展示 surface、提交 action；宿主校验归属、版本和重复提交。AG-UI 传输事件，A2UI 定义界面数据，两者都不会自动创建 HTTP 路由或前端页面。

## 10. Git 平台连接器

增加 `eliteforge-agent-connector` 和所需的 `official-plugin-connector-github/gitlab/gitee`。连接器是宿主可调用的远程平台能力；以 GitHub 为例：

```rust
use eliteforge_agent_connector::{Connection, Credential, ConnectorProvider};
use eliteforge_agent_official_plugin_connector_github::GitHubProvider;

// token_bytes 来自宿主已认证用户的秘密存储，类型 Vec<u8>。
let remote = GitHubProvider.connect(&Connection {
    id: "my-github".into(), provider: "github".into(),
    endpoint: "https://api.github.com".into(),
}, Credential::new(token_bytes)).await?;
remote.check().await?;
let repositories = remote.repositories();
```

具体 Reader/Writer 能力为 Option，先确认支持再调用。平台依赖、endpoint 与账号由宿主选择；GitHub 这一实现要求 GitHub.com API，不要用它连接任意 GitLab/Gitee 地址。若要开放给模型，使用连接器工具适配并绑定 `ConnectionResolver` 的访问控制；不把任意 URL/token 作为模型工具参数。

这些接口处理远端仓库、任务和评审，不替代本地 git、worktree、终端和文件工具。写请求结果不明时报告不确定并查远端状态，不能无条件重试创建操作。
