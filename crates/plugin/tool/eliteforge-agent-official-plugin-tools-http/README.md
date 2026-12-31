# `eliteforge-agent-official-plugin-tools-http`

Built-in **declarative HTTP tools**: turn provider-authored REST endpoints in
`manifest.json` (`http_tools`) into ordinary in-process `ToolBinding`s. This
lets a pure `manifest.json + skills/` package (`platform: "any"`,
`runtime: "declarative"`) cover services without an official remote MCP server
— no native binary and no WASM compilation required.

## Wiring

Install `HttpDeclarationFactoryPlugin` in the host Framework:

```rust
use eliteforge_agent_official_plugin_tools_http::HttpDeclarationFactoryPlugin;

let builder = builder.plugin(HttpDeclarationFactoryPlugin::new());
```

The plugin id is `framework.http-declaration-factory` and it provides
`HttpDeclarationFactoryService`. `eliteforge-agent-capability-runtime`'s
`ManagedCapabilityPack` automatically adds one managed plugin per
`manifest.http_tools` entry; that managed plugin depends on the factory and
calls `HttpDeclarationPluginFactory::create`. **If the factory plugin is not
installed, installing such a pack fails with `HTTP declaration factory plugin is
missing`.**

The official `local-first` pack already includes the factory
(`framework.tool-pack.http-declarative`). Tron's Framework host registers it
alongside the other built-in plugins.

Optional host policy:

```rust
HttpDeclarationFactoryPlugin::new()
    // local protocol fixtures only; never relaxes allowedHosts
    .with_allow_loopback(true)
    // host-managed encrypted variables for credential.kind == "variable"
    .with_variable_provider(Arc::new(my_variable_provider));
```

`HttpVariableProvider` is defined in `eliteforge-agent-capability-runtime`:

```rust
#[async_trait]
pub trait HttpVariableProvider: Send + Sync {
    async fn resolve_variable(&self, variable: &str, run: &RunContext)
        -> Result<SecretValue, String>;
}
```

The resolver may also be injected via `RunContext.extensions` as
`Arc<dyn HttpVariableProvider>` (takes precedence over the factory default).
External-account credentials are resolved from the run extension
`Arc<dyn ExternalAccountBroker>` (`ExternalAccountBroker::acquire_credential`),
so no extra wiring is needed when external accounts are already provided.

## Manifest declaration

```json
"http_tools": [
  {
    "id": "youtube.search",
    "name": "Search YouTube videos",
    "description": "Search public YouTube videos by keyword.",
    "method": "GET",
    "urlTemplate": "https://www.googleapis.com/youtube/v3/search",
    "allowedHosts": ["www.googleapis.com"],
    "inputSchema": {
      "type": "object",
      "properties": {
        "query": { "type": "string", "maxLength": 200 },
        "part": { "type": "string" }
      },
      "required": ["query"],
      "additionalProperties": false
    },
    "queryMapping": {
      "part": { "input": "/part", "required": true },
      "q": { "input": "/query", "required": true }
    },
    "operationKind": "query",
    "responseLimitBytes": 1048576,
    "credential": {
      "kind": "variable",
      "variable": "YOUTUBE_API_KEY",
      "header": "X-API-Key",
      "prefix": ""
    }
  },
  {
    "id": "notes.create",
    "name": "Create note",
    "description": "Create a note from JSON fields.",
    "method": "POST",
    "urlTemplate": "https://api.example.com/v1/notes",
    "allowedHosts": ["api.example.com"],
    "inputSchema": {
      "type": "object",
      "properties": { "title": { "type": "string" }, "body": { "type": "string" } },
      "required": ["title"],
      "additionalProperties": false
    },
    "bodyMapping": {
      "title": { "input": "/title", "required": true },
      "body": { "input": "/body" },
      "kind": { "constant": "note" }
    },
    "operationKind": "command",
    "credential": {
      "kind": "external_account",
      "accountKind": "example.workspace",
      "scopes": ["notes.write"]
    }
  }
]
```

`http_tools` declares the tool `id`, display `name` / `description`,
`method` (`GET`/`POST`/`PUT`/`PATCH`/`DELETE`), `urlTemplate`,
`allowedHosts`, `inputSchema`, optional `queryMapping` / `bodyMapping`, static
`headers`, `responseLimitBytes` (default 1 MiB, max 16 MiB), `credential`,
`operationKind` (`query` default, or `command`), and optional `callName`.
Manifest validation (in `eliteforge-agent-capability-runtime::manifest`) rejects
non-https templates, unknown template hosts, wildcard allowed hosts, forbidden
static headers (`Authorization`, `Cookie`, `Host`, `Keep-Alive`, `TE`, `Trailer`,
`Proxy-Connection`, …), empty/mutually-exclusive mappings, and out-of-range
response limits. A `variable` credential additionally requires an explicit
`variable.use:<variable>` entry in `manifest.permissions`; manifest validation
and the managed HTTP plugin both reject a declaration whose variable key is not
allowlisted.

### Mapping semantics

* **`urlTemplate` path placeholders**: `{name}` is replaced with the input
  field `name` (or JSON Pointer `/name`), percent-encoded as a single path
  segment. `.` and `..` are rejected. Placeholders are always required.
* **`queryMapping`**: `key` is the query parameter name. `input` is a JSON
  Pointer (`/query`) or top-level field name (`query`); `constant` is a literal
  string. A scalar becomes one value; an array appends repeated values.
  `required: true` rejects a missing/null input.
* **`bodyMapping`**: builds a JSON object `{ key: value }`. `input` may resolve
  any JSON value (object/array/scalar) and is inserted verbatim; `constant` is
  parsed as JSON when valid, otherwise used as a string. Non-empty `bodyMapping`
  on `GET`/`DELETE` is rejected.
* **`inputSchema`** is compiled and enforced before mapping. Defaults to
  `{"type":"object"}` when null.
* **`callName`** defaults to the declaration `id` sanitized to model-safe
  characters; names longer than 64 chars (or with invalid characters that would
  collide) are hashed.

The tool output is `ToolOutput::text(<response body>)` with
`structured = { status, contentType, headers, body }` (`body` parsed JSON when
the response is JSON, otherwise a string). Only the safe response header
allowlist (`content-type`, `content-length`, `etag`, `last-modified`,
`retry-after`, `x-request-id`, `cache-control`, `content-language`) is included.

## Security invariants

* **No arbitrary-host tool.** The host comes from `urlTemplate` + `allowedHosts`
  only; model input can fill path segments, query values and body fields but can
  never select the scheme, host or port.
* **HTTPS only** (loopback HTTP only when the host explicitly enables the
  loopback policy; and the host must still be in `allowedHosts`).
* **No redirects.** `reqwest` redirect policy is disabled; any 3xx is an error,
  so an injected `Authorization` header cannot leak cross-host.
* **SSRF guard.** The host is resolved before the request; every resolved IP
  must be public. Loopback, private, link-local, CGNAT, documentation,
  benchmarking, multicast, reserved, unique-local and IPv4-mapped IPv6 ranges
  are blocked. Validated addresses are pinned for the request (`resolve_to_addrs`)
  to prevent DNS rebinding. Loopback requires an explicit host opt-in.
* **Credentials only on the last hop.** External-account bearer tokens are
  minted per request by the host broker; variable values come from the host
  variable provider. Neither ever enters model input, tool output, structured
  data or diagnostics. The binding must be covered by
  `manifest.external_accounts` (account kind + scopes) for external accounts, or
  by `variable.use:<key>` in `manifest.permissions` for variables, before the
  plugin is materialized. Host-injected credential headers may be end-to-end
  headers (`Authorization`, `Cookie`, …) but never hop-by-hop/framing headers
  (`Host`, `Content-Length`, `Connection`, `Keep-Alive`, `TE`, `Trailer`,
  `Transfer-Encoding`, `Upgrade`, `Proxy-*`); static `headers` keep the stricter
  list that also forbids `Authorization`/`Cookie`.
* **Bounded responses and redacted errors.** Bodies are read with a hard byte
  limit; non-2xx errors include a ≤2 KiB redacted snippet; bearer-style tokens
  and literal credential values are redacted from every error message.
* **No blind retries of commands.** Transport failures after dispatch on a
  `command` tool become `ToolError::Indeterminate`; query failures become
  `ToolError::Failed`. A definite non-2xx HTTP response is a `Failed` error
  (the server answered, so the effect is known not to have succeeded).

## Public API

* `HttpDeclarationFactoryPlugin` — `Plugin` (`id()` =
  `framework.http-declaration-factory`); builder helpers `new()`,
  `with_allow_loopback(bool)`, `with_variable_provider(Arc<dyn HttpVariableProvider>)`.
* `HttpToolsPlugin` — one materialized declarative tool
  (`Plugin + ToolProvider`); `from_declaration(declaration, HttpToolOptions)`,
  `declaration()`, `descriptor()`.
* `HttpToolOptions { pack_id, namespace, allow_loopback, variable_provider,
  permissions, external_accounts }`. `from_declaration` is a trusted host Rust
  API and does not read a manifest, so it enforces the same credential rules
  from the explicit authority you pass: a `variable` credential is rejected
  unless `permissions` contains `variable.use:<key>`, and an
  `external_account` credential needs a covering `external_accounts` entry.
  Missing authority fails materialization just like an invalid manifest.
* `http_tool_category() -> ToolCategory`
* Contract types `DeclarativeHttpToolDeclaration`, `DeclarativeHttpMethod`,
  `DeclarativeHttpOperationKind`, `DeclarativeHttpParameterMapping`,
  `DeclarativeHttpCredentialBinding`, `HttpDeclarationContext`,
  `HttpDeclarationPluginFactory`, `HttpDeclarationFactoryService` and
  `HTTP_DECLARATION_FACTORY_PLUGIN_ID` are defined in
  `eliteforge-agent-capability-runtime` (this crate consumes them directly).
  The shared guard lives at `eliteforge-agent-capability-runtime::http_guard`
  (`HttpGuardPolicy`, `HttpCredentialSpec`, `HttpVariableProvider`,
  `send_guarded_http`, `validate_guarded_url`, `is_forbidden_ip`,
  `redact_sensitive_text`, …). The WASM host HTTP import uses the same guard.
