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

只读声明用 `Query`，写数据/启动进程用 `Command`；不标记默认为 `Unknown`。`ToolOutput::error` 是模型可见的业务失败；`ToolError` 表示调用本身未能可靠完成。真实 HTTP/数据库调用要响应 `context.cancelled()`、限制时间，并把账号权限绑定在宿主服务中。写工具使用业务幂等键；网络断开不能当成“肯定没执行”。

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
| `OAuth2Engine`（`framework.oauth2-engine`） | 插件或 sidecar 实现 | 执行授权跳转、换码、刷新、撤销等协议步骤 |
| 包 manifest `external_accounts` + `permissions` | 能力包 | 声明需要的账号类型与 scope，经 Host API 取令牌 |

类型由 `eliteforge-agent-external-account` crate 定义，`eliteforge-agent-framework` 与 `eliteforge-agent-capability-runtime` 重导出。`SecretValue` 的 `Debug`/`Display` 固定输出 `[REDACTED]`，但为跨 RPC 仍序列化为普通字符串：不要把含 `SecretValue` 的序列化结果写入日志。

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

### OAuth2 引擎：进程内插件或 sidecar

进程内实现用 `OAuth2EnginePlugin` 注册，它同时贡献 `OAuth2EngineService` 与 `dyn OAuth2Engine` 扩展，broker 可用 `framework.services()?.extensions::<dyn OAuth2Engine>()` 取到引擎：

```rust
let builder = builder.plugin(OAuth2EnginePlugin::named("host.oauth2", HostOAuth2Engine));
```

sidecar 包在 manifest 中声明 `framework.oauth2-engine` 实现与 `oauth2_providers`，并用 `TypedBackend::oauth2_engine` 注册四个操作（`begin_authorize`、`exchange_code`、`refresh_token`、`revoke_token`，参数为 `{"request": …}`，camelCase）。注意 `CapabilityPackManifest` 顶层键沿用 snake_case（`oauth2_providers`、`external_accounts`），只有条目内部字段是 camelCase；写成 `oauth2Providers` 会被 `deny_unknown_fields` 拒绝。可选的 `description` 是 locale → 文案的映射（如 `{"zh-CN": "…", "en": "…"}`），宿主在能力包卡片上按请求语言选用，缺省时回退到 README：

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
    "clientId": "<client id>", "usePkce": true, "defaultScopes": ["read:user"],
    "scopes": [{"id": "read:user", "name": "读取用户信息"}],
    "extraAuthParams": {"prompt": "consent"}
  }
]
```

安装校验：`authorizationUrl`、`tokenUrl` 及可选的 `revocationUrl`、`userinfoUrl` 必须是 `https`，且不得携带 userinfo（拒绝 `https://user:pass@host` 这类把凭据写进 URL 的写法）；`clientId` 不能为空；`id` 与 `accountKind` 遵循能力包 ID 规则（非空、≤128、仅字母数字与 `.-_`）；`id` 不得重复。`clientSecret`、`revocationUrl`、`userinfoUrl` 可省略。引擎错误以 `ExternalAccountError` 序列化到 `RpcFault.data`，宿主侧按原变体还原。

### 包侧：Host API

```rust
use eliteforge_agent_capability_runtime::BackendCallContext;
use eliteforge_agent_external_account::*;

async fn read_profile(context: &BackendCallContext) -> Result<ExternalCredentialLease, ExternalAccountError> {
    let _accounts = context.list_external_accounts("github").await?;
    context.acquire_external_account("github", &["read:user".into()], None, false).await
}
```

对应的原始 Host RPC 为 `host.external_account.list {accountKind}` → `ExternalAccountSummary[]` 与 `host.external_account.acquire {accountKind, scopes, accountCode?, forceRefresh?}` → `ExternalCredentialLease`，字段 camelCase。manifest 必须声明（顶层键 snake_case）：

```json
"permissions": ["external_account.list", "external_account.acquire"],
"external_accounts": [{"accountKind": "github", "required": true, "scopes": ["read:user"]}]
```

- 权限沿用前缀规则：`external_account.list`、`external_account.acquire` 或 `external_account.*`，未声明返回 `host capability not declared`。
- `list` 与 `acquire` 的 `accountKind` 都必须与 `external_accounts` 中某项精确相等（`required=false` 的条目同样算已声明），`list` 不能用来枚举未声明的账号类型；`acquire` 的 `scopes` 必须是该条目 `scopes` 的子集。越界时 Host 不调用 broker，返回 typed `RpcFault`（`code` `-32001`，`data` 为 `{"kind":"forbidden"}`），sidecar 经 `BackendCallContext` 还原为 `ExternalAccountError::Forbidden`。
- `external_accounts[].accountKind` 非空且不重复；`required=true`（默认）时至少声明一个 scope，`required=false` 可为空。
- broker 失败时 `ExternalAccountError` 从 `RpcFault.data` 还原为具体变体，例如 `Forbidden`、`NotConnected`、`InsufficientScopes{missing_scopes}`、`ReauthorizationRequired`；仅拿到 `bearer_token.expose()` 向 provider 发请求，不写日志、不持久化。
