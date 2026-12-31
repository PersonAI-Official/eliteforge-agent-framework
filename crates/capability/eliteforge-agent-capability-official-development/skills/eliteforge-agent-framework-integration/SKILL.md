---
name: eliteforge-agent-framework-integration
description: Build Rust Agent applications, plugins, tools, and capability packs using the EliteForge Agent Framework. When creating a new Tron capability pack, invoke the generator from the sibling eliteforge-agent-capability-pack-development skill to scaffold the complete project before filling in business logic. Covers models, context, Skills, MCP, the built-in OAuth2 engine, three-tier capability packs (declarative/WASM/native), Tron native component slots, pack-owned Agents, avatars, themes, approvals, persistence, streaming tutorials, and Tron menu-code and navigation validation.
metadata:
  version: 1.2.0
---

# EliteForge Agent Framework Guide

This skill is maintained and distributed by the Framework's `eliteforge.agent-development` capability pack. Whenever Framework interfaces change, keep the prose, references, and templates in this directory in sync.

The API baseline for this skill is the Framework commit that ships this skill's capability pack, as locked in the host's `Cargo.lock`. The body and accompanying chapters contain the code needed for implementation, so you do not need to clone the Framework repository or read `docs/` first. Consult the upstream GitHub repositories below (at the locked commit or tag) only when the target project uses a different version, an interface does not match, or you need to inspect or modify internal implementations.

## Upstream Source Repositories (GitHub)

| Repository | URL | Purpose |
| --- | --- | --- |
| `eliteforge-agent-framework` | https://github.com/PersonAI-Official/eliteforge-agent-framework | Framework runtime, plugins, three-tier capability pack manifest/WASM SDK, and this `development` capability pack source |
| `Tron-Harness` | https://github.com/PersonAI-Official/Tron-Harness | Tron host implementation (`tron/surfaces.json`, `tron/agents.json`, `tron/avatars.json`, `tron/themes.json`, `tron/navigation.json`, and capability pack lifecycle) |
| `eliteforge-agent-ui` | https://github.com/PersonAI-Official/eliteforge-agent-ui | React/Vue Agent UI component package and shared theme variables |
| `eliteforge-capability-google` | https://github.com/PersonAI-Official/eliteforge-capability-google | Official declarative (Tier 2a) MCP + external account capability pack reference implementation |
| `eliteforge-capability-computer-use` | https://github.com/PersonAI-Official/eliteforge-capability-computer-use | Official native (Tier 3) capability pack reference implementation |

When executing a task, read the target project's Cargo manifest and wiring entrypoint first, then follow the relevant tutorial below. For existing applications, preserve their configuration, directory layout, and identity model; do not copy the sample data or global scopes verbatim.

## Creating a New Tron Capability Pack: Scaffold First, Then Fill in Logic

Internal developers, external developers, and Agents running inside Tron all use this skill. When tasked with creating a new Tron capability pack, follow this workflow. When modifying an existing pack, work inside the existing project and do not regenerate it.

1. Determine the pack ID, name, version, and output directory from the task; clarify missing business requirements first. Verify that Node.js 22+ is available.
2. Replace `<pack-skill-dir>` below with the directory of the sibling `eliteforge-agent-capability-pack-development` skill (`../eliteforge-agent-capability-pack-development` relative to this skill directory) and run the generator via command tool. You do not need to read every template file or hand-write base files one by one.

   ```sh
   node "<pack-skill-dir>/assets/tron-harness-cap-template/scripts/tron-cap.mjs" create --id com.example.assistant --name "Example Assistant" --version 0.1.0 --runtime native --out "<user-workspace>/example-assistant"
   ```

   Supported flags include `--runtime native|wasm|declarative` (default: `native` Tier 3 native pack), `--category <category>`, `--with-agent` (generates `tron/agents.json`), `--with-avatars` (generates `tron/avatars.json` and `avatars/default.svg`), and `--with-themes` (generates `tron/themes.json` and unpacked v3 `themes/<slug>/skin.json`).

3. In one step, the generator creates `skills/`, `ui/`, `tron/`, `mcp/`, `resources/`, `scripts/`, and the runtime directory (`native/` or `wasm-src/`), along with the manifest, `Makefile`, and development docs. It no longer generates legacy `tron/pages.json` and does not overwrite existing directories. If generator files are missing, report that the skill assets are incomplete and fix the distribution rather than silently asking the model to rewrite the template.
4. Read the generated project's `AGENTS.md`, `README.md`, and requirement-relevant files, then fill in business tools, slot UIs, skills, navigation, MCP config, and resources. Update the manifest to match actual contributions while keeping the complete directory structure. The sample echo tool and overview slot are only scaffolding and do not complete the task.
5. Run `make install`, `make lint`, and `make build` per the project commands; native builds also require a Rust 2024 toolchain. Verify business behavior and the final ZIP, and explicitly call out any unverified installation or external service steps. Follow the user's preference on writing tests.

```mermaid
flowchart LR
    A[Capability Requirements] --> B[This Skill]
    B --> C[Run Generator]
    C --> D[Complete Project Scaffold]
    D --> E[Agent Fills Business Logic]
    E --> F[Validate and Build]
```

See [Pack Contract](../eliteforge-agent-capability-pack-development/assets/tron-harness-cap-template/docs/pack-contract.md) for template and packaging details; read it only when needed. For ordinary Framework applications, continue using the starter program or order-assistant template below.

## What's New in 1.8.0

- **Tron native component slots**: `tron/surfaces.json` (version 1) declares 11 standard slots. `ui/client.js` is a single ES module that exports `apply(ctx)` and registers components via `ctx.slots.register(surfaceId, Component)`. React is reused from the host's `window.__TRON_UI_RUNTIME__.React`; do not bundle a second copy. Supports `ctx.api.request/stream`, SSE subscriptions, `ctx.chat.*`, `context.setPageContext`, `onDispose`, and optional full-page `iframe` sandboxes (which allow plain `<form>` elements without `action`). See [Tron Native Slots and Capability Pack UI Declarations](references/tron-surfaces.md).
- **Pack-owned internal Agents**: Optional `tron/agents.json` (up to 8 Agents; `code` matches `^[a-z0-9_-]{1,32}$`; final code is `pack-<sanitized-packId>-<code>`, replacing characters such as `.` in the pack ID with `-`). Do not hardcode the final code; read the actual value from `ctx.packAgents[].code`. `isolatePackCapabilities` defaults to `true`, so the pack's tools and skills are not automatically injected into other general-purpose Agents. See [Tron Native Slots and Capability Pack UI Declarations](references/tron-surfaces.md#4-optional-tronagentsjson).
- **Pack-contributed optional Agent avatars**: Optional `tron/avatars.json` (up to 64 avatars; `id` matches `^[a-z0-9][a-z0-9_-]{0,31}$`; persisted ID is `pack:<packId>/<id>`; `file` supports png/jpg/jpeg/gif/webp/svg/ico up to 2 MiB; both `tron/avatars.json` and the image files must be listed in `manifest.resources`). See [Tron Native Slots and Capability Pack UI Declarations](references/tron-surfaces.md#5-optional-tronavatarsjson).
- **Pack-contributed appearance themes**: Optional `tron/themes.json` (up to 16 unpacked v3 themes; persisted ID is `pack:<packId>:<skinId>`; no nested theme `.zip`; `tron/themes.json`, each `skin.json`, and all local CSS/image/font/CSS `url(...)` assets must be listed in `manifest.resources`). Tron exposes them read-only in **Settings → Appearance** while the pack is enabled and falls back to `default` when disabled/uninstalled. See [Tron Native Slots and Capability Pack UI Declarations](references/tron-surfaces.md#6-optional-tronthemesjson).
- **Permission syntax**: `manifest.permissions` and `surfaces.json.permissions` are validated uniformly by crate-root `validate_permission_entry` (non-empty, ≤128 bytes, no whitespace, control characters, or `*` wildcards; the legacy `wasm::validate_permission_entry` path has been removed). WASM permissions: `http.request`, `http.host:<bare-host>`, `variable.use:<key>`, `external_account.list` / `external_account.acquire`, `storage.read` / `storage.write`, `log.write`. Standard UI permissions: `tools.call`, `backend.call`, `agent.read`. Host RPC permissions (exact declarations in manifest): `tools.list`, `tools.invoke`, `agent.spawn_child`, `thread.create` / `thread.wait` / `thread.close`, `context.identity`, `estimator.message`, `model.invoke`, `conversation.snapshot` / `conversation.append`, `extension.invoke`, `output`, `interaction.publish` / `interaction.get`, `state.load` / `state.create` / `state.claim` / `state.commit` / `state.release` / `state.renew`. Valid `host.<segment>(.<segment>)*` (segments contain only lowercase ASCII letters, digits, `_`, and `-`) is an open extension namespace; `host.*` permissions can be granted or revoked at any time on the capability pack details page. Unknown entries or typos inside known namespaces are rejected, while unknown namespaces remain accepted for compatibility. A `runtime: wasm` manifest declaring `implementations` is rejected during `validate()`.
- **Host-side capability slot primitives**: `CapabilityInstanceDirectory::from_services(&ServiceRegistry)` / `find_by_pack_id(&str)`, `CapabilityInstanceService::find_by_pack_id(&str)`, `invoke_tool_for_host(...)` (at crate root and under `wasm::`, sharing the entrypoint with `BackendInstance::wasm_call_tool` to mirror fuel/epoch/memory/`HttpGuardPolicy` sandboxing; override the per-run log sink via `wasm::set_wasm_log_sink` or `RunContext.extensions`), and `PageSession::new_for_pack(instance, PageDescriptor, PageContext, grants, host)` (defaults to `PageSessionOptions::for_descriptor`: empty `topics` → `AnyNonEmpty`, non-empty → `DeclaredOnly`; `new_for_pack_with_options` accepts `PageSessionOptions { topic_policy: TopicPolicy::{DeclaredOnly, AnyNonEmpty, Custom(...)}}`). See [Three-Tier Capability Packs](references/capability-tiers.md#6-host-side-capability-slot-primitives).

## What's New in 1.7.0

- **Default OAuth2 engine**: The Framework bundles `eliteforge-agent-official-plugin-oauth2` (`OAuth2DefaultPlugin`, ID `framework.oauth2.default`), wired by default in `LocalFirstCapabilityPack`. It provides RFC 9728 / RFC 8414 / OIDC discovery, CIMD / DCR / preconfigured client selection, and RFC 8707 `resource`. See [External Accounts and OAuth2 Engine](references/extensions.md#7-external-accounts-and-oauth2-engine).
- **Three-tier capability manifests**: `platform` / `runtime` (`declarative` / `wasm` / `native`) and `BackendEntrypoint::{Native, Wasm}`: Tier 2a declarative-only, Tier 2b WASI Preview 2 (`wasm32-wasip2` + `wasm-runtime` feature), and Tier 3 native. Legacy manifests remain valid. See [Three-Tier Capability Packs, Declarative HTTP, and MCP Declarations](references/capability-tiers.md).
- **Declarative HTTP tools**: Top-level `http_tools` in the manifest are materialized into in-process tools by `HttpDeclarationFactoryPlugin` (`LocalFirstCapabilityPack` includes `http_tools_pack()` by default). The model cannot choose the target host.
- **New MCP configuration**: `McpConfig` adds `auth_provider` / `elicitation` / `headless` + `fallback_url` / `skills_enabled` / `mrtr_mode`, along with `McpHttpAuthProvider`, `McpElicitationHandler`, `McpSkillProvider`, and run-scoped skill injection via `RunSkillProviders`. For manifest `mcp[].auth / fallback_url / elicitation / skills`, see [Three-Tier Capability Packs](references/capability-tiers.md#4-new-fields-in-mcp-declarations); for wiring details, see [Official Tools and Skills](references/tools.md#3-integrating-mcp).

## Tron Capability Pack Menu Codes (Mandatory)

Before creating, modifying, packaging, or publishing a capability pack with menus for Tron, you must read [Tron Navigation Contract](references/tron-navigation.md) and follow these rules. These are Tron host constraints, not universal constraints across all Framework hosts.

- `domains[].code` and `menus[].code` in `tron/navigation.json` must match `^[A-Z0-9_]{1,64}$` verbatim: ASCII uppercase letters, digits, and underscores only, length 1–64. No lowercase letters, dots, hyphens, whitespace, Chinese characters, or other symbols. Do not rely on import-time trimming or uppercasing.
- `layouts` keys must reference domain codes declared by this pack verbatim, and `menuCode` must reference menu codes declared by this pack verbatim. A non-empty `parentMenuCode` must reference a `Group` menu in the same layout. Update all references whenever a code changes.
- Domain codes and menu codes are each globally unique in their own namespace; they cannot override built-in, user-created, or other packs' codes. Use a stable pack-specific uppercase-underscore prefix during generation, and keep codes unique within the pack. Keep codes stable across normal upgrades; do not embed version numbers in codes.
- Do not confuse pack ID, menu code, and page ID: for pack `example.page-demo`, the menu code may be `EXAMPLE_PAGE_DEMO_OVERVIEW`, while `PackPage.pageCode` must be the `id` of a `page`-slot surface in this pack's `tron/surfaces.json` (such as `overview`). Do not substitute a menu code, URL, or manually prefixed pack ID. Legacy `tron/pages.json` is no longer parsed.
- Before packaging, uploading, or claiming a pack is installable, verify the codes, references, resource declarations, and host validation results inside the final ZIP. Passing JSON parsing or generic Framework ZIP validation alone does not prove Tron menus are installable. Fix failures instead of deleting menus or changing the pack ID as a workaround. If you have not run a real import/upgrade, state explicitly that it is unverified.

## 1. Five Core Objects

| Object | Purpose | Created When |
| --- | --- | --- |
| `Framework` | Holds installed plugin resources and manages the Agent runtime | Application startup, once per isolation scope |
| `Plugin` | Registers services and manages initialization and shutdown | Added to `FrameworkBuilder` |
| `CapabilityPack` | Combines plugins, declarative implementations, and Skills | Added to `FrameworkBuilder` |
| `Agent` | Selects installed models, tools, and context | Creating a role or configuring distinct permissions |
| `RunRequest` | Starts one execution turn within a session | Each time input is submitted |

```mermaid
flowchart LR
    P[Plugin / CapabilityPack] --> B[FrameworkBuilder]
    B --> F["Framework: Shared Resources"]
    F --> A["AgentSelection: Choose Capabilities"]
    A --> G[Agent]
    G --> R["RunRequest: session_id + input"]
    R --> O["RunResult / Event Stream / Awaiting Interaction"]
```

Installation provides candidates; selection determines what an Agent may use. By default an Agent has no tools, skills, or extra context. Call `agent.close()` to close an individual Agent, and `framework.close().await` on shutdown to release shared resources.

## 2. Your First Conversational Agent

Prepare a Rust toolchain supporting edition 2024, plus an endpoint, model name, and credentials for an OpenAI Chat Completions-compatible service. For other protocols, see [Model Integration](references/models.md).

The example below assumes your project is a sibling of the `eliteforge-agent-framework` repository containing Local First. New project `Cargo.toml`:

```toml
[package]
name = "my-agent"
version = "0.1.0"
edition = "2024"

[dependencies]
eliteforge-agent-framework = { path = "../eliteforge-agent-framework/crates/framework/eliteforge-agent-framework", default-features = false }
eliteforge-agent-capability-official-local-first = { path = "../eliteforge-agent-framework/crates/capability/eliteforge-agent-capability-official-local-first" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Complete `src/main.rs`:

```rust
use eliteforge_agent_framework::{AgentSelection, FrameworkBuilder, RunRequest};
use eliteforge_agent_capability_official_local_first::{
    LocalFirstCapabilityPack,
    model::{AdapterKind, AuthData, GenaiPlugin},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = std::env::var("ELITEFORGE_SKILL_AGENT_FRAMEWORK_MODEL")?;
    let endpoint = std::env::var("ELITEFORGE_SKILL_AGENT_FRAMEWORK_ENDPOINT")?;
    std::fs::create_dir_all("agent-data/artifacts")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            "agent-data/artifacts", std::fs::Permissions::from_mode(0o700),
        )?;
    }
    let framework = FrameworkBuilder::new()
        .capability_pack(
            LocalFirstCapabilityPack::new(
                "agent-data/state.sqlite", "agent-data/artifacts",
            ).model(
                GenaiPlugin::new(model)
                    .adapter(AdapterKind::OpenAI)
                    .endpoint(endpoint)
                    .auth(AuthData::from_env("ELITEFORGE_SKILL_AGENT_FRAMEWORK_API_KEY")),
            ),
        )
        .build().await?;
    let outcome = async {
        let agent = framework.agent(AgentSelection::default()).build().await?;
        agent.run(RunRequest::new("chat-1", "Introduce what you can do")).await
    }.await;
    // Always run shutdown even if Agent creation or execution fails.
    let shutdown = framework.close().await;
    let result = outcome?;
    if !shutdown.is_success() {
        return Err(format!("Shutdown failed: {shutdown:?}").into());
    }
    println!("Status: {:?}\n{}", result.status, result.output);
    Ok(())
}
```

Set the three environment variables below through the user's config or secret manager, then run `cargo run`. `ENDPOINT` is the service root URL (such as the `/v1/` base URL provided by the vendor), not the full `/chat/completions` URL. `MODEL` is the actual model identifier. The program calls a live model, prints the result, and persists state and artifacts under `agent-data/`.

Reusing `chat-1` on subsequent inputs continues the session; changing `session_id` starts a separate history. Servers should reuse `Framework` and `Agent` instances rather than reinstalling plugins per HTTP request.

## 3. From Chat to Business Actions

To let the model query orders, use the bundled [Order Assistant Template](assets/order-agent/Cargo.toml). The directory contains complete `Cargo.toml`, `src/main.rs`, and `src/orders.rs` files that you can copy as a new project or merge into an existing app.

The template includes real model configuration, a declarative capability pack, a query tool, system instructions, Agent selection, and a shutdown path. The demo order is `A100 → Shipped`; replace the in-memory lookup in `orders.rs` with your host's authorized order service. See [Extensions Development](references/extensions.md) for a step-by-step walkthrough.

To create or extend a standalone, reusable Framework capability pack crate, or design pack IDs, configuration types, declarative capabilities, and built-in Skills, use the `eliteforge-agent-capability-pack-development` skill. The table below links to minimal in-app capability pack and reference chapters.

| Goal | Guide | Topics Covered |
| --- | --- | --- |
| Multi-Agent setup, wiring, and permission selection | [Integration and Configuration](references/integration.md) | Defaults, selection fields, sharing scopes, reconfiguration |
| Model endpoints, multi-connections, embeddings, custom models | [Model Integration](references/models.md) | Config, `ModelRef`, policies, direct invocation |
| Custom tools, plugins, business packs, external accounts, OAuth2 | [Extensions Development](references/extensions.md) | Order implementation, macros, config, services and lifecycle, default OAuth2 engine, discovery APIs, `host.external_account.*` |
| Three-tier capability packs, WASM SDK, `http_tools`, MCP declarations | [Three-Tier Capability Packs and Declarations](references/capability-tiers.md) | `platform`/`runtime` validation, WASM sandbox and permissions, declarative HTTP, MCP auth/elicitation/skills |
| Tron native component slots, iframes, pack Agents, avatars, themes | [Tron Native Slots and Capability Pack UI Declarations](references/tron-surfaces.md) | 11 `tron/surfaces.json` slots, `ui/client.js` `apply(ctx)`, `window.__TRON_UI_RUNTIME__`, `ctx.api`, `tron/agents.json`, `tron/avatars.json`, `tron/themes.json` |
| Files/commands, MCP, Skills, Web/Media | [Official Tools and Skills](references/tools.md) | Enablement code, MCP auth/elicitation/skills, provider IDs, call parameters |
| System instructions, RAG, history budgets, memory | [Context and Storage](references/context.md) | Contributors, layout, SQLite, memory wiring |
| SSE, cancellation, Q&A/approvals, resumption | [Runtime and Interaction](references/runtime.md) | Request handling, state transitions, recovery and troubleshooting |
| Workflow/DAG, collaboration, PersonAI, dynamic packs | [Advanced Capabilities](references/capabilities.md) | Integration steps, APIs, inputs/outputs, host responsibilities |
| Internationalization, error messages, and model-facing tool descriptions | [Internationalization Contract](references/internationalization.md) | Locale propagation, stable keys, model-side description resources, log boundaries |

Read only the chapters relevant to your task. Each chapter is a self-contained tutorial inside this skill; code snippets state required dependencies and existing variables, and full files labeled with filenames can be copied directly.

## 4. Rules for Writing Applications

- Use the same checkout (or the same Git commit that includes Local First) for Framework crates; Cargo resolves internal path dependencies within that checkout. Business crates may use path dependencies into your own project.
- Override models or storage in official packs with `.model(...)` / `.storage(...)`; installing a duplicate plugin with the same ID or a second unique storage fails.
- `LocalFirstCapabilityPack` already includes `OAuth2DefaultPlugin` (`framework.oauth2.default`) plus the MCP and HTTP declaration factories. When assembling `FrameworkBuilder` manually, call `.plugin(...)` explicitly as needed and avoid duplicating plugin IDs already in the default bundle. Use `.without_oauth2()` to omit the built-in OAuth2 engine.
- Put plugin IDs in `tool_providers`, internal tool IDs in `tools`, skill names in `skills`, and source plugin IDs in `context_sources`. `call_name` is the model invocation name and cannot substitute for an internal ID.
- The host binds session, working directory, data scope, and credentials from the authenticated identity. Model parameters cannot grant new permissions; file-directory restrictions and tool approvals are not an OS sandbox.
- `AwaitingInput` means normal waiting for Q&A or approval and does not pause the parent goal. Resume using the saved run/interaction without re-executing the original request; goals explicitly paused by the user are not reactivated by submitting an answer. Verify external state before retrying write operations with uncertain outcomes.
- For unattended runs, the host inserts `NonInteractive` into `RunRequest.extensions`. Child runs inherit it automatically: new approvals are immediately denied, tool input requests become tool errors, and missing `sudo` passwords terminate the corresponding command instead of prompting the user. This restriction does not expand permissions or answer existing interactions; the host should still hide question and interactive UI tools and supply autonomous decision instructions.
- After finishing, run the target project's existing build checks. Real model and external service calls require task authorization; passing compilation does not prove live provider compatibility. Follow the user's preference on writing tests.

## Environment Variables

The variables below are used by the starter program and the order template; the Tron scaffold generator does not require them. When merging into an existing app, you may use the host's config object instead.

- `ELITEFORGE_SKILL_AGENT_FRAMEWORK_MODEL` [required] Chat model ID actually served by the provider.
- `ELITEFORGE_SKILL_AGENT_FRAMEWORK_ENDPOINT` [required] Base protocol URL for the model service, including any required version prefix.
- `ELITEFORGE_SKILL_AGENT_FRAMEWORK_API_KEY` [required] Model service credential; read from a secret manager or environment, never hardcoded or logged.

## Output Path

Follow this precedence: user-specified project and files → the current project's existing Cargo manifest, config entrypoint, and Agent wiring module. Copy `assets/order-agent/` only when a new project is needed; treat the directory argument as the project root and do not overwrite existing files with the same name. For existing projects, merge samples into their module layout and do not modify Cargo dependency caches.

For new Tron capability packs, prefer the user-specified directory; otherwise create a dedicated subdirectory under the currently authorized workspace and pass the full new path to the generator's `--out` flag. Build archives are written to the generated project's `output/`. Never generate business projects or build artifacts inside the skill's `assets/` directory.
