---
name: eliteforge-agent-capability-pack-development
description: Create or extend reusable EliteForge Agent Framework capability pack crates, or scaffold installable Tron capability pack projects (declarative, WASM, and native tiers aligned with Framework 1.2.0). Covers pack IDs and configuration, plugin composition, declarative capabilities, bundled skills, surfaces, agents, avatars, themes, navigation, exports, and verification.
metadata:
  version: 1.2.0
---

# Develop an EliteForge Capability Pack

A capability pack is the host's selection unit. It binds one stable pack ID and one configuration value to plugins, declarative capabilities, and optional Agent Skills. Linking the crate installs nothing: the host selects the pack with `FrameworkBuilder::capability_pack(...)`, and the Framework validates static conflicts before running the pack's synchronous factories and installing the resulting plugins during `FrameworkBuilder::build()`.

This skill is self-contained. Use the bundled API contract and patterns instead of looking for Framework source files to discover the API. The target project's pinned Framework version still determines what compiles. For **Tron installable ZIP capability packs**, use the bundled generator in [Tron capability pack project template](#tron-installable-capability-pack-template) below.

When you need to double-check locked-version internals or real-world pack implementations, refer to the upstream GitHub repositories:

- `eliteforge-agent-framework` (core contracts, macros, runtime, WASM SDK, this skill): https://github.com/PersonAI-Official/eliteforge-agent-framework
- `Tron-Harness` (host validation for `surfaces.json`, `agents.json`, `avatars.json`, `themes.json`, `navigation.json`): https://github.com/PersonAI-Official/Tron-Harness
- `eliteforge-capability-google` (Tier 2a declarative MCP + external account reference packs): https://github.com/PersonAI-Official/eliteforge-capability-google
- `eliteforge-capability-computer-use` (Tier 3 native capability pack reference): https://github.com/PersonAI-Official/eliteforge-capability-computer-use

## Tron Installable Capability Pack Template

This skill bundles the canonical Tron capability pack project template and generator at `<skill-dir>/assets/tron-harness-cap-template/` (aligned with Framework `^1.2.0`, GitHub `tag = "1.2.0"`). When creating a new Tron installable ZIP capability pack, run the generator first instead of writing scaffold files manually (Node.js 22+ required):

```sh
node "<skill-dir>/assets/tron-harness-cap-template/scripts/tron-cap.mjs" create \
  --id com.example.assistant \
  --name "Example Assistant" \
  --version 0.1.0 \
  --runtime native \
  --category productivity \
  --out "<user-workspace>/example-assistant"
```

Supported flags:

| Flag | Values / Effect |
| --- | --- |
| `--runtime` | `native` (default, Tier 3 sidecar in `native/`), `wasm` (Tier 2b `wasm32-wasip2` component in `wasm-src/` → `wasm/<slug>.wasm`), or `declarative` (Tier 2a, no `backend`, supports `http_tools`/`mcp`/`oauth2_providers`/`external_accounts`/`skills`/`surfaces`) |
| `--category` | Optional market category (for example `automation`, `development`, `knowledge`, `productivity`, `tools`) |
| `--with-agent` | Generates `tron/agents.json` (up to 8 dedicated agents, `isolatePackCapabilities: true`) |
| `--with-avatars` | Generates `tron/avatars.json` and `avatars/default.svg` (up to 64 selectable agent avatars, `pack:<packId>/<id>`) |
| `--with-themes` | Generates `tron/themes.json` and unpacked v3 `themes/<slug>/skin.json` (up to 16 appearance themes, `pack:<packId>:<skinId>`, no nested ZIP) |

The generated project includes `manifest.json` (`description`, optional `category`, `framework: "^1.2.0"`, `http_tools`, `oauth2_providers`, `external_accounts`), `tron/surfaces.json` (11 standard slots, native ES module `ui/client.js` reusing `window.__TRON_UI_RUNTIME__.React`), `tron/navigation.json` (including optional `domains[].mainAgentPrompt`), `mcp/servers.json` (supporting `fallback_url`, `elicitation`, `skills`, and `auth`), `skills/`, `resources/`, `scripts/`, and `Makefile`. See the [pack contract](assets/tron-harness-cap-template/docs/pack-contract.md) for validation rules and build commands (`make doctor`, `make install`, `make lint`, `make build`).

Do not generate business projects inside `assets/`. For existing packs, edit them in place instead of regenerating. After building a `.zip`, use the sibling `tron-capability-pack-publish` skill to install and verify it locally in Tron or submit it to `tron-market`.

## Output Path

Resolve the target in this order:

1. The explicit path given by the user.
2. The existing capability-pack crate or module when extending one; edit it in place and keep its pack ID.
3. A new crate that follows the target repository's layout. In the Framework repository, an official pack lives at `<framework-root>/crates/capability/eliteforge-agent-capability-official-<name>` and is added to the workspace `members`.

Confirm the absolute target before writing. Keep pack source inside the authorized project. Do not write into the skill directory, a Cargo dependency checkout, `target/`, or the user's global skill directory.

## 1. Define the pack boundary

Read the target Cargo manifests, existing packs, and the host's Framework assembly before editing. Then settle:

| Decision | Rule |
| --- | --- |
| Purpose | Name the reusable capability the pack installs. Do not group unrelated capabilities just to avoid a dependency line. |
| Pack ID | Stable, lowercase, dot-separated ID in a namespace the project owns, for example `acme.notes`. Every macro literal must match it exactly. |
| Configuration | Host-owned values the pack needs (service handles, limits, labels). Use `()` when none. Keep credentials and current-user authority in host services, not in model arguments. |
| Contributions | Choose the smallest set: reused plugins, declarative capability implementations, a new extension point, and/or bundled skills. |
| Placement | Extend the existing pack when one already owns the capability. Create a new crate only for a separately selectable product capability. |

If the host only needs one plugin in one application, install that plugin directly instead of creating a pack. Ask once only when a decision materially changes the API; otherwise follow the project's existing conventions.

## 2. Create the crate and its public entry point

Mirror sibling manifests for a workspace member: workspace `version`, `edition`, and `license`; `publish = false` for an internal pack. Depend on `eliteforge-agent-core` from the same Framework source and version as the host. Add `async-trait` for trait implementations and `serde_json` for tool schemas. A pack rarely needs `eliteforge-agent-framework`: core owns the pack trait, macros, and capability contracts; the framework crate owns host assembly.

Start from this shape:

```rust
use eliteforge_agent_core::CapabilityPackBuilder;

pub const PACK_ID: &str = "acme.notes";

pub struct NotesConfig {
    // Host-owned inputs, for example a label or an Arc to a host service.
}

pub fn capability_pack(config: NotesConfig) -> CapabilityPackBuilder<NotesConfig> {
    CapabilityPackBuilder::new(PACK_ID, config)
}
```

`CapabilityPackBuilder` already implements `CapabilityPack`; return it without calling `.build()`. Keep the entry point inert: no I/O, connection, credential lookup, or spawned work. Put asynchronous setup in `Plugin::install`. Re-export only the API the host should call; keep implementation modules private by default.

## 3. Declare capabilities

Pick the lightest mechanism that fits. The [development patterns](references/patterns.md) include a complete compiling notes pack with a tool and instructions.

| Need | Use |
| --- | --- |
| Reuse an already constructed plugin | `.plugin(plugin)` or `.plugin_arc(Arc<dyn Plugin>)` |
| Build a concrete plugin from pack configuration | `#[capability_factory(pack = "...", id = "...", config = Config)]` |
| Register a framework trait implementation | `#[capability(pack = "...", id = "...", config = Config, factory = Type::from_config)]` on the trait impl |
| Add a new extension contract | `#[extension_point]`, then register implementations with `#[capability]` |
| Select another reusable pack | `.include(child_pack)` (or `.capability_pack(child_pack)`) |
| Bundle Agent Skills | `.skills(skill_source())` with `capability_skills!()` |

Rules that prevent most pack failures:

- Every descriptor's `pack = "..."` literal must equal the `id()` (usually `PACK_ID`) of the builder that carries the matching configuration.
- IDs are global within the selected graph: ordinary plugin IDs and capability IDs share that namespace. Prefix them with the pack ID (`acme.notes.tools`, `acme.notes.instructions`, ...). Do not register one object both as a descriptor and as an ordinary plugin.
- A `#[capability_factory]` function is synchronous, non-generic, returns a concrete `Plugin` type, and takes exactly one `&Config` argument when `config = ...` is present. Initialization that awaits belongs in the plugin's `install`.
- `#[capability]` applies to a concrete trait implementation, not a generic impl. Put it above `#[async_trait]`. It needs both `config` and `factory` or neither; with neither, the type must implement `Default`.
- Use dependency arguments only for ordering. `depends_on = ["acme.notes.tools"]` requires that ID to exist in the selected graph; it never enables a pack or plugin. Use `.include(...)` to select a child pack.
- The pack has one configuration type `C`. Every `config = ...` attribute in that pack must name that same concrete type; otherwise `FrameworkBuilder::build()` returns a configuration-type error.
- Factories run once per Framework build, before any Agent exists. Share per-pack state with `Arc`, not global mutables. Installing a pack is not a permission grant: an Agent must still select `tool_providers`, `tools`, `context_sources`, or `skills` in `AgentSelection`.
- Every self-authored tool descriptor must explicitly call `.with_operation_kind(ToolOperationKind::Query)` or `.with_operation_kind(ToolOperationKind::Command)`; never leave it as the default `Unknown`. Mark pure reads, listings, and searches as `Query`. Mark file writes, state changes, messages, process starts, and persisted records (including session-scoped plans or artifact delivery records) as `Command`. Reserve `Unknown` only when forwarding untrusted external metadata that omits a read-only hint (such as remote MCP tools or third-party SDK inventories).

The complete attribute and lifecycle contract, including shared instances and extension points, is in the [capability pack contract](references/capability-pack-contract.md).

## 4. Bundle skills when the pack owns instructions

Put each skill in the pack's `skills/<skill-name>/` directory with a standard `SKILL.md` frontmatter (`name`, `description`) and any resources it needs. Embed the whole tree:

```rust
pub fn skill_source() -> eliteforge_agent_core::CapabilitySkillSource {
    eliteforge_agent_core::capability_skills!()
}
```

Add a build script so Cargo rebuilds when files are added, changed, or removed:

```rust
fn main() {
    eliteforge_agent_core::capability_skills_build!();
}
```

Add `eliteforge-agent-core` to `[build-dependencies]`, then chain `.skills(skill_source())` when constructing the builder. The host must install a Skills runtime (for example through `LocalFirstCapabilityPack`, which includes `SkillsPlugin`) and configure a writable `FrameworkBuilder::capability_skills_root(...)`. If either is missing, building the Framework or the Skills plugin fails; the pack cannot fix that from its own crate. Agent selection is separate: list the skill name in `AgentSelection.skills` and, for the default `SkillsPlugin`, select `"skills.default"` in both `AgentSelection.tool_providers` and `AgentSelection.context_sources`. The access list alone does not select the skill catalog context or the skill tools.

Embedding excludes symlinks, requires at least one file under `skills/`, and fingerprints the entire tree. Keep generated caches and secrets out of `skills/`. Use `CapabilitySkillSource::directory(path)` only when the host deliberately manages a live directory instead of embedding.

A pack can contribute a dynamic `SkillProvider` through `#[capability]`. A host can also attach additional providers to one logical run without global registration using `RunSkillProviders` in `RunRequest.extensions`; the Skills runtime merges them with host skills, applies `SkillAccess` and duplicate-name checks, routes loads by owner, and releases them with the run. See the [run-scoped providers contract](references/capability-pack-contract.md#run-scoped-skill-providers).

## 5. Verify and hand off

1. Run the target project's formatting, compile, and Clippy checks for the new crate; for a workspace member, add it to `members` and include it in the workspace check.
2. Build a host with `FrameworkBuilder::new().capability_pack(capability_pack(config)).build().await?` and confirm the build succeeds. This exercises descriptor validation, factories, and plugin installation.
3. Check each selection path the host exposes: `tool_providers` and `tools` use plugin and internal tool IDs, not the model call name; `context_sources` uses the contributor plugin ID; `skills` uses the skill name. Also verify every tool descriptor your pack exposes declares `ToolOperationKind::Query` or `ToolOperationKind::Command` (no self-authored `Unknown`).
4. Fix failures from the [failure diagnostics](references/capability-pack-contract.md#failure-diagnostics) instead of weakening validation or renaming an identity consumers depend on.
5. Follow the target repository's test policy: do not add test code unless the user asks. Run a runtime smoke check within the task's authorization; do not call real external services or models just to compile.

Report the pack ID, configuration shape, contributions, files changed, checks run, and anything not exercised by a real host or external service.
