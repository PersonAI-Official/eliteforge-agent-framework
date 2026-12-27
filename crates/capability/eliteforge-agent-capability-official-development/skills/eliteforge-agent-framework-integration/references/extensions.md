# 工具、插件与业务能力包

本章用订单查询演示完整扩展链。订单示例附带独立的 `Cargo.lock`，请保留它并使用 `cargo check --locked` 构建，复制到其他目录时需按入门示例调整 Cargo.toml 中的相对路径。可复制文件在技能的 `assets/order-agent/` 中，所有源码都随技能分发。示例增加 `eliteforge-agent-core`（同一 checkout）、`async-trait = "0.1"` 和 `serde_json = "1"`。

## 1. 先选扩展形式

| 目标 | 首选写法 |
| --- | --- |
| 添加一个可调用操作 | 实现 `Tool`，用 `ToolBindingPlugin` 绑定描述 |
| 每个用户看到不同的工具集 | 实现 `ToolProvider::lease`，由宿主上下文限定目录 |
| 添加角色/业务指令 | `ContextContributor` 或 `FixedInstructions` |
| 多个实现作为一个产品功能复用 | `CapabilityPackBuilder` + `#[capability]` / `#[capability_factory]` |
| 创建连接、共享资源、启动后台任务 | 自定义 `Plugin::install/ready` |
| 调用前审批/禁止写入 | `ToolPolicy`，不在描述文字中模拟权限 |
| 拦截执行或记录耗时 | 对应 Run/Model/Tool Middleware |
| 宿主按钮直接调用业务功能 | 普通业务服务或 `AgentOperation`；不必让 LLM 生成工具调用 |
| 让能力包使用用户的 GitHub 等外部账号 | 宿主安装 `ExternalAccountBroker`，包声明 `external_accounts` 并经 `host.external_account.*` 取短期令牌；见第 7 节 |

## 2. 定义模型可调用的工具

以下是一个完整工具模块，既能直接注册，也能作为能力包工厂的输出：

```rust
use async_trait::async_trait;
use eliteforge_agent_core::*;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

pub struct LookupOrder(pub Arc<BTreeMap<String, String>>);

#[async_trait]
impl Tool for LookupOrder {
    async fn call(&self, args: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        if context.is_cancelled() {
            return Err(ToolError::Failed("订单查询已取消".into()));
        }
        let id = args["order_id"].as_str()
            .ok_or_else(|| ToolError::Failed("order_id 必须是字符串".into()))?;
        Ok(match self.0.get(id) {
            Some(status) => ToolOutput::text(format!("订单 {id}：{status}")),
            None => ToolOutput::error(format!("没有找到订单 {id}")),
        })
    }
}

pub fn order_plugin(orders: Arc<BTreeMap<String, String>>) -> ToolBindingPlugin {
    ToolBindingPlugin::new(
        "shop.orders",
        ToolBinding::new(
            ToolDescriptor::new(
                "shop.orders.lookup", "lookup_order", "根据订单号查询订单状态",
                json!({
                    "type": "object",
                    "properties": {"order_id": {"type": "string"}},
                    "required": ["order_id"],
                    "additionalProperties": false
                }),
            ).with_operation_kind(ToolOperationKind::Query),
            LookupOrder(orders),
        ),
    )
}
```

三个名字分别是：`shop.orders` 插件/Provider ID，`shop.orders.lookup` 工具内部 ID，`lookup_order` 模型调用名。三者不互换。

在现有 `FrameworkBuilder` 上 `.plugin(order_plugin(orders))` 安装，其中 `orders` 是宿主构造的 `Arc<BTreeMap<String,String>>`。Agent 必须选择：

```rust
let selection = eliteforge_agent_framework::AgentSelection {
    tool_providers: Some(vec!["shop.orders".into()]),
    tools: Some(vec!["shop.orders.lookup".into()]),
    ..Default::default()
};
```

输入“查询 A100”后，支持工具调用的模型可发出 `lookup_order({"order_id":"A100"})`；Framework 校验 schema、策略和预算，再调用 `Tool::call`，将结果交回模型继续生成答复。不能仅看最终自然语言就断定工具执行过，应从运行事件/历史确认工具调用与结果。

每个自研工具的 `ToolDescriptor` **必须**显式调用 `.with_operation_kind(...)`，禁止留空默认为 `Unknown`：纯读取/列表/检索标 `Query`；写数据、发消息、启动进程或持久化记录（即使仅写入会话目录或交付记录）标 `Command`。仅在转发外部不可控元数据且上游未提供只读提示（例如未携带 `readOnlyHint` 的远程 MCP 或第三方 SDK 工具）时允许保留 `Unknown`。`ToolOutput::error` 是模型可见的业务失败；`ToolError` 表示调用本身未能可靠完成。真实 HTTP/数据库调用要响应 `context.cancelled()`、限制时间，并把账号权限绑定在宿主服务中。写工具使用业务幂等键；网络断开不能当成“肯定没执行”。

## 3. 将工具和指令封装为业务能力包

在上一节模块中追加如下配置和工厂（不要同时手工注册同一个 `order_plugin`）：

```rust
pub struct ShopConfig {
    pub name: String,
    pub orders: Arc<BTreeMap<String, String>>,
}

#[capability_factory(pack = "shop", id = "shop.orders", config = ShopConfig)]
fn orders_factory(config: &ShopConfig) -> ToolBindingPlugin {
    order_plugin(config.orders.clone())
}

#[capability_factory(pack = "shop", id = "shop.instructions", config = ShopConfig)]
fn instructions_factory(config: &ShopConfig) -> ContextContributorPlugin {
    ContextContributorPlugin::new(
        "shop.instructions",
        FixedInstructions::new(
            "shop.instructions",
            format!("你是{}的客服。查询订单必须调用 lookup_order。", config.name),
        ),
    )
}

pub fn shop_pack(config: ShopConfig) -> CapabilityPackBuilder<ShopConfig> {
    CapabilityPackBuilder::new("shop", config)
}
```

应用装配时：

```rust
let builder = builder.capability_pack(shop_pack(ShopConfig {
    name: "星河商店".into(),
    orders: Arc::new(BTreeMap::from([("A100".into(), "已发货".into())])),
}));
```

Agent 选择工具的同时加 `context_sources: Some(vec!["shop.instructions".into()])`。包是安装单元，不是权限单位。Cargo 引入 crate 只完成编译链接；调用 `.capability_pack(shop_pack(...))` 才选中并执行工厂。

要组合子包，用 `.include(other_pack)`。`depends_on` 只排序与校验依赖，不会自动启用子包。多个父包各自 `.include` 同一个子包（菱形依赖）时只选中一次，先遍历到的父包的实例生效；但顶层 roots 之间重复 id，或某个 root 同时又被其他 root `.include` 为子包，仍报 `CapabilityError::DuplicatePack`，包含环则报 `PackCycle`。工厂必须是同步函数；异步连接建立放到返回插件的 `install`。

模板的 `orders.rs` 还演示了另一种写法：在 `ContextContributor` 的 impl 上直接加 `#[capability(pack = "shop", id = "shop.instructions", config = ShopConfig, factory = ShopInstructions::from_config)]`。这适合已有 trait 实现；`#[capability_factory]` 则适合工具描述、第三方类型和配置对象。两种方案选一种，不能给同一 ID 重复注册。

## 4. 创建自己的扩展接口

例如业务插件需要多个支付审核规则：

```rust
use eliteforge_agent_core::{extension_point, capability};

#[extension_point]
pub trait PaymentRule: Send + Sync {
    fn allow(&self, total_cents: u64) -> bool;
}

#[derive(Default)]
pub struct SmallPayment;

#[capability(pack = "shop.rules")]
impl PaymentRule for SmallPayment {
    fn allow(&self, total_cents: u64) -> bool { total_cents <= 10_000 }
}
```

应用选择 `CapabilityPackBuilder::new("shop.rules", ())`。消费插件在 `ready` 中用 `context.extensions::<dyn PaymentRule>()` 获取所有实现。唯一实现接口用 `#[extension_point(single)]`，读取用 `context.extension::<dyn PaymentRule>()`；重复唯一实现会在装配时失败。

## 5. 管理资源的 Plugin

下面的完整插件管理一个后台任务。示例额外需要 `tokio` 的 `sync` feature。

```rust
use async_trait::async_trait;
use eliteforge_agent_core::{Plugin, PluginContext, PluginError};
use std::sync::{Arc, Mutex};

pub struct WorkerPlugin;

#[async_trait]
impl Plugin for WorkerPlugin {
    fn id(&self) -> &str { "shop.worker" }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            // 真实后台循环应在此监听 stopped，并在停止时结束 I/O。
            let _ = stopped.await;
        });
        let stop = Arc::new(Mutex::new(Some(stop)));
        let cleanup_stop = stop.clone();
        let abort = task.abort_handle();
        context.on_cleanup(move || {
            if let Ok(mut guard) = cleanup_stop.lock() {
                if let Some(stop) = guard.take() { let _ = stop.send(()); }
            }
            abort.abort();
        });
        context.on_shutdown(move || async move {
            if let Ok(mut guard) = stop.lock() {
                if let Some(stop) = guard.take() { let _ = stop.send(()); }
            }
            let _ = task.await;
            Ok(())
        });
        Ok(())
    }
}
```

`install` 注册服务并立即登记清理。`ready` 在所有插件安装结束后读取完整服务集合、校验消费者绑定，不能再注册新服务。正常关闭用异步 `on_shutdown`，构建失败/取消的兜底用同步 `on_cleanup`；不要依赖事件监听器释放资源。

```mermaid
flowchart LR
    S[选包] --> F[同步工厂]
    F --> I[全部 install]
    I --> R[全部 ready]
    R --> A[构建 Agent]
    I --> E[失败：逆序清理]
    R --> E
    A --> C[Framework close：关闭共享资源]
```

## 6. 中间件

记录每次 Run 正常返回的耗时：

```rust
use async_trait::async_trait;
use eliteforge_agent_core::*;

pub struct Timing;
#[async_trait]
impl RunMiddleware for Timing {
    async fn intercept(
        &self, _: &RunRequest, _: &RunContext, next: RunNext<'_>,
    ) -> Result<RunResult, AgentError> {
        let started = std::time::Instant::now();
        let result = next.run().await;
        eprintln!("success={} elapsed={:?}", result.is_ok(), started.elapsed());
        result
    }
}
```

在 builder 上安装 `.plugin(RunMiddlewarePlugin::new("shop.timing", Timing))`。`next` 只能调用一次。ModelMiddleware 包围 Chat 调用；ToolMiddleware 包围工具调用。取消时 future 可被丢弃，普通后置代码不会保证执行；资源释放仍按插件生命周期处理。

## 7. 外部账号与 OAuth2 引擎

能力包需要使用用户的外部账号（GitHub、GitLab、云盘等）时，不自行保存 token。职责分为三部分：

| 角色 | 归属 | 职责 |
| --- | --- | --- |
| `ExternalAccountBroker` | 宿主 | 保存已连接账号与凭据，校验运行归属，签发短期访问令牌 |
| `OAuth2Engine`（`framework.oauth2-engine`） | Framework 内置默认引擎、自定义进程内插件或 sidecar | 执行授权跳转、换码、刷新、撤销与 Resource Indicator 等协议步骤 |
| `OAuth2DiscoveryEngine` | Framework 内置默认引擎或自定义进程内实现 | RFC 9728 / RFC 8414 发现、CIMD / DCR 客户端注册与 MCP OAuth 组合流程 |
| 包 manifest `external_accounts` + `permissions` | 能力包 | 声明需要的账号类型与 scope，经 Host API 取令牌 |

类型由 `eliteforge-agent-external-account` crate 定义，`eliteforge-agent-framework` 与 `eliteforge-agent-capability-runtime` 重导出。`SecretValue` 的 `Debug`/`Display` 固定输出 `[REDACTED]`，但为跨 RPC 仍序列化为普通字符串：不要把含 `SecretValue` 的序列化结果写入日志。

### 默认内置引擎与 MCP OAuth 2.1 发现

Framework 1.1.0 起自带进程内实现 `eliteforge-agent-official-plugin-oauth2`，一般的 OAuth2 接入不再需要单独安装 sidecar 能力包：

```rust
use eliteforge_agent_official_plugin_oauth2::{OAuth2DefaultPlugin, OAuth2EngineConfig};

// 自己组装 FrameworkBuilder 的宿主：
let builder = builder.plugin(OAuth2DefaultPlugin::new());
// LocalFirstCapabilityPack 已默认装配它；不要重复 .plugin，否则插件 ID 冲突。
// 可显式替换或关闭：.oauth2(OAuth2DefaultPlugin::with_config(...)) / .without_oauth2()
```

- 默认插件的插件/实现 ID 固定为 `framework.oauth2.default`；`install` 同时贡献 `OAuth2EngineService`、`dyn OAuth2Engine` 与 `dyn OAuth2DiscoveryEngine`。`framework.oauth2-engine` 仍是唯一选择入口：`OAuth2EnginePlugin::named("host.oauth2", HostOAuth2Engine)` 仍用于自定义引擎，两者可以并存，候选与优先级由宿主决定。
- `OAuth2EngineConfig { allow_loopback_http, timeout }` 由 `OAuth2DefaultPlugin::with_config(...)` / `HttpOAuth2Engine::with_config(...)` 传入。默认只允许 `https://`；`allow_loopback_http: true` 仅用于本地测试，不放松其它护栏。
- 默认引擎实现 `begin_authorize` / `exchange_code` / `refresh_token` / `revoke_token` 以及全部 discovery。安全约束：HTTPS；仅允许同 scheme/host/port 的重定向（≤5 跳）；拒绝 loopback、私网、链路本地、云元数据地址（包括 DNS 解析结果）；错误诊断剥离 URL query 与密钥；刷新时服务端未返回新 `refresh_token` 则保留旧值，刷新不重新请求 userinfo。错误诊断不要自行拼接原始请求或 secret。
- 自定义 `OAuth2Engine` 只需实现原有四个 token 方法；`OAuth2Engine` 上的 discovery 方法带默认实现，未支持时返回 `ExternalAccountError::Invalid`。旧引擎实现无需改动即可编译，但不会凭空获得发现能力。

#### 发现 API

`eliteforge-agent-external-account` 定义、`eliteforge-agent-framework` 与 `eliteforge-agent-capability-runtime` 重导出：

- `OAuth2DiscoveryEngine`（自身也是 `#[extension_point(select)]` 扩展点）：`discover_protected_resource(&self, resource_url: &str) -> Result<ProtectedResourceMetadata, ExternalAccountError>`、`discover_authorization_server(&self, issuer: &str) -> Result<AuthorizationServerMetadata, ExternalAccountError>`、`register_dynamic_client(&self, request: &OAuth2ClientRegistrationRequest) -> Result<OAuth2ClientRegistration, ExternalAccountError>`、`discover_mcp_oauth(&self, request: &OAuth2McpDiscoveryRequest) -> Result<OAuth2McpDiscovery, ExternalAccountError>`（默认实现串起前三步）。
- `OAuth2Engine` 上有**同名带默认实现**的方法，因此 `Arc<dyn OAuth2Engine>` 可以直接调用 `engine.discover_mcp_oauth(...)`。
- `ProtectedResourceMetadata`（RFC 9728）：`resource`、`authorization_servers`、`scopes_supported`、`bearer_methods_supported`，可选 `resource_name` / `resource_documentation`，未知字段进入 `extra`。
- `AuthorizationServerMetadata`（RFC 8414 / OIDC Discovery）：`issuer`、`authorization_endpoint`、`token_endpoint`、`revocation_endpoint`、`registration_endpoint`、`client_id_metadata_document_supported`、`code_challenge_methods_supported`，以及 `scopes_supported`、`response_types_supported`、`grant_types_supported`、`token_endpoint_auth_methods_supported`、`userinfo_endpoint`、`extra`。
- `WwwAuthenticateChallenge`：`scheme`、`realm`、`error`、`error_description`、`scope`、`resource_metadata`；`parse(header)` 优先取 `Bearer`，另有 `parse_bearer`、`parse_all`、`scopes()`、`is_insufficient_scope()`。
- `OAuth2McpDiscoveryRequest`：`resource_url`、`redirect_uris`、`client_name`、`scopes`、`client_id_metadata_document`、`preconfigured_client_id`、`preconfigured_client_secret`、`token_endpoint_auth_method`。
- `OAuth2McpDiscovery { protected_resource, authorization_server, client }`；`client: OAuth2ClientRegistration { client_id, client_secret, method, registration_access_token, registration_client_uri, client_secret_expires_at, client_id_issued_at }`，`OAuth2ClientRegistrationMethod::{ClientIdMetadataDocument, DynamicClientRegistration, Preconfigured}`。
- `OAuth2McpDiscovery::provider_spec(provider_id, account_kind, display_name, default_scopes) -> OAuth2ProviderSpec`：把发现结果转成 `begin_authorize` / `exchange_code` 需要的 provider（`use_pkce: true`，填好授权/令牌/撤销/userinfo 端点与 client 凭据）。

宿主中完成第三方 MCP 的授权：

```rust
use eliteforge_agent_external_account::*;

let resource_url = "https://mcp.example.com/mcp".to_owned();
let discovery = engine.discover_mcp_oauth(&OAuth2McpDiscoveryRequest {
    resource_url: resource_url.clone(),
    redirect_uris: vec![redirect_uri.clone()],
    client_name: Some("My Host".into()),
    ..Default::default()
}).await?;
let provider = discovery.provider_spec(
    "mcp:orders", "mcp:orders", "Orders MCP", vec!["orders.read".into()],
);
let begin = engine.begin_authorize(&OAuth2BeginRequest {
    provider: provider.clone(), redirect_uri: redirect_uri.clone(),
    scopes: vec!["orders.read".into()], state: None,
    resource: Some(resource_url.clone()),
}).await?;
// 浏览器访问 begin.authorize_url 并处理回调后：
let grant = engine.exchange_code(&OAuth2ExchangeRequest {
    provider, code, pkce_verifier: begin.pkce_verifier,
    redirect_uri, resource: Some(resource_url),
}).await?;
```

- `discover_protected_resource` 先无凭据 GET resource URL，优先读取 `WWW-Authenticate` 的 `resource_metadata`；否则按 RFC 9728 well-known 探测。返回的 `resource` 必须与请求一致。`discover_authorization_server` 先 RFC 8414 well-known 再 OIDC Discovery，并校验 `issuer` 及所有发现端点的 HTTPS / SSRF 约束；`code_challenge_methods_supported` 非空且不含 S256 时拒绝。
- `register_dynamic_client`：`client_id_metadata_document_supported == true` 且提供了 `client_id_metadata_document` 时优先 CIMD（client id 即该 URL）；否则有 `registration_endpoint` 时走 RFC 7591 动态注册（`token_endpoint_auth_method` 缺省 `"none"`，`redirect_uris` 必填）；DCR 不可用或失败时回落 `preconfigured_client_id`；都没有则返回 `Invalid`。
- `OAuth2BeginRequest`、`OAuth2ExchangeRequest`、`OAuth2RefreshRequest` 都新增了 `resource: Option<String>`（RFC 8707 Resource Indicator），会分别写入授权 URL 与 token 请求表单；`ExternalCredentialRequest` 新增 `resource: Option<String>`（`force_refresh` 原已存在）。构造这些结构时须显式补齐 `resource`（可为 `None`）。
- `ExternalAccountError` 未新增变体：发现或协议失败使用 `Provider` / `Invalid`。

### 宿主：安装 Broker

```rust
use async_trait::async_trait;
use eliteforge_agent_external_account::*;
use eliteforge_agent_core::RunContext;

struct HostBroker; // 持有已认证用户、账号存储与凭据
#[async_trait]
impl ExternalAccountBroker for HostBroker {
    async fn list_accounts(&self, run: &RunContext, account_kind: &str)
        -> Result<Vec<ExternalAccountSummary>, ExternalAccountError> { /* 按运行归属过滤 */ unimplemented!() }
    async fn acquire_credential(&self, run: &RunContext, request: &ExternalCredentialRequest)
        -> Result<ExternalCredentialLease, ExternalAccountError> { /* 校验账号已授予 request.scopes，必要时刷新 */ unimplemented!() }
}
```

`ExternalAccountBroker` 不是扩展点，而是运行级宿主服务。Framework 在 `run.extensions.get::<Arc<dyn ExternalAccountBroker>>()` 查找；宿主为每个允许访问外部账号的运行放入：

```rust
let broker: std::sync::Arc<dyn ExternalAccountBroker> = std::sync::Arc::new(HostBroker);
request.extensions.insert(broker);
```

缺少 broker 时 Host API 返回 `ExternalAccountError::EngineNotInstalled`。`acquire_credential` 返回的 `ExternalCredentialLease` 只含 `account_code`、`token_type`、`bearer_token`、`expires_at`（Unix 毫秒，`0` 表示不过期），没有 refresh token 字段；刷新由 broker 自行完成。

### 自定义 OAuth2 引擎：进程内插件或 sidecar

进程内实现用 `OAuth2EnginePlugin` 注册，它同时贡献 `OAuth2EngineService` 与 `dyn OAuth2Engine` 扩展，broker 可用 `framework.services()?.extensions::<dyn OAuth2Engine>()` 取到引擎：

```rust
let builder = builder.plugin(OAuth2EnginePlugin::named("host.oauth2", HostOAuth2Engine));
```

sidecar 包在 manifest 中声明 `framework.oauth2-engine` 实现与 `oauth2_providers`，并用 `TypedBackend::oauth2_engine` 注册四个操作（`begin_authorize`、`exchange_code`、`refresh_token`、`revoke_token`，参数为 `{"request": …}`，camelCase）。注意 `CapabilityPackManifest` 顶层键沿用 snake_case（`oauth2_providers`、`external_accounts`），只有条目内部字段是 camelCase；写成 `oauth2Providers` 会被 `deny_unknown_fields` 拒绝。可选的 `description` 是 locale → 文案的映射（如 `{"zh-CN": "…", "en": "…"}`），宿主在能力包卡片上按请求语言选用，缺省时回退到 README。

自定义 sidecar 只覆盖四个 token 协议操作；`RemoteImplementation` 的 discovery 使用 `OAuth2Engine` 默认实现，因此 MCP OAuth 2.1 发现需要内置默认引擎或覆盖 discovery 方法的进程内引擎。

```rust
backend.oauth2_engine("pack.oauth2", std::sync::Arc::new(Engine))?;
```

```json
"implementations": [
  {"id": "pack.oauth2", "extension": "framework.oauth2-engine", "contract": "^1.0.0"}
],
"oauth2_providers": [
  {
    "id": "github", "accountKind": "github", "displayName": "GitHub",
    "authorizationUrl": "https://github.com/login/oauth/authorize",
    "tokenUrl": "https://github.com/login/oauth/access_token",
    "clientSecretRequired": true, "usePkce": true, "defaultScopes": ["read:user"],
    "scopes": [{"id": "read:user", "name": "读取用户信息"}],
    "extraAuthParams": {"prompt": "consent"}
  }
]
```

安装校验：`authorizationUrl`、`tokenUrl` 及可选的 `revocationUrl`、`userinfoUrl` 必须是 `https`，且不得携带 userinfo（拒绝 `https://user:pass@host` 这类把凭据写进 URL 的写法）；**禁止在 manifest 中写入 `clientId` 或 `clientSecret`**（两者统一由宿主在运行期注入，可用 `clientSecretRequired: true` 声明该提供商需要机密客户端密钥）；`id` 与 `accountKind` 遵循能力包 ID 规则（非空、≤128、仅字母数字与 `.-_`）；`id` 不得重复。`revocationUrl`、`userinfoUrl` 可省略。引擎错误以 `ExternalAccountError` 序列化到 `RpcFault.data`，宿主侧按原变体还原。

### 包侧：Host API

```rust
use eliteforge_agent_capability_runtime::BackendCallContext;
use eliteforge_agent_external_account::*;

async fn read_profile(context: &BackendCallContext) -> Result<ExternalCredentialLease, ExternalAccountError> {
    let _accounts = context.list_external_accounts("github").await?;
    context.acquire_external_account("github", &["read:user".into()], None, false).await
}
```

对应的原始 Host RPC 为 `host.external_account.list {accountKind}` → `ExternalAccountSummary[]` 与 `host.external_account.acquire {accountKind, scopes, accountCode?, forceRefresh?, resource?}` → `ExternalCredentialLease`，字段 camelCase。`resource` 是可选的 RFC 8707 resource indicator，映射到 `ExternalCredentialRequest.resource`；`BackendCallContext::acquire_external_account` 便利方法目前只有四个参数，需要透传 resource 时可直接调用公开的 `host_call("host.external_account.acquire", ...)` 并自行从 `RpcFault.data` 还原 `ExternalAccountError`。manifest 必须声明（顶层键 snake_case）：

```json
"permissions": ["external_account.list", "external_account.acquire"],
"external_accounts": [{"accountKind": "github", "required": true, "scopes": ["read:user"]}]
```

- 权限必须逐项声明 `external_account.list` 或 `external_account.acquire`，未声明返回 `host capability not declared`。manifest 校验会拒绝 `external_account.*` 等通配符，以及空白、大小写拼写错误。
- `list` 与 `acquire` 的 `accountKind` 都必须与 `external_accounts` 中某项精确相等（`required=false` 的条目同样算已声明），`list` 不能用来枚举未声明的账号类型；`acquire` 的 `scopes` 必须是该条目 `scopes` 的子集。越界时 Host 不调用 broker，返回 typed `RpcFault`（`code` `-32001`，`data` 为 `{"kind":"forbidden"}`），sidecar 经 `BackendCallContext` 还原为 `ExternalAccountError::Forbidden`。
- `external_accounts[].accountKind` 非空且不重复；`required=true`（默认）时至少声明一个 scope，`required=false` 可为空。
- broker 失败时 `ExternalAccountError` 从 `RpcFault.data` 还原为具体变体，例如 `Forbidden`、`NotConnected`、`InsufficientScopes{missing_scopes}`、`ReauthorizationRequired`；仅拿到 `bearer_token.expose()` 向 provider 发请求，不写日志、不持久化。
