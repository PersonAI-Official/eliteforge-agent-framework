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

## 6. 宿主侧能力插槽原语

Framework 1.1.0 为本机宿主（Tron）提供以下公开 API，用于把「能力包界面直调本包工具 / 侧车页面」接到同一套沙箱与租约上。均位于 `eliteforge_agent_capability_runtime` crate 根（`wasm` 模块下同样可见）：

```rust
// selection.rs
impl CapabilityInstanceService {
    pub fn find_by_pack_id(&self, pack_id: &str) -> Option<Arc<BackendInstance>>;
    pub fn directory(&self) -> CapabilityInstanceDirectory;
}
impl CapabilityInstanceDirectory {
    pub fn from_services(registry: &eliteforge_agent_plugin_core::ServiceRegistry) -> CapabilityInstanceDirectory;
    pub fn find_by_pack_id(&self, pack_id: &str) -> Option<Arc<BackendInstance>>;
}
// wasm/mod.rs（crate 根与 wasm:: 均重导出；feature = "wasm-runtime" 时执行，否则返回 WASM_UNAVAILABLE）
pub async fn invoke_tool_for_host(
    instance: &BackendInstance,
    name: &str,
    arguments: serde_json::Value,
    run_context: &eliteforge_agent_core::RunContext,
) -> Result<eliteforge_agent_core::ToolOutput, eliteforge_agent_core::ToolError>;
// pages.rs
pub enum TopicPolicy {
    DeclaredOnly,
    AnyNonEmpty,
    Custom(std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>),
}
pub struct PageSessionOptions { pub topic_policy: TopicPolicy }
impl PageSessionOptions {
    pub fn new() -> Self; // TopicPolicy::DeclaredOnly
    pub fn with_topic_policy(self, topic_policy: TopicPolicy) -> Self;
    pub fn for_descriptor(descriptor: &PageDescriptor) -> Self; // 空 topics → AnyNonEmpty；非空 → DeclaredOnly
}
impl PageSession {
    // 原 5 参数签名与行为不变（等价于 new_with_options(..., PageSessionOptions::new())）
    pub fn new(
        instance: Arc<BackendInstance>,
        page: &str,
        context: PageContext,
        grants: std::collections::BTreeSet<String>,
        host: Arc<dyn PageHost>,
    ) -> RuntimeResult<(Arc<PageSession>, tokio::sync::mpsc::Receiver<PageMessage>)>;
    pub fn new_with_options(
        instance: Arc<BackendInstance>,
        page: &str,
        context: PageContext,
        grants: std::collections::BTreeSet<String>,
        host: Arc<dyn PageHost>,
        options: PageSessionOptions,
    ) -> RuntimeResult<(Arc<PageSession>, tokio::sync::mpsc::Receiver<PageMessage>)>;
    // 原 5 参数签名不变；默认 PageSessionOptions::for_descriptor(&descriptor)
    pub fn new_for_pack(
        instance: Arc<BackendInstance>,
        descriptor: PageDescriptor,
        context: PageContext,
        grants: std::collections::BTreeSet<String>,
        host: Arc<dyn PageHost>,
    ) -> RuntimeResult<(Arc<PageSession>, tokio::sync::mpsc::Receiver<PageMessage>)>;
    pub fn new_for_pack_with_options(
        instance: Arc<BackendInstance>,
        descriptor: PageDescriptor,
        context: PageContext,
        grants: std::collections::BTreeSet<String>,
        host: Arc<dyn PageHost>,
        options: PageSessionOptions,
    ) -> RuntimeResult<(Arc<PageSession>, tokio::sync::mpsc::Receiver<PageMessage>)>;
}
```

- **解析活跃实例**：`RuntimePlugin` 为每个选中能力包实例贡献一个 `fw::CapabilityInstanceService(vec![instance])`。宿主可从 `framework.services()` 拿 `ServiceRegistry`：

  ```rust
  let services = framework.services()?;
  let directory = fw::CapabilityInstanceDirectory::from_services(&services);
  let instance = directory.find_by_pack_id(pack_id); // 已过滤 retired 实例
  ```

  也可以 `services.all::<fw::CapabilityInstanceService>()` 后调用 `find_by_pack_id`。`CapabilityInstanceDirectory` 是 `pub struct CapabilityInstanceDirectory(pub Vec<Arc<BackendInstance>>)`，可在宿主侧缓存或重建。
- **直调 WASM 工具**：`invoke_tool_for_host` 是宿主侧入口（例如界面经 `/api/v1/capabilities/packs/{id}/tools/{name}/invoke`）。它与 `BackendInstance::wasm_call_tool` 共用同一个 `invoke_tool_for_host` 入口（内部 `call_tool` 实现，`wasm::call_tool` 已收窄为 crate 内实现）：按实例缓存 Wasmtime store、线性内存上限、fuel、10ms epoch 中断与 wall-clock 超时、`RunContext` 取消，以及 `HttpGuardPolicy` / 凭据绑定 / `variable.use:<key>` allowlist。它不校验工具名是否在目录中，也不校验参数 schema；调用方应先用 `BackendInstance::wasm_list_tools()`（或 `wasm::list_tools(instance)`）取得目录并校验参数。错误映射与 Agent 调用一致：guest 失败为 `ToolError::Failed`，超时/取消/trap 为 `ToolError::Indeterminate`，不自动重试有副作用的调用。
- **WASM 运行期日志 sink 与 deadline**：guest `log.write` 默认写宿主 stderr（`StderrWasmLogSink`）；宿主可将 `Arc<dyn WasmLogSink>` 放入 `RunContext.extensions`（或调用 `wasm::set_wasm_log_sink(&mut run, sink)`）为单次运行覆盖日志 sink。`wasm::list_tools(instance)` 成功返回时清理本次调用的 deadline。
- **Tier 3 Sidecar 页面会话**：`PageSession::new_for_pack` 接受调用方构造的 `PageDescriptor`（例如由 Tron surface 构造：`id = surfaceId`、`title`、`plugin = packId`、`entry = surface entry`、`permissions`、`topics`），**不要求**该页面已注册在 `manifest.pages` 中（不同于 `PageSession::new(instance, page, ...)`），也不受实例页面选择集合约束。`descriptor.permissions` 仍与 `grants` 求交；会话持有 `page` `UsageLease`，`close()` 或 drop 时释放。
  - `new_for_pack` 的 5 参数签名不变，默认采用 `PageSessionOptions::for_descriptor(&descriptor)`：`descriptor.topics` 为空时策略为 `TopicPolicy::AnyNonEmpty`（Tier 3 Sidecar 的 `host.page.publish` 回调用它向宿主推任意非空 topic），非空时为 `TopicPolicy::DeclaredOnly`。需要自定义时用 `new_for_pack_with_options(..., options)` 传入 `PageSessionOptions { topic_policy }`（`DeclaredOnly` / `AnyNonEmpty` / `Custom(Arc<dyn Fn(&str) -> bool + Send + Sync>)`）；`publish` 统一由 `TopicPolicy::permits` 判定，空 topic 始终拒绝。`PageSession::new`（`manifest.pages` 路径）默认 `DeclaredOnly`，也新增 `new_with_options` 可显式指定策略。
  - `session.id()`、`session.descriptor()`、`instance.identity` 均为公开字段/方法：`session.call(session.id(), &instance.identity, method, params).await`。`PageHost` 由宿主实现，用于 `host.page.<capability>` 回调；仅推事件时传 `Arc::new(NoPageHost)` 即可（`host.page.publish` 在权限判断之前处理）。
  - 注意：`page.call` 在 Tier 3 native backend 的 SDK `BackendServer` 侧还会检查该 page id 是否在 `contributions.pages`（来自 `manifest.pages` 与实例选择）中。若要让后端真正处理 `page.call`，descriptor 的 `id` 应为该包已声明的 `manifest.pages` 页面 id；仅由宿主 `new_for_pack` 放行而不声明 `manifest.pages` 的 page id 会被后端以 `unknown page` 拒绝。
- **权限校验**：`eliteforge_agent_capability_runtime::validate_permission_entry(entry)`（crate 根与 `permissions::` 均导出，manifest 校验共用；旧 `wasm::validate_permission_entry` 路径已移除）要求条目非空、不超过 128 字节、不含空白/控制字符和 `*` 通配符。规则按命名空间数据驱动（crate 根重导出的 `WASM_PERMISSION_RULES`、`RPC_PERMISSION_RULES` 与标准界面规则合并；`permissions::permission_rules()` 返回完整规则集）：
  - WASM 沙箱：`http.request`、`http.host:<bare-host>`、`variable.use:<key>`、`external_account.list` / `external_account.acquire`、`storage.read` / `storage.write`、`log.write`。
  - 界面标准权限：`tools.call`、`backend.call`、`agent.read`。
  - 宿主 RPC（`RunHost::dispatch` 唯一真源，manifest 精确声明）：`tools.list`、`tools.invoke`、`agent.spawn_child`、`thread.create` / `thread.wait` / `thread.close`、`context.identity`、`estimator.message`、`model.invoke`、`conversation.snapshot` / `conversation.append`、`extension.invoke`、`output`、`interaction.publish` / `interaction.get`、`state.load` / `state.create` / `state.claim` / `state.commit` / `state.release` / `state.renew`。
  - 开放扩展命名空间：`host.<segment>(.<segment>)*`，每段仅小写 ASCII 字母、数字、`_`、`-`（空段、大写、空白一律拒绝）。

  已知命名空间中不符合规则的条目或拼写错误会被拒绝（包括大小写变体与通配符），未知命名空间仍按兼容性接受。`runtime: "wasm"` 的 manifest 若声明非空 `implementations`，`validate()` 直接拒绝。`surfaces.json.permissions` 必须是 `manifest.permissions` 的子集，并同样受这些规则约束。
