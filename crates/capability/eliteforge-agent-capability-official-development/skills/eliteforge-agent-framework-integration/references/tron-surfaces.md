# Tron 原生插槽与能力包界面声明

本页仅适用于 Tron 宿主。能力包通过 `tron/surfaces.json`（版本 1）把原生 React 组件注册进 Tron 的 11 个标准插槽；需要强隔离或非 React 技术栈时，可改用整页 `iframe` 沙箱。旧的 `tron/pages.json` 解析路径已移除，不再兼容。

- 声明文件：`tron/surfaces.json` 必须列入 `manifest.json.resources`。
- 原生入口：`ui/client.js`（单个 ES module 文件，`export function apply(ctx)`），可选 `ui/client.css`。
- 可选声明：`tron/agents.json`（专属内部 Agent）、`tron/avatars.json`（可选智能体头像）、`tron/navigation.json`（菜单/领域）。
- 宿主实现参考（https://github.com/PersonAI-Official/Tron-Harness）：`tron-backend/src/application/agent/framework_runtime/host_surfaces.rs`、`host_agents.rs`、`host_avatars.rs` 与 `tron-frontend/src/domain/capability-ui/`。

## 1. `tron/surfaces.json`

```json
{
  "version": 1,
  "entry": "ui/client.js",
  "style": "ui/client.css",
  "permissions": ["tools.call", "agent.read", "host.tasks.read", "host.chat.run"],
  "surfaces": [
    {
      "id": "dashboard",
      "slot": "page",
      "mode": "native",
      "title": { "zh-CN": "番茄专注", "en-US": "Pomodoro Focus" },
      "icon": "timer",
      "keepAlive": true
    },
    {
      "id": "details",
      "slot": "page",
      "mode": "iframe",
      "entry": "ui/details.html",
      "title": { "zh-CN": "详情", "en-US": "Details" }
    },
    {
      "id": "topbar-pill",
      "slot": "topbar.action",
      "title": { "zh-CN": "番茄钟", "en-US": "Pomodoro" },
      "order": 10
    },
    {
      "id": "task-focus",
      "slot": "right-panel.tab",
      "title": { "zh-CN": "专注任务", "en-US": "Focus Tasks" },
      "scopes": ["global", "chat", "topic", "task"]
    },
    {
      "id": "tool-card",
      "slot": "chat.tool-card",
      "title": { "zh-CN": "番茄钟结果", "en-US": "Pomodoro Result" },
      "matchTools": ["pomodoro_start", "pomodoro_status"]
    },
    {
      "id": "note-action",
      "slot": "chat.message.action",
      "title": { "zh-CN": "记笔记", "en-US": "Save Note" },
      "messageRoles": ["user", "assistant"],
      "placement": "actions"
    }
  ]
}
```

### 顶层字段

| 字段 | 规则 |
| --- | --- |
| `version` | 必须为 `1` |
| `surfaces` | 数组，最多 32 项；`id` 在包内唯一且匹配 `^[A-Za-z0-9_-]{1,64}$` |
| `entry` | 原生模式必填；单个 JS 文件（`ui/` 下、以 `.js` 结尾、≤ 4 MiB），且已列入 `manifest.resources` |
| `style` | 可选；CSS 文件（`ui/` 下、以 `.css` 结尾、≤ 1 MiB），且已列入 `manifest.resources` |
| `permissions` | 可省略（等价于空数组）；每项必须是受支持的权限且不得重复；必须是 `manifest.permissions` 的子集（见第 6 节） |

### surface 字段

| 字段 | 规则 |
| --- | --- |
| `id` | 必填；`^[A-Za-z0-9_-]{1,64}$`，包内唯一；`page` 插槽的 id 同时是 `PackPage.pageCode` 的目标 |
| `slot` | 必填；只允许下表 11 个插槽 id |
| `mode` | `"native"`（默认）或 `"iframe"`；`iframe` 仅可用于 `page` 插槽，且该 surface 必须声明自己的 `entry`（如 `ui/details.html`） |
| `title` | 必填；`zh-CN` 与 `en-US` 都必须是非空字符串 |
| `icon` | 可选图标名（沿用宿主 `DynamicIcon` 名称） |
| `order` | 可选整数，默认 `100`；升序排列 |
| `keepAlive` | 可选布尔值；`page` 插槽切换 Tab 时保留状态 |
| `scopes` | 可选；只允许 `global` / `chat` / `topic` / `task`，用于 `right-panel.tab` 过滤 |
| `matchTools` | 只在 `chat.tool-card` 允许；非空数组，每项必须是本包工具身份：manifest `tools` 的 `descriptor.id` / `descriptor.call_name`；`http_tools` 的 `id` 或由 `callName`（缺省 `id`）清洗得到的调用名（**不含** `http_tools[].name`）；WASM 的 `${packId}__<tool>` 或 `wasm/${packId}/<tool>`；MCP 的 `mcp_<sanitizedServerCode>_<suffix>`（也可带 `tron.` 前缀）。MCP/WASM 工具名以 `GET /api/v1/capabilities/packs/{id}/tools` 返回的 `callName` 为准，不要手写 |
| `messageRoles` | 只在 `chat.message.action` 允许；取值为 `user` / `assistant` |
| `placement` | 只在 `chat.message.action` 使用；`"actions"`（默认）或 `"addon"` |

资源与安全边界：所有界面资源（包括 iframe 的 `entry` 与素材）必须位于包内 `ui/`，逐项列入 `manifest.resources`，不得越界或包含符号链接；界面静态资源合计不超过 16 MiB。宿主按 manifest 资源清单读取，`tron/surfaces.json` 本身也必须在 `manifest.resources` 中。

### 11 个插槽

| 插槽 id | 组合形态 | 宿主挂载点与说明 |
| --- | --- | --- |
| `page` | keyed | 路由 `/capability-pages/:packId/:surfaceId`；native 组件或 iframe 整页 |
| `sidebar.widget` | keyed | 侧栏微件；折叠态或 Flyout 由宿主包装，无需自报尺寸 |
| `topbar.action` | list | 顶栏操作按钮/实时状态胶囊 |
| `right-panel.tab` | keyed | 右侧栏 Tab，按 `scopes` 过滤并注入当前路由上下文 |
| `bottom-panel.tab` | keyed | 底部面板 Tab，与终端并列 |
| `shell.overlay` | list | 跨页面存活的悬浮层（可用 `ctx.ui.FloatingPanelFrame` 或自绘） |
| `workspace.home` | list | 无打开标签页时的起始页卡片/微件 |
| `settings.page` | keyed | 设置路由 `/settings/capability-pages/:packId/:surfaceId`，进入扩展设置分组 |
| `chat.composer.action` | list | 对话输入区工具栏；用 `ctx.chat.insertDraft` / `attachContext` 回填上下文 |
| `chat.tool-card` | chain | 按 `matchTools` 匹配本包工具，渲染富结果卡片；宿主自动附带「查看原始 JSON」回退 |
| `chat.message.action` | list | 消息级操作按钮或内联 addon，按 `messageRoles` / `placement` 过滤 |

`page` 插槽的 native 组件也可以挂到 `tron/navigation.json` 的 `PackPage` 菜单：`pageCode` 填该 `page` surface 的 `id`。

## 2. 原生入口 `ui/client.js`

原生包是一个 ES module 单文件，由宿主动态 `import()`；**不要 import React、不要打包第二份 React、不要使用相对 import 或 CDN**。宿主在全局只读冻结对象中提供唯一运行时：

```js
window.__TRON_UI_RUNTIME__ = {
  React, ReactDOM,
  jsxRuntime: { jsx, jsxs, Fragment },
  DynamicIcon,
  FloatingPanelFrame,
  version: 1,
}
```

`FloatingPanelFrame` 是宿主提供的可拖拽/缩放浮窗容器，既可从 `window.__TRON_UI_RUNTIME__.FloatingPanelFrame` 读取，也通过 `ctx.ui.FloatingPanelFrame` 暴露。

入口导出 `apply(ctx)`，用 `ctx.slots.register(surfaceId, Component)` 把组件注册到 `tron/surfaces.json` 声明的 surface（注册后返回 disposer；也可以依赖 loader 在包停用/卸载时自动回收）：

```js
export function apply(ctx) {
  ctx.slots.register("dashboard", Dashboard);
  ctx.onDispose(() => { /* 清理定时器、全局监听等；插槽注册由宿主自动回收 */ });
}
```

最小完整示例见生成器产出的 `ui/client.js`。组件收到以下 props：

```ts
{
  ctx: CapabilityUiContext;
  surface: CapabilitySurfaceDescriptor; // { id, slot, mode, title, icon?, order?, ... }
  locale: string;                        // 当前语言
  appearance: "light" | "dark";
  workspaceCode: string | null;
  active?: boolean;                      // page 插槽是否激活；keepAlive 后台页面为 false，此时不要继续写 pageContext
  scope?: string;                        // right-panel.tab 当前 scope
  route?: { pathname: string; search: string; sessionCode?: string; taskCode?: string; topicCode?: string };
  message?: ChatMessage;                 // chat.message.action
  toolResult?: { toolName: string; toolId?: string; callName?: string; args: unknown; result: string; message?: ChatMessage; toolCallId?: string; isError?: boolean; status?: string };
}
```

`ctx` 是每包一份且冻结的宿主观测面：

- `ctx.packId`；`ctx.locale`、`ctx.appearance`、`ctx.workspaceCode` 是实时 getter。
- `ctx.packAgents`：`tron/agents.json` 同步出的本包专属 Agent（含最终 `code`）。
- `ctx.slots.register(surfaceId, component)`：注册插槽组件；返回 disposer。
- `ctx.events.subscribe(listener)`：订阅本包 SSE（`tool.completed`、Sidecar 自定义 topic、`pack.invalidated`）；返回退订函数。一个 pack 只维护一条 SSE 连接，宿主负责断线重连。
- `ctx.api.request(path, init)` / `ctx.api.stream(path, init)`：**唯一**业务访问通道；只允许同源 `/api/v1/...` 白名单路由，自动注入凭据、语言、工作区。`request` 会解包 `ApiResponse.data`；`stream` 返回原始 `Response`（AG-UI/SSE）。
- `ctx.chat.openSession(code)`、`openAssistant({ prefill?, autoSend? })`、`insertDraft(text, mode?)`、`attachContext(context)`。
- `ctx.context.setPageContext(context | null)`：把当前界面上下文（`packId`、`surfaceId`、`summary`、`data`）并入对话的 `AgentPageContext`；卸载/切换时清空。
- `ctx.ui.toast(message, options?)`、`ctx.ui.confirm(message, options?)`、`ctx.ui.navigate(path)`、`ctx.ui.FloatingPanelFrame`（宿主浮窗容器组件）。
- `ctx.onDispose(fn)`：注册卸载回调；停用/卸载/升级/StrictMode 重挂载时按 LIFO 回收。定时器、订阅、全局监听应在此清理。

每个插槽组件由宿主独立包裹 `CapabilityErrorBoundary`：单个组件抛错只降级自身，不能拖垮主界面。原生组件在宿主 React 树中运行，安全边界依靠「显式安装 + 后端凭据隔离 + `host.*` 路由授权」。

### 调用本包工具与实时刷新

```js
const base = `/api/v1/capabilities/packs/${encodeURIComponent(ctx.packId)}`;
const { tools } = await ctx.api.request(`${base}/tools`);       // tools: [{ id, callName, ... }]
const tool = tools.find(item => item.callName === "pomodoro_start") ?? tools[0];
await ctx.api.request(`${base}/tools/${encodeURIComponent(tool.callName)}/invoke`, {
  method: "POST",
  body: { arguments: { message: "hello" } },
});
```

`tools` 接口要求声明 `tools.call`。Agent 或界面调用本包工具成功后，宿主的 SSE 会推送 `tool.completed`；`ctx.events.subscribe` 收到后刷新本地状态即可。Tier 3 Sidecar 的 `PageSession::publish` 自定义 topic 也走同一条 SSE。

> Tier 3 的 `/backend-call` 由宿主根据 `tron/surfaces.json` 构造 `PageDescriptor`（优先 `page` 插槽的 surface，其次任一 native surface，再其次第一个 surface；`manifest.pages` 不再是必需）。宿主通过 `PageSession::new_for_pack` 建立 `page.call` / `PageMessage` 会话，所以仅声明 surfaces 的包也能到达 `page.call`。注意 Framework 的 Tier 3 backend SDK `BackendServer` 只会处理 `manifest.pages` 中声明的 page id；sidecar 若要真正处理 `page.call`，仍需在 `manifest.pages` 声明相同 id（`manifest.pages` 是 Framework 的页面贡献字段，与已移除的 `tron/pages.json` 无关；`tron/surfaces.json` 只是 UI 声明），否则 SDK 可能返回 `unknown page`。

## 3. 可选整页 `iframe` 模式

`mode: "iframe"` 的 `page` surface 用自身 `entry` 指向一个 HTML 文件（如 `ui/details.html`），宿主把入口及其目录下已声明的资源以 base64 bundle 通过 `srcDoc` 注入沙箱：

- `sandbox="allow-scripts allow-forms"`、`referrerPolicy="no-referrer"`。
- CSP：`default-src 'none'; script-src nonce; style-src 'unsafe-inline'; img-src blob:; font-src blob:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'`。
- 允许普通 `<form>`（可不带 `action`/`method`，由页面 JS 的 `onSubmit` 处理）；仍拒绝 `action`、`method`、`formaction` 与服务端外发，外发请求被 CSP 拦截。
- 脚本通过 `window.tronPage` 与宿主交互：`context` / `onContext`、`request` / `stream`、`setPageContext`、`openSession` / `openAssistant`。语义与 `ctx.api` 相同，仍受路由白名单与权限约束。
- 不要生成远程脚本、CDN、ES module、动态 import、嵌套 iframe 或表单外发。

## 4. 可选 `tron/agents.json`

包可以提供最多 8 个专属内部 Agent。声明后 Tron 在 `reconcile_capability_resources` 中创建/更新平台内部 Agent（`CapabilityResource{kind:"agent"}`），启用时生效、停用时禁用、卸载时删除并释放归属；默认 `isolatePackCapabilities: true`，本包工具与技能不自动进入其他通用 Agent 的 `AllTools` / 全局技能池（显式按分类/工具授权仍可用）。

```json
{
  "version": 1,
  "isolatePackCapabilities": true,
  "agents": [
    {
      "code": "pomodoro-coach",
      "name": { "zh-CN": "番茄钟助手", "en-US": "Pomodoro Coach" },
      "description": { "zh-CN": "管理专注计时、休息节奏与复盘", "en-US": "Manages focus timers, breaks, and reviews" },
      "rolePrompt": "You are a focused Pomodoro assistant. Always use your bound pomodoro tools to inspect or update timer state.",
      "groupName": "Productivity",
      "bindPackTools": true,
      "bindPackMcp": true,
      "bindPackSkills": true
    }
  ]
}
```

- `code`：必填，`^[a-z0-9_-]{1,32}$`，包内唯一。Tron 生成的全局最终编码是 `pack-<sanitized-packId>-<code>`：`pack.` / `<packId>` / `<code>` 中的 `.` 等字符清洗为 `-`，总长超过 64 时截断并加哈希后缀；冲突则拒绝安装该包。不要手工拼写最终编码，目录/详情与前端 `ctx.packAgents[].code` 暴露的就是这个实际值，优先读取 `ctx.packAgents`。
- `name` 需要非空 `zh-CN`、`en-US`；`rolePrompt` 必填；`bindPackTools` / `bindPackMcp` / `bindPackSkills` 默认只绑定本包对应资源。
- `isolatePackCapabilities` 在提供 `tron/agents.json` 时默认 `true`。
- `tron/agents.json` 必须列入 `manifest.resources`。

## 5. 可选 `tron/avatars.json`

包可以贡献最多 64 个可选智能体头像（供用户在 Agent 配置中选择）。声明后 Tron 在 `reconcile` 阶段注册到头像目录，停用/卸载时自动移除；运行时按已安装 `checksums.json` 校验 SHA-256。

```json
{
  "version": 1,
  "avatars": [
    {
      "id": "default",
      "label": { "zh-CN": "默认头像", "en-US": "Default Avatar" },
      "file": "avatars/default.svg",
      "pixelated": false
    }
  ]
}
```

- `version`：必须为 `1`。
- `id`：必填，`^[a-z0-9][a-z0-9_-]{0,31}$`，包内唯一；持久化头像 ID 为 `pack:<packId>/<id>`。
- `label`：必填，包含非空 `zh-CN` 与 `en-US`（各 ≤ 60 个字符，无控制字符）；其它 locale 键也须 ≤ 32 字符且无控制字符。
- `file`：必填，安全相对路径，支持 `png` / `jpg` / `jpeg` / `gif` / `webp` / `svg` / `ico`，单文件 ≤ 2 MiB。
- `pixelated`：可选布尔值，像素风头像设为 `true`。
- `tron/avatars.json`（≤ 256 KiB）以及每条 `avatars[].file` 都必须列入 `manifest.resources`。

## 6. 权限

`tron/surfaces.json.permissions` 可声明下列界面权限，并必须同时列入 `manifest.permissions`：

| 权限 | 含义 |
| --- | --- |
| `tools.call` | 列出并调用本包工具（`/packs/{id}/tools*`） |
| `backend.call` | 调用本包 Tier 3 Sidecar（`/packs/{id}/backend-call`） |
| `agent.read` | 只读访问：`GET`/`HEAD` 的 `/api/v1/agents*`（不含 `/agents/runs`、`/agents/agui`）、`/api/v1/skills*`（另含只读查询 `POST /api/v1/skills/search`）、`/api/v1/models*`、`/api/v1/model-providers*`、`/api/v1/prompts*`、`/api/v1/mcp*` |
| `host.<area>.read` / `host.<area>.write` / `host.chat.run` 等 | 敏感宿主 REST 路由；前端首次调用会弹原生授权框，授权持久化在服务端 |

`manifest.permissions` / `surfaces.json.permissions` 的语法由 crate 根 `validate_permission_entry` 统一校验：条目不超 128 字节，不能含空白、控制字符或 `*` 通配符。`host.*` 必须是合法的 `host.<segment>(.<segment>)*`：段非空，仅小写 ASCII 字母、数字、`_`、`-`；空段、大写、空白都会被拒绝。其他已知命名空间（`http`、`variable`、`external_account`、`storage`、`log`、`tools`、`backend`、`agent`、`thread`、`context`、`estimator`、`model`、`conversation`、`extension`、`interaction`、`state`，以及单段 `output`）也必须使用数据驱动规则中的精确小写权限名——例如 `storage.read`、`tools.call`、`tools.list`、`tools.invoke`、`agent.spawn_child`——不能写通配符或拼写错误；未知命名空间仍按兼容性接受。前端 `capabilityRoutePermission(method, path)` 把路由映射为所需权限；未匹配路由直接拒绝。敏感 `host.*` 未授权时宿主打开确认框，同意后 `PUT /api/v1/capabilities/packs/{id}/permissions`，拒绝则抛出权限错误、不发起请求。不要在界面代码中自行保存或读取任何令牌，凭据只在宿主侧。

## 7. 导航

`tron/navigation.json` 的 `PackPage` 菜单 `pageCode` 填本包某个 `page` 插槽 surface 的 `id`（例如 `dashboard`），不要再引用已移除的 `tron/pages.json`。`PackPage` 路由统一为 `/capability-pages/{packId}/{surfaceId}`。

`sidebar.widget` 插槽通过 `tron/navigation.json` 中 `menuType: "Widget"` 的菜单配置：`pageCode` 必须原样写 `pack:<packId>/<surfaceId>`，`<surfaceId>` 必须是本包 `sidebar.widget` surface 的 `id`，`url` 省略或为 `null`；不能指向内置微件（`chat.projects` / `chat.directories` / `chat.recents`）或其他包。Tron 读取后会规范化为本包前缀。能力包导航也不接受 `Internal`（内置页面）类型。详细编码、布局与示例见 [Tron 导航契约](tron-navigation.md)。

## 8. 生成与校验

```sh
node "<pack-skill-dir>/assets/tron-harness-cap-template/scripts/tron-cap.mjs" create \
  --id com.example.assistant --name "示例助手" --runtime native --out ./example-assistant --with-agent --with-avatars
```

生成器维护在同级 `eliteforge-agent-capability-pack-development` 技能的 `assets/tron-harness-cap-template/` 中，支持 `--runtime native|wasm|declarative`、`--category`、`--with-agent`（`tron/agents.json`）与 `--with-avatars`（`tron/avatars.json`）。会产出 `tron/surfaces.json`、原生 `ui/client.js` + `ui/client.css` 与 `PackPage` 导航。生成项目的 `make lint` 会做静态校验（manifest/资源/技能/MCP/surfaces/agents/avatars/导航引用），`make build` 编译（如需）并生成最终 ZIP。完整宿主校验（`matchTools` 归属、权限、资源细节）仍由 Tron 安装/启用时执行；静态检查通过不等于已实机验收。
