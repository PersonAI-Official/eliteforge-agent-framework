# Tools, Plugins, and Business Capability Packs

This chapter demonstrates the complete extension chain using order lookup. The order example ships with its own `Cargo.lock`—keep it and build with `cargo check --locked`; when copying it elsewhere, adjust the relative paths in `Cargo.toml` following the starter example. Copyable files live in the skill's `assets/order-agent/`, and all sources are distributed with the skill. The example adds `eliteforge-agent-core` (same checkout), `async-trait = "0.1"`, and `serde_json = "1"`.

## 1. Choose the Extension Form First

| Goal | Preferred Approach |
| --- | --- |
| Add a callable action | Implement `Tool` and bind its descriptor with `ToolBindingPlugin` |
| Show a different tool set per user | Implement `ToolProvider::lease`, scoping the catalog by host context |
| Add role or business instructions | `ContextContributor` or `FixedInstructions` |
| Reuse multiple implementations as one product feature | `CapabilityPackBuilder` + `#[capability]` / `#[capability_factory]` |
| Create connections, shared resources, or background tasks | Custom `Plugin::install/ready` |
| Require approval or block writes before invocation | `ToolPolicy` (do not simulate permissions in descriptions) |
| Intercept execution or measure latency | Corresponding Run / Model / Tool Middleware |
| Invoke business logic directly from a host button | Ordinary business service or `AgentOperation`; no need to ask an LLM to call a tool |
| Let a capability pack use a user's external account (e.g. GitHub) | Host installs `ExternalAccountBroker`; pack declares `external_accounts` and fetches short-lived tokens via `host.external_account.*` (see Section 7) |

## 2. Define a Model-Callable Tool

Below is a complete tool module that can be registered directly or emitted from a capability pack factory:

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
            return Err(ToolError::Failed("Order lookup cancelled".into()));
        }
        let id = args["order_id"].as_str()
            .ok_or_else(|| ToolError::Failed("order_id must be a string".into()))?;
        Ok(match self.0.get(id) {
            Some(status) => ToolOutput::text(format!("Order {id}: {status}")),
            None => ToolOutput::error(format!("Order {id} not found")),
        })
    }
}

pub fn order_plugin(orders: Arc<BTreeMap<String, String>>) -> ToolBindingPlugin {
    ToolBindingPlugin::new(
        "shop.orders",
        ToolBinding::new(
            ToolDescriptor::new(
                "shop.orders.lookup", "lookup_order", "Look up order status by order ID",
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

The three names are distinct and not interchangeable: `shop.orders` is the plugin/Provider ID, `shop.orders.lookup` is the internal tool ID, and `lookup_order` is the model call name.

Install it on the existing `FrameworkBuilder` with `.plugin(order_plugin(orders))`, where `orders` is an `Arc<BTreeMap<String,String>>` constructed by the host. The Agent must select it explicitly:

```rust
let selection = eliteforge_agent_framework::AgentSelection {
    tool_providers: Some(vec!["shop.orders".into()]),
    tools: Some(vec!["shop.orders.lookup".into()]),
    ..Default::default()
};
```

Given the input "Check A100", a tool-capable model can emit `lookup_order({"order_id":"A100"})`. The Framework validates the schema, policies, and budget, calls `Tool::call`, and feeds the result back to the model to generate the reply. Do not judge whether a tool ran solely from the final natural-language answer—verify tool calls and results in run events or history.

Every custom tool's `ToolDescriptor` **must** call `.with_operation_kind(...)` explicitly—never leave it at the default `Unknown`: mark pure read/list/search operations as `Query`, and mark operations that write data, send messages, spawn processes, or persist records (even if only to a session directory or delivery log) as `Command`. Leaving `Unknown` is allowed only when forwarding uncontrollable external metadata whose upstream lacks a read-only hint (such as a remote MCP or third-party SDK tool without `readOnlyHint`). `ToolOutput::error` represents a model-visible business failure; `ToolError` means the invocation itself could not complete reliably. Real HTTP or database calls must respect `context.cancelled()`, enforce timeouts, and bind account permissions in the host service. Write tools should use business idempotency keys; a dropped network connection does not guarantee the operation did not run.

## 3. Package Tools and Instructions as a Business Capability Pack

Append the following configuration and factories to the module from the previous section (do not also register the same `order_plugin` manually):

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
            format!("You are customer support for {}. Always call lookup_order to check orders.", config.name),
        ),
    )
}

pub fn shop_pack(config: ShopConfig) -> CapabilityPackBuilder<ShopConfig> {
    CapabilityPackBuilder::new("shop", config)
}
```

When assembling the app:

```rust
let builder = builder.capability_pack(shop_pack(ShopConfig {
    name: "Starlight Shop".into(),
    orders: Arc::new(BTreeMap::from([("A100".into(), "Shipped".into())])),
}));
```

Add `context_sources: Some(vec!["shop.instructions".into()])` alongside the Agent's tool selection. A pack is an installation unit, not a permission boundary. Adding a crate in Cargo only compiles and links it; calling `.capability_pack(shop_pack(...))` is what selects the pack and runs its factories.

To compose child packs, use `.include(other_pack)`. `depends_on` only orders and validates dependencies—it does not enable child packs automatically. When multiple parent packs each `.include` the same child pack (diamond dependency), it is selected once and the first-visited parent's instance wins; however, duplicate IDs among top-level roots, or a root also `.include`d by another root, still fail with `CapabilityError::DuplicatePack`, and cycles fail with `PackCycle`. Factories must be synchronous functions; move asynchronous connection setup into the returned plugin's `install`.

The template's `orders.rs` also illustrates an alternative style: placing `#[capability(pack = "shop", id = "shop.instructions", config = ShopConfig, factory = ShopInstructions::from_config)]` directly on the `ContextContributor` impl. That suits existing trait implementations; `#[capability_factory]` suits tool descriptors, third-party types, and configuration objects. Pick one style—never register the same ID twice.

## 4. Create Your Own Extension Point

For example, if a business plugin needs multiple payment-review rules:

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

The application selects `CapabilityPackBuilder::new("shop.rules", ())`. Consumer plugins call `context.extensions::<dyn PaymentRule>()` in `ready` to obtain all implementations. For a single-implementation interface, use `#[extension_point(single)]` and read via `context.extension::<dyn PaymentRule>()`; duplicate implementations fail at assembly time.

## 5. Plugins That Manage Resources

The complete plugin below manages a background task. This example additionally requires `tokio`'s `sync` feature.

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
            // A real background loop should watch `stopped` and terminate I/O on stop.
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

`install` registers services and immediately registers cleanup handlers. `ready` runs after all plugins are installed to inspect the complete service set and validate consumer bindings; it cannot register new services. Use async `on_shutdown` for normal shutdown and synchronous `on_cleanup` as the fallback on build failure or cancellation; do not rely on event listeners to release resources.

```mermaid
flowchart LR
    S[Select packs] --> F[Sync factories]
    F --> I[All install]
    I --> R[All ready]
    R --> A[Build Agent]
    I --> E[Failure: reverse cleanup]
    R --> E
    A --> C[Framework close: release shared resources]
```

## 6. Middleware

Measure elapsed time for each normally returning Run:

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

Install `.plugin(RunMiddlewarePlugin::new("shop.timing", Timing))` on the builder. `next` can be called only once. `ModelMiddleware` wraps Chat calls; `ToolMiddleware` wraps tool calls. On cancellation, a future may be dropped and ordinary trailing code is not guaranteed to run; handle resource release through the plugin lifecycle.

## 7. External Accounts and OAuth2 Engine

When a capability pack needs to access a user's external account (GitHub, GitLab, cloud drive, etc.), it must never store tokens itself. Responsibilities are split into three parts:

| Role | Owner | Responsibility |
| --- | --- | --- |
| `ExternalAccountBroker` | Host | Stores connected accounts and credentials, verifies run ownership, issues short-lived access tokens |
| `OAuth2Engine` (`framework.oauth2-engine`) | Framework built-in default engine, custom in-process plugin, or sidecar | Executes authorize redirect, code exchange, refresh, revoke, Resource Indicator, and other protocol steps |
| `OAuth2DiscoveryEngine` | Framework built-in default engine or custom in-process implementation | RFC 9728 / RFC 8414 discovery, CIMD / DCR client registration, and combined MCP OAuth flows |
| Pack manifest `external_accounts` + `permissions` | Capability pack | Declares required account kinds and scopes, fetching tokens via the Host API |

These types are defined in the `eliteforge-agent-external-account` crate and re-exported by `eliteforge-agent-framework` and `eliteforge-agent-capability-runtime`. `SecretValue`'s `Debug` and `Display` always print `[REDACTED]`, yet it still serializes as a plain string across RPC—never log serialized payloads containing `SecretValue`.

### Default Built-in Engine and MCP OAuth 2.1 Discovery

Starting with Framework 1.1.0, an in-process implementation `eliteforge-agent-official-plugin-oauth2` is included, so typical OAuth2 integrations no longer need a separate sidecar capability pack:

```rust
use eliteforge_agent_official_plugin_oauth2::{OAuth2DefaultPlugin, OAuth2EngineConfig};

// Hosts assembling FrameworkBuilder manually:
let builder = builder.plugin(OAuth2DefaultPlugin::new());
// LocalFirstCapabilityPack installs it by default; do not call .plugin again or plugin IDs collide.
// Replace or disable explicitly via: .oauth2(OAuth2DefaultPlugin::with_config(...)) / .without_oauth2()
```

- The default plugin's plugin/implementation ID is fixed to `framework.oauth2.default`; `install` contributes `OAuth2EngineService`, `dyn OAuth2Engine`, and `dyn OAuth2DiscoveryEngine`. `framework.oauth2-engine` remains the sole selection entry point: `OAuth2EnginePlugin::named("host.oauth2", HostOAuth2Engine)` is still used for custom engines, and both may coexist with candidates and priority controlled by the host.
- `OAuth2EngineConfig { allow_loopback_http, timeout }` is passed via `OAuth2DefaultPlugin::with_config(...)` / `HttpOAuth2Engine::with_config(...)`. Only `https://` is permitted by default; `allow_loopback_http: true` is for local testing only and does not relax any other guardrail.
- The default engine implements `begin_authorize` / `exchange_code` / `refresh_token` / `revoke_token` plus full discovery. Security constraints: HTTPS only; redirects restricted to the same scheme/host/port (≤5 hops); rejects loopback, private, link-local, and cloud-metadata addresses (including DNS resolution results); error diagnostics strip URL queries and secrets; when the server omits a new `refresh_token` on refresh, the previous one is preserved and `userinfo` is not re-fetched. Never concatenate raw requests or secrets into error diagnostics.
- A custom `OAuth2Engine` only needs to implement the original four token methods; discovery methods on `OAuth2Engine` have default implementations returning `ExternalAccountError::Invalid` when unsupported. Existing engine implementations still compile unchanged, though they do not automatically gain discovery support.

#### Discovery API

Defined in `eliteforge-agent-external-account` and re-exported by `eliteforge-agent-framework` and `eliteforge-agent-capability-runtime`:

- `OAuth2DiscoveryEngine` (itself an `#[extension_point(select)]` extension point): `discover_protected_resource(&self, resource_url: &str) -> Result<ProtectedResourceMetadata, ExternalAccountError>`, `discover_authorization_server(&self, issuer: &str) -> Result<AuthorizationServerMetadata, ExternalAccountError>`, `register_dynamic_client(&self, request: &OAuth2ClientRegistrationRequest) -> Result<OAuth2ClientRegistration, ExternalAccountError>`, and `discover_mcp_oauth(&self, request: &OAuth2McpDiscoveryRequest) -> Result<OAuth2McpDiscovery, ExternalAccountError>` (the default implementation chains the first three steps).
- `OAuth2Engine` provides **same-named methods with default implementations**, so `Arc<dyn OAuth2Engine>` can call `engine.discover_mcp_oauth(...)` directly.
- `ProtectedResourceMetadata` (RFC 9728): `resource`, `authorization_servers`, `scopes_supported`, `bearer_methods_supported`, optional `resource_name` / `resource_documentation`, with unknown fields captured in `extra`.
- `AuthorizationServerMetadata` (RFC 8414 / OIDC Discovery): `issuer`, `authorization_endpoint`, `token_endpoint`, `revocation_endpoint`, `registration_endpoint`, `client_id_metadata_document_supported`, `code_challenge_methods_supported`, plus `scopes_supported`, `response_types_supported`, `grant_types_supported`, `token_endpoint_auth_methods_supported`, `userinfo_endpoint`, and `extra`.
- `WwwAuthenticateChallenge`: `scheme`, `realm`, `error`, `error_description`, `scope`, `resource_metadata`; `parse(header)` prefers `Bearer`, alongside `parse_bearer`, `parse_all`, `scopes()`, and `is_insufficient_scope()`.
- `OAuth2McpDiscoveryRequest`: `resource_url`, `redirect_uris`, `client_name`, `scopes`, `client_id_metadata_document`, `preconfigured_client_id`, `preconfigured_client_secret`, `token_endpoint_auth_method`.
- `OAuth2McpDiscovery { protected_resource, authorization_server, client }`; `client: OAuth2ClientRegistration { client_id, client_secret, method, registration_access_token, registration_client_uri, client_secret_expires_at, client_id_issued_at }`, `OAuth2ClientRegistrationMethod::{ClientIdMetadataDocument, DynamicClientRegistration, Preconfigured}`.
- `OAuth2McpDiscovery::provider_spec(provider_id, account_kind, display_name, default_scopes) -> OAuth2ProviderSpec`: converts discovery results into the provider spec needed by `begin_authorize` / `exchange_code` (`use_pkce: true`, populated with authorization/token/revocation/userinfo endpoints and client credentials).

Completing third-party MCP authorization in the host:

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
// After the browser visits begin.authorize_url and handles the callback:
let grant = engine.exchange_code(&OAuth2ExchangeRequest {
    provider, code, pkce_verifier: begin.pkce_verifier,
    redirect_uri, resource: Some(resource_url),
}).await?;
```

- `discover_protected_resource` first sends an unauthenticated GET to the resource URL, preferring `resource_metadata` from `WWW-Authenticate` and otherwise probing RFC 9728 well-known locations. The returned `resource` must match the request. `discover_authorization_server` tries RFC 8414 well-known before OIDC Discovery, validating `issuer` and HTTPS/SSRF constraints on every discovered endpoint; if `code_challenge_methods_supported` is non-empty and omits `S256`, it rejects the server.
- `register_dynamic_client`: prefers CIMD when `client_id_metadata_document_supported == true` and `client_id_metadata_document` is supplied (using that URL as the client ID); otherwise uses RFC 7591 DCR when `registration_endpoint` is present (`token_endpoint_auth_method` defaults to `"none"`, `redirect_uris` is required); falls back to `preconfigured_client_id` if DCR is unavailable or fails; returns `Invalid` if none apply.
- `OAuth2BeginRequest`, `OAuth2ExchangeRequest`, and `OAuth2RefreshRequest` now include `resource: Option<String>` (RFC 8707 Resource Indicator), written to the authorization URL and token request form respectively; `ExternalCredentialRequest` adds `resource: Option<String>` (`force_refresh` already existed). Explicitly populate `resource` (may be `None`) when constructing these structs.
- `ExternalAccountError` adds no new variants: discovery and protocol failures use `Provider` / `Invalid`.

### Host: Installing the Broker

```rust
use async_trait::async_trait;
use eliteforge_agent_external_account::*;
use eliteforge_agent_core::RunContext;

struct HostBroker; // Holds authenticated users, account storage, and credentials
#[async_trait]
impl ExternalAccountBroker for HostBroker {
    async fn list_accounts(&self, run: &RunContext, account_kind: &str)
        -> Result<Vec<ExternalAccountSummary>, ExternalAccountError> { /* Filter by run ownership */ unimplemented!() }
    async fn acquire_credential(&self, run: &RunContext, request: &ExternalCredentialRequest)
        -> Result<ExternalCredentialLease, ExternalAccountError> { /* Verify account grants request.scopes; refresh if needed */ unimplemented!() }
}
```

`ExternalAccountBroker` is not an extension point; it is a run-scoped host service. The Framework looks it up via `run.extensions.get::<Arc<dyn ExternalAccountBroker>>()`, so the host inserts it into each run permitted to access external accounts:

```rust
let broker: std::sync::Arc<dyn ExternalAccountBroker> = std::sync::Arc::new(HostBroker);
request.extensions.insert(broker);
```

If no broker is present, the Host API returns `ExternalAccountError::EngineNotInstalled`. The `ExternalCredentialLease` returned by `acquire_credential` contains only `account_code`, `token_type`, `bearer_token`, and `expires_at` (Unix milliseconds; `0` means no expiry), with no refresh token field—the broker handles refreshes internally.

### Custom OAuth2 Engine: In-Process Plugin or Sidecar

Register an in-process implementation with `OAuth2EnginePlugin`, which contributes both `OAuth2EngineService` and the `dyn OAuth2Engine` extension so the broker can retrieve the engine via `framework.services()?.extensions::<dyn OAuth2Engine>()`:

```rust
let builder = builder.plugin(OAuth2EnginePlugin::named("host.oauth2", HostOAuth2Engine));
```

A sidecar pack declares a `framework.oauth2-engine` implementation and `oauth2_providers` in its manifest, and registers the four operations (`begin_authorize`, `exchange_code`, `refresh_token`, `revoke_token`, arguments `{"request": …}`, camelCase) via `TypedBackend::oauth2_engine`. Note that top-level keys of `CapabilityPackManifest` remain snake_case (`oauth2_providers`, `external_accounts`), while only inner entry fields use camelCase; writing `oauth2Providers` is rejected by `deny_unknown_fields`. The optional `description` is a locale → copy map (e.g. `{"zh-CN": "…", "en": "…"}`), selected by the host according to request language and falling back to README if absent.

A custom sidecar only covers the four token protocol operations; discovery on `RemoteImplementation` uses `OAuth2Engine`'s default implementation, so MCP OAuth 2.1 discovery requires either the built-in default engine or an in-process engine that overrides the discovery methods.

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
    "scopes": [{"id": "read:user", "name": "Read user profile"}],
    "extraAuthParams": {"prompt": "consent"}
  }
]
```

Install validation: `authorizationUrl`, `tokenUrl`, and optional `revocationUrl` / `userinfoUrl` must use `https` and must not carry userinfo (rejecting credential-bearing URLs like `https://user:pass@host`); **never put `clientId` or `clientSecret` in the manifest** (both are injected by the host at runtime; declare `clientSecretRequired: true` when the provider requires a confidential client secret); `id` and `accountKind` follow capability pack ID rules (non-empty, ≤128 chars, alphanumeric plus `.-_`); `id` must be unique. `revocationUrl` and `userinfoUrl` are optional. Engine errors serialize `ExternalAccountError` into `RpcFault.data` and are reconstructed as the original variant on the host side.

### Pack Side: Host API

```rust
use eliteforge_agent_capability_runtime::BackendCallContext;
use eliteforge_agent_external_account::*;

async fn read_profile(context: &BackendCallContext) -> Result<ExternalCredentialLease, ExternalAccountError> {
    let _accounts = context.list_external_accounts("github").await?;
    context.acquire_external_account("github", &["read:user".into()], None, false).await
}
```

The underlying raw Host RPCs are `host.external_account.list {accountKind}` → `ExternalAccountSummary[]` and `host.external_account.acquire {accountKind, scopes, accountCode?, forceRefresh?, resource?}` → `ExternalCredentialLease`, with camelCase fields. `resource` is an optional RFC 8707 resource indicator mapped to `ExternalCredentialRequest.resource`; the `BackendCallContext::acquire_external_account` convenience method currently takes only four parameters, so when you need to pass `resource`, call the public `host_call("host.external_account.acquire", ...)` directly and deserialize `ExternalAccountError` from `RpcFault.data`. The manifest must declare (top-level keys in snake_case):

```json
"permissions": ["external_account.list", "external_account.acquire"],
"external_accounts": [{"accountKind": "github", "required": true, "scopes": ["read:user"]}]
```

- Declare `external_account.list` and `external_account.acquire` individually; omitting one returns `host capability not declared`. Manifest validation rejects wildcards such as `external_account.*`, whitespace, and casing typos.
- Both `list` and `acquire` require `accountKind` to match an entry in `external_accounts` exactly (`required=false` entries also count as declared), so `list` cannot enumerate undeclared account kinds; `scopes` in `acquire` must be a subset of that entry's `scopes`. Violations return a typed `RpcFault` (`code` `-32001`, `data` `{"kind":"forbidden"}`) without invoking the broker, reconstructed by `BackendCallContext` as `ExternalAccountError::Forbidden`.
- `external_accounts[].accountKind` must be non-empty and unique; when `required=true` (the default), at least one scope must be declared (`required=false` may be empty).
- On broker failure, `ExternalAccountError` is reconstructed from `RpcFault.data` into its concrete variant, such as `Forbidden`, `NotConnected`, `InsufficientScopes{missing_scopes}`, or `ReauthorizationRequired`. Call `bearer_token.expose()` only when sending requests to the provider—never log or persist it.
