# 能力包约定

`manifest.json` 位于 ZIP 根目录，使用 `manifest_version: 1`。版本遵循 SemVer；模板默认 `framework: "^1.2.0"`（兼容校验也接受 `^1.1.0`），Rust 依赖固定到 GitHub `https://github.com/PersonAI-Official/eliteforge-agent-framework.git` 的 `tag = "1.2.0"`。每次升级 Framework 都应重新校验生成包。

```mermaid
flowchart LR
    T[完整模板和包 ID] --> S[独立项目源码]
    S --> C[静态校验与可选 Rust/WASM 编译]
    C --> Z[manifest + 内容 + checksums.json]
    Z --> I[Tron 导入或能力中心分发]
    I --> E[启用与 Agent 资源授权]
```

## 文件和分发

- 包 ID 使用小写字母、数字、点和连字符；ID 确定包身份，升级保持不变。
- `resources` 列出文件，不能填写目录。`skills` 列出技能根目录。
- 打包器只收集声明的资源、技能目录及运行产物，不打包项目源码、凭据、缓存或整个工作目录。声明路径不得越界或经过符号链接。
- `checksums.json` 为除自身之外每个文件记录 SHA-256。输出为未签名的开发归档；可经 Tron 当前导入流程校验，不代表具有发布者签名。
- 原生 ZIP 只适用于文件名和 manifest 标注的当前操作系统、架构；`declarative` 与 `wasm` 生成跨平台 `universal` ZIP。

## 运行层与 manifest 字段

| 层 | `--runtime` | `platform` | `runtime` | `backend` |
| --- | --- | --- | --- | --- |
| Tier 2a 纯声明 | `declarative` | `"any"` | `"declarative"` | 省略（支持 `mcp` / `http_tools` / `oauth2_providers` / `external_accounts` / `skills` / `surfaces`） |
| Tier 2b WASM 沙箱 | `wasm` | `"any"` | `"wasm"` | `{"kind":"wasm","module":"wasm/<slug>.wasm","wit_version":"1.0.0","limits":{"memory_mib":64,"fuel":10000000,"timeout_ms":30000}}` |
| Tier 3 原生 | `native` | `<os>-<arch>`（构建时写入） | `"native"`（构建时写入） | `{"kind":"native","executables":{...},"args":[]}` |

可选顶层元数据：
- `description`：`{ "zh-CN": "...", "en": "..." }`，用于能力中心卡片摘要。
- `category`：分类代码（如 `automation`、`development`、`knowledge`、`productivity`、`tools`）。
- `config_schema`：仅在能力包确实支持配置项时声明 JSON Schema 对象；无配置项时省略（Tron 将非 null 的 `config_schema` 识别为可配置）。
- `http_tools`、`oauth2_providers`、`external_accounts`：声明式 HTTP 工具与外部账号/OAuth2 提供商。

校验规则：
- `platform` 与 `runtime` 必须同时出现或同时省略。
- `declarative` 不得有 `backend` 或 `implementations`。
- `wasm` 必须有 `kind: "wasm"` 的 `backend`、`module` 为安全相对路径且以 `.wasm` 结尾并列入 `resources`、`memory_mib` 1–256、`fuel`/`timeout_ms` > 0；模板会在 `wasm-src/` 生成 `wasm32-wasip2` 源码并在 `make build` 时自动编译复制到 `backend.module`。
- `native` 构建时写入 `platform: "<os>-<arch>"` 与 `runtime: "native"`；`backend.executables` 的键为 `<arch>-<os>`（如 `aarch64-macos`），不要与 `platform` 混写。

## 界面插槽、专属 Agent 与头像

- `tron/surfaces.json`（version 1）：声明 11 个标准插槽（`page`、`sidebar.widget`、`topbar.action`、`right-panel.tab`、`bottom-panel.tab`、`shell.overlay`、`workspace.home`、`settings.page`、`chat.composer.action`、`chat.tool-card`、`chat.message.action`）。入口 `ui/client.js` 为单个 ES module，`export function apply(ctx)` 后通过 `ctx.slots.register(surfaceId, Component)` 注册；React 复用 `window.__TRON_UI_RUNTIME__.React`。`surfaces.permissions` 必须是 `manifest.permissions` 的子集。可选整页 `mode: "iframe"` 仅用于 `page` 插槽。旧 `tron/pages.json` 已移除。
- `tron/agents.json`（`--with-agent`，version 1）：最多 8 个专属内部 Agent，`code` 匹配 `^[a-z0-9_-]{1,32}$`，默认 `isolatePackCapabilities: true`。Tron 生成最终编码 `pack-<sanitized-packId>-<code>`，从 `ctx.packAgents[].code` 读取。必须列入 `manifest.resources`。
- `tron/avatars.json`（`--with-avatars`，version 1）：最多 64 个可选智能体头像，`id` 匹配 `^[a-z0-9][a-z0-9_-]{0,31}$`，持久化 ID 为 `pack:<packId>/<id>`；`label` 需非空 `zh-CN` 与 `en-US`（各 ≤ 60 字符）；`file` 支持 `png`/`jpg`/`jpeg`/`gif`/`webp`/`svg`/`ico`（≤ 2 MiB），且 `tron/avatars.json` 与所有图片文件均须列入 `manifest.resources`。

## 导航编码与升级

- `tron/navigation.json` 的 `domains[].code` 与 `menus[].code` 须原样匹配 `^[A-Z0-9_]{1,64}$`。
- `domains[].mainAgentPrompt`（可选）：`{ "mode": "Append" | "Override", "content": "..." }`，`content` 非空且 ≤ 65,536 字节。
- `PackPage.pageCode` 指向本包 `tron/surfaces.json` 中 `slot: "page"` 的 `id`；`Widget.pageCode` 必须原样写 `pack:<packId>/<surfaceId>`；能力包导航不接受 `Internal`。
- 升级时保持包 ID 不变，递增 `manifest.version`（及对应 `Cargo.toml` 版本），重新打包。

## 校验边界

`make lint` 执行模板静态校验（manifest、资源、技能、MCP、surfaces、agents、avatars、navigation 与对应 Rust/WASM `cargo check`）；`make build` 编译（如需）并生成带 `checksums.json` 的 ZIP。验证真实 Framework 安装器兼容性时，在技能的 `assets/tron-harness-cap-template` 目录执行：

```sh
cargo run --locked --bin validate-pack -- /absolute/path/package.zip
```
