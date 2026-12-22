# 官方工具与 Skills

本章沿用入门程序的官方包依赖。`official` 是构造中的 `LocalFirstCapabilityPack`，最终传给 `builder.capability_pack(official)`。`selection` 用于 `framework.agent(selection)`。

## 1. 读取工作区文件

```rust
use eliteforge_agent_capability_official_local_first::tools::FileSystemToolsConfig;
use eliteforge_agent_framework::AgentSelection;

let official = official.read_only_filesystem(
    FileSystemToolsConfig::new("./workspace").with_max_read_bytes(64 * 1024),
);
let selection = AgentSelection {
    tool_providers: Some(vec!["framework.filesystem.readonly.tools".into()]),
    ..Default::default()
};
```

先由宿主创建/确定 `workspace`。文件工具参数使用相对根目录路径；普通静态配置拒绝 `..`、绝对路径和符号链接。模型可以读取、列目录和搜索，但不能写入。

要开放写入，额外调用 `.write_filesystem(FileSystemToolsConfig::new("./workspace"))`，并将 `framework.filesystem.write.tools` 加入同一 `tool_providers` 列表。不要用新的 selection 覆盖已有的业务工具选择。

| 模型工具 | 使用方法 | 返回值需要检查什么 |
| --- | --- | --- |
| `fs_read_text` | `items: [{path|fileRef, startLine?, endLine?, maxBytes?}]`，单项也用数组 | 实际返回范围、截断与内容；`fileRef` 分块流式走 `FileReferenceReader::read_range`，到 `endLine`/`maxBytes` 早停；附件不授予工作区编辑凭证 |
| `fs_write_text` | `items: [{path, content, mode}]`；mode 必填 create/overwrite/append | 按输入顺序的逐项结果；独立批量允许部分成功 |
| `fs_apply_patch` | `items: [{mode, ...}]`；每项用 `mode: text` 配合 path/oldText/newText，或 `mode: patch` 配合 Begin Patch 内容 | status、受影响路径、diff 和冲突原因 |
| `search_grep` / `search_glob` / `search_path` | 传查询及根内范围；`search_grep` 可改用 `fileRef`（与 `root` 互斥）直接检索 offloaded_output / session_attachment；有 nextCursor 可续页 | complete、limitReason、truncated |

这是破坏性协议更新。不要调用 `fs_apply_unified_patch`，不要传 `expectedVersion`/`expectedVersions` 或旧 action/target 参数。text 模式要求非空 oldText，默认唯一精确匹配；多处替换必须同时给出 replaceAll=true 与准确 expectedCount。patch 模式可选 cwd/dryRun，不接受 text 模式参数；移动文件使用 `*** Update File: 旧路径` 加下一行 `*** Move to: 新路径`。授权或路径变化导致未执行时先核对当前状态，再发起新调用。

`fs_apply_patch` 与其他文件工具一致使用 `items` 批量入口，单项也必须包装成数组；每项独立校验和执行。同一文件的多个写项会因重叠被拒绝；同一文件的多处修改应写成一个 `mode: patch` 项，在同一个 `*** Update File: 路径` 块下按文件顺序列出多个 `@@` hunk。该 patch 项在同一文件租约下整次提交，任一 hunk 冲突都会回滚，不会留下逐项执行的半完成状态。一个 patch 信封内不要为同一路径重复写多个 Update File 块。

```json
{"items":[{"path":"a.txt","content":"A","mode":"create"},{"path":"b.txt","content":"B","mode":"create"}]}
```

```json
{"items":[{"mode":"text","path":"src/main.rs","oldText":"old","newText":"new"}]}
```

```json
{"items":[{"mode":"patch","patch":"*** Begin Patch\n*** Update File: note.txt\n@@\n-old\n+new\n*** End Patch"}]}
```

创建要求目标不存在；覆盖已有文件和删除要求完整且未过期的读取基线；移动要求源版本未变、目标不存在；追加在锁内写入最新的已有内容。局部修改的旧文本与上下文必须实际读过。整文件哈希变化后仍可在最新内容上精确匹配，保留其他主体的无关修改；缺失或歧义才要求重读相关片段。dryRun 不授予读取凭证。

文件工具共享 `coordination::FileCoordinationBackend` 单实例扩展，默认使用进程级共享的 `LocalFileCoordination`。能力包可通过 `file_coordination_pack(Arc<dyn FileCoordinationBackend>)` 注册后端；重复注册在装配时报错，显式后端故障不退回本地。后端负责租约与读取状态，编辑器负责哈希、精确匹配、暂存和回滚。

宿主每轮通过 `FileCoordinationIdentity(FileSubject { security_domain, session_id, task_instance_id })` 提供可信主体；同一任务续跑使用相同身份，子任务必须不同。省略身份的独立集成采用保守的 run 级隔离。通过 `FileSystemToolsConfig::with_coordination_root(root, storage_namespace, workspace_id)` 配置工作区身份；不同 worktree 使用不同 ID，同一共享存储的不同挂载使用同一 ID。revision 只使读取凭证失效，不改变同文件锁身份。

本轮只提供本地后端。未来 Redis 能力包必须实现状态、条件更新、租约校验/续期/丢失通知，不能只替换 mutex。租约 token 不代表普通文件系统支持 fencing。结果可能为 notApplied/applied/rolledBack/indeterminate；结果不确定时核对路径，禁止盲目重放。这不是跨进程、跨文件原子可见或断电恢复事务。会话/任务关闭时调用后端 invalidate 清理凭证；路径锁只覆盖参与协调的文件工具，不覆盖 Shell 或外部程序。

## 2. 执行命令

```rust
use eliteforge_agent_capability_official_local_first::tools::{FileSystemToolsConfig, SystemCommandConfig};
let official = official.system_commands(
    SystemCommandConfig::new()
        .with_directory_scope(FileSystemToolsConfig::new("./workspace"))
        .with_timeout(std::time::Duration::from_secs(30)),
);
```

Agent 选择 `framework.system-command.tools`。命令权限由宿主工具策略和审批链路控制；`SystemCommandConfig` 不再提供旧的命令名白名单配置。`SystemCommandConfig::new()` 不是安全沙箱，不应直接用于未受信任用户。

模型入口 `command_exec` 只接收一个完整 `command` 字符串，由宿主 Shell 解释命令串联、管道、重定向和含空格路径。底层 `CommandRequest`／`invocation(command, Some(args))` 仍支持直接程序加独立参数，供能力包和内部调用使用；不要把这个旧接口重新暴露成模型字段。需要展示给模型的 schema 更窄时，可用 `ToolDescriptor::with_model_input_schema`，执行和校验仍使用完整 schema。

需要持续终端时，从 `eliteforge_agent_capability_official_local_first::tools` 导入终端类型和装配函数，构造共享 `PtyService` 并用 `pty_pack(service)` 安装。宿主终端 UI 和 Agent 复用同一个 service，关闭由其 owner 管理。每轮工作目录/权限变化的应用使用 `scoped_local_tools_pack(provider, service)`：`LocalToolScopeProvider` 从已认证的运行上下文返回授权快照；同一 revision 不能表示不同授权。不要让模型提交 root 后直接作为授权目录。

## 3. 接入 MCP

不为 MCP 已有工具再写一层 `Tool`。下面连接一个宿主已经安装的 stdio 服务；路径需要替换成真实可执行文件：

```rust
use eliteforge_agent_capability_official_local_first::mcp::{McpConfig, McpToolsPlugin, McpTransport};

let mcp = McpToolsPlugin::new(
    "orders.mcp",
    McpConfig::new("orders", McpTransport::Stdio {
        program: "/opt/order-service/bin/order-mcp".into(),
        args: vec!["--stdio".into()],
        env: Default::default(),
        current_dir: None,
        inherit_env: false,
    }),
);
let official = official.mcp(mcp);
```

在 `AgentSelection.tool_providers` 中加入 `orders.mcp`。服务运行所需环境通过 `env` 显式传入；关闭环境继承后不要依赖 shell 初始化脚本。连接已有 HTTP 服务时改为：

```rust
let transport = McpTransport::StreamableHttp {
    url: "https://your-mcp-service.example/mcp".into(),
    headers: Default::default(),
};
```

该 URL 是示意值，替换为用户的真实服务；认证 header 由宿主秘密配置注入。构建 Framework 会连接 MCP，stdio 会启动进程。多个 MCP 插件使用不同 ID 与命名空间。

构建后可由宿主查看真实工具目录：

```rust
use eliteforge_agent_capability_official_local_first::mcp::DiscoverMcpTools;
let tools = agent.execute(DiscoverMcpTools { plugin_id: "orders.mcp".into() }).await?;
for tool in tools { println!("{} -> {}", tool.id, tool.call_name); }
```

再按返回的内部 ID 收紧 `selection.tools`，不要猜测 MCP 的调用名和 ID。仅提供 resources 的 MCP 不会自动变成系统提示；宿主按资源工具/上下文需求接入。

## 4. 让 Agent 使用本地 Skills

目录结构：

```text
company-skills/
└── order-review/
    ├── SKILL.md
    └── references/
        └── policy.md
```

`SKILL.md` 最少包含：

```markdown
---
name: order-review
description: 查询订单并按售后规则判断是否需要人工处理。
---
先用 lookup_order 查询真实状态，再按 references/policy.md 的规则处理。
缺少订单号时向用户询问，不编造状态。
```

配置来源并完成三项选择：

```rust
use eliteforge_agent_capability_official_local_first::skills::{FileSystemSkillsConfig, SkillsPlugin};
use eliteforge_agent_framework::AgentSelection;

let official = official.skills(SkillsPlugin::filesystem(
    FileSystemSkillsConfig::new()
        .without_system_directory()
        .with_local_directory("./company-skills"),
));
let selection = AgentSelection {
    tool_providers: Some(vec!["skills.default".into(), "shop.orders".into()]),
    context_sources: Some(vec!["skills.default".into(), "shop.instructions".into()]),
    skills: Some(vec!["order-review".into()]),
    ..Default::default()
};
```

没有订单包时删去两个 `shop.*` 项，并相应修改技能中的业务工具说明。

第一次模型输入含技能摘要；模型按需 `skill_load` 读取正文，`skill_read_resource` 读取 `references/policy.md`。来源已安装、技能名已授权、工具 Provider 已选择、目录上下文已选择，这四步缺一不可。`allowed-tools` 不会自动授予权限；技能里的脚本不会自动执行。

## 5. 随业务包发布 Skills

在业务 crate 的 `skills/order-review/` 中放入上述文件。`Cargo.toml` 同时声明：

```toml
[build-dependencies]
eliteforge-agent-core = { path = "../eliteforge-agent-framework/crates/framework/eliteforge-agent-core" }
```

`build.rs` 完整内容：

```rust
fn main() { eliteforge_agent_core::capability_skills_build!(); }
```

包入口改为 `.skills(eliteforge_agent_core::capability_skills!())`；宿主 builder 配置 `.capability_skills_root("./agent-data/resources")`。只用内嵌来源时，官方包的 Skills 可改为 `SkillsPlugin::sources_only()`，避免额外扫描目录。Agent 的技能名、Provider 和上下文选择仍需要显式配置。

产品如果有“技能管理中心”，安装时还要遍历实际选中的包及其子包，读取 `CapabilityPack::registry_skill_sources()` 同步名称、来源、版本与资源。运行时 Provider 注册不会自动写入产品数据库，也不会自动给产品中的 Agent 分配技能。

## 6. Web、Media、Discovery

在官方包的 Cargo 依赖中加 `features = ["web", "media", "discovery"]`。按需使用，不必全部启用：

```rust
use eliteforge_agent_capability_official_local_first::{
    web::{WebToolsPlugin, WebFetchConfig}, media::MediaToolsConfig,
};
let official = official
    .web(WebToolsPlugin::new().fetch(WebFetchConfig::restricted(["docs.rs"])))
    .media(MediaToolsConfig::new("./workspace"));
```

Agent 分别选择 `framework.web.tools`、`framework.media.tools`。搜索还需 `.search(backend)`；只有 fetch 配置不会凭空产生搜索服务。Media 提供根目录内图片/PDF 读取，不等于浏览器自动化。

`MediaToolsConfig` 默认对本地文件/附件返回零复制延迟引用（`local-media:`），仅在视觉模型调用前由 `MediaHydrator` 按需解码；需要回退为直接返回 Base64 时调用 `.with_inline_base64(true)`。按会话动态切换工作区根目录的宿主，应向 `FrameworkBuilder` 安装 `scoped_local_media_resolver(base_config, scope_provider)`，并装配 `tools::tool_output_offload_pack(ToolOutputOffloadConfig::default())`（`LocalFirstCapabilityPack` 默认包含）。该插件会在 `64 KiB` 文本阈值（或 `ToolOutputOffloadConfig::max_tokens` 近似 token 阈值）与 `0` 字节内存 Base64 媒体阈值下自动转存至 `ArtifactStore`（`offloaded_output` 引用）、提供 `framework.context.artifact-offload`（统一读取入口 `session_file_read`，隐藏 legacy alias `artifact_read`），并在视觉模型请求前统一水合延迟媒体，而 AG-UI 与历史记录仅保留公开 URL 与元数据。自动转存的会话级 FIFO 配额由 `ToolOutputOffloadConfig::auto_artifact_quota` 配置（默认 64 MiB / 64 个文件）。

工具太多时，把 Provider 交给 Discovery，而不是同时直接安装：

```rust
use eliteforge_agent_capability_official_local_first::{
    discovery::ToolDiscoveryPlugin, web::{WebToolsPlugin, WebFetchConfig},
};
let discovery = ToolDiscoveryPlugin::new().provider(
    WebToolsPlugin::new().fetch(WebFetchConfig::restricted(["docs.rs"])),
);
let official = official.tool_discovery(discovery);
```

此时只选择 `framework.tools.discovery`；模型先看见 `tool_search`、`tool_schema`、`tool_execute` 三个基础入口。`tool_search` 只返回调用名和描述摘要，`tool_schema` 按精确调用名返回执行时使用的完整 schema（批量工具带 `items` 包装，单项工具保持原结构），`tool_execute` 执行网关后的工具。这里的 Web Provider 不再通过 `.web(...)` 安装第二次。发现只改变已授权工具的可见性，不扩大权限。

需要让少数已授权工具直接出现在模型工具列表中时，在 `RunRequest.extensions` 放入运行级白名单。白名单按稳定工具 ID 选择暴露方式，不注册执行器、不授予权限；未准入、隐藏或撤权的工具不会被暴露：

```rust
request.extensions.insert(eliteforge_agent_core::NativeToolWhitelist::new()
    .with("system.command.exec"));
```

原生工具仍走同一 binding、权限、审批、批量拆解和审计链路，调用时沿用 `{"items":[...]}` 契约（单项工具除外）。白名单默认为空，网关工具列表保持“三个基础入口 + 白名单中可用的原生工具”的确定性排序。

### 命令输出、游标与文件捕获

`command_exec` 默认只返回 stdout/stderr 各 16 KiB 的初始预览（首屏截断时为首尾 Head + Tail，见下），即使进程已完成也不能直接当作全量。`stdout` / `stderr` 是结构化页对象：

| 字段 | 含义 |
| --- | --- |
| `content` | 本页 UTF-8 文本 |
| `headPreview?` | 仅当命令已结束且该路输出超过 16 KiB 的截断首屏：流开头最多 4 KiB 的 UTF-8 文本（与 `content` 的尾部不重叠） |
| `headPreviewBytes?` | `headPreview` 覆盖的从字节 0 开始的原始字节跨度（≤ 4096）；普通游标读或整条流可一次返回时省略 |
| `pageStartCursor` | 本页首个字节的流内游标；`pageStartCursor = 请求 cursor + droppedBytes + omittedPrefixBytes` |
| `nextCursor` | 下一页游标，即本页返回内容的结束位置 |
| `endCursor` | 整条流的绝对结束游标，**不是本页末尾** |
| `hasMore` | `nextCursor < endCursor` |
| `droppedBytes` | 自请求游标起已被环形缓冲**永久淘汰**的字节数（`retainedStart - 请求 cursor`，未淘汰时为 0）；仍缓冲但被省略的字节不计入这里 |
| `omittedPrefixBytes` | `pageStartCursor` 之前仍留在缓冲里的字节，等于 `pageStartCursor - retainedStart`（Head + Tail 首屏下包含已由 `headPreview` 展示的开头部分）；或游标落在 UTF-8 标量中间时跳过的 1–3 字节对齐。普通页边界读取为 0，仍可用更小游标读到 |
| `returnedBytes` | 本页实际消费/返回的字节跨度：`nextCursor - pageStartCursor`；**不是** `content.length`（无效 UTF-8 经有损替换后 content 可能更长） |
| `remainingBufferedBytes` | `endCursor - nextCursor`，`nextCursor` 之后仍缓冲的字节数 |
| `captureStatus` / `captureError` | `running`、`eof`、`read_error`、`drain_timeout`；不要用进程退出状态替代采集状态 |
| `fileCapture?` | 存在捕获时的元数据，见下 |

**首屏 Head + Tail 预览**：命令已经结束且某一路输出超过 16 KiB 时，`command_exec` 的初始页返回 `headPreview`（流开头最多 4 KiB）与 `content`（保留缓冲中最后最多 12 KiB 的**纯连续尾部**，按 UTF-8 标量边界对齐），两者合计 ≤ 16 KiB（`headPreviewBytes + returnedBytes ≤ 16384`）。`content` 仍是纯连续尾部切片：`pageStartCursor` 指向尾部起点，`nextCursor=endCursor`、`hasMore=false`、`remainingBufferedBytes=0`；`droppedBytes` 只统计被环形缓冲淘汰的字节（`retainedStart`，≤64 KiB 输出为 0），`pageStartCursor` 之前仍缓冲的字节（含 `headPreview` 覆盖的开头段）记在 `omittedPrefixBytes = pageStartCursor - retainedStart`（20 KiB 输出：`headPreviewBytes=4096, pageStartCursor=8192, droppedBytes=0, omittedPrefixBytes=8192`；200 KiB 输出：`droppedBytes=retainedStart, pageStartCursor=192512, omittedPrefixBytes=53248`）。恒有 `pageStartCursor = 请求 cursor + droppedBytes + omittedPrefixBytes`，且 `headPreview` 与 `content` 不重叠。`headPreview` / `headPreviewBytes` 只在截断首屏出现，普通游标读（`command_exec_write`）与未超过 16 KiB 的流省略。游标读取仍是权威口径：用 `command_exec_write` 传 `stdoutCursor`/`stderrCursor`；传 `0` 从当前最早保留字节重新开始，传小于 `pageStartCursor` 的游标则从该位置（按保留窗口裁剪）读取，`omittedPrefixBytes` 指向的字节仍可这样读到。被环形缓冲淘汰的字节无法从内存恢复，`droppedBytes>0` 的游标读即不可恢复缺口。

**回读全量日志的两条路径**：`fileCapture.fileRef` 存在时，**全量回读或检索大日志必须使用 `session_file_read(fileRef)`（按 `nextOffset` 翻页）或 `search_grep(fileRef)`**；`command_exec_write` 只能访问最后 64 KiB 的尾部环形缓冲（`droppedBytes>0` 时开头已不在缓冲内），不要用 `command_exec_write(cursor=0)` 试图读全量。`command_exec_write` 只用于：向交互式进程写 stdin、轮询运行中任务，或读取该 64 KiB 尾部环形缓冲。

**回显收敛**：`command` / `args` 在 `command_exec`、`command_exec_write` 与任务摘要的返回结果中仅做回显：单字段最多 512 B，整个 `args` 最多 1 KiB；超出时按 UTF-8 边界截断并附 `…[N bytes omitted]`，`args` 多余参数折叠为单条 `…[N more args, M bytes omitted]`。截断只作用于模型回显 DTO，不影响进程实际执行与审计。

**翻页**：`command_exec_write` 的 `data` 省略或为空且 `closeStdin=false` 时是**纯读取**：不写 stdin，对运行中、后台（非交互）以及已结束的任务都可用。传 `taskId`、上一页的 `stdoutCursor`/`stderrCursor`（默认 0）、可选 `maxBytes`（1–65536，默认 16384）与 `waitMs`（0 或省略表示立即快照；正数等待到新输出或退出，最长 10 秒）。**不要用 `command_exec_stop` 翻页**：它总是请求终止进程，只用于停止任务；停止后也会返回一页输出。只有从游标 0 连续读取、所有页 `droppedBytes=0`、两路 `captureStatus=eof` 且 `hasMore=false`，才能确认拿到了完整环形输出；否则以 `fileCapture.fileRef` 指向的转存文件为准。

**文件捕获与自动溢出**：宿主须在运行扩展注入 `CommandOutputCaptureService(Arc<dyn CommandOutputCaptureProvider>)`；不提供时，显式 `captureToFile: true` 会在进程启动前报错。`SystemCommandConfig::with_auto_capture_overflow(true)` 开启自动溢出捕获，阈值由 `SystemCommandConfig::with_auto_capture_threshold_bytes(usize)` 配置，默认 16 KiB；`capturedBytes` 超过阈值才调用 `publish` 持久化。任务 id（`cmd-<uuid>`）在打开捕获前生成，也作为 `taskId` 返回。

```rust
#[async_trait]
pub trait CommandOutputCaptureProvider: Send + Sync {
    async fn create(
        &self,
        stream: &str,                   // "stdout" | "stderr"
        mode: CommandOutputCaptureMode,  // AutoOverflow | ExplicitCapture
        task_id: &str,                   // 已生成的 cmd-<uuid>
        run: &RunContext,
    ) -> Result<CommandOutputFile, ToolError>;
}

pub trait CommandOutputWriter: Write + Send {
    fn publish(&mut self) -> Result<CommandOutputPublish, String>;
}

pub enum CommandOutputPublish {
    Published(serde_json::Value),
    SkippedQuota,
}
```

- `ExplicitCapture`（`captureToFile: true`）：宿主写入用户可见的**会话附件**，`publish` 返回 `Published({"kind":"session_attachment","attachmentCode":"..."})`；建议用 `explicit_capture_file_name(task_id, stream)` 命名（`cmd-<任务 UUID 前 8 位>-<stream>.txt`）。
- `AutoOverflow`（自动溢出）：宿主**不得**创建会话附件，应写入会话级 `ArtifactStore` 自动转存，`publish` 返回 `Published({"kind":"offloaded_output","id":"<uuid>"})`。推荐调用 `ArtifactStore::put_auto_overflow(bytes, session, SessionAutoArtifactQuota::default(), cancellation)`（默认每会话 64 MiB / 64 个文件，超限 FIFO 淘汰）再以 `ArtifactMetadata.id` 构造 `fileRef`；配额不足（`ArtifactError::TooLarge` / `InvalidLimits`）时返回 `Ok(CommandOutputPublish::SkippedQuota)`，不要当成 `Err`。
- `create` 可以只创建临时 sink，`publish` 时才真正持久化；自动溢出流未超过阈值时工具会直接丢弃 writer 而不调用 `publish`。临时文件须在 drop 时清理，已发布文件沿用会话资源/自动转存的生命周期。

`fileCapture` 字段：`status`（`writing`、`saved`、`limit_exceeded`、`skipped_quota`、`write_error`、`publish_error`）、`capturedBytes`、`maxBytes`、`truncated`（`status == "limit_exceeded"`，即达到 `maxBytes` 被截断）、`savedBytes`（等于 `capturedBytes`）、`fileRef`、可选 `retrievalHint`（仅当 `fileRef` 存在）与 `error`。空流不生成 `fileRef`；自动溢出未超过阈值时整个 `fileCapture` 省略。`skipped_quota` 时 `fileRef` 为空、没有 `retrievalHint`，命令结果本身不受影响。`saved` 只代表发布成功；要求 `captureStatus=eof` 且 `capturedBytes == endCursor` 才能认定文件完整。

### 统一 fileRef 与 session_file_read

会话文件统一用 `fileRef` 表达为两种类型：

- `{"kind":"offloaded_output","id":"<uuid-v4>"}`：自动转存到 `ArtifactStore` 的工具输出（`command_exec` 自动溢出、单工具超 64 KiB 文本阈值、batch/轮次预算降级等）；不再叫 `artifact`。
- `{"kind":"session_attachment","attachmentCode":"..."}`：用户上传的聊天附件，或显式 `captureToFile` 生成的附件。

`session_file_read` 是统一读取入口：入参 `{fileRef, offset?(默认 0), maxBytes?(默认 65536，上限 131072)}`，返回 `{fileRef, sizeBytes, offset, returnedBytes, nextOffset, eof, encoding:"utf8"|"base64", content}`，按 `nextOffset` 翻页直到 `eof`。UTF-8 页以 `utf8` 返回（页尾拆分的标量留到下一页），非 UTF-8 页以 `base64` 无损返回。它**不接受** `workspace_path`，也不读工作区文件；工作区仍由 `fs_read_text` 负责。宿主应把 `session.file.read` / `session_file_read` 放入原生基础设施白名单（`session.file.read` 是工具 ID，`session_file_read` 是调用名）。

`offloaded_output` 读取必须做跨会话鉴权：用 `SessionLifecycleStore::has_artifact(session, artifact_id)` 校验当前 `RunContext.session_id` 加上受信任扩展 `AuthorizedArtifactSessions`（例如委派来源会话）中的会话，至少一个命中；缺失生命周期服务或查询失败按 fail-closed 处理，未命中统一返回“不存在/未授权”，不泄漏其它会话是否存在该 artifact。可用核心导出的 `artifact_access_granted(run, &dyn SessionLifecycleStore, artifact_id)` 做同口径判断。`session_attachment` 的鉴权交由宿主 `FileReferenceReader`（`run.extensions` 中的 `FileReferenceReaderService`）。宿主还需向运行扩展提供 `ArtifactStoreService`（类型来自 `eliteforge_agent_context_contracts`，能力包 `tools` 已重导出；`Arc<dyn SessionLifecycleStore>` 由框架在运行开始时注入，也接受 `SessionLifecycleStoreService`）。

旧模型入口 `artifact_read`（`{id, length, offset}`，仅 UUID）和 `chat_attachment_read_text` 降级为**隐藏 legacy alias**，内部转发到同一套鉴权与范围读；新会话默认目录不再列出它们，但已持久化历史会话与旧脚本仍可调用。不要在新文档或提示里引导使用它们。

转存后直接返回的 `retrievalHint` 形状固定为：

```json
{"tool":"session_file_read","toolId":"session.file.read",
 "arguments":{"fileRef":{"kind":"offloaded_output","id":"<uuid>"},"offset":0,"maxBytes":65536},
 "description":"Call session_file_read with this fileRef; continue with offset=nextOffset until eof."}
```

### fileRef 检索与 fs_read_text

`search_grep` 新增可选 `fileRef`（与 `root` 互斥）：对 `offloaded_output` 走 `ArtifactStore` + 同样的会话鉴权，对 `session_attachment` 走 `FileReferenceReader::read_range`；以 256 KiB 分块流式扫描（默认上限 32 MiB、15 秒、10000 条结果 / 2 MiB 行数据），无需把 20 MiB 日志整块读入上下文。`contextLines`（0–100）用流式上下文窗口附带前后行；`mode=content|files|count`，其中 `files` 在首个匹配后即停止扫描。content 行含 `path`、`line`、`byteOffset`、`text`、`textTruncated`、`isMatch`：`byteOffset` 是返回的 `text` 首字节的绝对偏移，可作为 `session_file_read` 的 `offset`；不超过 8 KiB 的行整行匹配且 `byteOffset` 等于行首。超过 8 KiB 的长行按至多约 80 KiB（64 KiB 步进 + 两侧各 8 KiB 重叠）的重叠窗口流式匹配：单次匹配文本不超过 8 KiB 时跨窗口/分块必能找到，超过该重叠的单个超长匹配可能漏检，`^`/`$` 只在真实行边界解释；命中后返回匹配位置附近至多 8 KiB 的 UTF-8 安全窗口（`byteOffset` 为该窗口起点、可能大于行首；`textTruncated` 表示窗口被裁剪），不会把整行缓冲进内存。结果同样使用 120 秒快照分页（`nextCursor`）；`complete` / `limitReason` 表示是否完整扫描，`scannedBytes` / `scannedLines` / `sizeBytes` 描述实际扫描量。`fileRef` 与 `root` 同时给出、非法 kind/id、无权或不存在都会明确报错。原有按 `root` 的忽略规则、glob 与分页行为不变。

`fs_read_text` 的 `fileRef` 分支（非 `workspace_path`）按 256 KiB 分块调用 `FileReferenceReader::read_range` **流式**渲染，不再先收集整文件：内存中只保留当前分块、受限的当前行前缀与返回内容；达到 `endLine` 或 `maxBytes` 输出预算耗尽（`truncated=true`）即停止读取，因此 `startLine=1,endLine=50` 不会读完大文件。首个 range 的 `size_bytes` 超过 `max_edit_bytes` 时在继续读取前报错。UTF-8 校验（跨分块保留不完整标量，非法 UTF-8 报错；只校验实际扫描到的字节，早停后未读部分不校验）、NUL 二进制拒绝、`\r\n` 行切分、`maxBytes` 的字符边界截断与 `startLine`/`endLine` 语义均与工作区读取一致。`workspace_path` 仍转换为普通工作区路径，行为（含 `version`/`totalLines`）不变；`fileRef` 读取**没有工作区编辑凭证**：`version` 为空字符串，`totalLines` 只是已扫描到的行数（早停或截断时是真实总行数的下界，只有扫描到 EOF 才等于全文件行数）。返回字段仍为 `content`、`startLine`、`endLine`（最后一条完整返回的行，截断行不计）、`version`、`totalLines`、`truncated`、`path`（fileRef 为 null）、`fileName`、`fileRef`。宿主 `FileReferenceReader::read_range` 应实现真正的范围读并返回 `ReferencedFileRange {name, reference, size_bytes, offset, bytes}`；缺省回退到 `read(offset + max_bytes)`，其 `size_bytes` 可能只是下界。

### 工具输出预算

模型可见的工具结果还受两层字节预算约束，由 `ToolOutputOffloadConfig` 配置：

- `batch_output_budget`（`BatchOutputBudget`，默认 64 KiB）：一个批量结果。
- `turn_output_budget`（`TurnOutputBudget`，默认 128 KiB）：一步内所有独立顶层结果合计。

超限时先将完整原始结果或各批量项转存到 `ArtifactStore`，模型看到等份额的有界预览，并带整批、单项或嵌套的 `fileRef` 与 `retrievalHint`；turn 预算从最大的输出开始降级，直到合计达标。`session_file_read` 的显式分页结果不按单工具阈值再次转存，但仍计入 turn 预算。宿主可提供自定义 `ToolOutputBudgetGuard`（经 `ToolOutputBudgetService` 安装）替换预算与转存策略；未安装 guard 时引擎按预算做结构化截断作为兜底。转存结果仍是 `offloaded_output`，按上面的 `session_file_read` 读取。
