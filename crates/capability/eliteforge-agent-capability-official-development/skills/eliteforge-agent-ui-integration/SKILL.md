---
name: eliteforge-agent-ui-integration
description: "指导其他 agent 将 @personai/agent-ui-* npm 包接入 React/Vue、React Native 或浏览器应用，包括包选择、统一版本、样式、ChatAdapter、A2UI action、消息交付文件、MCP 交互卡片、Composer 回调和终端 transport；也用于从本地链接迁移到 npm。"
metadata:
  version: 1.0.42
---

# EliteForge Agent UI 对接

让宿主通过公开 npm 包使用 Agent UI，由宿主负责业务 API、鉴权、持久化和运行控制。此 skill 用于消费组件；修改公共组件主题时再使用主题 skill。普通接入不需要修改或发布 Agent UI 本身。

## Output Path

1. 用户指定的宿主项目及模块路径优先。
2. 未指定模块时，沿用宿主的依赖清单、锁文件、UI 入口、adapter/transport 与样式目录；不要创建另一套平行应用。
3. 接入代码属于宿主项目，公共库缺陷在 Agent UI 仓库修复。不要编辑 `node_modules`、复制渲染器源码或建立隐式 `.agent-deps/agent-ui` 链接。

## 工作流程

1. 检查宿主框架、构建工具、已有 UI/设计系统、所需功能及已安装包。按[包与安装](references/packages.md)选择所需包，核对目标版本的 `exports`、`peerDependencies` 和类型声明。源码分支中的新 API 不代表已在 npm 发布。
2. 通过公共 npm 安装同一个明确版本的全部 Agent UI 依赖，并更新锁文件。当前已发布的基线版本为 `1.0.0-preview.47`；本文标注“自 `1.0.0-preview.43` 起”等具体版本起点的接口均以该版本为起点，并已包含在当前基线中。`latest` / `next` 都是可移动标签，不要假设它们指向该版本，以 `npm view ... dist-tags` 的实际结果和精确版本为准。用户另定版本时先核对该版本元数据。
3. 显式导入对应样式；评估全局主题对宿主的影响。只通过公开导出、属性、插槽、CSS 变量和主题挂点扩展。
4. 按所需模块读取[宿主运行契约](references/host-contracts.md)，实现 adapter/transport/回调。先用 mock 验证 UI 可以，但交付时必须区分 mock 与真实后端的验证结果。
5. 运行宿主已有类型检查、构建及相关检查，检查浏览器真实交互和资源释放。仅在用户要求时新增测试代码。

## 接入边界

- React Composer 提供可选的命令建议回调 `onCommandSelect(exactEnter)`（自 `1.0.0-preview.41` 起包含）。仅在完整命令独占输入框且按 Enter 时参数为 true。同步返回 true 消费命令并保留前文与焦点，返回 false 沿用文本插入。异步任务由宿主处理。

- React/Vue 共享 core 数据契约，但组件属性和事件语法各不相同；核对对应包类型，不能把 React 回调名直接套到 Vue。
- `ChatRuntimeWindow` 管理会话与运行状态；宿主完全控制状态时使用 `ChatPanel`，浮窗使用 `ChatWindow`。只需输入区时选择独立 `Composer`，无需引入聊天运行时。
- 不把宿主实体直接强转成公共类型；保留稳定 ID、错误代码、AbortSignal 和运行身份。断开流观察不等于停止 Agent，停止必须走后端 `stopRun`。
- 运行失败通知可显示宿主诊断：在终止 `RUN_ERROR` 事件上附带 `diagnostic: { traceId, href }`，chat-core 校验后带到 `runError` notice；`href` 必须是同源绝对路径。React/Vue 用 `workRailLabels.notices.traceId(traceId)` / `viewTrace` 翻译，React 可用 `renderRunNoticeExtra(notice)` 追加内容。诊断来自事件，`HistoryRun` 不携带 trace，刷新后的入口需宿主自行提供。
- 失败通知只来自真正失败的运行：历史里仅 `HistoryRun.status === "Failed"` 的 `error` 会生成失败通知与错误详情；手动停止的运行（`Interrupted`，或 `AGENT_CANCELLED` / `AGENT_RUN_STOPPED` / `CANCELLED` 的 `RUN_ERROR`）显示停止状态，不算运行失败。`historyRunFailure(run)` 与 `isChatCancellationError(raw, code)` 可供宿主复用同一判断。该修复从 `1.0.0-preview.43` 起提供。
- 消息操作行可由宿主追加按钮：React 的 `ChatPanel` / `ChatRuntimeWindow` 使用 `renderMessageActions(message)`，Vue 使用 `#messageActions="{ message }"` 作用域插槽，React Native 的 `ChatPanel` / `MessageList` / `MessageBubble` 也使用 `renderMessageActions(message)`。React/Vue 在每条非工作过程消息的复制按钮之后渲染（React Native 在气泡下方），Web 节点复用 `ef-chat__icon-button` 保持悬停与图标尺寸一致（自 `1.0.0-preview.41` 起包含）。
- 聊天扩展挂点（自 `1.0.0-preview.43` 起）：`chat-core` 导出 `ChatToolResultRenderContext`（`toolName`、`toolId?`、`toolCallId?`、`args?`、`result`、`isError?`、`status?`、`message?`）与 `ChatMessageAddonContext`（`message`、`isStreaming?`、`processMessage?`）。React `ChatPanel` / `ChatRuntimeWindow` 提供 `renderToolResult(context, defaultView)` 与 `renderMessageAddon(context)`；前者在工具完成且有结果时调用，`defaultView` 是内置 `<ToolResultView />` 元素（`chat-react` 与 `chat-vue` 都导出 `ToolResultView`），返回非空节点即自动显示在工具卡标题行下方（无需手动展开），未命中工具返回 `null` 以保留原有可展开操作详情；后者在每条经 `ChatBubble` 渲染的普通消息（含 `SYSTEM` 通知消息；工作过程消息、异步任务通知与交互回执除外）操作行之后渲染。Vue 使用 `#tool-result="{ ...context, defaultView }"`（别名 `#toolResult`，驼峰优先；`defaultView` 为 VNode）与 `#message-addon`（别名 `#messageAddon`，驼峰优先）插槽，并支持 `#message-actions` 作为 `#messageActions` 的小写别名。`ChatRuntimeSubmitter` 新增 `insertDraft(text, mode?: "append" | "replace"): void`：React 通过 `submitterRef`，Vue 的 `ChatRuntimeWindow` 通过模板 ref（`defineExpose`；Vue 的 `ChatRuntimeSubmitter` 仅暴露 `insertDraft`）调用，`append` 在现有草稿与插入文本之间没有空白边界时补 `\n`，不发送消息。详见宿主运行契约。
- 消息批注：`ChatMessage.annotations` 保存用户所选原文与评论。React/Vue 的 `ChatRuntimeWindow` / `ChatPanel` 提供 Web 的划线选择、编辑与待发送批注（`pendingAnnotations` / `onPendingAnnotationsChange`）；React Native 的 `ChatPanel` / `MessageList` 只展示消息上已有的批注，用户消息显示批注计数，并只在所属轮次的最终答复末尾列出未内联引用（`#chat-annotation-<id>`）的批注标签。`chat-core/headless` 导出平台无关的 `chatAnnotationsByMessage`、`chatAnnotationAnswerMessageIds`、`chatAnnotationTooltip`、`chatAnnotationForHref`；`annotationLabels` 和 `formatAnnotationCount(count)` 可覆盖文案，`MessageBubble` 单独使用时传入 `annotations` 和 `showAnnotationCitations`。RN 的批注展示自 `1.0.0-preview.43` 起提供。
- A2UI 的协议 `version` / Catalog ID 与 npm 包版本不同；协议字段必须符合包内 schema，不得替换成 npm 版本号。A2UI 不自动发送网络请求或恢复审批。
- 交付文件走 `ChatMessage.artifacts`（`version: "v1"` 的扁平 `items`），UI 不接收文件路径或 `source`。React/Vue adapter 实现 `artifactAction` / `artifactContentUrl` 并可按需声明 `supportsArtifacts`；`actions` 是权威列表，前两个动作以内联纯图标按钮展示（首个为主按钮，悬停或键盘聚焦时显示文案，其余动作进入保留文字的溢出菜单）；未知版本、畸形载荷或空 `items` 不渲染。RN 使用 `ArtifactList`，预览只能由宿主提供；状态用 `artifactStates` 表达，失败重试重复上次动作。Web 端纯图标按钮与 tooltip 样式自 `1.0.0-preview.43` 起提供。
- MCP 交互卡片（自 `1.0.0-preview.46` 起提供，`1.0.0-preview.47` 完善）：`chat-react`、`chat-vue` 与 `chat-react-native` 均提供纯展示组件 `McpElicitationCard` 与 `McpStepUpAuthCard`，`chat-core`（含 `/headless`）导出表单 schema 解析/校验、URL 校验与默认文案工具；Agent UI 不承担 MCP 协议、后端 hub、API 提交、toast 或外部浏览器打开，全部由宿主负责。详见宿主运行契约。
- A2UI 每条消息包含 `version` 和一个操作，`surfaceId`、`components` 放在操作对象内。`1.0.0-preview.4` 支持 `TextField.placeholder` 字符串/路径绑定；启用时必须核对前后端 Catalog 和渲染版本，不将提示作为字段值。
- A2UI Surface 展示消息沿用所属运行的状态，不独立代表执行中。`1.0.0-preview.4` 修复 Surface 缺少历史记录导致已完成运行持续显示“工作中”的问题；验收时同时检查历史恢复与真实执行中的状态。
- 浏览器终端通过宿主 PTY 服务工作，不在前端创建 shell。服务端凭据、模型密钥和权限判断留在服务端。
- 浏览器终端活动区使用原生 `<details>`：思考、工具组和单个工具在运行中即可展开/收起，流式事件只更新内容，不重置用户选择的展开状态，运行结束也不自动折叠；展开后显示工具参数与已返回结果。此行为从 `1.0.0-preview.31` 开始提供。
- React Native 宿主使用 `chat-react-native` + `a2ui-react-native` + `chat-core/headless`，不从 `chat-react` 或 CSS 入口取样式。`1.0.0-preview.38` 起，`chat-react-native` 的 `ChatPanel` / `MessageList` / `MessageBubble` / `WorkRail` / `ToolCard` 与 `chat-react` 保持同一转录与工作轨逻辑：区分 `provenance.sender.kind === "SYSTEM"` 系统通知与人类消息、`AsyncTaskNoticeNativeCard` 折叠 `command_completion` / `ChildRunCompletion` / `ThreadAwaitingAnswer`、按 `historyWorkGroups` 与 `buildTranscriptWorkTimeline` 渲染 `HistoryWorkRail` / `AguiRunWorkRail` / `ToolGroupCard` / `ReasoningCard` / `WorkTodoCard` / `WaitingRail`、隐藏空历史过程消息，且 `ToolCard` 支持 `nested`/`compact`/子代理派发与 `labels.tool.completed`/`running` 模板、展开只显示操作字段；`chat-core/headless` 导出 `workTodos`、`workClock`、`messageProvenance`、`compaction`、`composerLabels`、`toolActionSummary` 与 `asyncTaskNotice`。审批/问答用 `ApprovalCard`，A2UI 用 `ChatA2uiSession` 水合状态。RN `Composer` 与 React/Vue 使用同一 `draft/onDraftChange/onSend` 契约，并提供 `composerHeader`、`footerAddon`、`renderAttachmentControl`、`renderAttachment`、`renderSuggestion`、`styles` 扩展位（`ChatPanel` 已透传队列/附件/建议及等待交互时的 `disabledInputReason`）；附件选择、上传和图片压缩由宿主负责。RN 没有浏览器粘贴事件，宿主通过 `clipboard.readFile()` 注入剪贴板适配器，Composer 在附件按钮上提供长按粘贴，不单独占一个按钮；移动端剪贴板通常只支持一张图片或一个 URL。问答/审批卡片自带边框、圆角和内边距，宿主不要再包一层卡片；它应作为转录/消息列表的一部分按内容自然撑高，不要放进固定高度或嵌套 `ScrollView`，否则会出现内层滚动条、题头或确认按钮被裁切。提交后必须保留 `InteractionReceipt`（“已解答疑惑 / 已提供数据 / 已批准”胶囊），不要只删除待回答卡片；`ChatPanel` / `MessageList` 会自动用 `interactionMessages` 装饰，自行组装时也要传入已回答的 `ChatUserInputRequest`。

- `1.0.0-preview.8` 的 React/Vue 工作时间使用前端单调时钟每秒刷新，事件只提供首次历史基线；等待回答时暂停，回答确认后恢复。宿主须保留 `requestId`、`runId`、`status` 与 `answeredAt`，已回答请求不能继续显示为等待。详见宿主运行契约。

## 验收

- 所有已使用的 `@personai/agent-ui-*` 版本一致，锁文件解析到 npm tarball；`npm ls --all` 无缺失或无效依赖。
- 检查 manifest、lockfile、构建 alias、TS paths、安装脚本和 `.agent-deps`；实际安装路径不得指向本地 Agent UI 源码。检查嵌套依赖，不能只检查顶层版本号。
- 按本次接入范围验证：消息发送/恢复/停止、历史定位栏的默认显示与关闭、输入法与附件、A2UI action、主题切换、终端连接/resize/dispose；使用终端时另需在真实后端确认工具运行中可展开、工具结束但整轮未结束时仍可展开、新事件到达后已展开项保持打开，以及“终止会话”和资源释放无回归；未实现能力不要声明为支持。
- 汇报修改的宿主项目、分支、包版本、真实后端覆盖及未完成事项。安装成功、构建成功与端到端通过是不同结论。

## 维护依据

本 skill 由 Framework 的 `eliteforge.agent-development` 能力包统一维护，Agent UI 接口变更时同步更新。两个 references 的源码导航均相对于 Agent UI 仓库根目录，不是技能安装目录。skill 单独分发时，references 必须随附；仓库文档不可用时，以目标版本 npm 包的 README、导出和类型声明为准，缺少契约时再获取对应源码，不假定消费项目有本地源码目录。
