---
name: __PACK_SLUG__
description: 使用 __PACK_ID__ 能力包的工具与插槽界面（运行层：__RUNTIME__）；开发者应随业务实现更新此描述。
---

# __PACK_ID__

当前包基于 `__RUNTIME__` 运行层。若为 `native` 或 `wasm`，示例提供 `__TOOL_NAME__` 工具（参数 `message` 为字符串，结果为原文），用于确认工具是否已正确授权和连接；若为 `declarative`，请在 `manifest.json` 的 `http_tools` 或 `mcp/servers.json` 中声明业务工具。

开发业务功能后，更新本文件中的使用条件、参数和结果说明。不要把示例描述成已完成的业务操作。概览插槽页面位于本包导航领域，顶栏示例操作与概览组件由 `ui/client.js` 注册到 `tron/surfaces.json` 声明的 surface；可分发资源见 `resources/guide.md`。
