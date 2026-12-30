# MCP Servers

Maintain the server array in `servers.json`; it is written into `manifest.mcp` of the archive at build time. The initial array is empty, so the pack does not register any example servers.

Configure an existing HTTP MCP server using the format below, replacing the URL with your actual service endpoint before building:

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

- Only `id`, `transport`, and `url` are required; `fallback_url`, `elicitation` (`auto`/`disabled`/`fallback_on_headless`), `skills` (`{"enabled": true}`), and `auth` are optional. Omitting `auth` is equivalent to `{"kind":"none"}`.
- `auth.kind` may be `none`, `bearer_static`, `external_account` (`accountKind` + `scopes`), or `mcp_oauth` (optional `scopes`/`resource`/`clientId`). It declares only the binding policy; **never write client secrets, secrets, tokens, or bearer values into the manifest — credentials are managed by the host / Tron secret store**.
- `fallback_url` is used only in headless / non-interactive runtimes (`headless`); omit it if no fallback is needed. `elicitation` is a host policy, and `skills.enabled` enables SEP-2640 Skills by default.
- Host wiring is required for MCP auth and elicitation to take effect: `auth` maps to `McpTransport::StreamableHttp.auth_provider`, and `elicitation` maps to `McpConfig.elicitation` and `McpConfig.headless`. Writing the manifest alone does not automatically perform OAuth sign-in or display confirmation forms.

Never embed credentials in URLs. Server identity and availability are managed by the deployment environment and Tron MCP configuration.

For `stdio` servers, `program` must be an executable path inside the pack, with the binary and its dependencies listed in `manifest.resources` (for example `bin/my-mcp`, never global commands like `node` or `npx`). Build the binary for each target platform and adjust the packaging script if needed. Prefer the project's built-in Rust backend for common business tools; prefer top-level `http_tools` in `manifest.json` over MCP for REST APIs that need no native code.
