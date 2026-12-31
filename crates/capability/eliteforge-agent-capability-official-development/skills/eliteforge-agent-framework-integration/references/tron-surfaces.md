# Tron Native Slots and Capability Pack UI Declarations

This page applies only to the Tron host. Capability packs register native React components into Tron's 11 standard slots via `tron/surfaces.json` (version 1). When strong isolation or a non-React stack is needed, use a full-page `iframe` sandbox instead. The legacy `tron/pages.json` parser path has been removed and is no longer supported.

- Declaration file: `tron/surfaces.json` must be listed in `manifest.json.resources`.
- Native entrypoint: `ui/client.js` (a single ES module file with `export function apply(ctx)`), plus optional `ui/client.css`.
- Optional declarations: `tron/agents.json` (pack-owned internal Agents), `tron/avatars.json` (optional Agent avatars), `tron/themes.json` (appearance themes), and `tron/navigation.json` (menus/domains).
- Host implementation references (https://github.com/PersonAI-Official/Tron-Harness): `tron-backend/src/application/agent/framework_runtime/host_surfaces.rs`, `host_agents.rs`, `host_avatars.rs`, and `tron-frontend/src/domain/capability-ui/`.

## 1. `tron/surfaces.json`

```json
{
  "version": 1,
  "entry": "ui/client.js",
  "style": "ui/client.css",
  "permissions": ["tools.call", "agent.read", "host.tasks.read", "host.chat.run"],
  "surfaces": [
    {
      "id": "dashboard",
      "slot": "page",
      "mode": "native",
      "title": { "zh-CN": "番茄专注", "en-US": "Pomodoro Focus" },
      "icon": "timer",
      "keepAlive": true
    },
    {
      "id": "details",
      "slot": "page",
      "mode": "iframe",
      "entry": "ui/details.html",
      "title": { "zh-CN": "详情", "en-US": "Details" }
    },
    {
      "id": "topbar-pill",
      "slot": "topbar.action",
      "title": { "zh-CN": "番茄钟", "en-US": "Pomodoro" },
      "order": 10
    },
    {
      "id": "task-focus",
      "slot": "right-panel.tab",
      "title": { "zh-CN": "专注任务", "en-US": "Focus Tasks" },
      "scopes": ["global", "chat", "topic", "task"]
    },
    {
      "id": "tool-card",
      "slot": "chat.tool-card",
      "title": { "zh-CN": "番茄钟结果", "en-US": "Pomodoro Result" },
      "matchTools": ["pomodoro_start", "pomodoro_status"]
    },
    {
      "id": "note-action",
      "slot": "chat.message.action",
      "title": { "zh-CN": "记笔记", "en-US": "Save Note" },
      "messageRoles": ["user", "assistant"],
      "placement": "actions"
    }
  ]
}
```

### Top-Level Fields

| Field | Rules |
| --- | --- |
| `version` | Must be `1` |
| `surfaces` | Array of up to 32 entries; `id` is unique within the pack and matches `^[A-Za-z0-9_-]{1,64}$` |
| `entry` | Required for native mode; single JS file under `ui/`, ending in `.js`, ≤ 4 MiB, listed in `manifest.resources` |
| `style` | Optional; CSS file under `ui/`, ending in `.css`, ≤ 1 MiB, listed in `manifest.resources` |
| `permissions` | Optional (equivalent to an empty array); each entry must be supported and unique, and must be a subset of `manifest.permissions` (see Section 6) |

### Surface Fields

| Field | Rules |
| --- | --- |
| `id` | Required; `^[A-Za-z0-9_-]{1,64}$`, unique within the pack; the `id` of a `page` slot is also the target for `PackPage.pageCode` |
| `slot` | Required; must be one of the 11 slot IDs in the table below |
| `mode` | `"native"` (default) or `"iframe"`; `iframe` is allowed only on the `page` slot, and that surface must declare its own `entry` (e.g., `ui/details.html`) |
| `title` | Required; both `zh-CN` and `en-US` must be non-empty strings |
| `icon` | Optional icon name (reusing host `DynamicIcon` names) |
| `order` | Optional integer, default `100`; sorted ascending |
| `keepAlive` | Optional boolean; preserves state when switching tabs on the `page` slot |
| `scopes` | Optional; allows only `global` / `chat` / `topic` / `task`, used to filter `right-panel.tab` |
| `matchTools` | Allowed only on `chat.tool-card`; non-empty array where each item must be a tool identity belonging to this pack: `descriptor.id` / `descriptor.call_name` for manifest `tools`; `id` or sanitized `callName` (defaulting to `id`) for `http_tools` (**excluding** `http_tools[].name`); `${packId}__<tool>` or `wasm/${packId}/<tool>` for WASM; `mcp_<sanitizedServerCode>_<suffix>` for MCP (optionally prefixed with `tron.`). Use the `callName` returned by `GET /api/v1/capabilities/packs/{id}/tools` for MCP/WASM tools rather than constructing it by hand |
| `messageRoles` | Allowed only on `chat.message.action`; values are `user` / `assistant` |
| `placement` | Used only on `chat.message.action`; `"actions"` (default) or `"addon"` |

Resources and security boundaries: all UI assets (including iframe `entry` and media) must reside under `ui/` inside the pack, be listed individually in `manifest.resources`, and not escape the directory or contain symlinks. Total UI static assets must not exceed 16 MiB. The host reads assets strictly from the manifest resource list, so `tron/surfaces.json` itself must also be listed in `manifest.resources`.

### The 11 Slots

| Slot ID | Composition | Host Mount Point and Notes |
| --- | --- | --- |
| `page` | keyed | Route `/capability-pages/:packId/:surfaceId`; native component or full-page iframe |
| `sidebar.widget` | keyed | Sidebar widget; collapsed state or Flyout is wrapped by the host, so no self-reported sizing is needed |
| `topbar.action` | list | Topbar action button / live status pill |
| `right-panel.tab` | keyed | Right-panel tab, filtered by `scopes` and injected with the current route context |
| `bottom-panel.tab` | keyed | Bottom-panel tab, alongside the terminal |
| `shell.overlay` | list | Floating overlay persisting across pages (use `ctx.ui.FloatingPanelFrame` or custom rendering) |
| `workspace.home` | list | Home-screen card/widget shown when no tab is open |
| `settings.page` | keyed | Settings route `/settings/capability-pages/:packId/:surfaceId`, under the Extensions settings group |
| `chat.composer.action` | list | Chat composer toolbar; use `ctx.chat.insertDraft` / `attachContext` to inject context |
| `chat.tool-card` | chain | Matches this pack's tools via `matchTools` to render rich result cards; the host automatically attaches a "View Raw JSON" fallback |
| `chat.message.action` | list | Message-level action button or inline addon, filtered by `messageRoles` / `placement` |

A native `page` slot component can also be mounted in a `tron/navigation.json` `PackPage` menu by setting `pageCode` to that `page` surface's `id`.

## 2. Native Entrypoint `ui/client.js`

A native pack ships a single ES module file dynamically loaded via `import()`. **Do not import React, do not bundle a second copy of React, and do not use relative imports or CDNs.** The host provides the single runtime via a read-only frozen global object:

```js
window.__TRON_UI_RUNTIME__ = {
  React, ReactDOM,
  jsxRuntime: { jsx, jsxs, Fragment },
  DynamicIcon,
  FloatingPanelFrame,
  version: 1,
}
```

`FloatingPanelFrame` is a host-provided draggable/resizable floating window container, accessible via both `window.__TRON_UI_RUNTIME__.FloatingPanelFrame` and `ctx.ui.FloatingPanelFrame`.

The entrypoint exports `apply(ctx)` and registers components for the surfaces declared in `tron/surfaces.json` with `ctx.slots.register(surfaceId, Component)` (it returns a disposer; the loader also automatically reclaims registrations when the pack is disabled or uninstalled):

```js
export function apply(ctx) {
  ctx.slots.register("dashboard", Dashboard);
  ctx.onDispose(() => { /* Clean up timers, global listeners, etc.; slot registrations are reclaimed automatically by the host */ });
}
```

See the generated `ui/client.js` for a minimal complete example. Components receive the following props:

```ts
{
  ctx: CapabilityUiContext;
  surface: CapabilitySurfaceDescriptor; // { id, slot, mode, title, icon?, order?, ... }
  locale: string;                        // Current locale
  appearance: "light" | "dark";
  workspaceCode: string | null;
  active?: boolean;                      // Whether a page slot is active; false for keepAlive background pages, which must stop writing pageContext
  scope?: string;                        // Current scope for right-panel.tab
  route?: { pathname: string; search: string; sessionCode?: string; taskCode?: string; topicCode?: string };
  message?: ChatMessage;                 // chat.message.action
  toolResult?: { toolName: string; toolId?: string; callName?: string; args: unknown; result: string; message?: ChatMessage; toolCallId?: string; isError?: boolean; status?: string };
}
```

`ctx` is a frozen per-pack host surface:

- `ctx.packId`; `ctx.locale`, `ctx.appearance`, and `ctx.workspaceCode` are live getters.
- `ctx.packAgents`: this pack's dedicated Agents synced from `tron/agents.json` (including their final `code`).
- `ctx.slots.register(surfaceId, component)`: registers a slot component and returns a disposer.
- `ctx.events.subscribe(listener)`: subscribes to this pack's SSE stream (`tool.completed`, custom sidecar topics, `pack.invalidated`); returns an unsubscribe function. Each pack maintains a single SSE connection, and the host handles reconnection.
- `ctx.api.request(path, init)` / `ctx.api.stream(path, init)`: the **only** business API access channel; allows only same-origin `/api/v1/...` allowlisted routes and automatically injects credentials, locale, and workspace. `request` unwraps `ApiResponse.data`; `stream` returns the raw `Response` (AG-UI/SSE).
- `ctx.chat.openSession(code)`, `openAssistant({ prefill?, autoSend? })`, `insertDraft(text, mode?)`, `attachContext(context)`.
- `ctx.context.setPageContext(context | null)`: merges current UI context (`packId`, `surfaceId`, `summary`, `data`) into the conversation's `AgentPageContext`; clear on unmount or switch.
- `ctx.ui.toast(message, options?)`, `ctx.ui.confirm(message, options?)`, `ctx.ui.navigate(path)`, `ctx.ui.FloatingPanelFrame` (host floating window component).
- `ctx.onDispose(fn)`: registers a teardown callback invoked in LIFO order on disable, uninstall, upgrade, or StrictMode remount. Clean up timers, subscriptions, and global listeners here.

Each slot component is wrapped individually in a `CapabilityErrorBoundary` so a single component error degrades only itself without crashing the main UI. Native components execute inside the host React tree; security relies on explicit installation, backend credential isolation, and `host.*` route authorization.

### Invoking Pack Tools and Live Refresh

```js
const base = `/api/v1/capabilities/packs/${encodeURIComponent(ctx.packId)}`;
const { tools } = await ctx.api.request(`${base}/tools`);       // tools: [{ id, callName, ... }]
const tool = tools.find(item => item.callName === "pomodoro_start") ?? tools[0];
await ctx.api.request(`${base}/tools/${encodeURIComponent(tool.callName)}/invoke`, {
  method: "POST",
  body: { arguments: { message: "hello" } },
});
```

The `tools` endpoint requires declaring `tools.call`. After an Agent or UI successfully invokes a tool belonging to this pack, the host SSE stream pushes `tool.completed`; refresh local state inside `ctx.events.subscribe`. Custom topics from a Tier 3 sidecar's `PageSession::publish` travel over the same SSE stream.

> For Tier 3 `/backend-call`, the host synthesizes a `PageDescriptor` from `tron/surfaces.json` (preferring a `page`-slot surface, then any native surface, then the first surface; `manifest.pages` is no longer mandatory). The host creates the `page.call` / `PageMessage` session via `PageSession::new_for_pack`, so packs that declare only surfaces can still reach `page.call`. Note that the Framework's Tier 3 backend SDK `BackendServer` handles only page IDs declared in `manifest.pages`; if the sidecar actually handles `page.call`, declare the same ID in `manifest.pages` (`manifest.pages` is the Framework page contribution field, unrelated to the removed `tron/pages.json`; `tron/surfaces.json` is purely the UI declaration), otherwise the SDK may return `unknown page`.

## 3. Optional Full-Page `iframe` Mode

A `mode: "iframe"` `page` surface points its own `entry` to an HTML file (e.g., `ui/details.html`). The host injects the entry and declared assets under its directory as a base64 bundle via `srcDoc`:

- `sandbox="allow-scripts allow-forms"`, `referrerPolicy="no-referrer"`.
- CSP: `default-src 'none'; script-src nonce; style-src 'unsafe-inline'; img-src blob:; font-src blob:; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'`.
- Allows plain `<form>` elements (without `action`/`method`, handled via JS `onSubmit`); still rejects `action`, `method`, `formaction`, and server submissions, and outbound requests are blocked by CSP.
- Scripts interact with the host via `window.tronPage`: `context` / `onContext`, `request` / `stream`, `setPageContext`, `openSession` / `openAssistant`. Semantics match `ctx.api`, subject to route allowlists and permissions.
- Do not generate remote scripts, CDNs, ES modules, dynamic imports, nested iframes, or outbound form submissions.

## 4. Optional `tron/agents.json`

A pack can provide up to 8 dedicated internal Agents. Once declared, Tron creates or updates platform internal Agents (`CapabilityResource{kind:"agent"}`) in `reconcile_capability_resources`—activating them on enable, disabling them on disable, and deleting them while releasing ownership on uninstall. `isolatePackCapabilities` defaults to `true`, so the pack's tools and skills are not automatically added to other general-purpose Agents' `AllTools` / global skill pool (explicit per-category or per-tool grants still work).

```json
{
  "version": 1,
  "isolatePackCapabilities": true,
  "agents": [
    {
      "code": "pomodoro-coach",
      "name": { "zh-CN": "番茄钟助手", "en-US": "Pomodoro Coach" },
      "description": { "zh-CN": "管理专注计时、休息节奏与复盘", "en-US": "Manages focus timers, breaks, and reviews" },
      "rolePrompt": "You are a focused Pomodoro assistant. Always use your bound pomodoro tools to inspect or update timer state.",
      "groupName": "Productivity",
      "bindPackTools": true,
      "bindPackMcp": true,
      "bindPackSkills": true
    }
  ]
}
```

- `code`: required, `^[a-z0-9_-]{1,32}$`, unique within the pack. Tron generates the final global code `pack-<sanitized-packId>-<code>`: characters such as `.` in `<packId>` / `<code>` are replaced with `-`, and totals exceeding 64 characters are truncated with a hash suffix; collisions reject installation. Do not construct the final code by hand—directory/details endpoints and `ctx.packAgents[].code` expose the actual value, so read from `ctx.packAgents`.
- `name` requires non-empty `zh-CN` and `en-US`; `rolePrompt` is required; `bindPackTools` / `bindPackMcp` / `bindPackSkills` bind only this pack's corresponding resources by default.
- `isolatePackCapabilities` defaults to `true` when `tron/agents.json` is provided.
- `tron/agents.json` must be listed in `manifest.resources`.

## 5. Optional `tron/avatars.json`

A pack can contribute up to 64 optional Agent avatars selectable in Agent configuration. Once declared, Tron registers them in the avatar catalog during `reconcile` and removes them automatically on disable/uninstall. At runtime, SHA-256 checksums are verified against the installed `checksums.json`.

```json
{
  "version": 1,
  "avatars": [
    {
      "id": "default",
      "label": { "zh-CN": "默认头像", "en-US": "Default Avatar" },
      "file": "avatars/default.svg",
      "pixelated": false
    }
  ]
}
```

- `version`: must be `1`.
- `id`: required, `^[a-z0-9][a-z0-9_-]{0,31}$`, unique within the pack; persisted avatar ID is `pack:<packId>/<id>`.
- `label`: required, containing non-empty `zh-CN` and `en-US` (each ≤ 60 characters, no control characters); other locale keys must be ≤ 32 characters with no control characters.
- `file`: required, safe relative path supporting `png` / `jpg` / `jpeg` / `gif` / `webp` / `svg` / `ico`, ≤ 2 MiB per file.
- `pixelated`: optional boolean; set `true` for pixel-art avatars.
- `tron/avatars.json` (≤ 256 KiB) and every `avatars[].file` must be listed in `manifest.resources`.

## 6. Optional `tron/themes.json`

A pack can contribute up to 16 v3 appearance themes to **Settings → Appearance**. Once declared, Tron validates `skin.json` and CSS during import, indexes active packs during `reconcile`, and serves assets read-only from the installed pack directory (never copying into `config_dir/skins`). Every resource read re-verifies pack activity and SHA-256 checksums against `checksums.json`. Disabling or uninstalling the pack removes its themes from the Appearance list and falls back cleanly to `default`.

```json
{
  "version": 1,
  "themes": [
    {
      "file": "themes/old-school-v3/skin.json"
    }
  ]
}
```

- `version`: must be `1`.
- `themes[].file`: required, safe relative path ending in `.json`, pointing to an unpacked v3 `skin.json` (≤ 256 KiB). Do **not** embed a nested theme `.zip` inside the capability pack; if you want a standalone theme ZIP for manual import, attach it separately as a release asset.
- Persisted theme ID: `pack:<packId>:<skinId>` (no `/`, avoiding `%2F` path-segment issues). Pack themes are read-only in **Settings → Appearance** (no delete button) and managed from the Capability Center.
- Resource paths in `skin.json` (`resources.css`, `resources.background`, `resources.font`) and local `url(...)` references in CSS resolve relative to the directory containing that `skin.json`.
- `tron/themes.json` (≤ 256 KiB), every `themes[].file`, and every local referenced resource (`css` ≤ 1 MiB, `background`/`font`/CSS assets ≤ 20 MiB) must be listed in `manifest.resources`.

## 7. Permissions

`tron/surfaces.json.permissions` may declare the UI permissions below, and each must also be listed in `manifest.permissions`:

| Permission | Meaning |
| --- | --- |
| `tools.call` | List and invoke this pack's tools (`/packs/{id}/tools*`) |
| `backend.call` | Call this pack's Tier 3 sidecar (`/packs/{id}/backend-call`) |
| `agent.read` | Read-only access: `GET`/`HEAD` on `/api/v1/agents*` (excluding `/agents/runs` and `/agents/agui`), `/api/v1/skills*` (plus read-only query `POST /api/v1/skills/search`), `/api/v1/models*`, `/api/v1/model-providers*`, `/api/v1/prompts*`, and `/api/v1/mcp*` |
| `host.<area>.read` / `host.<area>.write` / `host.chat.run`, etc. | Sensitive host REST routes; the frontend prompts with a native authorization dialog on first call and persists grants on the server |

Syntax for `manifest.permissions` / `surfaces.json.permissions` is validated uniformly by crate-root `validate_permission_entry`: entries must be ≤ 128 bytes with no whitespace, control characters, or `*` wildcards. `host.*` must match `host.<segment>(.<segment>)*` with non-empty segments containing only lowercase ASCII letters, digits, `_`, and `-`; empty segments, uppercase letters, and whitespace are rejected. Other known namespaces (`http`, `variable`, `external_account`, `storage`, `log`, `tools`, `backend`, `agent`, `thread`, `context`, `estimator`, `model`, `conversation`, `extension`, `interaction`, `state`, and single-segment `output`) must likewise use the exact lowercase permission names from the data-driven rules—for example `storage.read`, `tools.call`, `tools.list`, `tools.invoke`, `agent.spawn_child`—without wildcards or typos; unknown namespaces remain accepted for compatibility. The frontend helper `capabilityRoutePermission(method, path)` maps routes to required permissions and rejects unmatched routes. When a sensitive `host.*` permission is ungranted, the host opens a confirmation dialog; approving calls `PUT /api/v1/capabilities/packs/{id}/permissions`, while denying throws a permission error without sending the request. Never store or read tokens in UI code—credentials stay strictly on the host side.

## 8. Navigation

For `PackPage` menus in `tron/navigation.json`, set `pageCode` to the `id` of a `page`-slot surface in this pack (for example `dashboard`); do not reference the removed `tron/pages.json`. The unified `PackPage` route is `/capability-pages/{packId}/{surfaceId}`.

For the `sidebar.widget` slot, add a menu with `menuType: "Widget"` in `tron/navigation.json`: `pageCode` must be verbatim `pack:<packId>/<surfaceId>`, where `<surfaceId>` is the `id` of a `sidebar.widget` surface in this pack, and `url` is omitted or `null`. Do not point to built-in widgets (`chat.projects` / `chat.directories` / `chat.recents`) or other packs. Tron normalizes the prefix to this pack when reading. Capability pack navigation also rejects `Internal` (built-in page) menus. See [Tron Navigation Contract](tron-navigation.md) for encoding, layout, and examples.

## 9. Generation and Validation

```sh
node "<pack-skill-dir>/assets/tron-harness-cap-template/scripts/tron-cap.mjs" create \
  --id com.example.assistant --name "Example Assistant" --runtime native --out ./example-assistant --with-agent --with-avatars --with-themes
```

The generator lives in `assets/tron-harness-cap-template/` inside the sibling `eliteforge-agent-capability-pack-development` skill and supports `--runtime native|wasm|declarative`, `--category`, `--with-agent` (`tron/agents.json`), `--with-avatars` (`tron/avatars.json`), and `--with-themes` (`tron/themes.json`). It outputs `tron/surfaces.json`, native `ui/client.js` + `ui/client.css`, and `PackPage` navigation. The generated project's `make lint` runs static validation (manifest/resources/skills/MCP/surfaces/agents/avatars/themes/navigation references), and `make build` compiles (if needed) and builds the final ZIP. Full host validation (`matchTools` ownership, permissions, resource details) still runs during Tron installation/activation; passing static checks does not guarantee live verification.
