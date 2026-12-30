# Advanced Capabilities Integration

Each section below can be used independently. `builder`, `official`, `framework`, and `agent` refer to the builder, official capability pack, Framework, and Agent from the starter program. All additional crates come from the same Framework checkout.

## 1. Continuously Executing a Goal

A single `run` executes one round of a task. Goal is an optional policy plugin and is not part of the Framework's default policy. Add `eliteforge-agent-official-plugin-goal` to your application dependencies and install it:

```rust
use eliteforge_agent_framework::AgentSelection;
use eliteforge_agent_official_plugin_goal::{GoalAgentExt, GoalPlugin, ModelGoalPolicy};

let framework = builder.plugin(GoalPlugin).build().await?;
// Official defaults already install ReAct. Since Goal adds a second loop,
// choose the worker loop explicitly.
let agent = framework.agent(AgentSelection {
    agent_loop: Some("official.loop.react".into()),
    ..Default::default()
}).build().await?;
```

When the official pack enables the `goal` feature, you can also install `GoalPlugin` directly via `LocalFirstCapabilityPack::goal_loop(true)`; since multiple loops coexist, you must still explicitly select the worker loop for the Agent (such as `official.loop.react`).

After building, create a real Session/Goal, then start goal execution:

```rust
use eliteforge_agent_official_plugin_goal::{GoalAgentExt, GoalFrameworkExt, ModelGoalPolicy};
use std::sync::Arc;

let session = framework.sessions()?.create(SessionRecord::new("Order review")).await?;
let goal = framework.goals()?.set(GoalRecord::new(
    &session.id, "Verify order details and provide an evidence-backed resolution",
)).await?;
let mut request = RunRequest::new(&session.id, "Start verifying");
request.limits.max_model_calls_per_step = Some(3);
request.limits.max_total_tokens = 60_000;
request.limits.max_steps = 20;
let last_run = agent.run_to_goal(
    request, &goal.id, Arc::new(ModelGoalPolicy::default()),
).await?;
let goal = framework.goals()?.get(&goal.id).await?;
println!("goal={:?}, last_run={:?}", goal.status, last_run.status);
```

Goal continuations do not count against the child-agent run quota; a custom `eliteforge_agent_official_plugin_goal::GoalPolicy` is managed by the Goal plugin's continuation driver. By default, goals have no run count limit (`max_runs = 0`); a positive number sets an explicit cap. `max_model_calls_per_step = None` means model calls are unlimited. Whether a goal is complete depends on the persisted Goal status, not just the output of the last run. Multiple runs share the original budget and deadline; waiting for user input, failure, or budget exhaustion pauses execution. If the host needs custom completion criteria, implement this plugin trait instead of wrapping calls in an outer loop that retries indefinitely whenever it sees a keyword.

## 2. Fixed Workflows and Custom Loops

The ReAct and Goal loops are provided by standalone plugins. The External Agent loop and its transport adapter are provided together by `eliteforge-agent-official-plugin-agent-external`. The Framework only defines and schedules the `AgentLoop` contract; it has no built-in default loop and no `WorkflowAgentLoop` / `DagAgentLoop`.

A simple two-stage flow can be orchestrated explicitly by the host:

```rust
let analysis = agent.run(RunRequest::new("review-1", "Analyze the order anomaly and list the evidence")).await?;
// Proceed only if analysis completed normally; awaiting input and errors are handled in the Runtime chapter.
println!("analysis status: {:?}", analysis.status);
```

The host validates the status before submitting input for the next stage, and the same Session preserves the previous stage's history. This is only sequential orchestration—it does not promise automatic DAG checkpoints, node scheduling, or branch recovery. For complex tasks, implement and install a custom `AgentLoop`, or use the host's existing workflow engine.

Full shape of a Loop executed solely by business services without calling models or tools:

```rust
use async_trait::async_trait;
use eliteforge_agent_framework::*;

struct HostLoop;
#[async_trait]
impl AgentLoop for HostLoop {
    async fn run(
        &self, _: &RunRequest, context: &RunContext, _: &AgentServices,
    ) -> Result<RunResult, AgentError> {
        context.check_cancelled()?;
        // Replace with actual host execution and result mapping; do not fabricate a completed status.
        Err(AgentError::Run("Business executor is not configured yet".into()))
    }
}
```

Install it with `.plugin(AgentLoopPlugin::named("host.loop", HostLoop))`, and configure the Agent with `agent_loop: Some("host.loop".into())`. If a custom Loop needs to call models, invoke tools, or support durable recovery, it must explicitly implement the corresponding execution capability, budgeting, policies, and checkpointing—do not call tools directly by bypassing runtime services.

## 3. Child Agents and Independent Collaboration Sessions

The official pack installs `tools.agents` by default, but an Agent can use it only when selected:

```rust
let selection = AgentSelection {
    tool_providers: Some(vec!["tools.agents".into()]),
    ..Default::default()
};
let mut request = RunRequest::new("research-1", "Delegate a subtask to verify order constraints");
request.limits.max_child_runs = 4;
request.limits.max_delegation_depth = 2;
```

| Tool / Method | When to Use | Lifecycle |
| --- | --- | --- |
| `agent_spawn`, e.g. `{"task":"Check refund rules"}` | Current task needs a sub-conclusion | Waits for return; inherits parent cancellation, budget, and depth |
| `thread_create` | Independent continuable session | Returns `session_id`; runs independently |
| `thread_wait` / `thread_read` | Wait for or inspect collaboration results | Addressed by `session_id` |
| `thread_send` | Send follow-up input to a session whose run has finished | Does not replace answering a pending interaction |
| `thread_answer` | Collaboration task is in `AwaitingInput` | Validates the answer and resumes the original run |
| `thread_close` | Release capacity after completion or pause | Must not close still-active tasks |

The default runtime supports in-process collaboration for the current Agent and does not include a directory of business-named Agents. `agentCode` requires the host's `AgentCollaborationRuntime` to resolve it and enforce authorization; clear the resolved `request.agent_code` before dispatching, and preserve the child execution relationship via the target Agent's public `run_child(request, parent)`. When you need the run ID, events, or cancellation control, use `start_child_owned(request, parent)`, retain the returned handle, and call `wait`. The default independent Thread registry does not recover across processes; if you need queuing or recovery, implement persistent task management in the host.

`RunRequest.host_context` can carry host identity or task ownership, but it is not automatically converted into prompts and is not an unverified authorization credential. A custom collaboration bridge must preserve the original host context and narrow target permissions.

## 4. PersonAI

Add `eliteforge-agent-capability-official-personai`. The host is responsible for login, device binding, account authorization, and credential refresh; the capability pack does not log in on the user's behalf.

The following function shows the full connection creation entry point with explicit parameter types:

```rust
use eliteforge_agent_capability_official_personai::{
    PersonAiConfig, PersonAiConnection, PersonAiContextProvider,
};
use std::sync::Arc;

async fn connect_personai(
    base_url: &str, account: Arc<dyn PersonAiContextProvider>,
) -> Result<Arc<PersonAiConnection>, String> {
    PersonAiConnection::connect(PersonAiConfig::new(base_url), account, None).await
}
```

`account.current()` must already hold an authenticated `AccountContext`, and `subscribe()` delivers account changes. You can use `PersonAiContextHandle` to hold host login results and publish a higher revision whenever credentials change. `None` means no persistent model catalog cache is provided; to cache the catalog, pass the host's `Arc<dyn ModelCatalogStore>`.

Once connected, replace the default model source and install the pack:

```rust
use eliteforge_agent_capability_official_personai::PersonAiCapabilityPack;
let builder = builder
    .capability_pack(official.without_model())
    .capability_pack(PersonAiCapabilityPack::new(connection.clone()));
```

In this snippet, `builder` does not have `official` installed yet; do not install it twice. Select a synced real model with `ModelRef::new("personai", model_id)`. To use the pack's built-in tools, select `framework.tools.discovery`; the model first calls `tool_search` to discover PersonAI tools and then calls `tool_schema` to obtain the exact schema.

The pack supports bindings for Chat, embeddings, reranking, multimedia, speech, and detection; the exact catalog depends on the server and authorization. The default tools are `personai_generate_image` (generate an image) and `personai_query_image` (query an image task), exposed via the pack's Discovery provider; legacy search and text/image detection tools have been removed. Clients for login, check-in, account management, and similar operations are exposed to the host through `connection.services()` and are not automatically registered as Agent tools.

The initial `connect` must succeed online and complete synchronization. Multiple Frameworks may share an `Arc` connection for the same account, but never across accounts; close the Frameworks first, and call `connection.close().await` last. Closing a single Agent does not close the shared connection. If you already have a unified Discovery provider, add `pack.tools()` to it and install `pack.without_tools()` to avoid duplicate discovery providers.

## 5. Automatic Model Routing

The official pack exports `auto_routing` (the underlying policy implementation lives in `eliteforge-agent-official-plugin-auto-routing`, registered via standard `#[extension_point]` plugins so later-enabled capability packs in the host container can override it and disabling them automatically falls back). The function below requires the host to provide an authorized candidate data source:

```rust
use eliteforge_agent_framework::{AutoRouteDataSource, AutoRouters};
use eliteforge_agent_capability_official_local_first::auto_routing::{AutoRoutingCapabilityPack, OrderedAutoRouter};
use std::sync::Arc;

fn routing_pack(source: Arc<dyn AutoRouteDataSource>) -> AutoRoutingCapabilityPack {
    AutoRoutingCapabilityPack(AutoRouters {
        source: Some(source),
        chat: Some(Arc::new(OrderedAutoRouter)),
        text_generation: Some(Arc::new(OrderedAutoRouter)),
        embedding: Some(Arc::new(OrderedAutoRouter)),
        multimodal_embedding: Some(Arc::new(OrderedAutoRouter)),
        rerank: Some(Arc::new(OrderedAutoRouter)),
        ..Default::default()
    })
}
```

Install via `builder.capability_pack(routing_pack(source))` or directly via `.plugin(AutoRoutingPlugin::default())`. Candidates returned by `source` must already be registered and within the current user's authorization scope; the routing algorithm does not generate account credentials. `NeutralChatAutoRouter`, `StableAutoRouter`, `RoundRobinAutoRouter`, and `RunScopedFailoverAutoRouter` are all provider-neutral strategies; PersonAI quality filtering applies only to PersonAI's own candidates and does not exclude other providers.

Explicit models, stage rules, and existing vector index constraints take precedence; embedding routing must never silently switch an existing `EmbeddingSpace`.

## 6. Document Chunking

The official pack's `chunking` module can be used standalone without running an Agent first:

```rust
use eliteforge_agent_framework::*;
use eliteforge_agent_capability_official_local_first::chunking::built_in_chunk_strategies;

let document = ChunkDocument {
    id: "returns-policy-v1".into(),
    title: "After-sales policy".into(),
    blocks: vec![ChunkBlock {
        id: "p1".into(), text: "Refunds can be requested within seven days of receipt.".into(),
        kind: ChunkBlockKind::Paragraph, heading_path: vec!["Refunds".into()],
        boundary: None, table: None, location: serde_json::json!({"page": 1}),
    }],
};
let strategies = built_in_chunk_strategies();
let strategy_id = strategies.descriptors()[0].id.clone();
let plan = strategies.split(&strategy_id, &document, &ChunkingOptions::default())?;
for chunk in plan.chunks { println!("{}: {}", chunk.id, chunk.text); }
```

This example picks the first item in the catalog to demonstrate the call; in production, expose `descriptors` for user selection and persist the strategy ID and version. Input consists of structural blocks parsed by the host; output contains `chunks`, context, source `spans`, and `warnings`. Resolve warnings before publishing an index. Chunking does not download PDFs or automatically select a knowledge base.

## 7. Integrating an External Agent Engine

Enable `features = ["external"]` on the existing Local First dependency. This suits external CLIs that the host has already installed and authorized; it does not download or install executables automatically:

```rust
use eliteforge_agent_capability_official_local_first::external::{
    EXTERNAL_AGENT_ID, CliExternalAgent, ExternalCli, ExternalCliKind,
};
let adapter = CliExternalAgent::new(
    ExternalCli::new(ExternalCliKind::Dsh, "dsh", None), None,
);
let builder = builder.capability_pack(official.external_agent(adapter));
let selection = AgentSelection {
    external_agent: Some(EXTERNAL_AGENT_ID.into()),
    ..Default::default()
};
```

`external_agent` replaces ReAct and disables the local model. A multi-engine host can assemble it separately using `external::external_agent_pack_with_loop(adapter, "host.external-loop")` and specify `agent_loop` explicitly per Agent. CLI command, arguments, workspace, and login state are configured by the host; preserve the external native session ID and cancellation protocol. The Framework cannot reconstruct internal tool state that an external engine does not expose, nor can it treat native history deletion as a supported feature.

## 8. Dynamically Installing Capability Packs

Native Rust packs are compiled into the host; runtime ZIP packs are selected and adapted via `CapabilityPackManager`, not by calling `dlopen` on a Rust dynamic library. The Framework re-exports the relevant types.

```rust
use eliteforge_agent_framework::{CapabilityPackManager, InstallPolicy};

let manager = CapabilityPackManager::new("./agent-data/capabilities")?;
// public_key: publisher's Ed25519 public key verified by the host, type [u8; 32].
manager.trust_key("publisher", public_key)?;
manager.install_file("./order-pack.zip", InstallPolicy::Signed)?;
let selected = manager.select(
    "company.orders", &"=1.0.0".parse()?, "customer-support",
    "config-v1", serde_json::json!({}),
)?;
let builder = builder.capability_pack(selected);
```

The ZIP, pack ID, and configuration schema must match the actual release package. `Signed` verifies origin and does not automatically grant contribution permissions. Use `contributions(CapabilityContributionSelection)` to restrict plugins, implementations, pages, MCP servers, or Skills, then configure `AgentSelection` using the installed IDs. Do not automatically downgrade to `Development` just to work around a load failure.

Starting with 1.1.0, installable packs fall into three tiers based on `platform` / `runtime`: `declarative` (`platform: "any"`, no backend; manifest + skills/UI declarations only), `wasm` (`platform: "any"`, `backend.kind = "wasm"`, executed in a WASI Preview 2 sandbox with the `wasm-runtime` feature enabled), and `native` (`platform: "<os>-<arch>"`, `backend.kind = "native"`, launching a separate backend process when a contribution requiring it is selected). Legacy manifests without these two fields remain valid. `http_tools` and declared `mcp` entries are materialized as tools by the host's installed HTTP and MCP declaration factories, respectively; `LocalFirstCapabilityPack` includes both by default. See [Three-Tier Capability Packs and MCP Declarations](capability-tiers.md) for fields, validation, and sandbox permissions.

Pure Skills or static asset packs do not need a backend. Tron capability pack UIs declare native slots or full-page iframes via `tron/surfaces.json` and call allowlisted business routes through permission-scoped `ctx.api.request/stream` (or `window.tronPage` inside an iframe); never embed host secrets in UI assets. See [Tron Native Slots and Capability Pack UI Declarations](tron-surfaces.md).

```mermaid
flowchart LR
    Z[Signed ZIP] --> M[Manager install and version check]
    M --> S[select exact version and contributions]
    S --> F[Framework installs adapter]
    F <-->|Versioned RPC| B[Pack backend process]
    P[Pack slot UI] <-->|ctx.api / allowlisted routes| H[Host UI]
```

Installing a new version does not mutate the active Framework. To switch, build a candidate Framework, validate the Agent, drain old executions, publish the new one, and then close the old Framework. Retain the old pack version/pin if in-flight recovery still depends on it; rolling back code does not automatically roll back business data.

When providing menus or slot pages for Tron, you must obey the main skill's hard constraints on menu codes and read [Tron Navigation Contract](tron-navigation.md) and [Tron Native Slots Declaration](tron-surfaces.md). Generic capability pack validation does not replace Tron's checks for uppercase snake-case codes, layout references, and resource name collisions.

## 9. Observability and UI

The official pack's OTel integration uses the host's global provider by default; to supply specific providers:

```rust
use eliteforge_agent_capability_official_local_first::telemetry::{TelemetryConfig, TelemetryPlugin};
// traces / metrics are the TracerProvider / MeterProvider initialized by the host.
let telemetry = TelemetryPlugin::new("app.telemetry", &traces, &metrics, TelemetryConfig::default())?;
let official = official.telemetry(telemetry);
```

Exporters, sampling, and SDK provider lifecycles are owned by the host; close the Framework first, then flush and shut down providers. Do not record secrets or unauthorized full model inputs. If you need a collection/query service, deploy `official-plugin-otel-collector` separately—installing `TelemetryPlugin` alone does not automatically deploy a collector.

To query persisted telemetry, install `eliteforge_agent_official_plugin_storage_local::TelemetryStoragePlugin` (or use `SqliteTelemetryStore` directly); it exposes `TelemetryStore` via `framework.services()?.get::<TelemetryStoreService>()`. `query_trace_records` / `query_root_spans` accept a `TelemetryRecordQuery` (attributes, exclusions, predicates, keywords, `contains_span`, sorting, and pagination) and return records with `TelemetryRollup`, alongside `distinct_span_attributes` and `ancestor_spans`. Ownership attributes such as tenant and workspace must be written by the host and filtered for authorization prior to querying.

A2UI requires adding `eliteforge-agent-official-plugin-a2ui`. Once the client confirms support for the matching version and catalog, wire and invoke it as follows:

```rust
use eliteforge_agent_official_plugin_a2ui::{
    A2uiPack, A2uiRunOptions, A2uiClientCapabilities,
    A2UI_SKILL_NAME, VERSION, MINIMAL_CATALOG_ID,
};
let builder = builder.capability_pack(A2uiPack::new()?);
let selection = AgentSelection {
    tool_providers: Some(vec!["agent.a2ui".into(), "skills.default".into()]),
    context_sources: Some(vec!["agent.a2ui".into(), "skills.default".into()]),
    skills: Some(vec![A2UI_SKILL_NAME.into()]),
    ..Default::default()
};
let mut request = RunRequest::new("chat-1", "Collect order feedback with a form");
request.extensions.insert(A2uiRunOptions {
    capabilities: A2uiClientCapabilities {
        version: VERSION.into(), catalog_ids: vec![MINIMAL_CATALOG_ID.into()],
    },
    owner_agent_id: "support-agent".into(),
});
```

Do not install both `A2uiPack` and the same `A2uiPlugin` simultaneously. The capability declaration above must reflect actual client support—never fabricate negotiation results just to make tools appear. The frontend renders surfaces and submits actions through host APIs; the host validates ownership, version, and duplicate submissions. AG-UI transports events while A2UI defines UI data; neither automatically creates HTTP routes or frontend pages.

## 10. Git Platform Connectors

Add `eliteforge-agent-connector` and the required `official-plugin-connector-github/gitlab/gitee`. Connectors are remote platform capabilities callable by the host; using GitHub as an example:

```rust
use eliteforge_agent_connector::{Connection, Credential, ConnectorProvider};
use eliteforge_agent_official_plugin_connector_github::GitHubProvider;

// token_bytes comes from the authenticated user's secret store in the host, type Vec<u8>.
let remote = GitHubProvider.connect(&Connection {
    id: "my-github".into(), provider: "github".into(),
    endpoint: "https://api.github.com".into(),
}, Credential::new(token_bytes)).await?;
remote.check().await?;
let repositories = remote.repositories();
```

Specific Reader/Writer capabilities are `Option` values; confirm support before calling. Platform dependencies, endpoints, and accounts are selected by the host; this GitHub implementation requires the GitHub.com API—do not point it at arbitrary GitLab/Gitee URLs. To expose them to a model, use the connector tool adapter and bind access control via `ConnectionResolver`; do not expose arbitrary URLs or tokens as model tool arguments.

These interfaces handle remote repositories, issues, and reviews and do not replace local `git`, worktree, terminal, or file tools. When the outcome of a write request is uncertain, report uncertainty and inspect remote state instead of blindly retrying create operations.
