# Tron Capability Pack Navigation Contract

Applies only to `tron/navigation.json` for the Tron host. Rules derive from Tron's `src/domain/navigation/model.rs`, `src/application/navigation/packs.rs`, `src/application/navigation/tree.rs`, `src/application/agent/framework_runtime/host_navigation.rs`, and `host_surfaces.rs` (all relative to `tron-backend/`). For other Tron versions, verify against that version's implementation.

## Codes and References

| Field | Requirement |
| --- | --- |
| `domains[].code` | Matches `^[A-Z0-9_]{1,64}$` verbatim; unique within domains |
| `domains[].mainAgentPrompt` | Optional object `{ "mode": "Append" \| "Override", "content": "..." }`; `mode` defaults to `"Append"` when omitted, and `content` must be non-empty and ≤ 65,536 bytes. Applies only to `main-agent`, not PersonAI (`main-assistant`) or other Agents; user edits in the admin UI are preserved across pack upgrades |
| `menus[].code` | Matches `^[A-Z0-9_]{1,64}$` verbatim; unique within menus |
| `menus[].menuType` | Allows only `Group` / `PackPage` / `ExternalLink` / `Widget`; packs cannot use `Internal` (built-in page), and `BuiltInPage` is not a valid type |
| `layouts` object keys | Exactly match one of this pack's `domains[].code` |
| `layouts.*[].menuCode` | Exactly match one of this pack's `menus[].code`, appearing at most once per layout |
| `layouts.*[].parentMenuCode` | `null` or omitted for root nodes; otherwise exactly references a `Group` menu in the same layout with no self-references or cycles |
| `menus[].pageCode` (`PackPage`) | Exactly matches the `id` of a `slot: "page"` surface in this pack's `tron/surfaces.json`; `url` must be empty. Tron adds the pack ID prefix when reading |
| `menus[].pageCode` (`Widget`) | Must be verbatim `pack:<packId>/<surfaceId>`, where `<packId>` equals this pack's ID and `<surfaceId>` is a `slot: "sidebar.widget"` surface ID in this pack; `url` must be empty |
| `menus[].url` (`ExternalLink`) | Must be an `http://` or `https://` URL with empty `pageCode`; `Group` / `PackPage` / `Widget` must omit `url` or set it to `null` |

Domain codes and menu codes are checked separately for global uniqueness. Upgrading the same pack may reuse its own existing codes, but cannot claim built-in, user-created, or other packs' codes. Choosing a stable pack-specific prefix is a generation convention—the backend does not require a fixed prefix. On collision, pick new codes and update all references. When fixing malformed codes in an already published pack, check existing layouts and upgrade behavior instead of treating a rename as a harmless formatting change.

Valid menu code example: `EXAMPLE_PAGE_DEMO_OVERVIEW`. Invalid examples: `example.page-demo.overview`, `example_overview`, `EXAMPLE-OVERVIEW`, ` EXAMPLE_OVERVIEW `, empty strings, and codes longer than 64 characters. The regex does not require the first character to be a letter; do not claim the backend enforces that restriction.

The underlying generic code helper trims whitespace and uppercases ASCII, but capability pack validation additionally requires the normalized result to equal the raw input verbatim—so declarations with whitespace or lowercase letters are rejected rather than auto-corrected.

```text
Pack ID: example.page-demo
  ├─ Domain code: EXAMPLE_PAGE_DEMO
  ├─ Menu code: EXAMPLE_PAGE_DEMO_OVERVIEW
  └─ Page surface ID: overview ← referenced verbatim by PackPage.pageCode
```

Page surface IDs use a different rule: `^[A-Za-z0-9_-]{1,64}$`, unique within the pack. Capability pack navigation rejects `Internal` (built-in page) menus and built-in widget references; do not apply the menu-code regex to target fields such as `pageCode`. `PackPage` targets must be `slot: "page"` surfaces in `tron/surfaces.json` (both `native` and `iframe` are allowed); legacy `tron/pages.json` is no longer read.

## Complete Navigation Example

Below is a complete `tron/navigation.json`, assuming `tron/surfaces.json` declares a `slot: "page"` surface with `id: "overview"`:

```json
{
  "version": 1,
  "domains": [
    {
      "code": "EXAMPLE_PAGE_DEMO",
      "name": {"zh-CN": "页面示例", "en-US": "Page demo"}
    }
  ],
  "menus": [
    {
      "code": "EXAMPLE_PAGE_DEMO_GROUP",
      "name": {"zh-CN": "示例入口", "en-US": "Demo pages"},
      "menuType": "Group",
      "pageCode": null,
      "url": null
    },
    {
      "code": "EXAMPLE_PAGE_DEMO_OVERVIEW",
      "name": {"zh-CN": "概览", "en-US": "Overview"},
      "menuType": "PackPage",
      "pageCode": "overview",
      "url": null
    }
  ],
  "layouts": {
    "EXAMPLE_PAGE_DEMO": [
      {"menuCode": "EXAMPLE_PAGE_DEMO_GROUP", "parentMenuCode": null, "position": 0, "childDisplay": "Inline"},
      {"menuCode": "EXAMPLE_PAGE_DEMO_OVERVIEW", "parentMenuCode": "EXAMPLE_PAGE_DEMO_GROUP", "position": 0, "childDisplay": "Inline"}
    ]
  }
}
```

Declaration files use camelCase fields; unknown fields are rejected. `version` must be `1`, and `name` on both domains and menus must have non-empty `zh-CN` and `en-US`. `position` is a non-negative integer that cannot repeat under the same parent; nesting depth cannot exceed the target host's configured limit. `Group` omits page and URL; `PackPage` requires a valid `pageCode` and an empty URL.

## Widget Menus (`sidebar.widget`)

`sidebar.widget` is a sidebar widget slot and cannot be opened by a `PackPage` menu. Add a `menuType: "Widget"` menu in `tron/navigation.json` and declare the matching `slot: "sidebar.widget"` surface in `tron/surfaces.json`. For example, surface declaration:

```json
{
  "id": "focus-widget",
  "slot": "sidebar.widget",
  "title": { "zh-CN": "今日专注", "en-US": "Today Focus" }
}
```

Corresponding menu:

```json
{
  "code": "EXAMPLE_PAGE_DEMO_WIDGET",
  "name": { "zh-CN": "今日专注", "en-US": "Today Focus" },
  "menuType": "Widget",
  "pageCode": "pack:example.page-demo/focus-widget",
  "url": null
}
```

Rules:

- `pageCode` must be `pack:<manifest.id>/<surfaceId>`, where `<surfaceId>` exists in this pack's `tron/surfaces.json` with `slot: "sidebar.widget"`. Missing prefixes, wrong pack IDs, unknown surfaces, and extra `/` characters are rejected.
- `url` must be omitted or `null`.
- Cannot reference built-in widgets (`chat.projects`, `chat.directories`, `chat.recents`, etc.) or widgets from other packs.
- Capability pack menus cannot use `menuType: "Internal"` (built-in page); `BuiltInPage` is not a valid type. `Group` must omit `pageCode`/`url`; `ExternalLink` requires an http(s) `url` and empty `pageCode`; `PackPage` requires `pageCode` and empty `url`.

## Pre-Packaging and Release Checklist

1. Add `tron/navigation.json` to the manifest's `resources`; when using slot pages, also declare `tron/surfaces.json`, `ui/client.js` (native), or iframe entrypoints and assets under `ui/`. Navigation files omitted from `resources` are ignored by Tron.
2. Inspect the declarations inside the final ZIP, not just the working directory: every code matches the regex verbatim, domains and menus have no duplicates, layout and parent-child references are intact, `page` surface IDs exist, and all resources are present.
3. Confirm via the target Tron host's navigation validator that codes do not conflict with existing resources. Framework signature, archive, and manifest checks do not replace the host's `NavigationContribution::validate` and `NavigationService::validate_pack` checks; do not invent non-existent CLI validation commands.
4. When shipping a fix as a new version of the same pack, keep the manifest pack ID unchanged, bump the semantic version, repackage, and update hashes/signatures. Renaming the ZIP file alone does not update the manifest; never overwrite a published version to mask a fix.
5. Perform a real import or upgrade when authorized by the user, confirm the menu appears and opens the target page after enabling, and report verification results accurately. If only static checks ran, say so explicitly; this skill does not automatically authorize uploading or publishing.
