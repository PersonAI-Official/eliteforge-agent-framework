# Three-Tier Capability Packs, Declarative HTTP, and MCP Declarations

This page explains the additive three-tier capability pack model under `manifest_version: 1`, declarative `http_tools`, and the new MCP declaration fields. They serve installable ZIP capability packs; pure Rust packs compiled into the host still use `CapabilityPackBuilder` (see [Extensions Development](extensions.md)).

## 1. Choose a Runtime Tier

| Tier | `platform` | `runtime` | `backend` | Best For |
| --- | --- | --- | --- | --- |
| Tier 1 Built-in Primitives | Omitted (built into Framework) | Omitted | Omitted | Default OAuth2 engine, MCP client, declarative HTTP factory, Skills, Web/Media, and other host-compiled capabilities |
| Tier 2a Declarative-Only Pack | `"any"` | `"declarative"` | Omitted | `manifest.json + skills/ + pages/` with optional `mcp`, `oauth2_providers`, `external_accounts`, `http_tools`; a few KB, zero compilation |
| Tier 2b Sandboxed Logic Pack | `"any"` | `"wasm"` | `{"kind":"wasm", ...}` | Custom logic without low-level OS calls, compiled once to a `wasm32-wasip2` component shared across all platforms |
| Tier 3 Native Heavy Capability | `<os>-<arch>` | `"native"` | `{"kind":"native", ...}` | Keyboard/mouse/screenshots, local sandboxes, hardware/GPU/high-performance native libraries requiring OS access or cross-compilation |

`platform` is either `"any"` or `<os>-<arch>`, where `os` is one of `macos`, `windows`, `linux`, `wsl` and `arch` is `aarch64` or `x86_64` (e.g., `macos-aarch64`, `windows-x86_64`, `linux-x86_64`, `wsl-x86_64`). `validate_platform(&str)` performs the same check.

- `platform` and `runtime` **must appear together or be omitted together**. Omitting both is a pre-1.1.0 legacy manifest and remains valid.
- `declarative` ⇒ `platform: "any"`, no `backend`, and no `implementations` (existing validation still requires a backend for implementations).
- `wasm` ⇒ `platform: "any"`, `backend` must be `Wasm`, `module` is a safe relative path ending in `.wasm`, `wit_version` is non-empty, and `limits` are valid.
- `native` ⇒ `platform` must be a concrete platform (not `"any"`), `backend` must be `Native`, and `executables` must be non-empty.
- Legacy native manifests (without `platform`/`runtime`, and omitting `backend.kind`) remain compatible; do not force-add fields to existing packs just to "upgrade" them.

### Manifest Shapes

Declarative-only pack (the Google Gmail-style `mcp` block is just an example; substitute any remote service):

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

WASM pack:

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

Native pack:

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

Keys in `executables` may be either legacy `"native"` or the host/marketplace `platformKey` (currently `<arch>-<os>`, e.g., `aarch64-macos`); `manifest.platform` is always `<os>-<arch>`. Do not mix the two formats. Native ZIPs are built per platform; WASM and declarative packs are built once.

### Rust Types

`eliteforge_agent_capability_runtime::manifest` (publicly re-exported) provides:

```rust
pub enum PackRuntimeKind { Declarative, Wasm, Native }
pub enum BackendKind { Native, Wasm }
pub struct WasmLimits { pub memory_mib: u64, pub fuel: u64, pub timeout_ms: u64 } // Default: 64 / 10_000_000 / 30_000
pub enum BackendEntrypoint {
    Native { executables: BTreeMap<String, String>, args: Vec<String> },
    Wasm { module: String, wit_version: String, limits: WasmLimits },
}
```

- `BackendEntrypoint` always serializes with `"kind"`. During deserialization, `native` may omit `kind` (for compatibility with legacy `tron.computer-use` manifests), whereas `wasm` must specify `kind: "wasm"` and `module`, with `wit_version` defaulting to `"1.0.0"`.
- Helper methods: `kind()`, `executables()`, `args()`, `native_executable(platform)`, `wasm_module()`, `wasm_limits()`. Use the `Option<&BTreeMap<..>>` returned by `executables()` instead of assuming a `backend.executables` field.
- Constants: `DEFAULT_WASM_MEMORY_MIB`, `MAX_WASM_MEMORY_MIB` (256), `DEFAULT_WASM_FUEL`, `DEFAULT_WASM_TIMEOUT_MS`, `DEFAULT_HTTP_RESPONSE_LIMIT_BYTES`, `MAX_HTTP_RESPONSE_LIMIT_BYTES` (16 MiB).
- Validation failures return `RuntimeError::Invalid(...)` from `CapabilityPackManifest::validate()`; the installer, host, and `CapabilityPackManager` share this implementation.

## 2. Tier 2b: WASI Preview 2 Sandboxed Component

Tier 2b packs are authored with `eliteforge-agent-capability-wasm-sdk` against the WIT contract `tron:capability@1.0.0` (`eliteforge-agent-capability-runtime/wit/tron-capability.wit`). Minimal pack:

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
# Place the artifact at wasm/<pack>.wasm and reference it from manifest backend.module
```

You can also scaffold a project:

```sh
cargo run -p eliteforge-agent-capability-wasm-sdk --bin eliteforge-capability-wasm-scaffold -- \
  --id com.example.notes.wasm --name "Example Notes" --dir ./notes-wasm
```

- `CapabilityPackage` requires `Default + Send + Sync + 'static`. `export_capability!(Type)` exports `tool-provider`'s `list-tools` / `call-tool` and generates the component ABI. `ToolDefinition.input_schema` is a JSON string; `ToolResult::json` returns both text and structured output; `ToolError::indeterminate` indicates side effects may have occurred and must not be retried blindly.
- The host must enable the `wasm-runtime` feature (`--features wasm-runtime`) on the build containing `CapabilityPackManager` / the installer; otherwise `wasm_runtime_available()` is `false` and WASM packs cannot run. `wasm-runtime` enables both wasmtime and wasmtime-wasi (Preview 2).
- Hard sandbox: no preopened filesystem, no env vars or argv, no raw sockets. Execution is bounded by `memory_mib` (≤256), fuel, epoch timeouts, and a host fallback timeout; timeouts and traps after invocation begins are reported as indeterminate.
- Guests can leave the sandbox only through WIT host imports: `tron:capability/http` (`host::http::request`, `host::http_get`, `host::http_post_json`; requires `http.request` + `http.host:<bare-host>`, plus `variable.use:<exact-key>` for variable credentials; redirects disabled, private/metadata/loopback blocked, 4 MiB response cap, last-hop credential injection), `external-account` (`host::external_account::list_accounts`, requires `external_account.list`; returns redacted summaries only, and the account kind must be declared in `manifest.external_accounts`), `storage` (`storage_get/set`, `storage::delete/list_keys`, requires `storage.read` / `storage.write`; pack/run-isolated KV), and `log` (`log.write`, redacted by the host). `wasi:http` and WASI TCP/UDP/DNS are not linked.
- HTTP credentials are declared via `CredentialBinding::ExternalAccount(ExternalAccountCredential { account_kind, scopes })` or `CredentialBinding::Variable(VariableCredential { variable, header, prefix })`; the host resolves them from `ExternalAccountBroker` or `HttpVariableProvider`, and the guest never sees the raw token. `Variable` key names must be allowlisted verbatim via `variable.use:<key>` in `manifest.permissions` (no wildcards); missing entries fail before resolution or egress. End-to-end auth headers such as `Authorization` and `Cookie` may be injected by the host for credentials, while transport/framing headers (`Host`, `Content-Length`, `Connection`, `Transfer-Encoding`, etc.) remain forbidden even for credentials. Guest-supplied and static `headers` keep the stricter policy forbidding `Authorization`, `Cookie`, `Proxy-Authorization`, etc.

## 3. Tier 1: Declarative HTTP Tools (`http_tools`)

`http_tools` is a top-level manifest array. When present, `HttpDeclarationFactoryPlugin` (plugin ID `framework.http-declaration-factory`) materializes declarations into in-process `ToolBinding`s with no native or WASM binary required. `LocalFirstCapabilityPack` already includes `http_tools_pack()`; hosts not using local-first must install `eliteforge_agent_official_plugin_tools_http::HttpDeclarationFactoryPlugin` themselves.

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

JSON fields use camelCase (`snake_case` aliases are also accepted). Rust types are `DeclarativeHttpToolDeclaration`, `DeclarativeHttpMethod`, `DeclarativeHttpOperationKind`, `DeclarativeHttpParameterMapping`, and `DeclarativeHttpCredentialBinding`.

| Field | Rules |
| --- | --- |
| `id` / `name` | Required; `id` follows capability pack ID rules and is unique within `http_tools` |
| `method` | `GET` / `POST` / `PUT` / `PATCH` / `DELETE` |
| `urlTemplate` | Required, `https://`, no embedded credentials; `{name}` placeholders pull values from `queryMapping`/`bodyMapping`; host must appear in `allowedHosts` |
| `allowedHosts` | Non-empty list of exact bare hosts (no wildcards); authoritative allowlist for final destinations |
| `inputSchema` | Optional; omitted/null defaults to `{"type":"object"}`; must be a JSON object |
| `queryMapping` / `bodyMapping` | Keys are parameter names; values are `{"input": "/pointer" or "field", "constant": "...", "required": false}` with exactly one of `input` or `constant`; `input` uses a JSON Pointer (e.g. `/query`) or top-level field name; `required` only rejects calls when the input is missing |
| `headers` | Static header constants; cannot directly set sensitive/transport headers like `Authorization`, `Cookie`, `Host`, or `Content-Length`—use `credential` instead |
| `responseLimitBytes` | Defaults to 1,048,576; range `1..=16,777,216` |
| `operationKind` | `query` (read-only) or `command` (write operation, which the host may gate behind confirmation). Although it defaults to `query`, declare it explicitly on every tool; never let `POST`/`PUT`/`PATCH`/`DELETE` silently default to `query` |
| `credential` | Omit for no credential; `{"kind":"external_account","accountKind","scopes","required"}` or `{"kind":"variable","variable","header":"Authorization","prefix":"Bearer "}` |

- `external_account` credentials: `accountKind` must be declared in `manifest.external_accounts`, and `scopes` must be a subset of that entry; when `required=true` (default), `scopes` must be non-empty. The actual token is injected by the host at the last hop and never appears in models, logs, or errors.
- `variable` credentials: resolved by the host's `Arc<dyn HttpVariableProvider>`. Install a default source via `HttpDeclarationFactoryPlugin::with_variable_provider(...)`, or override per run via `Arc<dyn HttpVariableProvider>` in `RunContext.extensions`; `resolve_variable(variable, run)` returns `SecretValue`. `variable` must be covered by an exact `variable.use:<key>` entry in `manifest.permissions`, otherwise manifest validation/installation rejects it. Host-injected headers may use `Authorization`/`Cookie`, but not `Host`, `Content-Length`, or hop-by-hop headers (static `headers` still forbid auth headers).
- Guardrails: HTTPS only, redirects never followed, private/loopback/link-local/metadata addresses blocked (including resolved DNS IPs), response size capped, and errors redacted. `HttpDeclarationFactoryPlugin::with_allow_loopback(true)` is strictly for local testing and does not relax `allowedHosts`.
- Without a manifest, construct `HttpToolsPlugin::from_declaration(declaration, HttpToolOptions { pack_id, namespace, allow_loopback, variable_provider, permissions, external_accounts })` and install it as a plugin; inspect the result via `declaration()` / `descriptor()`. Because this trusted host Rust API does not read a manifest, callers must supply equivalent authority explicitly: exact `variable.use:<key>` entries in `permissions` and `external_accounts` declarations are still validated and fail construction if missing. Prefer the manifest factory so validation stays centralized.

## 4. New Fields in MCP Declarations

`mcp[]` retains its existing shape with string `transport` (`{"id":"...","transport":"http","url":"..."}` or `transport: "stdio", program, args`) and adds four optional snake_case fields:

| Field | Values | Meaning |
| --- | --- | --- |
| `fallback_url` | `http(s)` URL | Fallback endpoint for headless/non-interactive runs (e.g., Google `/mcp/v1self`); used when `McpConfig.headless = true` and must not carry credentials or fragments |
| `elicitation` | `"auto"` (default) / `"disabled"` / `"fallback_on_headless"` | Elicitation policy for interactive vs. headless runs |
| `skills` | `{ "enabled": true }` (default `true`) | Whether to request SEP-2640 `io.modelcontextprotocol/skills` |
| `auth` | See below | Authentication binding; omitting equals `{"kind":"none"}` |

`auth` `kind` values (Rust enum `McpAuthDeclaration`):

- `{"kind":"none"}` (`McpAuthDeclaration::None`)
- `{"kind":"bearer_static"}` (`BearerStatic`; credentials are always held by the host, never written into the manifest)
- `{"kind":"external_account","accountKind":"google.workspace","scopes":[...]}` (`ExternalAccount { account_kind, scopes }`; `accountKind` is camelCase)
- `{"kind":"mcp_oauth","scopes":[...],"resource":"https://...","clientId":"..."}` (`McpOAuth { scopes, resource, client_id }`; last two optional, `clientId` is camelCase; serde tag is **`mcp_oauth`**, not `mcp_o_auth`)

These fields are declaration/policy data, not a ready-to-connect `McpConfig`. `McpDeclarationFactoryPlugin` (included by default in `mcp_tools_pack` / local-first) generates connections covering `transport`, `fallback_url`, and `skills.enabled`. Host runtime assembly must still wire `auth` into `McpTransport::StreamableHttp.auth_provider` and `elicitation` into `McpConfig.elicitation`/`headless` (as Tron's `McpService` does). Do not assume the `auth` fields perform automatic network authentication on their own.

When you need direct control over MCP behavior, configure `McpConfig` directly; see [Official Tools and Skills: Integrating MCP](tools.md#3-integrating-mcp). At the manifest layer, only structural checks (URLs, `accountKind`, etc.) run; capability packs cannot use these fields to read host secrets.

## 5. Compatibility with Legacy Fields

- `manifest_version` remains `1`; `platform`, `runtime`, `http_tools`, and the four new MCP fields are optional additions.
- Legacy manifests (without `platform`/`runtime`, without `backend.kind`, or MCP entries containing only `id`/`transport`) continue to pass `validate()`. However, a `wasm` backend must explicitly declare both `runtime: "wasm"` and `platform: "any"`.
- The new `framework` requirement is `^1.1.0`; older `^1.0.0`/`^1.0.13` packs remain installable on 1.1.0 hosts.

## 6. Host-Side Capability Slot Primitives

Framework 1.1.0 exposes the following public APIs for local hosts (Tron) to wire "UI directly invoking a pack's tools / sidecar pages" onto the same sandbox and lease machinery. All live at the `eliteforge_agent_capability_runtime` crate root (and are also visible under `wasm`):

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
// wasm/mod.rs (re-exported at crate root and wasm::; executes when feature = "wasm-runtime", otherwise returns WASM_UNAVAILABLE)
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
    pub fn for_descriptor(descriptor: &PageDescriptor) -> Self; // empty topics → AnyNonEmpty; non-empty → DeclaredOnly
}
impl PageSession {
    // Original 5-arg signature and behavior unchanged (equivalent to new_with_options(..., PageSessionOptions::new()))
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
    // Original 5-arg signature unchanged; defaults to PageSessionOptions::for_descriptor(&descriptor)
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

- **Resolving active instances**: `RuntimePlugin` contributes a `fw::CapabilityInstanceService(vec![instance])` for each selected capability pack instance. Hosts obtain `ServiceRegistry` from `framework.services()`:

  ```rust
  let services = framework.services()?;
  let directory = fw::CapabilityInstanceDirectory::from_services(&services);
  let instance = directory.find_by_pack_id(pack_id); // filters out retired instances
  ```

  You can also iterate `services.all::<fw::CapabilityInstanceService>()` and call `find_by_pack_id`. `CapabilityInstanceDirectory` is `pub struct CapabilityInstanceDirectory(pub Vec<Arc<BackendInstance>>)` and can be cached or rebuilt on the host side.
- **Direct WASM tool invocation**: `invoke_tool_for_host` is the host entrypoint (e.g., UI calls via `/api/v1/capabilities/packs/{id}/tools/{name}/invoke`). It shares the exact same entrypoint as `BackendInstance::wasm_call_tool` (backed by crate-private `wasm::call_tool`): per-instance cached Wasmtime store, linear memory limit, fuel, 10 ms epoch interruption and wall-clock timeout, `RunContext` cancellation, `HttpGuardPolicy`, credential binding, and `variable.use:<key>` allowlist. It does not check whether the tool name is in the catalog or validate argument schemas; callers should call `BackendInstance::wasm_list_tools()` (or `wasm::list_tools(instance)`) first and validate inputs. Error mapping matches Agent invocations: guest failures map to `ToolError::Failed`, while timeouts, cancellations, and traps map to `ToolError::Indeterminate`—never auto-retry calls with side effects.
- **WASM runtime log sink and deadline**: guest `log.write` writes to host stderr (`StderrWasmLogSink`) by default; the host may insert `Arc<dyn WasmLogSink>` into `RunContext.extensions` (or call `wasm::set_wasm_log_sink(&mut run, sink)`) to override the sink for a single run. `wasm::list_tools(instance)` clears that invocation's deadline upon returning successfully.
- **Tier 3 sidecar page sessions**: `PageSession::new_for_pack` accepts a caller-built `PageDescriptor` (e.g., built from a Tron surface: `id = surfaceId`, `title`, `plugin = packId`, `entry = surface entry`, `permissions`, `topics`). Unlike `PageSession::new(instance, page, ...)`, it does **not** require the page to be registered in `manifest.pages` and is not restricted by the instance's page selection set. `descriptor.permissions` is still intersected with `grants`; the session holds a `page` `UsageLease` released on `close()` or drop.
  - The 5-argument `new_for_pack` signature is unchanged and defaults to `PageSessionOptions::for_descriptor(&descriptor)`: when `descriptor.topics` is empty, the policy is `TopicPolicy::AnyNonEmpty` (letting Tier 3 sidecars push any non-empty topic via `host.page.publish`); when non-empty, the policy is `TopicPolicy::DeclaredOnly`. Use `new_for_pack_with_options(..., options)` with `PageSessionOptions { topic_policy }` (`DeclaredOnly` / `AnyNonEmpty` / `Custom(Arc<dyn Fn(&str) -> bool + Send + Sync>)`) to customize. `publish` is always checked by `TopicPolicy::permits`, and empty topics are always rejected. `PageSession::new` (the `manifest.pages` path) defaults to `DeclaredOnly` and also adds `new_with_options` for explicit policies.
  - `session.id()`, `session.descriptor()`, and `instance.identity` are public: `session.call(session.id(), &instance.identity, method, params).await`. `PageHost` is implemented by the host to handle `host.page.<capability>` callbacks; pass `Arc::new(NoPageHost)` if only pushing events (`host.page.publish` runs before permission checks).
  - Note: on the Tier 3 native backend side, the SDK's `BackendServer` still checks whether the page ID is in `contributions.pages` (populated from `manifest.pages` and instance selection). For the backend to actually handle `page.call`, declare the descriptor's `id` in `manifest.pages`; a page ID allowed only by host `new_for_pack` without a `manifest.pages` entry is rejected by the backend as `unknown page`.
- **Permission validation**: `eliteforge_agent_capability_runtime::validate_permission_entry(entry)` (exported at crate root and under `permissions::`, shared by manifest validation; legacy `wasm::validate_permission_entry` has been removed) requires non-empty entries ≤ 128 bytes with no whitespace, control characters, or `*` wildcards. Rules are data-driven by namespace (`WASM_PERMISSION_RULES` and `RPC_PERMISSION_RULES` re-exported at crate root, merged with standard UI rules; `permissions::permission_rules()` returns the full set):
  - WASM sandbox: `http.request`, `http.host:<bare-host>`, `variable.use:<key>`, `external_account.list` / `external_account.acquire`, `storage.read` / `storage.write`, `log.write`.
  - Standard UI permissions: `tools.call`, `backend.call`, `agent.read`.
  - Host RPC (single source of truth in `RunHost::dispatch`, declared verbatim in manifest): `tools.list`, `tools.invoke`, `agent.spawn_child`, `thread.create` / `thread.wait` / `thread.close`, `context.identity`, `estimator.message`, `model.invoke`, `conversation.snapshot` / `conversation.append`, `extension.invoke`, `output`, `interaction.publish` / `interaction.get`, `state.load` / `state.create` / `state.claim` / `state.commit` / `state.release` / `state.renew`.
  - Open extension namespace: `host.<segment>(.<segment>)*`, where each segment contains only lowercase ASCII letters, digits, `_`, and `-` (empty segments, uppercase, and whitespace are rejected).

  Invalid entries or typos inside known namespaces (including case variants and wildcards) are rejected, while unknown namespaces remain accepted for compatibility. A `runtime: "wasm"` manifest declaring non-empty `implementations` is rejected by `validate()`. `surfaces.json.permissions` must be a subset of `manifest.permissions` and obeys the same rules.
