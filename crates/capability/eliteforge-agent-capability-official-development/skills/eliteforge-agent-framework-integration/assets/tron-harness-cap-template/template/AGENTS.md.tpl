# 开发约定

- 项目骨架已由生成器创建；按用户需求填写业务内容，保留完整目录，不重新编写基础模板。示例 echo 工具不代表业务开发完成。
- 运行 `make install` 准备依赖，修改后执行 `make lint` 和 `make build`。
- 只有用户要求时才编写测试代码。不要将调试凭据放进能力包。
- Framework Git 提交固定在 native/Cargo.toml，升级时确认目标 Tron 的兼容版本。
- 新增资源必须登记 manifest.json；MCP 声明只维护 mcp/servers.json。
- 界面插槽只写在 `tron/surfaces.json`（旧 `tron/pages.json` 已移除）；`ui/client.js` 为单个 ES module，必须复用 `window.__TRON_UI_RUNTIME__.React`，不得打包第二份 React 或使用相对 import/远程脚本。新增 surface 的 `entry`/`style` 或 iframe 入口须位于 `ui/` 下并列入 `manifest.resources`。
- `tron/surfaces.json.permissions` 必须是 `manifest.permissions` 的子集；`host.*` 权限由 Tron 宿主持久化授权，不要在界面里保存任何凭据。`matchTools` 只能引用本包工具。
- 可选 `tron/agents.json` 的 `code` 使用小写字母、数字、`_`、`-`（≤ 32）；Tron 生成的最终编码是 `pack-<sanitized-packId>-<code>`（`.` 等字符替换为 `-`）。不要自己写前缀或猜测最终编码，需要时从 `ctx.packAgents[].code` 读取。
- stdout 用于 Framework 协议，原生程序的日志输出到 stderr。
- 只在授权的工作目录内执行文件和命令操作；导入、启用、授权、发布遵循用户任务范围。
