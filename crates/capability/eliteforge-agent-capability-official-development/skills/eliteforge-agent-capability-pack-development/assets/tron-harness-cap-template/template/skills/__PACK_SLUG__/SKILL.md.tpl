---
name: __PACK_SLUG__
description: Use the tools and UI surfaces provided by the __PACK_ID__ capability pack (runtime: __RUNTIME__); update this description as business logic is implemented.
---

# __PACK_ID__

This pack runs on the `__RUNTIME__` runtime tier. For `native` or `wasm`, the starter template provides the `__TOOL_NAME__` tool (takes a string `message` argument and echoes it back) to verify that the tool is properly authorized and connected. For `declarative`, declare business tools in `manifest.json`'s `http_tools` or in `mcp/servers.json`.

After implementing business functionality, update this file with real usage conditions, parameters, and output descriptions. Do not describe the example tool as a finished business operation. The overview surface page is located under this pack's navigation domain, and the top-bar example action and overview component are registered by `ui/client.js` onto the surfaces declared in `tron/surfaces.json`. See `resources/guide.md` for distributable resources.
