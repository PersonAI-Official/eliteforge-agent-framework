# __PACK_ID__

This is a Tron capability pack project generated from `tron-harness-cap-template` (runtime: `__RUNTIME__`, initial version: `__PACK_VERSION__`, target Framework: `^1.2.0`). It can be maintained independently with no dependency on the template repository.

After generating the skeleton, fill in your business tools, UI surfaces, skill instructions, navigation, MCP / HTTP tool configs, and resources before validating and building. The example tool and overview surface are only a starting point and do not represent completed business requirements.

```text
manifest.json         Pack identity, description, category, version, and contribution declarations
skills/               Agent skills and reference materials
native/               native only (Tier 3): Rust native tools and Framework backend entrypoint
wasm-src/             wasm only (Tier 2b): wasm32-wasip2 component source (builds to wasm/*.wasm)
ui/client.js          Native surface entrypoint (ES module, exports apply(ctx))
ui/client.css         Surface styles (reuses host theme variables)
tron/surfaces.json    UI surface declarations (11 standard slots)
tron/navigation.json  Menu and domain codes
tron/agents.json      Optional: dedicated internal agents (generated with --with-agent)
tron/avatars.json     Optional: optional agent avatars (generated with --with-avatars)
avatars/              Optional: avatar image assets (generated with --with-avatars)
tron/themes.json      Optional: appearance themes (generated with --with-themes)
themes/               Optional: unpacked v3 theme skin.json and assets (generated with --with-themes)
mcp/                  MCP server config and integration guide
resources/            Resources distributed with the pack
scripts/              Validation, build, and packaging scripts
```

Requires Node.js 22+; `native` requires the Rust 2024 toolchain and platform build tools; `wasm` requires the `wasm32-wasip2` target (`rustup target add wasm32-wasip2`); `declarative` requires only Node.js 22+. Run from the project root:

```sh
make doctor
make install
make lint
make build
```

Without GNU Make, run `node scripts/project.mjs doctor`, `install`, `lint`, and `build` directly. `declarative` and `wasm` produce cross-platform `universal` ZIPs; `native` must be built natively on each target platform. Keep the `Cargo.lock` generated on first install and use locked dependencies thereafter.

Import the generated ZIP under `output/` in Tron (`Settings → Capability Packs`), enable it, and assign skill and tool permissions. Select this pack in the navigation domain to open the `overview` page surface; the example action button appears in the top bar.

UI surfaces are declared in `tron/surfaces.json` (version 1). Entrypoint `ui/client.js` exports `apply(ctx)` and registers components via `ctx.slots.register(surfaceId, Component)`. Components must use React from the host's `window.__TRON_UI_RUNTIME__` (do not bundle a second copy of React, use relative imports, or load remote scripts), call allowlisted routes via `ctx.api.request` / `ctx.api.stream`, and subscribe to SSE events such as `tool.completed` via `ctx.events.subscribe`. `surfaces.json.permissions` must also be listed in `manifest.permissions`; the host prompts for confirmation on first access to `host.*` routes. By default the generator provides two surfaces: `overview` (`page`) and `topbar-action` (`topbar.action`); you can add more across the 11 slots such as `sidebar.widget`, `right-panel.tab`, and `chat.tool-card`.

Optional extensions:
- **Dedicated internal agents**: Pass `--with-agent` during generation to create `tron/agents.json` (up to 8 agents, `isolatePackCapabilities: true` by default). Final codes are `pack-<sanitized-packId>-<code>`, read from `ctx.packAgents[].code`.
- **Optional agent avatars**: Pass `--with-avatars` during generation to create `tron/avatars.json` and `avatars/default.svg` (up to 64 avatars, persisted ID `pack:<packId>/<id>`, supporting `png`/`jpg`/`jpeg`/`gif`/`webp`/`svg`/`ico`, ≤ 2 MiB per file).
- **Optional appearance themes**: Pass `--with-themes` during generation to create `tron/themes.json` and unpacked v3 `themes/<slug>/skin.json` (up to 16 themes, persisted ID `pack:<packId>:<skinId>`, no nested ZIP; list `tron/themes.json`, each `skin.json`, and every local CSS/image/font asset in `manifest.resources`).
- **Declarative HTTP tools**: Declare them in top-level `http_tools` of `manifest.json` with no native or WASM binary required; explicitly set `operationKind` (`query` / `command`) on every declaration.
- **MCP servers**: Maintain them in `mcp/servers.json`, with support for `fallback_url`, `elicitation`, `skills`, and `auth` (`none` / `bearer_static` / `external_account` / `mcp_oauth`).

```mermaid
flowchart LR
    S[Edit source and declarations] --> C[Validate and optional build]
    C --> Z[ZIP with SHA-256 checksums]
    Z --> I[Tron import]
    I --> E[Enable and authorize]
    E --> A[Agent skills and tools / native UI surfaces / dedicated agents / avatars]
```

To bump the version, update both `manifest.json` and the corresponding `Cargo.toml` (`native/Cargo.toml` or `wasm-src/Cargo.toml`). `make build VERSION=x.y.z` only accepts a version matching the manifest and does not modify source files. Existing ZIPs with the same name are never overwritten; move the archive or run `make clean` before rebuilding. `make deploy` fails explicitly when no publish target is configured.

The generated ZIP is unsigned and intended for Tron's development pack import flow. Packaging collects only declared resources and build artifacts and never publishes automatically to the Capability Center.
