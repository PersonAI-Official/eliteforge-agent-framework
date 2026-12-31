# Capability Pack Contract

`manifest.json` sits at the root of the ZIP archive with `manifest_version: 1`. Versions follow SemVer; the template defaults to `framework: "^1.2.0"` (compatibility checks also accept `^1.1.0`), and Rust dependencies are pinned to `tag = "1.2.0"` of `https://github.com/PersonAI-Official/eliteforge-agent-framework.git`. Re-validate generated packs on every Framework upgrade.

```mermaid
flowchart LR
    T[Full template and pack ID] --> S[Standalone project source]
    S --> C[Static checks and optional Rust/WASM build]
    C --> Z[manifest + contents + checksums.json]
    Z --> I[Tron import or Capability Center distribution]
    I --> E[Enable and grant Agent resources]
```

## Files and Distribution

- Pack IDs use lowercase letters, digits, dots, and hyphens. The ID defines pack identity and remains unchanged across upgrades.
- `resources` lists individual files, not directories. `skills` lists skill root directories.
- The packer collects only declared resources, skill directories, and build artifacts. It never packages project source code, credentials, caches, or the entire working directory. Declared paths must not escape the project root or traverse symlinks.
- `checksums.json` records the SHA-256 digest of every file except itself. Outputs are unsigned development archives; they pass Tron's current import checks but do not carry a publisher signature.
- Native ZIPs apply only to the current OS and architecture named in the filename and manifest. `declarative` and `wasm` produce cross-platform `universal` ZIPs.

## Runtime Tiers and Manifest Fields

| Tier | `--runtime` | `platform` | `runtime` | `backend` |
| --- | --- | --- | --- | --- |
| Tier 2a Declarative | `declarative` | `"any"` | `"declarative"` | Omitted (supports `mcp` / `http_tools` / `oauth2_providers` / `external_accounts` / `skills` / `surfaces`) |
| Tier 2b WASM Sandbox | `wasm` | `"any"` | `"wasm"` | `{"kind":"wasm","module":"wasm/<slug>.wasm","wit_version":"1.0.0","limits":{"memory_mib":64,"fuel":10000000,"timeout_ms":30000}}` |
| Tier 3 Native | `native` | `<os>-<arch>` (written at build time) | `"native"` (written at build time) | `{"kind":"native","executables":{...},"args":[]}` |

Optional top-level metadata:
- `description`: `{ "zh-CN": "...", "en": "..." }`, shown on Capability Center cards.
- `category`: Category code (e.g., `automation`, `development`, `knowledge`, `productivity`, `tools`).
- `config_schema`: JSON Schema object declared only when the pack actually supports configuration items; omit otherwise (Tron treats any non-null `config_schema` as configurable).
- `http_tools`, `oauth2_providers`, `external_accounts`: Declarative HTTP tools and external account / OAuth2 providers.

Validation rules:
- `platform` and `runtime` must either both be present or both be omitted.
- `declarative` must not declare `backend` or `implementations`.
- `wasm` requires `backend.kind: "wasm"`, `module` as a safe relative path ending in `.wasm` and listed in `resources`, `memory_mib` in 1–256, and `fuel`/`timeout_ms` > 0. The template generates `wasm32-wasip2` source in `wasm-src/` and automatically compiles and copies it to `backend.module` during `make build`.
- `native` writes `platform: "<os>-<arch>"` and `runtime: "native"` at build time. Keys in `backend.executables` use `<arch>-<os>` (e.g., `aarch64-macos`); do not confuse them with `platform`.

## UI Surfaces, Dedicated Agents, Avatars, and Themes

- `tron/surfaces.json` (version 1): Declares the 11 standard slots (`page`, `sidebar.widget`, `topbar.action`, `right-panel.tab`, `bottom-panel.tab`, `shell.overlay`, `workspace.home`, `settings.page`, `chat.composer.action`, `chat.tool-card`, `chat.message.action`). Entrypoint `ui/client.js` is a single ES module exporting `apply(ctx)` and registering components via `ctx.slots.register(surfaceId, Component)`. React must be reused from `window.__TRON_UI_RUNTIME__.React`. `surfaces.permissions` must be a subset of `manifest.permissions`. Optional full-page `mode: "iframe"` is only valid for the `page` slot. Legacy `tron/pages.json` has been removed.
- `tron/agents.json` (`--with-agent`, version 1): Up to 8 dedicated internal agents with `code` matching `^[a-z0-9_-]{1,32}$` and `isolatePackCapabilities: true` by default. Tron generates the final code `pack-<sanitized-packId>-<code>`, read at runtime from `ctx.packAgents[].code`. Must be listed in `manifest.resources`.
- `tron/avatars.json` (`--with-avatars`, version 1): Up to 64 optional agent avatars with `id` matching `^[a-z0-9][a-z0-9_-]{0,31}$` and persisted ID `pack:<packId>/<id>`. `label` requires non-empty `zh-CN` and `en-US` values (each ≤ 60 characters). `file` supports `png`/`jpg`/`jpeg`/`gif`/`webp`/`svg`/`ico` (≤ 2 MiB), and both `tron/avatars.json` and every image file must be listed in `manifest.resources`.
- `tron/themes.json` (`--with-themes`, version 1): Up to 16 v3 appearance themes declared via `{ "version": 1, "themes": [{ "file": "themes/<id>/skin.json" }] }`. Do **not** embed a nested theme `.zip` inside the capability pack; list `tron/themes.json`, each `skin.json` (≤ 256 KiB), and every local resource (`css` ≤ 1 MiB, `background`/`font` and local CSS `url(...)` assets ≤ 20 MiB) directly in `manifest.resources`. Tron exposes active pack themes read-only in **Settings → Appearance** under the namespaced ID `pack:<packId>:<skinId>` and removes them automatically on disable/uninstall (falling back to `default`).

## Navigation Codes and Upgrades

- `domains[].code` and `menus[].code` in `tron/navigation.json` must literally match `^[A-Z0-9_]{1,64}$`.
- `domains[].mainAgentPrompt` (optional): `{ "mode": "Append" | "Override", "content": "..." }`, where `content` is non-empty and ≤ 65,536 bytes.
- `PackPage.pageCode` references an `id` in this pack's `tron/surfaces.json` with `slot: "page"`. `Widget.pageCode` must be written verbatim as `pack:<packId>/<surfaceId>`. Pack navigation does not accept `Internal`.
- On upgrade, keep the pack ID unchanged, bump `manifest.version` (and the corresponding `Cargo.toml` version), and rebuild the archive.

## Validation Boundary

`make lint` runs template static checks (manifest, resources, skills, MCP, surfaces, agents, avatars, themes, navigation, and the corresponding Rust/WASM `cargo check`). `make build` compiles (if needed) and emits a ZIP with `checksums.json`. To verify real Framework installer compatibility, run from the skill's `assets/tron-harness-cap-template` directory:

```sh
cargo run --locked --bin validate-pack -- /absolute/path/package.zip
```
