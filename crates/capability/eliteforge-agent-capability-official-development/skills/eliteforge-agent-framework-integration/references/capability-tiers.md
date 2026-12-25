# 三层能力包、声明式 HTTP 与 MCP 声明

本页说明 `manifest_version: 1` 下纯增量加入的三层能力包模型、`http_tools` 声明式 HTTP 工具，以及 MCP 声明的新配置字段。它们服务于可安装 ZIP 能力包；纯 Rust 编译进宿主的能力包仍走 `CapabilityPackBuilder`，见[扩展开发](extensions.md)。

## 1. 先选运行层

| 层 | `platform` | `runtime` | `backend` | 适合 |
| --- | --- | --- | --- | --- |
| Tier 1 内置原语 | 不写（Framework 自带） | 不写 | 不写 | OAuth2 默认引擎、MCP 客户端、声明式 HTTP 工厂、Skills、Web/Media 等随宿主编译的能力 |
| Tier 2a 纯声明包 | `"any"` | `"declarative"` | 省略 | `manifest.json + skills/ + pages/`，可声明 `mcp`、`oauth2_providers`、`external_accounts`、`http_tools`；几 KB、零编译 |
| Tier 2b 沙箱逻辑包 | `"any"` | `"wasm"` | `{"kind":"wasm", ...}` | 无 OS 底层调用的自定义逻辑，编译为单个 `wasm32-wasip2` 组件，所有平台共用 |
| Tier 3 原生重能力 | `<os>-<arch>` | `"native"` | `{"kind":"native", ...}` | 键鼠/截图、本地沙箱、硬件/GPU/高性能原生库等必须 OS 底层或交叉编译的能力 |

`platform` 取 `"any"` 或 `<os>-<arch>`，其中 `os` 为 `macos`、`windows`、`linux`、`wsl` 之一，`arch` 为 `aarch64` 或 `x86_64`（例如 `macos-aarch64`、`windows-x86_64`、`linux-x86_64`、`wsl-x86_64`）。`validate_platform(&str)` 做同一校验。

- `platform` 与 `runtime` **必须同时出现或同时省略**。两者都省略的是 1.1.0 之前的旧 manifest，继续合法。
- `declarative` ⇒ `platform: "any"` 且没有 `backend`；也不能有 `implementations`（现有校验仍要求实现必须有 backend）。
- `wasm` ⇒ `platform: "any"`，`backend` 必须是 `Wasm`，`module` 为安全相对路径并以 `.wasm` 结尾，`wit_version` 非空，`limits` 有效。
- `native` ⇒ `platform` 必须是具体平台且不是 `"any"`，`backend` 必须是 `Native` 且 `executables` 非空。
- 旧 native manifest（不带 `platform`/`runtime`、`backend.kind` 省略）保持兼容；不要为了“升级”强制给所有旧包加字段。

### Manifest 形状

纯声明包（Google Gmail 的 `mcp` 只是示例，可换成任意远程服务）：

```json
{
  "manifest_version": 1,
  "id": "com.example.notes",
  "name": "Example Notes",
  "version": "1.0.0",
  "framework": "^1.1.0",
  "platform": "any",
  "runtime": "declarative",
  "skills": ["skills"],
  "mcp": [
    {
      "id": "com.example.notes.mcp",
      "transport": "http",
      "url": "https://notes.example.com/mcp",
      "fallback_url": "https://notes.example.com/mcp/v1self",
      "elicitation": "fallback_on_headless",
      "skills": { "enabled": true },
      "auth": { "kind": "external_account", "accountKind": "example.account", "scopes": ["notes.read"] }
    }
  ],
  "external_accounts": [
    { "accountKind": "example.account", "required": true, "scopes": ["notes.read"] }
  ],
  "oauth2_providers": [],
  "http_tools": [],
  "resources": ["README.md"]
}
```

WASM 包：

```json
{
  "manifest_version": 1,
  "id": "com.example.notes.wasm",
  "name": "Example Notes WASM",
  "version": "1.0.0",
  "framework": "^1.1.0",
  "platform": "any",
  "runtime": "wasm",
  "backend": {
    "kind": "wasm",
    "module": "wasm/notes.wasm",
    "wit_version": "1.0.0",
    "limits": { "memory_mib": 64, "fuel": 10000000, "timeout_ms": 30000 }
  },
  "permissions": ["http.request", "http.host:api.example.com"],
  "skills": ["skills"],
  "resources": ["README.md"]
}
```

原生包：

```json
{
  "manifest_version": 1,
  "id": "com.example.notes.native",
  "name": "Example Notes Native",
  "version": "1.0.0",
  "framework": "^1.1.0",
  "platform": "macos-aarch64",
  "runtime": "native",
  "backend": {
    "kind": "native",
    "executables": { "aarch64-macos": "bin/backend" },
    "args": ["backend"]
  },
  "implementations": [
    { "id": "com.example.notes.tools", "extension": "framework.tool-provider", "contract": "^1.0.0" }
  ],
  "resources": ["README.md"]
}
```

`executables` 的键既可以是旧 `"native"`，也可以是宿主/市场的 `platformKey`（当前为 `<arch>-<os>`，如 `aarch64-macos`）；`manifest.platform` 始终是 `<os>-<arch>`。两者是不同维度，不要混写。原生 ZIP 只在对应平台构建；WASM 与纯声明包只需构建一次。

### Rust 侧类型

`eliteforge_agent_capability_runtime::manifest`（模块公开重导出）提供：

```rust
pub enum PackRuntimeKind { Declarative, Wasm, Native }
pub enum BackendKind { Native, Wasm }
pub struct WasmLimits { pub memory_mib: u64, pub fuel: u64, pub timeout_ms: u64 } // Default: 64 / 10_000_000 / 30_000
pub enum BackendEntrypoint {
    Native { executables: BTreeMap<String, String>, args: Vec<String> },
    Wasm { module: String, wit_version: String, limits: WasmLimits },
}
```

- `BackendEntrypoint` 序列化时总带 `"kind"`；反序列化时 `native` 可省略 `kind`（兼容旧 `tron.computer-use` manifest），`wasm` 必须写 `kind: "wasm"`、`module`，`wit_version` 缺省 `"1.0.0"`。
- 辅助方法：`kind()`、`executables()`、`args()`、`native_executable(platform)`、`wasm_module()`、`wasm_limits()`。访问原生路径时用 `executables()` 返回的 `Option<&BTreeMap<..>>`，不要假设 `backend.executables` 字段。
- 常量：`DEFAULT_WASM_MEMORY_MIB`、`MAX_WASM_MEMORY_MIB`（256）、`DEFAULT_WASM_FUEL`、`DEFAULT_WASM_TIMEOUT_MS`、`DEFAULT_HTTP_RESPONSE_LIMIT_BYTES`、`MAX_HTTP_RESPONSE_LIMIT_BYTES`（16 MiB）。
- 校验失败是 `RuntimeError::Invalid(...)`，由 `CapabilityPackManifest::validate()` 返回；安装器、宿主和 `CapabilityPackManager` 使用同一实现。

## 2. Tier 2b：WASI Preview 2 沙箱组件

Tier 2b 用 `eliteforge-agent-capability-wasm-sdk` 编写，WIT 契约为 `tron:capability@1.0.0`（`eliteforge-agent-capability-runtime/wit/tron-capability.wit`）。最小包：

```rust
use eliteforge_agent_capability_wasm_sdk::*;

#[derive(Default)]
struct Notes;

impl CapabilityPackage for Notes {
    fn list_tools(&self) -> Result<Vec<ToolDefinition>, String> {
        Ok(vec![ToolDefinition {
            name: "echo".into(),
            description: "Echo a message".into(),
            input_schema: r#"{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}"#.into(),
            operation_kind: OperationKind::Query,
        }])
    }

    fn call_tool(&self, name: &str, arguments_json: &str) -> Result<ToolResult, ToolError> {
        let args: serde_json::Value = serde_json::from_str(arguments_json)
            .map_err(|error| ToolError::failed(error.to_string()))?;
        match name {
            "echo" => Ok(ToolResult::text(args["text"].as_str().unwrap_or_default())),
            _ => Err(ToolError::failed("unknown tool")),
        }
    }
}

export_capability!(Notes);
```

```sh
cargo build --target wasm32-wasip2 --release
# 把产物放到 wasm/<pack>.wasm，并在 manifest 的 backend.module 引用
```

也可用脚手架生成骨架：

```sh
cargo run -p eliteforge-agent-capability-wasm-sdk --bin eliteforge-capability-wasm-scaffold -- \
  --id com.example.notes.wasm --name "Example Notes" --dir ./notes-wasm
```

- `CapabilityPackage` 要求 `Default + Send + Sync + 'static`；`export_capability!(Type)` 导出 `tool-provider` 的 `list-tools` / `call-tool` 并生成组件 ABI。`ToolDefinition.input_schema` 是 JSON 字符串；`ToolResult::json` 同时给文本和结构化输出；`ToolError::indeterminate` 表示可能已有副作用，不得盲目重试。
- 宿主必须在 `CapabilityPackManager` / 安装器所在构建启用 `wasm-runtime` feature（`--features wasm-runtime`），否则 `wasm_runtime_available()` 为 `false`，WASM 包不可执行。`wasm-runtime` 同时启用 wasmtime 与 wasmtime-wasi（Preview 2）。
- 硬沙箱：无文件系统预打开、无环境变量/参数、无原始 socket；`memory_mib`（≤256）、fuel、epoch 超时与宿主兜底超时限制执行；超时/trap 在调用开始后按 indeterminate 报告。
- 访客只能通过 WIT host imports 出沙箱：`tron:capability/http`（`host::http::request`、`host::http_get`、`host::http_post_json`；权限 `http.request` + `http.host:<bare-host>`，变量凭证另需 `variable.use:<exact-key>`；重定向禁用、私网/元数据/loopback 拦截、4 MiB 响应上限、最后一跳注入凭证）、`external-account`（`host::external_account::list_accounts`，权限 `external_account.list`；只返回脱敏摘要，账号类型必须在 `manifest.external_accounts` 声明）、`storage`（`storage_get/set`、`storage::delete/list_keys`，权限 `storage.read` / `storage.write`；包/运行隔离 KV）、`log`（`log.write`，宿主脱敏）。`wasi:http` 与 WASI TCP/UDP/DNS 不链接。
- HTTP 凭证通过 `CredentialBinding::ExternalAccount(ExternalAccountCredential { account_kind, scopes })` 或 `CredentialBinding::Variable(VariableCredential { variable, header, prefix })` 声明，宿主从 `ExternalAccountBroker` 或 `HttpVariableProvider` 解析，访客永远拿不到原始 token。`Variable` 的密钥名必须在 `manifest.permissions` 以 `variable.use:<key>` 精确放行（不支持通配符），未命中时在解析或出站前拒绝。`Authorization`、`Cookie` 等端到端认证头可由宿主代注凭证使用；`Host`、`Content-Length`、`Connection`、`Transfer-Encoding` 等传输/分帧头对凭证也禁止。访客自填及静态 `headers` 仍使用更严格规则，禁止 `Authorization`、`Cookie`、`Proxy-Authorization` 等。

## 3. Tier 1：`http_tools` 声明式 HTTP 工具

`http_tools` 是 manifest 顶层数组，存在时由 `HttpDeclarationFactoryPlugin`（插件 ID `framework.http-declaration-factory`）把声明物化为进程内 `ToolBinding`，不需要 native 或 WASM 二进制。`LocalFirstCapabilityPack` 已把 `http_tools_pack()` 加入默认组合；不使用 local-first 的宿主需要自行安装 `eliteforge_agent_official_plugin_tools_http::HttpDeclarationFactoryPlugin`。

```json
{
  "id": "com.example.notes.search",
  "name": "Search Notes",
  "description": "Search notes by keyword.",
  "method": "GET",
  "urlTemplate": "https://api.example.com/v1/notes?q={query}&limit={limit}",
  "allowedHosts": ["api.example.com"],
  "inputSchema": {
    "type": "object",
    "properties": { "query": { "type": "string" }, "limit": { "type": "integer" } },
    "required": ["query"],
    "additionalProperties": false
  },
  "queryMapping": {
    "q": { "input": "/query", "required": true },
    "limit": { "input": "limit" },
    "source": { "constant": "tron" }
  },
  "bodyMapping": {},
  "headers": { "Accept": "application/json" },
  "responseLimitBytes": 1048576,
  "operationKind": "query",
  "callName": "search_notes",
  "credential": {
    "kind": "external_account",
    "accountKind": "example.account",
    "scopes": ["notes.read"],
    "required": true
  }
}
```

JSON 字段是 camelCase（同时接受 `snake_case` 别名），Rust 类型为 `DeclarativeHttpToolDeclaration`、`DeclarativeHttpMethod`、`DeclarativeHttpOperationKind`、`DeclarativeHttpParameterMapping`、`DeclarativeHttpCredentialBinding`。

| 字段 | 规则 |
| --- | --- |
| `id` / `name` | 必填；`id` 遵循能力包 ID 规则并在 `http_tools` 内唯一 |
| `method` | `GET` / `POST` / `PUT` / `PATCH` / `DELETE` |
| `urlTemplate` | 必填，`https://`，不得内嵌凭据；`{name}` 占位从 `queryMapping`/`bodyMapping` 取值；主机必须出现在 `allowedHosts` |
| `allowedHosts` | 非空、精确 bare host（不支持通配符）；这是最终目标的权威 allowlist |
| `inputSchema` | 可选；省略/null 时按 `{"type":"object"}` 处理；需要是 JSON object |
| `queryMapping` / `bodyMapping` | 键为参数名；值 `{"input": "/pointer" 或 "field", "constant": "...", "required": false}`，`input` 与 `constant` 必须恰有一个；`input` 使用 JSON Pointer（如 `/query`）或顶层字段名；`required` 仅约束 input 缺失时拒绝调用 |
| `headers` | 静态 header 常量；不能直接设置 `Authorization`、`Cookie`、`Host`、`Content-Length` 等敏感/传输控制 header，请用 `credential` |
| `responseLimitBytes` | 默认 1,048,576，范围 1..=16,777,216 |
| `operationKind` | `query`（只读）或 `command`（写操作，宿主可按策略要求确认）。虽默认为 `query`，但每个声明都应显式填写；`POST`/`PUT`/`PATCH`/`DELETE` 等非只读操作严禁依赖默认值静默变成 `query` |
| `credential` | 省略=无凭证；`{"kind":"external_account","accountKind","scopes","required"}` 或 `{"kind":"variable","variable","header":"Authorization","prefix":"Bearer "}` |

- `external_account` 凭证：`accountKind` 必须已在 manifest 的 `external_accounts` 中声明，`scopes` 必须是该条目的子集；`required=true`（默认）时 `scopes` 非空。实际令牌由宿主在最后一跳注入，模型、日志和错误不包含它。
- `variable` 凭证：变量由宿主的 `Arc<dyn HttpVariableProvider>` 解析。可在 `HttpDeclarationFactoryPlugin::with_variable_provider(...)` 安装默认来源，或在 `RunContext.extensions` 放入 `Arc<dyn HttpVariableProvider>` 覆盖；`resolve_variable(variable, run)` 返回 `SecretValue`。`variable` 必须被 manifest 的 `permissions` 中精确的 `variable.use:<key>` 覆盖，否则 manifest 校验/安装阶段拒绝；宿主代注 header 可用 `Authorization`/`Cookie`，但不能是 `Host`、`Content-Length` 或 hop-by-hop 头（静态 `headers` 仍严格禁止认证头）。
- 护栏：HTTPS、绝不跟随重定向、拦截私网/loopback/链路本地/元数据（包括 DNS 解析结果）、按声明字节上限读取响应并脱敏错误。`HttpDeclarationFactoryPlugin::with_allow_loopback(true)` 仅供本地测试且不放松 `allowedHosts`。
- 不走 manifest 时，可构造 `HttpToolsPlugin::from_declaration(declaration, HttpToolOptions { pack_id, namespace, allow_loopback, variable_provider, permissions, external_accounts })` 并作为插件安装；`declaration()` / `descriptor()` 可读取物化结果。该路径是可信宿主 Rust API，不读取 manifest，因此调用方必须显式提供与 manifest 同等的 authority：`permissions` 中精确的 `variable.use:<key>` 与 `external_accounts` 声明仍会校验，缺少时构造直接失败。优先使用 manifest 工厂，因为它会从包清单统一校验这些声明。

## 4. MCP 声明的新字段

`mcp[]` 继续使用 `transport` 为字符串的既有形状（`{"id":"...","transport":"http","url":"..."}` 或 `transport: "stdio", program, args`）。新增四个可选字段（snake_case）：

| 字段 | 值 | 含义 |
| --- | --- | --- |
| `fallback_url` | `http(s)` URL | 无头/非交互运行的回退端点（例如 Google `/mcp/v1self`）；在 `McpConfig.headless = true` 时使用，且不得携带凭据或 fragment |
| `elicitation` | `"auto"`（默认） / `"disabled"` / `"fallback_on_headless"` | 交互式与无头场景的 elicitation 策略 |
| `skills` | `{ "enabled": true }`（默认 true） | 是否请求 SEP-2640 `io.modelcontextprotocol/skills` |
| `auth` | 见下 | 认证绑定；省略等同 `{"kind":"none"}` |

`auth` 的 `kind`（Rust 枚举 `McpAuthDeclaration`）：

- `{"kind":"none"}`（`McpAuthDeclaration::None`）
- `{"kind":"bearer_static"}`（`BearerStatic`；凭据永远由宿主保存，不写进 manifest）
- `{"kind":"external_account","accountKind":"google.workspace","scopes":[...]}`（`ExternalAccount { account_kind, scopes }`；`accountKind` 为 camelCase）
- `{"kind":"mcp_oauth","scopes":[...],"resource":"https://...","clientId":"..."}`（`McpOAuth { scopes, resource, client_id }`；后两项可选，`clientId` 为 camelCase；serde 名称是 **`mcp_oauth`**，不是 `mcp_o_auth`）

这些字段是声明/策略数据，不是可直接启动连接的完整 `McpConfig`。`McpDeclarationFactoryPlugin`（`mcp_tools_pack` / local-first 默认包含）会从声明生成连接并落实 `transport`、`fallback_url` 与 `skills.enabled`；`auth` 对应的 `McpTransport::StreamableHttp.auth_provider`、`elicitation` 对应的 `McpConfig.elicitation`/`headless` 必须由宿主在装配运行级连接时接线（Tron 的 `McpService` 即如此）。不要把 `auth` 里的字段误认为已经自动联网鉴权。

需要直接控制 MCP 行为时，使用 `McpConfig` 的完整配置，见[官方工具与技能：接入 MCP](tools.md#3-接入-mcp)。manifest 层面只校验 URL、`accountKind` 等结构；能力包也不能借此读取宿主秘密。

## 5. 与旧字段的兼容

- `manifest_version` 仍为 1；`platform`、`runtime`、`http_tools`、MCP 的四个新字段都是可选增量。
- 旧 manifest（无 `platform`/`runtime`、`backend` 不带 `kind`、MCP 只有 id/transport）继续通过 `validate()`；但 `wasm` backend 必须同时声明 `runtime: "wasm"` 与 `platform: "any"`。
- 新增的 `framework` 版本要求是 `^1.1.0`；`^1.0.0`/`^1.0.13` 的旧包仍可安装到 1.1.0 宿主。
