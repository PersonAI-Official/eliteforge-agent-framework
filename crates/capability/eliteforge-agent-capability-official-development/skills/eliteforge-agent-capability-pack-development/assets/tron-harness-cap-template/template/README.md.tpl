# __PACK_ID__

这是由 `tron-harness-cap-template` 生成的 Tron 能力包项目（运行层：`__RUNTIME__`，初始版本：`__PACK_VERSION__`，目标 Framework：`^1.2.0`）。项目可以独立维护，不依赖模板仓库。

骨架生成后，先根据用户需求填写业务工具、插槽界面、技能说明、导航、MCP / HTTP 工具配置和资源，再校验与构建。示例工具与概览插槽仅用于起步，不能当作业务需求已完成。

```text
manifest.json         包身份、描述、分类、版本与贡献声明
skills/               Agent 技能和参考资料
native/               仅 native（Tier 3）：Rust 原生工具及 Framework backend 入口
wasm-src/             仅 wasm（Tier 2b）：wasm32-wasip2 组件源码（编译产出 wasm/*.wasm）
ui/client.js          原生插槽入口（ES module，export apply(ctx)）
ui/client.css         插槽样式（复用宿主主题变量）
tron/surfaces.json    界面插槽声明（11 个标准插槽）
tron/navigation.json  菜单与领域编码
tron/agents.json      可选：专属内部 Agent（--with-agent 时生成）
tron/avatars.json     可选：可选智能体头像（--with-avatars 时生成）
avatars/              可选：头像图片资源（--with-avatars 时生成）
mcp/                  MCP 服务配置及接入说明
resources/            随包分发的资源
scripts/              校验、编译和打包脚本
```

需要 Node.js 22+；`native` 需要 Rust 2024 工具链及当前平台编译工具，`wasm` 需要安装 `wasm32-wasip2` target（`rustup target add wasm32-wasip2`），`declarative` 只需 Node.js 22+。在项目根目录执行：

```sh
make doctor
make install
make lint
make build
```

没有 GNU Make 时，可分别执行 `node scripts/project.mjs doctor`、`install`、`lint`、`build`。`declarative` 与 `wasm` 生成跨平台 `universal` ZIP；`native` 需在各目标平台原生构建。保留首次安装生成的 `Cargo.lock`，后续使用锁定依赖。

将 `output/` 下生成的 ZIP 导入 Tron「设置 → 能力包」，启用后分配技能和工具权限。在导航领域选择本包即可打开 `overview` 页面插槽；顶栏会出现示例操作按钮。

界面由 `tron/surfaces.json`（version 1）声明，入口 `ui/client.js` 导出 `apply(ctx)`，用 `ctx.slots.register(surfaceId, Component)` 注册组件。组件只能使用宿主 `window.__TRON_UI_RUNTIME__` 提供的 React（不要打包第二份 React，也不要相对 import 或加载远程脚本），并用 `ctx.api.request` / `ctx.api.stream` 访问白名单路由、用 `ctx.events.subscribe` 订阅 `tool.completed` 等 SSE 事件。`surfaces.json.permissions` 必须同时列入 `manifest.permissions`；首次访问 `host.*` 路由时宿主会弹窗确认。生成器默认提供 `overview`（`page`）与 `topbar-action`（`topbar.action`）两个 surface；可继续添加 `sidebar.widget`、`right-panel.tab`、`chat.tool-card` 等 11 个插槽。

可选扩展：
- **专属内部 Agent**：生成时加 `--with-agent` 生成 `tron/agents.json`（最多 8 个，默认 `isolatePackCapabilities: true`），最终编码为 `pack-<sanitized-packId>-<code>`，从 `ctx.packAgents[].code` 读取。
- **可选智能体头像**：生成时加 `--with-avatars` 生成 `tron/avatars.json` 与 `avatars/default.svg`（最多 64 个，持久化 ID 为 `pack:<packId>/<id>`，支持 png/jpg/jpeg/gif/webp/svg/ico，单文件 ≤ 2 MiB）。
- **声明式 HTTP 工具**：在 `manifest.json` 顶层 `http_tools` 中声明，无需原生或 WASM 二进制；每个声明应显式填写 `operationKind`（`query` / `command`）。
- **MCP 服务**：维护在 `mcp/servers.json`，支持 `fallback_url`、`elicitation`、`skills` 与 `auth`（`none` / `bearer_static` / `external_account` / `mcp_oauth`）。

```mermaid
flowchart LR
    S[修改源码及声明] --> C[校验和可选编译]
    C --> Z[带 SHA-256 校验清单的 ZIP]
    Z --> I[Tron 导入]
    I --> E[启用和授权]
    E --> A[Agent 技能和工具 / 原生插槽界面 / 专属 Agent / 头像]
```

版本升级需同时修改 `manifest.json` 和对应的 `Cargo.toml`（`native/Cargo.toml` 或 `wasm-src/Cargo.toml`）。`make build VERSION=x.y.z` 仅接受与清单相同的版本，不改写源码。已有同名 ZIP 不会被覆盖，重新构建前移动归档或执行 `make clean`。`make deploy` 在没有配置发布目标时明确报错。

当前 ZIP 未签名，供 Tron 的开发包导入流程使用。打包只收集声明资源和编译产物，不会自动发布到能力中心。
