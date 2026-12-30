# 开发约定

- 项目骨架已由生成器创建；按用户需求填写业务内容，保留完整目录，不重新编写基础模板。示例 echo 工具与概览插槽不代表业务开发完成。
- 运行 `make install` 准备依赖，修改后执行 `make lint` 和 `make build`。
- 只有用户要求时才编写测试代码。不要将调试凭据放进能力包。
- `manifest.json` 面向 Framework `^1.2.0`：按需使用 `description`（`zh-CN`/`en`）、`category`、`http_tools`、`external_accounts`、`oauth2_providers` 与 `config_schema`（无配置项时不要声明 `config_schema`，避免被识别为可配置）。
- 运行层三选一：`native`（Tier 3 原生程序，`native/`，依赖固定在 `native/Cargo.toml`）、`wasm`（Tier 2b `wasm32-wasip2` 沙箱组件，`wasm-src/` → `wasm/*.wasm`，依赖固定在 `wasm-src/Cargo.toml`）、`declarative`（Tier 2a 纯声明，无 `backend`）。升级 Framework 时确认目标 Tron 的兼容版本。
- 新增资源必须逐文件登记 `manifest.resources`；MCP 声明只维护 `mcp/servers.json`。
- 界面插槽只写在 `tron/surfaces.json`（旧 `tron/pages.json` 已移除）；`ui/client.js` 为单个 ES module，必须复用 `window.__TRON_UI_RUNTIME__.React`，不得打包第二份 React 或使用相对 import/远程脚本。新增 surface 的 `entry`/`style` 或 iframe 入口须位于 `ui/` 下并列入 `manifest.resources`。
- `tron/surfaces.json.permissions` 必须是 `manifest.permissions` 的子集；`host.*` 权限由 Tron 宿主持久化授权，不要在界面里保存任何凭据。`matchTools` 只能引用本包工具（不含 `http_tools[].name`）。
- 可选 `tron/agents.json` 的 `code` 使用小写字母、数字、`_`、`-`（≤ 32）；Tron 生成的最终编码是 `pack-<sanitized-packId>-<code>`（`.` 等字符替换为 `-`）。不要自己写前缀或猜测最终编码，需要时从 `ctx.packAgents[].code` 读取。
- 可选 `tron/avatars.json` 的 `id` 匹配 `^[a-z0-9][a-z0-9_-]{0,31}$`，持久化 ID 为 `pack:<packId>/<id>`；头像文件（png/jpg/jpeg/gif/webp/svg/ico，≤ 2 MiB）必须列入 `manifest.resources`。
- 原生 backend 的 stdout 仅用于 Framework 协议，日志输出到 stderr。
- 只在授权的工作目录内执行文件和命令操作；导入、启用、授权、发布遵循用户任务范围。
