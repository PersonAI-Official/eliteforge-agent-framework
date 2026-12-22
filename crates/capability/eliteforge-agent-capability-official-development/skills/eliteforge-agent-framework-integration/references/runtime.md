# 运行、交互与恢复

本章沿用已构建的 `agent`、`framework`，使用 `eliteforge_agent_framework::*`。`?` 片段位于返回 `Result` 的异步函数中。SSE 示例使用入门程序的官方包，JSON 示例增加 `serde_json = "1"`。

## 1. 普通请求与限制

```rust
let mut request = RunRequest::new("chat-1", "查询订单 A100");
request.limits.max_steps = 12;
request.limits.max_tool_calls = 20;
request.limits.max_parallel_tools = 1;
request.limits.max_context_tokens = 16_000;
request.limits.max_total_tokens = 60_000;
request.limits.max_model_output_tokens = 2_000;
request.limits.model_timeout = std::time::Duration::from_secs(60);
request.limits.tool_timeout = std::time::Duration::from_secs(30);
request.limits.run_timeout = std::time::Duration::from_secs(300);
let result = agent.run(request).await?;
println!("{:?}: {}", result.status, result.output);
```

这些值是应用示例，应按实际模型窗口和任务调整。计数的“无限”使用 `RunLimits::UNLIMITED_COUNT`；token 的“无限”使用 `RunLimits::UNLIMITED_TOKENS`。不要把 UI 的 0 当无限，`max_tool_calls = 0` 明确不允许工具。

同一 Agent 同一 Session 同时只运行一个请求，服务端排队或明确返回忙碌。不同 session_id 表示不同历史，但不等于不同访问权限。

## 2. 将 AG-UI 流送到前端

```rust
use eliteforge_agent_capability_official_local_first::agui::AgUiStream;

let (handle, mut stream) = agent.start_with_output::<AgUiStream>(
    RunRequest::new("chat-1", "查询订单 A100"),
)?;
let send = async {
    while let Some(frame) = stream.recv_sse().await? {
        // frame 已是 SSE 格式；在 HTTP handler 中写到响应 body。
        print!("{frame}");
    }
    Ok::<(), eliteforge_agent_capability_official_local_first::agui::ag_ui::Error>(())
};
let (result, sent) = tokio::join!(agent.wait(handle), send);
sent?;
let result = result?;
```

HTTP 层返回 `Content-Type: text/event-stream`，及时刷新。消费流和等待结果要并发进行。不能先完整 `wait` 再尝试消费有界通道；也不能只读流而丢弃 RunHandle。

页面断开是否取消任务由产品决定。需后台继续时，由后台任务持有 handle 并 `wait`，页面只持有 `handle.observe()` 返回的观察对象或宿主广播订阅；丢弃观察者不取消运行，丢弃拥有运行的 handle/wait future 会取消。

`AgUiOptions`（`AgUiPlugin::new(options)`）控制呈现流的 `capacity`（默认 256）、`max_event_bytes`（默认 1 MiB，范围 1 KiB–16 MiB）、`max_open_items`（默认 1024）、`include_reasoning`（默认 true）和 `include_error_details`（默认 false，失败仅给通用文案）。单个事件超过 `max_event_bytes` 时会先剥离媒体、截断展示文本（标记 `[truncated for presentation]`），仍放不下才以 `AGUI_EVENT_TOO_LARGE` 终止本次呈现流；队列满为 `AGUI_STREAM_OVERFLOW`。这些失败只关闭呈现流，不取消运行，事实结果仍以 `agent.wait` 与持久历史为准；截断后的展示内容也不能当作完整业务数据。

## 3. 原始事件流

不需要 AG-UI 时，使用框架事件：

```rust
use tokio::sync::broadcast::error::RecvError;

let mut handle = agent.start(RunRequest::new("chat-1", "你好"))?;
let mut events = agent.events(&mut handle)?;
let consume = async {
    loop {
        match events.recv().await {
            Ok(envelope) => if let AgentEvent::TextDelta(text) = envelope.event {
                print!("{text}");
            },
            Err(RecvError::Lagged(count)) => {
                eprintln!("有 {count} 条实时事件未收到，请用最终结果校正展示");
            }
            Err(RecvError::Closed) => break,
        }
    }
};
let (result, ()) = tokio::join!(agent.wait(handle), consume);
let result = result?;
```

第一次 `events(&mut handle)` 可取得启动时已缓冲事件；`subscribe(&handle)` 只订阅调用之后的新事件。它们都是实时通道，不保证永久回放。重连用持久历史或宿主实现的回放机制。

## 4. 追加指令与取消

```rust
let handle = agent.start(RunRequest::new("chat-1", "分析项目"))?;
let control = agent.control(&handle)?;
agent.steer(&control, "优先检查订单模块")?;
// 用户明确取消时调用：agent.cancel(&control)?;
let result = agent.wait(handle).await?;
```

服务端把 control 按 run/execution 存入内存表，让其他请求处理用户操作。`steer` 成功只表示入队，不中断已经发出的模型/工具调用。新执行或恢复需要新 control；取消不撤销已发生的业务副作用。

## 5. 人工问答

官方包已安装 Human 工具，Agent 在 `tool_providers` 中加入 `tools.human`。模型调用 `ask_user` 后，结果进入 `AwaitingInput`，交互已落库，本次 SSE 结束；等待期间无需保留模型请求。

`AwaitingInput` 也用于写操作审批，是正常的可恢复执行状态。持久化层保留目标原有状态；宿主根据待处理交互显示“等待回答”或“等待审批”，不能将其展示为用户暂停。提交答案只恢复原运行，不覆盖等待期间用户主动暂停或取消目标的决定。异常停止分别记录 `execution_failed`、`execution_cancelled`、`execution_exhausted` 或 `recovery_required`。

本地存储打开时会根据历史事件修正旧版将正常等待写成暂停的记录：必须匹配同一事务中相邻的自动暂停和 `AWAITING_INPUT` 结束事件，且没有后续目标修改或异常运行。修正只恢复目标状态并追加审计事件，不重放工具或自动启动运行。

宿主通过以下流程渲染和回答：

```rust
let pending = agent.pending_interactions("chat-1").await?;
// 根据 pending 中每项的 presentation / response_schema 渲染问题。
// interaction_id 与 answer_json 来自用户对该问题的实际提交。
let resume = agent.answer("chat-1", interaction_id, answer_json).await?;
let result = agent.run(resume).await?;
```

`interaction_id` 是保存的交互 ID，不是问题文案；`answer_json` 必须符合该交互的 schema。例如 ask_user 的选项回答为：

```json
{"answers":{"实际-question-id":{"option_id":"实际-option-id"}}}
```

自由输入用 `{"text":"用户答案"}`，跳过用 `{"skip":true}`，前提是该问题允许。先校验当前用户拥有 session 和 interaction，再调用 answer。不能把答案当新的普通 RunRequest 输入绕过原问题校验。

## 6. 写操作审批

无人值守运行可在首次执行前设置：

```rust
request.extensions.insert(eliteforge_agent_core::NonInteractive);
```

此限制按原生执行树继承，子运行不能通过自带 extensions 取消它。需要新审批的工具不会执行；`AwaitInput`、`RequestInput` 变成工具错误交给模型选择替代方案，sudo 密码输入也不会调用宿主密码提供器。已有显式审批不会被伪造或扩展。普通运行不设置此扩展，继续使用问答和审批契约。宿主应隐藏交互工具，并明确指示 Agent 自主选择合理假设；权限或凭据不足时如实报告阻塞，不向用户索取输入。

外部 CLI 同样支持无人值守。`CliExternalAgent` 继承 `NonInteractive` 后调用 `ExternalCli::with_non_interactive(true)`；直接使用 transport 的宿主需自行设置该选项。它会注入自主决策约束、关闭 stdin 人工输入（dsh 的 stdin 仅传任务），并禁用 dsh 问答工具。自动授权独立通过 `with_auto_approve(true)` 明确启用：Codex 使用 `--dangerously-bypass-approvals-and-sandbox`，dsh 使用 `--permission-mode danger-full-access --approval-policy never`，OpenCode 自动回复权限请求。前两者包含完整文件访问授权，宿主必须依据用户选择设置，不能仅因 `NonInteractive` 自动授予。OpenCode 权限回复失败会终止并返回错误，避免继续等待无人处理的审批。

下面完整策略针对内部工具 ID `shop.orders.update` 要求批准；其他工具正常放行：

```rust
use async_trait::async_trait;
use eliteforge_agent_core::*;

pub struct ApproveOrderWrite;
#[async_trait]
impl ToolPolicy for ApproveOrderWrite {
    async fn evaluate(&self, call: &ToolInvocationContext<'_>)
        -> Result<ToolPolicyDecision, AgentError>
    {
        Ok(if call.descriptor.id == "shop.orders.update" {
            ToolPolicyDecision::RequireApproval("确认修改订单？".into())
        } else {
            ToolPolicyDecision::Allow
        })
    }
}
```

安装 `.plugin(ToolPolicyPlugin::new("shop.approval", ApproveOrderWrite))`；Agent 可用 `tool_policies: Some(vec!["shop.approval".into()])` 明确选择。示例策略只有实际安装了对应写工具才会触发；订单模板只有查询工具。

审批提交 JSON 布尔值：

```rust
let resume = agent.answer("chat-1", interaction_id, serde_json::json!(true)).await?;
let result = agent.run(resume).await?;
```

批准绑定原始工具、参数和调用位置；恢复时仍检查工具与策略。拒绝用 `false`。不要用用户一句“同意”授权任意新工具调用。

```mermaid
stateDiagram-v2
    [*] --> Running: start / run
    Running --> AwaitingInput: 提问或审批，保存检查点
    AwaitingInput --> Running: answer 返回恢复请求
    Running --> Completed: 正常完成
    Running --> Interrupted: 取消、错误或进程中断
    Interrupted --> Running: 显式恢复已有 run
    Completed --> [*]
```

## 7. 重启后恢复

保存 `start` 返回的 `handle.run_id`，重启时使用同一数据库和兼容的能力配置重建 Agent：

```rust
let mut request = RunRequest::new("chat-1", "");
request.resume = Some(ResumeRequest { run_id, ..Default::default() });
let result = agent.run(request).await?;
```

`run_id` 是之前保存的真实 ID。等待问题的运行用上一节的 `answer` 生成请求；单传 run_id 不提供用户答案。相同答案可幂等提交，不同答案冲突。旧运行存在有效执行租约时先处理其生命周期，不能靠换 session ID 强行恢复。

恢复沿用预算和执行记录。工具可能“已发出但结果未知”，此时检查外部状态或业务幂等记录，不重跑整个原始用户请求。已完成运行返回保存结果。

## 8. 历史、删除与诊断

```rust
let runs = framework.runs()?.list("chat-1").await?;
let history = framework.history()?;
let page = history.read_session("chat-1", HistoryQuery::default()).await?;
```

先完成宿主授权再查询。Framework 没有持久化事件日志：`ef_messages` 与 `ef_tool_calls` 是界面展示与模型上下文的唯一数据源，会话状态本身就是记录。`page.records` 含步骤、消息与工具调用，`page.pending_interactions` / `page.active_runs` 供状态展示；SSE 仍是唯一的逐 token 实时通道，不要用历史模拟流式回放。

Token 明细来自步骤记录：`HistoryStep.usage` 给出输入/输出 token，`HistoryStep.detail`（`cached_input_tokens()` / `reasoning_tokens()`）给出供应商私有指标。界面上的用量面板请用批量聚合 `history.usage_summaries(&session_ids)`（会话级合计与最新一步，一次查询），不要分页拉取全部消息来求和。上下文预算与装配快照属于宿主业务数据，不要写入 Framework 事件。

批量组装会话投影时使用批量接口而不是跨库 JOIN：`sessions().get_sessions(&ids)`、`read_contexts(&ids, key)`、`find_active_goal_sessions(&ids)`，以及 `history.latest_non_summary_runs(&ids)`、`history.pending_interaction_counts(&ids)`，结果均按输入顺序返回、缺失项为 `None`。

删除普通对话轮次：

```rust
let history = framework.history()?;
let version = history.context_revision("chat-1").await?;
let new_version = history.delete_turn("chat-1", root_run_id, &version).await?;
```

`root_run_id` 来自要删除的真实轮次。要求会话空闲并匹配版本；逻辑删除把该轮消息移出后续模型上下文（`in_model_context = 0`）并失效摘要，不撤销外部操作。外部 Agent 原生上下文不能通过这个入口重建。

导入或派生会话历史（无执行过程）使用一次事务写入：

```rust
history.import_history(session_record, runs, RunRecords { messages, steps, tool_calls, interactions }).await?;
```

自定义 Loop 接入存储：`Checkpoint` 只是运行中的轻量游标（进入终态即删除，空闲时 0 行），消息、工具调用、步骤与交互通过 `StateStore::create/commit` 的 `RunCommitDelta` 与检查点同一事务提交；恢复时用 `history.run_records(run_id)` 读回记录。携带工具调用的助手消息先以 `in_model_context = false` 落库，待该批次全部工具的 `model_result` 写入后再置回 `true`，保证投影出的转录始终满足 `validate_messages`。

| 现象 | 按顺序处理 |
| --- | --- |
| 模型看不见工具 | 确认安装 → tool_providers 插件 ID → tools 内部 ID → 当前运行授权 |
| 技能不可用 | 来源中存在 → skills 名称 → skills.default 工具与上下文均选择 |
| 构建报重复服务 | 检查官方包是否已安装同模型/唯一存储；改包配置替换 |
| 同名 Rust 类型不兼容 | `cargo tree -d` 检查混用 Git/path/registry 或不同 revision |
| Busy | 仍有运行、未消费 handle 或操作；先完成/取消并等待 |
| 上下文超限 | 检查模型窗口、输出预留、Data 块预算和历史 reducer |
| SSE 缺少事件 | 处理 Lagged，用最终结果与持久历史修正，不重放业务工具 |
| 关闭后后台任务还存在 | 核对 Framework close、插件 on_shutdown、外部进程 owner |
