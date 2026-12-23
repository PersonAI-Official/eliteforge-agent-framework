# Capability pack development patterns

These examples use the API in [the capability pack contract](capability-pack-contract.md). Add `async-trait` and `serde_json` to the pack crate when an example uses them, and add `tokio` with the `sync` and `rt` features for the worker example.

## 1. End-to-end: a configured tool and instructions

This pack reads host-owned configuration, exposes one model tool through `#[capability_factory]`, and contributes instructions through `#[capability]` on a trait impl.

For an official workspace member, the manifest follows the other packs in the workspace:

```toml
[package]
name = "eliteforge-agent-capability-acme-notes"
description = "Acme notes capability pack"
version.workspace = true
edition.workspace = true
license.workspace = true
repository.workspace = true
publish = false

[dependencies]
async-trait.workspace = true
eliteforge-agent-core = { path = "../../framework/eliteforge-agent-core" }
serde_json.workspace = true
```

A host-owned workspace should use that workspace's own dependency source and version for `eliteforge-agent-core`.

`src/lib.rs`:

```rust
use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use eliteforge_agent_core::{
    capability, capability_factory, AgentError, CapabilityPackBuilder, ContextBlock,
    ContextContributor, ContextInput, ContextSourceKind, Message, RunContext, Tool,
    ToolBinding, ToolBindingPlugin, ToolDescriptor, ToolError, ToolOperationKind, ToolOutput,
};
use serde_json::{json, Value};

pub const PACK_ID: &str = "acme.notes";

pub struct NotesConfig {
    pub label: String,
    pub notes: Arc<BTreeMap<String, String>>,
}

struct LookupNote {
    notes: Arc<BTreeMap<String, String>>,
}

#[async_trait]
impl Tool for LookupNote {
    async fn call(
        &self,
        arguments: Value,
        _context: &RunContext,
    ) -> Result<ToolOutput, ToolError> {
        let Some(note_id) = arguments.get("note_id").and_then(Value::as_str) else {
            return Err(ToolError::Failed("note_id must be a string".into()));
        };
        Ok(match self.notes.get(note_id) {
            Some(body) => ToolOutput::text(body.clone()),
            None => ToolOutput::error(format!("No note with id {note_id}")),
        })
    }
}

#[capability_factory(
    pack = "acme.notes",
    id = "acme.notes.tools",
    config = NotesConfig
)]
fn notes_tools(config: &NotesConfig) -> ToolBindingPlugin {
    ToolBindingPlugin::new(
        "acme.notes.tools",
        ToolBinding::new(
            ToolDescriptor::new(
                "acme.notes.lookup",
                "lookup_note",
                "Look up one note by identifier.",
                json!({
                    "type": "object",
                    "properties": {"note_id": {"type": "string"}},
                    "required": ["note_id"],
                    "additionalProperties": false
                }),
            )
            .with_operation_kind(ToolOperationKind::Query),
            LookupNote {
                notes: config.notes.clone(),
            },
        ),
    )
}

pub struct NotesInstructions {
    text: String,
}

impl NotesInstructions {
    fn from_config(config: &NotesConfig) -> Self {
        Self {
            text: format!(
                "You answer questions about {}. Call lookup_note before quoting a note.",
                config.label
            ),
        }
    }
}

#[capability(
    pack = "acme.notes",
    id = "acme.notes.instructions",
    config = NotesConfig,
    factory = NotesInstructions::from_config
)]
#[async_trait]
impl ContextContributor for NotesInstructions {
    fn kind(&self) -> ContextSourceKind {
        ContextSourceKind::Instruction
    }

    fn block_id(&self) -> &str {
        "acme.notes.instructions"
    }

    async fn contribute(&self, _: &ContextInput<'_>) -> Result<ContextBlock, AgentError> {
        Ok(ContextBlock::instructions(
            self.block_id(),
            vec![Message::system(self.text.clone())],
        ))
    }
}

pub fn capability_pack(config: NotesConfig) -> CapabilityPackBuilder<NotesConfig> {
    CapabilityPackBuilder::new(PACK_ID, config)
}
```

With the host's existing loop and model packs already added to the builder, the host installs and selects the results like this:

```rust
use std::{collections::BTreeMap, sync::Arc};

use eliteforge_agent_capability_acme_notes::{capability_pack, NotesConfig};
use eliteforge_agent_framework::{AgentSelection, FrameworkBuilder};

let framework = FrameworkBuilder::new()
    // Add the host's loop, model, storage, and other packs here.
    .capability_pack(capability_pack(NotesConfig {
        label: "Acme notes".into(),
        notes: Arc::new(BTreeMap::from([(
            "a1".into(),
            "First note".into(),
        )])),
    }))
    .build()
    .await?;

let agent = framework
    .agent(AgentSelection {
        tool_providers: Some(vec!["acme.notes.tools".into()]),
        tools: Some(vec!["acme.notes.lookup".into()]),
        context_sources: Some(vec!["acme.notes.instructions".into()]),
        ..Default::default()
    })
    .build()
    .await?;

// Use `agent`, then close the Framework on every path, including errors.
drop(agent);
framework.close().await;
```

The three identifiers have different jobs:

| Value | Role |
| --- | --- |
| `acme.notes.tools` | Plugin/provider ID, selected in `tool_providers`. |
| `acme.notes.lookup` | Internal tool ID (`ToolDescriptor.id`), selected in `tools` and used for policy and history. |
| `lookup_note` | Model-facing function name from `ToolDescriptor.call_name`; never put it in selection lists. |

The Agent does not receive the tool or instructions merely because the pack is installed. Both require an explicit selection.

## 2. Bundle a skill with the pack

```
acme-notes-capability/
├── build.rs
├── skills/
│   └── notes-help/
│       └── SKILL.md
└── src/
    └── lib.rs
```

`build.rs` keeps Cargo tracking the skill tree:

```rust
fn main() {
    eliteforge_agent_core::capability_skills_build!();
}
```

Add the build dependency:

```toml
[build-dependencies]
eliteforge-agent-core = { path = "../../framework/eliteforge-agent-core" }
```

In `src/lib.rs`, embed the tree and attach it to the pack:

```rust
use eliteforge_agent_core::{CapabilityPackBuilder, CapabilitySkillSource};

pub fn skill_source() -> CapabilitySkillSource {
    eliteforge_agent_core::capability_skills!()
}

pub fn capability_pack(config: NotesConfig) -> CapabilityPackBuilder<NotesConfig> {
    CapabilityPackBuilder::new(PACK_ID, config).skills(skill_source())
}
```

The host side needs both a Skills runtime and a resource root. `LocalFirstCapabilityPack` includes `SkillsPlugin` by default, so a host using that pack already satisfies the first requirement; the second is explicit:

```rust
let framework = FrameworkBuilder::new()
    .capability_pack(capability_pack(config))
    .capability_skills_root(host_data_dir.join("capability-skills"))
    .build()
    .await?;

let agent = framework
    .agent(AgentSelection {
        tool_providers: Some(vec!["skills.default".into()]),
        context_sources: Some(vec!["skills.default".into()]),
        skills: Some(vec!["notes-help".into()]),
        ..Default::default()
    })
    .build()
    .await?;
```

Use an app-managed, writable directory for `host_data_dir`, and create any required permissions before building. The pack should not know that path; the host owns it. If the host has no Skills plugin, add `SkillsPlugin` explicitly (or include `LocalFirstCapabilityPack`) or build the plugin with `SkillsPlugin::sources_only()` for pack-provided skills only.

`skills.default` is the ID under which the default `SkillsPlugin` registers its catalog context and skill tools. `AgentSelection.skills` only grants access to named skills; both `skills.default` selections are also required, or the skill is installed but unusable. If the host already selects other providers, append `skills.default` to those lists rather than replacing them.

## 3. Own a resource from a plugin

Pack factories are synchronous. When a capability needs a connection, background task, or other live resource, put it in a `Plugin`:

```rust
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use eliteforge_agent_core::{Plugin, PluginContext, PluginError};

pub struct WorkerPlugin;

#[async_trait]
impl Plugin for WorkerPlugin {
    fn id(&self) -> &str {
        "acme.worker"
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            // Run the worker loop here and finish it when `stopped` resolves.
            let _ = stopped.await;
        });

        let stop = Arc::new(Mutex::new(Some(stop)));
        let cleanup_stop = stop.clone();
        let abort = task.abort_handle();
        context.on_cleanup(move || {
            if let Ok(mut stop) = cleanup_stop.lock() {
                if let Some(stop) = stop.take() {
                    let _ = stop.send(());
                }
            }
            abort.abort();
        });
        context.on_shutdown(move || async move {
            if let Ok(mut stop) = stop.lock() {
                if let Some(stop) = stop.take() {
                    let _ = stop.send(());
                }
            }
            let _ = task.await;
            Ok(())
        });
        Ok(())
    }
}
```

Register both callbacks immediately after acquiring the resource and before the next `.await`. Async shutdown runs on explicit close and on install/ready failure, and can await graceful stoppage. If the build future is dropped or cancelled, only the synchronous `on_cleanup` callbacks run, so they must be able to cancel, abort, and release correctness-critical resources on their own. In `ready`, read services and extensions from the complete plugin set; `ready` cannot register new services. Register the plugin with `CapabilityPackBuilder::plugin(WorkerPlugin)` (or return it from a `#[capability_factory]` function).

## 4. Add a multi-implementation extension point

```rust
use eliteforge_agent_core::{capability, extension_point};

#[extension_point]
pub trait PriceRule: Send + Sync {
    fn apply(&self, cents: u64) -> u64;
}

#[derive(Default)]
pub struct DiscountRule;

#[capability(pack = "acme.pricing")]
impl PriceRule for DiscountRule {
    fn apply(&self, cents: u64) -> u64 {
        cents.saturating_sub(100)
    }
}
```

A plugin that wants to consume all rules reads them after the complete registry exists:

```rust
async fn ready(
    &self,
    context: &mut eliteforge_agent_core::PluginReadyContext<'_>,
) -> Result<(), eliteforge_agent_core::PluginError> {
    let rules = context.extensions::<dyn PriceRule>();
    if rules.is_empty() {
        return Err(eliteforge_agent_core::PluginError::message(
            "acme.pricing needs at least one PriceRule",
        ));
    }
    Ok(())
}
```

Use `#[extension_point(single)]` when at most one implementation is allowed, and read it with `context.extension::<dyn TaxPolicy>()`. The methods are also available on `PluginContext` during `install`, but that phase sees only implementations registered so far. Implementations can instead be added with a `dyn`-typed `Arc`:

```rust
let rule: Arc<dyn PriceRule> = Arc::new(DiscountRule);
context.contribute_extension(rule)?;
```

## 5. Compose child packs and validate configuration

Include a child pack when selecting the parent must also select the child:

```rust
pub fn capability_pack(
    config: NotesConfig,
    audit: AuditConfig,
) -> CapabilityPackBuilder<NotesConfig> {
    CapabilityPackBuilder::new(PACK_ID, config).include(audit::capability_pack(audit))
}
```

A child gets its own configuration and ID. Do not also add the child as a root: a pack that is both a root and an included child is `DuplicatePack`. Two parents may `.include` the same child pack; it is selected once and the first parent's instance wins. Use `depends_on` only when you need ordering between selected IDs; it never selects the child.

`CapabilityPackBuilder` has no configuration-validation hook. If the pack needs one, implement `CapabilityPack` directly and keep the same descriptor configuration type:

```rust
use std::sync::Arc;

use eliteforge_agent_core::{AgentError, CapabilityConfig, CapabilityPack, Plugin};

pub struct NotesPack {
    config: NotesConfig,
}

impl CapabilityPack for NotesPack {
    fn id(&self) -> &str {
        PACK_ID
    }

    fn configuration(&self) -> &CapabilityConfig {
        &self.config
    }

    fn preflight(&self) -> Result<(), AgentError> {
        if self.config.label.trim().is_empty() {
            return Err(AgentError::InvalidConfiguration(
                "acme.notes.label must not be empty".into(),
            ));
        }
        Ok(())
    }

    fn plugins(&self) -> Vec<Arc<dyn Plugin>> {
        Vec::new()
    }
}
```

Descriptor factories still work with a custom `CapabilityPack`: they receive the value returned by `configuration()`. Validate pure configuration in `preflight`; do not open a connection there. Switching from the builder to a custom struct loses builder conveniences: implement `plugins()`, `included_packs()`, and `skill_sources()` yourself, or keep a private `CapabilityPackBuilder` and delegate those methods to it. Builder fields are private; you cannot copy them out individually.

## 6. Review checklist

- The pack has one stable ID, one configuration type, and one public constructor that returns an inert `CapabilityPack`.
- Every capability or plugin ID is unique, namespaced, and intentionally stable across releases.
- No factory does I/O, reads ambient credentials, or spawns tasks; async work starts in `Plugin::install`.
- `depends_on` names existing selected IDs and includes no cycles; child packs use `.include(...)`.
- Embedded skills have `skills/<name>/SKILL.md` with matching `name` and `description`, a build script with `capability_skills_build!()`, and host documentation for the Skills runtime and resource root.
- Host selection lists use provider/plugin IDs, internal tool IDs, contributor IDs, and skill names in the right fields.
- The code compiles with the target Framework version, the tests policy is respected, and the handoff states which runtime paths were exercised.
