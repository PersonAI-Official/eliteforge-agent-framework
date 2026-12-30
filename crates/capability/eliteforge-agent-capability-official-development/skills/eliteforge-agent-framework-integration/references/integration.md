# Assembly and Configuration

This chapter reuses the Cargo dependencies from the starter program. In the snippets below, `builder` is a `FrameworkBuilder` before `.build()`, and `framework` is the built instance.

## What the Official Pack Provides

```rust
use eliteforge_agent_capability_official_local_first::LocalFirstCapabilityPack;
let official = LocalFirstCapabilityPack::new("agent-data/state.sqlite", "agent-data/artifacts");
```

| Installed by Default | Effect | How to Change Configuration |
| --- | --- | --- |
| Genai | Registers model connections; requires model config | `.model(configured_plugin)` |
| LocalStorage | SQLite state, sessions, interactions, memory, summaries, and artifacts | `.storage(local_storage_plugin)` |
| Human | `ask_user` candidate tool | Disable with `.human_interaction(false)` |
| Agents | Child-agent and independent-session tool candidates; requires host resolution/scheduling services | Disable with `.agent_tools(false)` |
| Skills | Scans skill sources and provides catalog/load tools | `.skills(configured_plugin)` or `.without_skills()` |
| AG-UI | Output adapter that can emit SSE frames | `.agui(configured_plugin)` or `.without_agui()` |
| MCP | No servers and no remote tools by default | `.mcp(configured_plugin)` (can add multiple) |
| OTel | Uses the host's global provider | `.telemetry(configured_plugin)` |
| ReAct | Default execution loop | Enable `external`, then switch to an external engine via `.external_agent(adapter)` |

Local filesystem read/write and system commands are not enabled by default. Web, Media, and Discovery require enabling their namesake Cargo features on the official pack dependency in addition to configuration. Selecting the official pack does not mean an Agent automatically receives all tools.

To replace the model, call `official.model(my_model_plugin)`; do not install another plugin with the same ID alongside the official pack's default model. `without_model()` disables the model provided by the official pack. The Framework itself does not install a default model.

## Two Agents Sharing Resources with Different Capabilities

Assume a tool provider with ID `shop.orders`, a context source with ID `shop.instructions` (supplied by the order template), and the model and storage from the starter program are already installed:

```rust
use eliteforge_agent_framework::{AgentSelection, RunRequest};

let chat = framework.agent(AgentSelection::default()).build().await?;
let support = framework.agent(AgentSelection {
    tool_providers: Some(vec!["shop.orders".into()]),
    tools: Some(vec!["shop.orders.lookup".into()]),
    context_sources: Some(vec!["shop.instructions".into()]),
    ..Default::default()
}).build().await?;

let answer = support.run(RunRequest::new("customer-42-chat-1", "Check order A100")).await?;
println!("{}", answer.output);
chat.close().await;
// support can still run; the database and model plugins belong to framework.
```

Storage services within the same Framework are shared. Distinct `Agent` objects are not a tenant isolation boundary; the host must verify whether a user can access a session and bind tools to that account's data scope. When directories, credentials, or databases must be fully isolated, create separate Frameworks.

## How to Fill in AgentSelection Fields

| Field | Value | Common Mistake |
| --- | --- | --- |
| `model` | `ModelRef::new(connection_id, model_id)` | Passing the plugin ID as `connection_id` |
| `model_strategy` | ID of the registered `ModelStrategyPlugin`, e.g. `model.strategy` | Installing a strategy without selecting it |
| `agent_loop` | Plugin ID providing `LoopService` | Expecting a custom loop to be picked by default after installing it |
| `external_agent` | External engine adapter plugin ID, e.g. `external::EXTERNAL_AGENT_ID` | Confusing it with `agent_loop`; they select the external engine vs. the local execution loop |
| `tool_providers` | List of plugin IDs owning providers | Passing a pack ID or `lookup_order` |
| `tools` | Internal IDs of tools within the selected providers | Passing the model call name |
| `tool_policies` | List of tool policy plugin IDs | Accidentally stripping policies with an empty list |
| `context_sources` | List of plugin IDs owning `ContextContributor`s | Passing a Data `block_id` instead of the plugin ID |
| `skills` | Skill `name` from frontmatter | Passing a file path |
| `skills_from_host` | When `true`, reads `SkillAccess` from `RunRequest.extensions` every turn | Missing `SkillAccess` fails with `MissingService("host SkillAccess")`; the static `skills` list is ignored |
| `outputs` | List of plugin IDs owning output factories | Assuming filtering outputs stops execution |
| `context_assembler/budget/reducer` | Plugin IDs of the corresponding candidate services | Mixing a custom assembler with a separate budget configuration |

`None` and `Some(vec![])` differ. `None` usually inherits Framework defaults; default `tool_providers`, `skills`, and `context_sources` are all empty. `tools = None` does not further restrict tools from selected providers, whereas `Some(vec![])` allows none of them. Policies and outputs keep installed services by default; pass explicit lists when filtering. Tool policies do not inherit selection fields via `.defaults(...)`; select them explicitly on the Agent or keep the default of all installed policies.

When `skills_from_host = true`, do not also rely on static `skills`; the host must insert `eliteforge_agent_core::SkillAccess { names }` into `RunRequest.extensions` on every turn based on authenticated user authorization. Omitting it returns `MissingService("host SkillAccess")` when starting a run.

You can configure shared defaults for multiple Agents:

```rust
use eliteforge_agent_framework::AgentSelection;
let builder = builder.defaults(AgentSelection {
    context_sources: Some(vec!["shop.instructions".into()]),
    ..Default::default()
});
```

## Switching Existing Configuration

To change only which already-installed candidates are selected, wait until the Agent is idle and reconfigure it:

```rust
let next = framework.agent(AgentSelection {
    tool_providers: Some(vec!["shop.orders".into()]),
    context_sources: Some(vec!["shop.instructions".into()]),
    ..Default::default()
});
support.reconfigure(next).await?;
```

If reconfiguration fails, the previous configuration is preserved. New plugin sets cannot be installed through selection fields; to replace a database plugin or add connection lifecycles, stop accepting new tasks, drain the old environment, and build a new Framework. Do not overwrite old plugin resources while runs are in flight.

## Without the Official Pack

If you only need a model and SQLite, assemble them manually. Add the following dependencies (keep other version settings matching the starter program):

```toml
eliteforge-agent-official-plugin-model-genai = { path = "../eliteforge-agent-framework/crates/plugin/model/eliteforge-agent-official-plugin-model-genai" }
eliteforge-agent-official-plugin-storage-local = { path = "../eliteforge-agent-framework/crates/plugin/storage/eliteforge-agent-official-plugin-storage-local" }
```

```rust
use eliteforge_agent_framework::FrameworkBuilder;
use eliteforge_agent_official_plugin_storage_local::LocalStoragePlugin;

// model_plugin is a GenaiPlugin built as shown in the Model Integration chapter;
// the artifacts directory must be created and secured in advance.
let framework = FrameworkBuilder::new()
    .plugin(model_plugin)
    .plugin(LocalStoragePlugin::new("agent-data/state.sqlite", "agent-data/artifacts"))
    .build().await?;
```

This path includes no Skills, human Q&A, or AG-UI; add each plugin as needed. Missing storage reports a configuration error and never falls back to in-memory storage.
