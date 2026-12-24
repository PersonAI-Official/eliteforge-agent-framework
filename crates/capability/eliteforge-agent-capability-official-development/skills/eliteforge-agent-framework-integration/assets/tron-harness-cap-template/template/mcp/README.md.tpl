# MCP 服务

在 `servers.json` 中维护服务数组，构建时写入归档的 `manifest.mcp`。初始数组为空，因此包不会注册任何示例服务。

已有 HTTP MCP 服务可按以下格式配置，填写实际服务地址后再构建：

```json
[
  {
    "id": "__PACK_ID__.remote",
    "transport": "http",
    "url": "https://your-service.example/mcp",
    "fallback_url": "https://your-service.example/mcp/v1self",
    "elicitation": "fallback_on_headless",
    "skills": { "enabled": true },
    "auth": { "kind": "external_account", "accountKind": "example.account", "scopes": ["notes.read"] }
  }
]
```

- 只有 `id`、`transport`、`url` 必填；`fallback_url`、`elicitation`（`auto`/`disabled`/`fallback_on_headless`）、`skills`（`{"enabled": true}`）与 `auth` 均可省略。省略 `auth` 等同 `{"kind":"none"}`。
- `auth.kind` 可以是 `none`、`bearer_static`、`external_account`（`accountKind` + `scopes`）或 `mcp_oauth`（可选 `scopes`/`resource`/`clientId`）。它只声明绑定策略；**不要把 client secret、secret、token 或 bearer 值写进 manifest，凭据由宿主/Tron 秘密存储管理**。
- `fallback_url` 只在无头/非交互运行时使用（`headless`），不走回退就不应配置；`elicitation` 是宿主策略，`skills.enabled` 默认开启 SEP-2640 Skills。
- 让 MCP 的认证/elicitation 真正生效需要宿主接线：`auth` 对应 `McpTransport::StreamableHttp.auth_provider`，`elicitation` 对应 `McpConfig.elicitation` 与 `McpConfig.headless`。仅写 manifest 不会自动完成 OAuth 登录或弹出确认表单。

不要把凭据放进 URL。服务身份和可用性由部署环境及 Tron MCP 配置管理。

stdio 服务的 `program` 必须是包内可执行文件路径，同时将程序及依赖文件列入 `manifest.resources`。例如 `bin/my-mcp`，不能填写全局命令 `node` 或 `npx`。自行构建程序以匹配目标平台，必要时调整打包脚本。常见业务工具优先使用项目自带的 Rust backend；不需要原生代码的 REST 服务优先使用 manifest 顶层的 `http_tools`，而不是 MCP。
