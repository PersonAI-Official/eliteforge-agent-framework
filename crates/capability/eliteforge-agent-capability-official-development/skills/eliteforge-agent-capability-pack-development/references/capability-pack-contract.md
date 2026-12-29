# Capability pack API contract

This contract describes the API shipped with this skill. Names and signatures come from `eliteforge-agent-core` unless the text names `eliteforge-agent-framework`. Check the target project's pinned Framework version when its types disagree.

```rust
pub type CapabilityConfig = dyn Any + Send + Sync;
pub type CapabilityInstance = Arc<dyn Any + Send + Sync>;
pub type CapabilityFactory =
    fn(&CapabilityConfig) -> Result<CapabilityInstance, CapabilityError>;
```

## Build sequence

`FrameworkBuilder::capability_pack(...)` only records a selection root. `FrameworkBuilder::build()` then:

1. Resolves the selected pack closure through `included_packs()`. A pack listed twice in `roots`, or listed as a root while some root also includes it, is `DuplicatePack`; a child that two parents both include is selected once (the first parent's instance wins). An inclusion cycle is `PackCycle`.
2. Calls `preflight()` on every selected pack. This is the place for inert configuration validation; it must not acquire resources.
3. Collects ordinary plugins plus each pack's `plugins()` and validates all capability descriptors for the selected pack IDs: IDs, dependencies, cycles, and shared-instance compatibility. Validation completes before any factory runs.
4. Calls descriptor factories in dependency order with the owning pack's `configuration()`. Repeated declarations of one shared instance reuse one object. Each result is wrapped in a plugin.
5. Turns every selected capability skill source into a registration plugin, then installs all plugins (`Plugin::install`) and finally runs `Plugin::ready`.
6. An Agent built later chooses installed services through `AgentSelection`; it does not rerun capability factories. `framework.close().await` releases shared resources.

Factories run once per Framework build, not once per Agent or run. Descriptors are linked in through `inventory`; only descriptors whose `pack` literal matches a selected pack's `id()` participate.

## `CapabilityPack`

```rust
pub trait CapabilityPack: Send + Sync {
    fn id(&self) -> &str;
    fn configuration(&self) -> &CapabilityConfig;
    fn preflight(&self) -> Result<(), AgentError> { Ok(()) }
    fn plugins(&self) -> Vec<Arc<dyn Plugin>> { Vec::new() }
    fn included_packs(&self) -> Vec<Arc<dyn CapabilityPack>> { Vec::new() }
    fn skill_sources(&self) -> Vec<CapabilitySkillSource> { Vec::new() }
    fn registry_skill_sources(&self) -> Vec<CapabilitySkillSource> { self.skill_sources() }
    fn requires_skills_runtime(&self) -> bool { false }
    fn for_framework_scope(&self, _scope: &str) -> Option<Arc<dyn CapabilityPack>> { None }
}
```

- **`id`** is non-empty and unique among selected packs. It is matched literally against every descriptor's `pack` argument.
- **`configuration`** returns the value passed to `CapabilityPackBuilder::new`. Factories downcast it to their declared concrete `Config` type. One pack must use one configuration type. `()` is the convention for no configuration.
- **`preflight`** validates configuration before any plugin installs. Return `AgentError::InvalidConfiguration("reason".into())` for a bad value. Keep it synchronous and free of side effects.
- **`plugins`** returns already-constructed plugin declarations. The Framework calls this method during preflight and again during installation, so returning equivalent declarations without side effects is required. Each plugin's `id()` must be unique in the selected graph.
- **`included_packs`** adds child packs to the explicit selection closure. A child that two parents both include is selected once (the first parent's instance wins); listing that child as a root as well is `DuplicatePack`. `depends_on` does not select another pack.
- **`skill_sources`** contributes embedded or directory-backed Agent Skills. `registry_skill_sources` defaults to the same list and is the host-registration view; a pack with its own dynamic `SkillProvider` can override it.
- **`requires_skills_runtime`** is normally derived automatically from `#[capability]` descriptors. Override it only for a pack that contributes a `SkillProvider` outside the descriptor system.
- **`for_framework_scope`** is an advanced hook for rebuilding a pack for a Framework instance's scope. A normal pack leaves it as `None`.
- `version_bindings` belongs to managed dynamic-pack lifecycle. Native pack development leaves its default.

For most packs implement none of this trait directly. `CapabilityPackBuilder<C>` implements `CapabilityPack` and covers configuration, plugins, includes, and skills. Use a custom struct when you need `preflight`, a custom `plugins()` calculation, or another hook above.

## `CapabilityPackBuilder<C>`

`C: Any + Send + Sync` throughout. The builder is itself a `CapabilityPack`, so pass it directly to `FrameworkBuilder::capability_pack(...)`.

| Method | Effect |
| --- | --- |
| `CapabilityPackBuilder::new(id, configuration)` | Creates an empty pack with ID `id` and configuration value `configuration`. |
| `.include(pack: impl CapabilityPack + 'static)` | Adds a child pack to the selection closure. `include_arc(Arc<dyn CapabilityPack>)` accepts a shared pack; `.capability_pack(pack)` is an alias for `.include`. |
| `.skills(source: CapabilitySkillSource)` | Adds one skill source. `CapabilitySkillSource::embedded(bundle)` accepts a bundle, and `capability_skills!()` produces one. |
| `.skills_directory(path: impl Into<PathBuf>)` | Adds `CapabilitySkillSource::directory(path)`. |
| `.plugin(plugin: impl Plugin + 'static)` | Adds a concrete plugin instance. `.plugin_arc(Arc<dyn Plugin>)` accepts an existing shared value. |
| `.plugin_factory(ConfiguredPluginFactory)` | Defines a deferred, rebuildable plugin declaration. For ordinary pack configuration prefer `#[capability_factory]`. |
| `.build()` | Available as a readability no-op; returns the same builder. The Framework accepts the builder without calling it. |

Do not put construction work, connections, secret lookup, or task spawning in a builder closure or pack constructor. Those belong in `Plugin::install`; validation belongs in `preflight`.

## Capability factory: `#[capability_factory]`

Registers a function that returns a concrete `Plugin`. The function runs when a host selects the pack, after static validation.

```rust
#[capability_factory(
    pack = "acme.notes",
    id = "acme.notes.tools",
    config = NotesConfig
)]
fn notes_tools(config: &NotesConfig) -> ToolBindingPlugin {
    // Build descriptors and executors from config. Do not perform I/O here.
}
```

| Argument | Form | Meaning |
| --- | --- | --- |
| `pack` | `"..."`, required | Owning pack ID; must equal a selected pack's `id()`. |
| `id` | `"..."`, optional | Globally unique capability/plugin ID. Set it explicitly for any stable contract; the default includes module and function names. |
| `config` | `Type`, optional | Concrete configuration type. With it the function takes exactly one `&Type` argument and the pack must use that exact type. Omit it for a no-argument factory. |
| `instance` | `"..."`, optional | Explicit shared-instance key. Sharing requires the same pack, concrete type, configuration type, and factory identity. |
| `depends_on` | `["id", ...]`, optional | Orders this plugin after existing capability or ordinary plugin IDs in the selected graph. A missing ID is `MissingDependency`; a cycle is `DependencyCycle`. |
| `skills_runtime` | flag, optional | Advanced: marks a factory that provides the aggregate Skills runtime itself. An ordinary skill contribution or `SkillProvider` does not need it. |

Requirements:

- The function must be synchronous, non-generic, and return a concrete type that implements `Plugin`; `impl Plugin` is rejected by the macro.
- With `config = Config`, the signature must be `fn(&Config) -> YourPlugin` (exactly one `&Config` argument). Without it, take no arguments.
- The Framework wraps the returned plugin so its registered plugin ID is the descriptor's `id`. Dependencies reported by the inner plugin are retained and merged with `depends_on`.
- When `instance` is omitted, the implicit shared-instance key is the pack plus the concrete return type. Two factories in the same pack that return the same concrete plugin type therefore conflict with `InstanceFactoryConflict`; give each a distinct `instance` value (for example its `id`). A single factory returning a type used by one declaration needs no `instance`.

## Capability trait implementation: `#[capability]`

Registers a concrete trait implementation as a capability. The attribute goes on the `impl`, outside `#[async_trait]`:

```rust
#[capability(
    pack = "acme.notes",
    id = "acme.notes.instructions",
    config = NotesConfig,
    factory = NotesInstructions::from_config
)]
#[async_trait]
impl ContextContributor for NotesInstructions {
    // trait methods
}
```

| Argument | Form | Meaning |
| --- | --- | --- |
| `pack` | `"..."`, required | Owning pack ID. |
| `id` | `"..."`, optional | Globally unique ID; set it explicitly for stable identity. |
| `config` | `Type`, optional | Must be paired with `factory`. The pack configuration must be this exact type. |
| `factory` | `Type::from_config`, optional | Must be paired with `config`; an associated function path with at least two segments taking `&Config` and returning `Self`. |
| `instance` | `"..."`, optional | Explicit shared-instance key. |
| `depends_on` | `["id", ...]`, optional | Dependency ordering, as for `#[capability_factory]`. |
| `adapter` | `Type::into_plugin`, optional | Advanced custom adapter function path (at least two segments). It receives the `Arc<dyn Trait>` implementation and returns a value that implements `Plugin`. Omit it; the macro selects the standard adapter for built-in contracts and generated extension points. |

Rules:

- The impl must be non-generic and target a supported capability trait. Supported built-ins: `ToolProvider`, `EventSink`, `ContextContributor`, `ModelMiddleware`, `ToolMiddleware`, `RunMiddleware`, `ToolPolicy`, `RunLifecycleHook`, `RunOutputFactory`, `ConversationStore`, `LongTermMemory`, `AgentLoop`, `ContextAssembler`, `ContextBudgetPolicy`, `ContextReducer`, `MediaHydrator`, `MediaSourceResolver`, `StateStore`, `InteractionStore`, `SummaryStore`, `ArtifactStore`, `ModelSelectionStrategy`, `ChatModel`, `SkillProvider`, and `Plugin`. A trait declared with `#[extension_point]` is also accepted.
- Provide both `config` and `factory`, or neither. Without them the macro calls `Default::default()` and ignores the pack configuration, so the concrete type must implement `Default`.
- A concrete type with several trait impls registered under the same pack shares one default instance by type (one object can serve multiple roles). Declarations that share an instance must use the same factory and configuration; otherwise use distinct `instance` keys.
- The adapter registers the implementation through the normal contract plugin (`ContextContributorPlugin`, `ToolProviderPlugin`, `ExtensionPlugin`, and so on). Tool providers still need their descriptors and executors to agree, and every self-authored `ToolDescriptor` must explicitly declare `.with_operation_kind(ToolOperationKind::Query)` or `.with_operation_kind(ToolOperationKind::Command)` rather than defaulting to `Unknown`. Use `Query` only for pure reads/listings/searches; use `Command` for any write, side effect, process launch, or persisted record (including session-scoped writes such as plans or delivery records). Keep `Unknown` solely for forwarded external metadata lacking a read-only hint.

## Extension points: `#[extension_point]`

Declare a new plugin-facing contract when several implementations must be selected through the plugin graph.

```rust
#[extension_point]
pub trait PriceRule: Send + Sync {
    fn apply(&self, cents: u64) -> u64;
}

#[extension_point(single)]
pub trait TaxPolicy: Send + Sync {
    fn tax_cents(&self, cents: u64) -> u64;
}
```

- A plain `#[extension_point]` is a multi-implementation contract. Read all implementations with `context.extensions::<dyn PriceRule>()`, which returns `Vec<Arc<dyn PriceRule>>`.
- `#[extension_point(single)]` allows at most one implementation. Read it with `context.extension::<dyn TaxPolicy>()`, which returns `Option<Arc<dyn TaxPolicy>>`.
- Register implementations with `#[capability(pack = "...")]` on the trait impl. During `Plugin::install` you can register one programmatically with a `dyn`-typed `Arc`:

  ```rust
  let rule: Arc<dyn PriceRule> = Arc::new(DiscountRule);
  context.contribute_extension(rule)?;
  ```
- `PluginContext` during `install` sees only implementations registered so far. `PluginReadyContext::extensions` / `extension` during `ready` sees the complete set. Validate cross-plugin requirements in `ready`; `ready` cannot register new services or extensions.
- Traits must be non-generic and `Send + Sync`. The `select` and `contribute` attribute forms plus `adapter = Type::into_plugin` are framework-internal binding options; a normal extension contract uses the forms above.

## Plugin lifecycle essentials

```rust
#[async_trait]
pub trait Plugin: Send + Sync {
    fn id(&self) -> &str;
    fn dependencies(&self) -> Vec<String> { Vec::new() }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError>;
    async fn ready(&self, context: &mut PluginReadyContext<'_>) -> Result<(), PluginError> {
        Ok(())
    }
}
```

- `install` registers services with `context.provide(...)` or `context.contribute(...)`, registers extensions, and registers cleanup. Register `context.on_cleanup(...)` (synchronous fallback) and `context.on_shutdown(...)` (async graceful shutdown) immediately after acquiring a resource, before the next `.await`.
- `ready` runs after every plugin installed. It can read the complete service and extension sets and register more cleanup, but cannot register new services.
- Callbacks run in reverse registration order. Install/ready failure and explicit close await the asynchronous path, which runs both `on_shutdown` and `on_cleanup` callbacks. Dropping or cancelling the build future, or dropping the container, runs only the synchronous `on_cleanup` callbacks; `on_shutdown` closures are dropped without being polled. Make `on_cleanup` sufficient to cancel or abort and release correctness-critical resources, and use `on_shutdown` to await graceful shutdown.
- Plugin `dependencies()` and `depends_on` both contribute ordering edges. They never install the dependency.

## Skills bundled by a pack

`capability_skills!()` embeds every regular file under the crate's `skills/` directory (or the normal package-relative directory passed as a string literal). It returns a `CapabilitySkillSource`, usually added with `.skills(...)`.

```rust
pub fn skill_source() -> eliteforge_agent_core::CapabilitySkillSource {
    eliteforge_agent_core::capability_skills!()
}
```

- Put the files at `skills/<skill-name>/SKILL.md` plus optional references, scripts, and assets. `SKILL.md` starts with YAML frontmatter that includes `name` and `description`; `name` must match the skill directory for standard Agent Skills discovery.
- Add `build.rs` calling `eliteforge_agent_core::capability_skills_build!()` and add `eliteforge-agent-core` to `[build-dependencies]`. This tracks the directory and every file so adding, removing, or editing a skill invalidates the crate build.
- Embedding rejects an empty or missing directory and symlinks. File order and content are hashed into the pack's resource cache key, so generated caches and credentials do not belong under `skills/`.
- The host needs a Skills runtime plugin, such as `SkillsPlugin` (enabled by default in `LocalFirstCapabilityPack`), and a writable `FrameworkBuilder::capability_skills_root(...)` directory. Without the runtime, Framework build reports that a Skills runtime plugin is required; without the resource root, the Skills plugin reports that the embedded pack needs a skill resource root.
- The runtime materializes embedded files under the host-provided root and exposes them to Agents. Select skills per Agent with `AgentSelection.skills = Some(vec!["<skill-name>".into()])` (or `skills_from_host` when the host supplies a trusted `SkillAccess`). The default `SkillsPlugin` registers its catalog context and skill tools under the provider ID `skills.default`. To make a skill usable, also put `"skills.default"` in both `AgentSelection.tool_providers` and `AgentSelection.context_sources`; `skills` alone only grants access.
- `CapabilitySkillSource::directory(path)` serves a live, app-managed directory instead of embedding. Use it only when the host intentionally owns that directory; it cannot be distributed inside the crate.

A `#[capability]` implementation of `SkillProvider` is detected as requiring a Skills runtime. A pack may also implement `requires_skills_runtime` for a provider it contributes outside the descriptor system.

### Run-scoped skill providers

A host can attach additional `SkillProvider` implementations to exactly one logical run without registering them globally. Put `RunSkillProviders` in `RunRequest.extensions`; the Skills runtime reads the same value from `RunContext.extensions` while that run executes.

```rust
let mut run_providers = eliteforge_agent_core::RunSkillProviders::new();
run_providers.push("mcp.orders", provider); // provider: Arc<dyn SkillProvider>
request.extensions.insert(run_providers);
request.extensions.insert(eliteforge_agent_core::SkillAccess {
    names: names.into_iter().collect(),
});
```

- `RunSkillProviders::providers` is `Vec<(String, Arc<dyn SkillProvider>)>`; use `new()`, `push(provider_id, provider)`, or `with_provider(...)`. The provider id must be non-empty and is used in duplicate-name diagnostics.
- When the Skills runtime builds the immutable snapshot for one `run_id`, it merges the host-global provider with every run-scoped provider, then applies the same `SkillAccess` filtering and duplicate-name checks as host skills. A skill name must be unique across all of those providers. `load` / `read_resource` are routed to the owning provider, and all snapshot providers receive `release(context)` when the run finishes.
- The same logical run must present the same set of provider instances (same `Arc` identity and ids) on later calls; replacing them for an existing `run_id` is a configuration error. Run-scoped state disappears with the run, so this is the place for one already-connected MCP client and its skills.
- `SkillAccess` is still required: put the run's dynamic names into the `SkillAccess` you insert, or list them in `AgentSelection.skills`. With the default `SkillsPlugin`, also select `"skills.default"` in `tool_providers` and `context_sources`. A provider's `catalog()` only advertises metadata; actual loading must still verify integrity (for example `McpSkillProvider` checks the SEP-2640 SHA-256 digest).

## Host wiring and selection

```rust
use eliteforge_agent_framework::{AgentSelection, FrameworkBuilder};

let framework = FrameworkBuilder::new()
    .capability_pack(capability_pack(config))
    .build()
    .await?;

let agent = framework
    .agent(AgentSelection {
        tool_providers: Some(vec!["acme.notes.tools".into(), "skills.default".into()]),
        tools: Some(vec!["acme.notes.lookup".into()]),
        context_sources: Some(vec!["acme.notes.instructions".into(), "skills.default".into()]),
        skills: Some(vec!["notes-help".into()]),
        ..Default::default()
    })
    .build()
    .await?;
```

The `skills.default` entries are required only for hosts using the default `SkillsPlugin`. Without them the skill name is selected but its catalog context and skill tools are not routed to the Agent.

| `AgentSelection` field | Value |
| --- | --- |
| `tool_providers` | Tool provider/plugin IDs. |
| `tools` | Optional allow-list of internal tool IDs (`ToolDescriptor.id`), not model `call_name` values. |
| `context_sources` | Context contributor plugin IDs, not their context block IDs. |
| `skills` | Skill names from the `skills/` tree. |
| `skills_from_host` | Use a trusted host-supplied `SkillAccess` instead of the static list. |

A host normally also installs a loop, model, context, and storage pack such as `LocalFirstCapabilityPack`; without those, Agent construction or a run fails for reasons unrelated to your pack. `FrameworkBuilder::defaults(...)` can set selections reused by Agents. Ensure the host calls `framework.close().await` on every path so shared resources shut down.

## Failure diagnostics

| Variant or message | Likely cause | Fix |
| --- | --- | --- |
| `CapabilityError::EmptyPackId` / `EmptyCapabilityId` | An ID string is empty. | Use a non-empty stable ID. |
| `CapabilityError::DuplicatePack` | A pack ID appears twice in `roots`, or is both a root and an included child. A child shared by two parents is fine. | Select it once; remove the duplicate root or include. |
| `CapabilityError::PackCycle` | `included_packs()` contains a cycle. | Remove the cyclic include. |
| `CapabilityError::DuplicateCapabilityId` | Two descriptors share an ID. | Merge them or give each a unique namespaced ID. |
| `CapabilityError::PluginIdConflict` | A descriptor ID equals an ordinary plugin ID. | Use one registration path and a unique ID. |
| `CapabilityError::MissingDependency` / `DependencyCycle` | `depends_on` names an ID outside the selected graph or forms a cycle. | Fix the ID, install the dependency, or break the ordering cycle. |
| `CapabilityError::ConfigurationType` | The builder's configuration type differs from the descriptor's `config = ...` type. | Use one exact configuration type per pack, or remove the mismatched `config`. |
| `CapabilityError::InstanceFactoryConflict` / `InstancePackConflict` | Declarations share an instance key but have different concrete types, factories, or packs. | Share only the same factory and type; use distinct `instance` values for separate plugins. |
| `CapabilityError::InstanceType` | A factory produced a value whose type cannot be adapted to the declared trait. | Make the factory return the implementing concrete type, or correct the custom adapter. |
| Duplicate plugin ID (`PluginError`) | Two ordinary plugins, a descriptor, or a descriptor and plugin claim one ID. | Register each role once with a unique ID. |
| "selected SkillProvider implementations require a Skills runtime plugin" | No Skills runtime is installed for a pack that contributes skill providers. | Install `SkillsPlugin` (for example include `LocalFirstCapabilityPack`) or use `SkillsPlugin::sources_only()` for pack-only skills. |
| "embeds skills; configure a skill resource root" | The host did not set a writable directory for embedded skills. | Call `FrameworkBuilder::capability_skills_root(host_data_dir.join("capability-skills"))`. |
| Skill never appears although the pack builds | The skill name is not in `AgentSelection.skills`, `skills.default` is missing from `tool_providers` or `context_sources`, its `SKILL.md` frontmatter or directory name is wrong, or the selected pack's skills runtime is absent. | Check all three selection fields, the `skills/<name>/SKILL.md` name, and the host Skills setup. |
| Descriptor never runs and no error names it | Its `pack = "..."` literal does not match any selected pack's `id()`, or the defining crate is not linked. | Make the literal identical to the pack ID and use the pack constructor from the defining crate. |
| Build fails in `preflight` | The pack rejected its configuration. | Inspect the returned configuration message and pass valid values. |
