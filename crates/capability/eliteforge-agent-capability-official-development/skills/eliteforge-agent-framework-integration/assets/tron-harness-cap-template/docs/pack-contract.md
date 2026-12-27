# 能力包约定

`manifest.json` 位于 ZIP 根目录，使用 `manifest_version: 1`。版本遵循 SemVer；模板默认 `framework: ^1.1.0`（`platform` / `runtime` / `http_tools` 等 1.1.0 字段要求这个最低版本），Rust 依赖固定到包含 1.1.0 manifest 字段的 Framework 提交 `b18622621e1303aaafa60cb83f945335b2ba5d04`。每次升级 Framework 都应重新校验生成包。模板生成的是 Tier 3 原生包；`make build` 会在归档 manifest 中写入 `platform` 与 `runtime`。

```mermaid
flowchart LR
    T[完整模板和包 ID] --> S[独立项目源码]
    S --> C[静态校验与可选 Rust 编译]
    C --> Z[manifest + 内容 + checksums.json]
    Z --> I[Tron 导入或能力中心分发]
    I --> E[启用与 Agent 资源授权]
```

## 文件和分发

- 包 ID 使用小写字母、数字、点和连字符；ID 确定包身份，升级保持不变。
- `resources` 列出文件，不能填写目录。`skills` 列出技能根目录。
- 打包器只收集声明的资源、技能目录及原生程序，不打包项目源码、凭据、缓存或整个工作目录。声明路径不得越界或经过符号链接。
- `checksums.json` 为除自身之外每个文件记录 SHA-256。输出为未签名的开发归档；它可经 Tron 当前导入流程校验，不代表具有发布者签名。
- 原生 ZIP 只适用于文件名和 manifest 标注的当前操作系统、架构。分别在目标平台构建；不要将 macOS 程序重命名为 Windows 或 Linux 程序。WSL2 使用 Linux 构建，操作 Windows 桌面需单独设计桥接。

## 运行层与 manifest 字段

Framework 1.1.0 在 `manifest_version: 1` 下以可选字段加入三层能力包模型：

| 层 | `platform` | `runtime` | `backend` |
| --- | --- | --- | --- |
| Tier 2a 纯声明 | `"any"` | `"declarative"` | 必须省略（仅 manifest + skills + 界面声明，可声明 `mcp`/`oauth2_providers`/`http_tools`） |
| Tier 2b WASM 沙箱 | `"any"` | `"wasm"` | `{"kind":"wasm","module":"wasm/x.wasm","wit_version":"1.0.0","limits":{"memory_mib":64,"fuel":10000000,"timeout_ms":30000}}` |
| Tier 3 原生 | `<os>-<arch>` | `"native"` | `{"kind":"native","executables":{...},"args":[...]}`，`executables` 非空 |

- `platform` 取 `"any"` 或 `<os>-<arch>`：`os` 为 `macos`/`windows`/`linux`/`wsl`，`arch` 为 `aarch64`/`x86_64`。`platform` 与 `runtime` 必须同时出现或同时省略；两者都省略的旧 manifest 仍然合法。
- 模板生成的 native 包在 `make build` 时才写入 `"platform": "<os>-<arch>"` 与 `"runtime": "native"`；`backend.executables` 的键是旧 `platformKey` 形式的 `<arch>-<os>`（如 `aarch64-macos`），与 `platform` 的 `<os>-<arch>` 是两个维度，不要混写。
- 校验：`declarative` 不得有 `backend`；`wasm` 必须有 `kind: "wasm"` 的 `backend`、`module` 为安全相对路径且以 `.wasm` 结尾、`wit_version` 非空、`memory_mib` 1–256、`fuel`/`timeout_ms` 大于 0；`native` 必须有具体 `platform`、`backend` 为 native（`kind` 可省略）且 `executables` 非空。WASM 包由 `eliteforge-agent-capability-wasm-sdk` 编写为 `wasm32-wasip2` 组件，宿主必须以 `wasm-runtime` feature 编译才能执行；本模板不生成该形态。旧的 `backend` 无 `kind` 写法（如 `tron.computer-use`）继续兼容。`make lint` 与 `make build` 按 `backend.kind` 分派：`native` 校验并编译 `native/`，`wasm` 只校验 `platform`/`runtime`/`backend.module` 与资源清单后直接归档（不需要 `native/` 目录），没有 `backend` 的声明式包只做静态校验。

## 界面插槽

界面声明写入 `tron/surfaces.json`（version 1），菜单写入 `tron/navigation.json`。旧的 `tron/pages.json` 已移除，不再解析。生成器默认产出两个插槽：`overview`（`slot: "page"` 的原生组件）与 `topbar-action`（`slot: "topbar.action"`），并在导航中把 `PackPage.pageCode` 指向 `overview`。启用后在 Tron 导航领域选择本包。

- `entry`：`ui/client.js`，单个 ES module；`export function apply(ctx)` 后用 `ctx.slots.register(surfaceId, Component)` 注册 `tron/surfaces.json` 中声明的 surface。React 只能来自 `window.__TRON_UI_RUNTIME__.React`，**不要打包第二份 React**，不要相对 import 或远程脚本。
- `style`：可选 `ui/client.css`；颜色使用宿主 `--color-*` 变量。
- 11 个插槽：`page`、`sidebar.widget`、`topbar.action`、`right-panel.tab`、`bottom-panel.tab`、`shell.overlay`、`workspace.home`、`settings.page`、`chat.composer.action`、`chat.tool-card`、`chat.message.action`。`chat.tool-card` 用 `matchTools` 匹配本包工具（`http_tools[].name` 不是工具身份，不能用于 `matchTools`）；`chat.message.action` 用 `messageRoles` / `placement`；`right-panel.tab` 用 `scopes`。
- 界面所需权限写入 `surfaces.json.permissions`（`tools.call`、`backend.call`、`agent.read`、`host.*`），并且必须同时在 `manifest.permissions` 中声明；`host.*` 首次调用由宿主弹授权框。
- 可选整页隔离：`mode: "iframe"` 仅用于 `page`，并声明自己的 `entry`（如 `ui/details.html`）；允许普通 `<form>`（无 `action`/`method`），仍拒绝外部提交；通过 `window.tronPage` 使用 `request`/`stream`/`context`/`setPageContext`/`openSession`/`openAssistant`。
- 界面资源（包括 iframe 的 `entry` 与素材）必须位于 `ui/`、逐项列入 `manifest.resources`、不得越界或含符号链接；界面资源合计 ≤ 16 MiB，`entry` ≤ 4 MiB，`style` ≤ 1 MiB。

可选 `tron/agents.json` 声明本包专属内部 Agent：`version: 1`，最多 8 个，`code` 匹配 `^[a-z0-9_-]{1,32}$` 且包内唯一；Tron 生成的最终全局编码是 `pack-<sanitized-packId>-<code>`（包 ID 中的 `.` 等字符替换为 `-`，超过 64 字符时截断并加哈希后缀），不要手工拼写，前端从 `ctx.packAgents[].code` 读取实际值。默认 `isolatePackCapabilities: true` 让本包工具与技能不自动进入其他通用 Agent。声明后也须列入 `manifest.resources`。

## 导航编码与升级

菜单和领域编码均须原样匹配 `^[A-Z0-9_]{1,64}$`。合法示例为 `COM_EXAMPLE_ASSISTANT_OVERVIEW`；`com.example.assistant.overview`、`assistant-overview`、` overview ` 都不合法。Tron 会比较规范化结果与原值，大小写或首尾空白不同也会拒绝导入。

`layouts` 的键对应本包领域编码，`menuCode` 对应本包菜单编码，非空 `parentMenuCode` 指向同一布局中的 `Group`。同一布局内菜单不可重复，`position` 是非负整数，同一父节点下不能重复；深度不得超过目标 Tron 的配置。领域和菜单 `name` 均需非空 `zh-CN`、`en-US`。

`PackPage.pageCode` 对应本包 `tron/surfaces.json` 中某个 `slot: "page"` surface 的 `id`，surface ID 使用 `^[A-Za-z0-9_-]{1,64}$`，不要将菜单编码规则套到 surface ID。能力包导航不接受 `Internal`（内置页面），也不能引用内置微件。`sidebar.widget` 微件用 `menuType: "Widget"` 声明：`pageCode` 必须原样写 `pack:<packId>/<surfaceId>`（`surfaceId` 是本包 `slot: "sidebar.widget"` 的 surface），`url` 省略或为 `null`。声明 `tron/navigation.json`、`tron/surfaces.json` 和界面资源到 manifest 的 `resources`，否则宿主不会读取这些声明。

修复已发布包时保持包 ID，递增 manifest 的语义版本，重新生成 ZIP 和校验和；仅改 ZIP 文件名不算升级。若需修复旧编码，核对已安装布局与全部引用。实际导入还会检查与既有领域/菜单的归属冲突；Framework 安装器通过不代表 Tron 导航校验通过，启用后菜单展示与跳转仍需实机确认。

## 工具和 MCP

原生 backend 通过 Framework SDK 的 `TypedBackend`、`BackendResource` 和 stdio 协议实现，stdout 只用于协议或显式的 `catalog` 命令。示例工具是无副作用的 echo。增加业务工具时同时更新目录描述和执行实现；需要宿主服务时复用 SDK 的上下文，不另建 Agent 循环或绕过权限。

`manifest.tools` 是展示元数据，不能单独提供执行器。原生构建从程序的 `catalog` 输出生成目录，避免手工维护两份工具定义。每个自研工具的 `ToolDescriptor` 必须显式指定 `.with_operation_kind(ToolOperationKind::Query)`（纯读取/列表/检索）或 `.with_operation_kind(ToolOperationKind::Command)`（写操作、副作用、启动进程或持久化记录），不得留空默认为 `Unknown`；仅转发外部未声明只读提示的工具（如缺失 `readOnlyHint` 的上游 SDK/MCP）时保留 `Unknown`。

MCP 声明维护在 `mcp/servers.json`，初始为空数组；打包器将其合并到归档 manifest。提供的示例使用 HTTP 服务。若自行添加 stdio MCP，`program` 必须是包内可执行程序路径，并在 `resources` 中列出；不能直接写 `node`、`npx` 或主机绝对路径。外部服务的连通性、身份配置和工具权限在 Tron 中确认。

`manifest_version: 1` 的 `mcp[]` 支持以下可选声明字段（写法见 `template/mcp/README.md` 与 `mcp/servers.json`）：

- `fallback_url`：无头/非交互运行的回退端点（如 Google `/mcp/v1self`），可绝对或相对主 URL。
- `elicitation`：`"auto"`（默认）/`"disabled"`/`"fallback_on_headless"`。
- `skills`：`{"enabled": true}`（默认启用，请求 SEP-2640 `io.modelcontextprotocol/skills`）。
- `auth`：`{"kind":"none"}`、`{"kind":"bearer_static"}`、`{"kind":"external_account","accountKind":"...","scopes":[...]}` 或 `{"kind":"mcp_oauth","scopes":[...],"resource":"https://...","clientId":"..."}`。`auth` 只描述绑定策略，凭据仍由宿主保管；`accountKind`、`clientId` 是 camelCase。

没有官方远程 MCP 的 REST 服务可在 manifest 顶层声明 `http_tools`（默认空数组）由 Framework 内置的声明式 HTTP 工厂物化为工具，无需编译或 sidecar。每个声明包含 `id`、`name`、`method`（`GET`/`POST`/`PUT`/`PATCH`/`DELETE`）、`urlTemplate`（HTTPS）、`allowedHosts`（精确 host 白名单）、`inputSchema`、`queryMapping`/`bodyMapping`（`input` 或 `constant` 二选一）、`headers`、`responseLimitBytes`（默认 1 MiB，上限 16 MiB）、`operationKind`（`query`/`command`，必须显式声明；非只读方法禁止依赖默认 `query`）及可选 `credential`（`external_account` 或 `variable`）。`external_account` 的 `accountKind` 必须在 `external_accounts` 中声明且 `scopes` 为其子集。模型不能选择目标主机；重定向禁用、私网/元数据地址拦截、凭证仅在宿主最后一跳注入。完整字段与校验见 framework-integration 技能的 `references/capability-tiers.md`。在 Tron 中，`http_tools` 的 `credential` 与实际账号连接同样由宿主管理。

## 校验边界

`make lint` 检查模板约定、声明路径、技能、能力包的 `tron/surfaces.json` 字段、权限子集与界面资源引用；`make build` 对 `native` 包编译 sidecar 并打包，对 `wasm` 与声明式包只做静态校验后直接归档。打包不会启动 Tron、联系 MCP 服务或发布文件。需要验证宿主兼容性时，在技能的 `assets/tron-harness-cap-template` 目录执行 `cargo run --locked --bin validate-pack -- /absolute/path/package.zip`（该目录自己的 `Cargo.toml`/`Cargo.lock` 也固定到同一 Framework 提交），它调用真实 Framework 安装器并使用临时目录，不启用包。最终插槽展示、授权和真实业务调用仍需在 Tron 中验收。
