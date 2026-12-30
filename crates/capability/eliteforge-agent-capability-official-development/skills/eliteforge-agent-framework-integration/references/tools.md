# Official Tools and Skills

This chapter reuses the official pack dependency from the starter program. `official` is a `LocalFirstCapabilityPack` under construction, eventually passed to `builder.capability_pack(official)`. `selection` is passed to `framework.agent(selection)`.

## 1. Reading Workspace Files

```rust
use eliteforge_agent_capability_official_local_first::tools::FileSystemToolsConfig;
use eliteforge_agent_framework::AgentSelection;

let official = official.read_only_filesystem(
    FileSystemToolsConfig::new("./workspace").with_max_read_bytes(64 * 1024),
);
let selection = AgentSelection {
    tool_providers: Some(vec!["framework.filesystem.readonly.tools".into()]),
    ..Default::default()
};
```

Create or resolve `workspace` in the host first. File tool arguments use paths relative to the root; standard static configs reject `..`, absolute paths, and symlinks. The model can read, list directories, and search, but cannot write.

To enable writes, additionally call `.write_filesystem(FileSystemToolsConfig::new("./workspace"))` and add `framework.filesystem.write.tools` to the same `tool_providers` list. Do not overwrite existing business tool selections with a brand-new `selection`.

| Model Tool | Usage | What to Inspect in the Response |
| --- | --- | --- |
| `fs_read_text` | `items: [{path|fileRef, startLine?, endLine?, maxBytes?}]`; single items still use an array | Actual returned range, truncation, and content; `fileRef` streams in chunks via `FileReferenceReader::read_range` and stops early at `endLine`/`maxBytes`; attachments do not grant workspace edit tokens |
| `fs_write_text` | `items: [{path, content, mode}]`; `mode` required (`create`/`overwrite`/`append`) | Per-item results in input order; independent batch items allow partial success |
| `fs_apply_patch` | `items: [{mode, ...}]`; each item uses `mode: text` with `path`/`oldText`/`newText`, or `mode: patch` with Begin Patch content | `status`, affected paths, diff, and conflict reason |
| `search_grep` / `search_glob` / `search_path` | Query and scope within root; `search_grep` may pass `fileRef` instead (mutually exclusive with `root`) to search `offloaded_output` / `session_attachment` directly; paginate via `nextCursor` | `complete`, `limitReason`, `truncated` |

This is a breaking protocol update. Do not call `fs_apply_unified_patch`, and do not pass `expectedVersion`/`expectedVersions` or legacy `action`/`target` parameters. `text` mode requires a non-empty `oldText` and defaults to a unique exact match; multi-site replacement requires both `replaceAll=true` and an exact `expectedCount`. `patch` mode accepts optional `cwd`/`dryRun` and rejects `text`-mode fields; to move a file, use `*** Update File: old_path` followed by `*** Move to: new_path` on the next line. If authorization or path changes prevented execution, inspect current state before issuing a new call.

Like other file tools, `fs_apply_patch` uses the `items` batch entry point—even a single item must be wrapped in an array, and each item is validated and executed independently. Multiple write items targeting the same file are rejected as overlapping; put multiple edits to the same file into a single `mode: patch` item with multiple `@@` hunks ordered by file position under one `*** Update File: path` block. That patch item commits atomically under a single file lease, rolling back if any hunk conflicts instead of leaving partial per-item edits. Do not repeat multiple `Update File` blocks for the same path inside one patch envelope.

```json
{"items":[{"path":"a.txt","content":"A","mode":"create"},{"path":"b.txt","content":"B","mode":"create"}]}
```

```json
{"items":[{"mode":"text","path":"src/main.rs","oldText":"old","newText":"new"}]}
```

```json
{"items":[{"mode":"patch","patch":"*** Begin Patch\n*** Update File: note.txt\n@@\n-old\n+new\n*** End Patch"}]}
```

Creation requires the target not to exist; overwriting an existing file or deleting requires a complete, unexpired read baseline; moving requires an unchanged source version and a non-existent destination; appending writes against the latest existing content while holding the lock. Partial edits require that `oldText` and context were actually read. After a whole-file hash change, exact matching still proceeds against the latest content, preserving unrelated edits from other actors; re-reading is required only on missing or ambiguous matches. `dryRun` does not grant read tokens.

File tools share the singleton extension `coordination::FileCoordinationBackend`, defaulting to the process-wide `LocalFileCoordination`. Capability packs can register a backend via `file_coordination_pack(Arc<dyn FileCoordinationBackend>)`; duplicate registrations fail at assembly time, and an explicit backend failure never falls back to local. The backend manages leases and read state, while the editor handles hashing, exact matching, staging, and rollback.

On each turn, the host supplies a trusted identity via `FileCoordinationIdentity(FileSubject { security_domain, session_id, task_instance_id })`; resuming the same task reuses the same identity, while child tasks must use distinct ones. Standalone integrations omitting identity fall back to conservative run-level isolation. Configure workspace identity via `FileSystemToolsConfig::with_coordination_root(root, storage_namespace, workspace_id)`: distinct worktrees use distinct IDs, while different mounts of the same shared storage use the same ID. A `revision` invalidates only read tokens, not the file-lock identity.

Only the local backend is provided in this release. A future Redis capability pack must implement state, conditional updates, and lease validation/renewal/loss notification—not just swap a mutex. A lease token does not imply that an ordinary filesystem supports fencing. Outcomes may be `notApplied`, `applied`, `rolledBack`, or `indeterminate`; on an indeterminate result, inspect the path and never replay blindly. This is not a cross-process, cross-file atomically visible, or power-loss-safe transaction. Call backend `invalidate` when a session or task closes to clean up tokens; path locks cover only participating file tools, not shells or external programs.

## 2. Executing Commands

```rust
use eliteforge_agent_capability_official_local_first::tools::{FileSystemToolsConfig, SystemCommandConfig};
let official = official.system_commands(
    SystemCommandConfig::new()
        .with_directory_scope(FileSystemToolsConfig::new("./workspace"))
        .with_timeout(std::time::Duration::from_secs(30)),
);
```

Select `framework.system-command.tools` on the Agent. Command permissions are governed by host tool policies and the approval pipeline; `SystemCommandConfig` no longer exposes the legacy command-name allowlist. `SystemCommandConfig::new()` is not a security sandbox and must not be exposed directly to untrusted users.

The model entry point `command_exec` accepts only a single full `command` string interpreted by the host shell for chaining, pipes, redirection, and paths with spaces. Underlying `CommandRequest` / `invocation(command, Some(args))` still supports passing a program and separate argument vector for capability packs and internal callers; do not re-expose that legacy interface as model fields. When the schema shown to the model should be narrower, use `ToolDescriptor::with_model_input_schema`; execution and validation continue to enforce the full schema.

For persistent terminals, import the terminal types and assembly functions from `eliteforge_agent_capability_official_local_first::tools`, construct a shared `PtyService`, and install it with `pty_pack(service)`. The host terminal UI and Agent share the same service, whose owner manages shutdown. For applications whose working directory or permissions change per turn, use `scoped_local_tools_pack(provider, service)`: `LocalToolScopeProvider` returns an authorization snapshot from the authenticated run context, and the same revision must never represent different permissions. Never accept a model-supplied `root` directly as an authorized directory.

## 3. Integrating MCP

Do not write another `Tool` wrapper for tools an MCP server already provides. The snippet below connects to a stdio server already installed on the host; replace the path with the real executable:

```rust
use eliteforge_agent_capability_official_local_first::mcp::{McpConfig, McpToolsPlugin, McpTransport};

let mcp = McpToolsPlugin::new(
    "orders.mcp",
    McpConfig::new("orders", McpTransport::Stdio {
        program: "/opt/order-service/bin/order-mcp".into(),
        args: vec!["--stdio".into()],
        env: Default::default(),
        current_dir: None,
        inherit_env: false,
    }),
);
let official = official.mcp(mcp);
```

Add `orders.mcp` to `AgentSelection.tool_providers`. Pass required runtime environment variables explicitly via `env`; when environment inheritance is disabled, do not rely on shell startup scripts. To connect to an existing HTTP service instead:

```rust
let transport = McpTransport::StreamableHttp {
    url: "https://your-mcp-service.example/mcp".into(),
    headers: Default::default(),
    auth_provider: None, // Option<Arc<dyn McpHttpAuthProvider>>, see 3.1
};
let mut config = McpConfig::new("orders", transport);
config.fallback_url = Some("/mcp/v1self".into()); // Headless fallback endpoint; absolute or relative to primary URL
config.elicitation = Some(handler);              // See 3.2; None disables elicitation declaration
config.skills_enabled = true;                    // Defaults to true; see 3.3
let mcp = McpToolsPlugin::new("orders.mcp", config);
```

The URL above is a placeholder—replace it with the user's real service. Static headers work for simple authentication without dynamic refresh; dynamic Bearer tokens must use `auth_provider` (both cannot set `authorization` simultaneously). Building the Framework connects to MCP, and stdio spawns the process. Use distinct IDs and namespaces across multiple MCP plugins.

Key fields on `McpConfig` (all except `namespace`/`transport` have defaults, so usually only a few need overriding): `stdio_framing` (`JsonLines` / `ContentLength` / `Auto`), `connect_timeout`, `request_timeout`, `cancellation_timeout`, `close_timeout`, `max_pages`, `max_tools`, `max_result_bytes`, `max_concurrent_requests`, `elicitation` (`Option<Arc<dyn McpElicitationHandler>>`), `elicitation_timeout`, `headless` (`bool`), `fallback_url`, `skills_enabled`, `max_skills`, `mrtr_mode`, and `max_mrtr_rounds`. `McpConfig::validate()` applies consistent checks on namespace, timeouts, pagination/result limits, and URLs; defaults are `headless = false`, `skills_enabled = true`, `mrtr_mode = Interaction`, and `elicitation = None`.

MCP can also be declared in a capability pack manifest (`mcp[]` / `mcp/servers.json` in templates). `LocalFirstCapabilityPack` installs `McpDeclarationFactoryPlugin` via `mcp_tools_pack`, materializing declared `transport`, `fallback_url`, and `skills.enabled` into `McpToolsPlugin`; `auth` and `elicitation` policies must still be wired to `auth_provider` / `elicitation` / `headless` by the host during run-level connection. See [Three-Tier Capability Packs and MCP Declarations](capability-tiers.md#4-new-fields-in-mcp-declarations) for declaration fields and security boundaries.

After building, the host can inspect the real tool catalog:

```rust
use eliteforge_agent_capability_official_local_first::mcp::DiscoverMcpTools;
let tools = agent.execute(DiscoverMcpTools { plugin_id: "orders.mcp".into() }).await?;
for tool in tools { println!("{} -> {}", tool.id, tool.call_name); }
```

Then narrow `selection.tools` using the returned internal IDs—never guess MCP call names or IDs. An MCP server providing only resources does not automatically become system prompt text; wire it via resource tools or context contributors as needed.

### 3.1 Dynamic Authentication, 401 Retry, and 403 Step-Up

`McpHttpAuthProvider` is the host-implemented dynamic token source (supplied via `StreamableHttp.auth_provider`):

```rust
#[async_trait]
pub trait McpHttpAuthProvider: Send + Sync {
    async fn bearer_token(&self) -> Option<String>;   // Injected before each request without the "Bearer " prefix
    async fn force_refresh(&self) -> Option<String>;   // Refreshed at most once after a 401 on an idempotent operation
}
```

- `bearer_token()` is called before every HTTP request so short-lived tokens are never baked into the connection. Implementations should coalesce refreshes (single-flight); `force_refresh` is used only for a single 401 retry on idempotent operations such as `tools/list`, `skills/list`, and `resources/read`—**`tools/call` is never replayed**. Returning `None` sends the request unauthenticated so the server can respond with `401 WWW-Authenticate`.
- A structured 401 error is `McpError::Unauthorized { error, error_description, resource_metadata }`; a 403 `insufficient_scope` is `McpError::InsufficientScope { required_scopes, resource_metadata, error_description }`. The host uses these to initiate step-up authorization and report the outcome to the user.
- A 401/403 during a tool call is also surfaced as a normal (non-indeterminate) error result carrying structured data: `ToolOutput.structured` has `kind = MCP_TOOL_ERROR_KIND` (`"mcp_tool_error"`) and `code` equal to `MCP_TOOL_FAILURE_INSUFFICIENT_SCOPE` (`"insufficient_scope"`) or `MCP_TOOL_FAILURE_AUTHORIZATION_REQUIRED` (`"authorization_required"`). Read it with `mcp_tool_failure(&output) -> Option<McpToolFailure>`; never retry calls that may already have caused side effects.
- Auth implementations can reuse `ExternalAccountBroker`'s `ExternalCredentialRequest` (including `resource`); the default built-in OAuth2 engine handles discovery and authorization protocol steps—see [Extension Development: External Accounts and OAuth2 Engine](extensions.md#7-external-accounts-and-oauth2-engine).

### 3.2 Elicitation (Form / URL) and MRTR

```rust
#[async_trait]
pub trait McpElicitationHandler: Send + Sync {
    async fn elicit(
        &self,
        request: McpElicitationRequest,
        cancellation: CancellationToken,
    ) -> Result<ElicitResult, McpElicitationError>;
}
```

- Setting `McpConfig.elicitation = Some(handler)` declares elicitation capability; when `headless = true`, elicitation is never declared and the client connects to `fallback_url` if configured. When `elicitation_timeout` expires, it replies `cancel` automatically and triggers `cancellation`.
- `McpElicitationRequest` (camelCase): `mode: Form|Url`, `message`, optional `requested_schema` (restricted flat schema), optional `url` (`https://` only) and `origin` (`scheme://host[:port]`, displayed prominently so users see the target origin), and optional `elicitation_id`. Credentials must never enter model context. `McpElicitationError::{Cancelled, Timeout, Failed(String)}`.
- `ElicitResult` / `ElicitationAction` / `InputResponses` are re-exported by the plugin (from the `rmcp` model). Form mode accepts only restricted flat JSON Schema; URL mode displays only the HTTPS origin; invalid requests return `McpError::InvalidElicitation`.
- `McpMrtrMode::Interaction` (default): when `tools/call` receives a `2026-07-28` `input_required`, it pauses via `ToolOutput::request_input(InteractionRequest)`; `presentation.kind` is always `MCP_ELICITATION_PRESENTATION_KIND` (`"mcp_elicitation"`), and `McpElicitationPresentation::from_interaction(&request)` parses `namespace`, `tool`, `requests: Vec<McpElicitationPrompt>`, and `request_state`. After persisting it, the host uses `requests[].id` from `McpElicitationPresentation` as keys in `inputResponses`.
- `McpMrtrMode::InFlight`: hands each `input_required` straight to the `elicitation` handler inside the same open `tools/call`, fitting hosts that already have an in-flight interactive UI. `max_mrtr_rounds` caps rounds per call and fails with `ToolError::Failed` (`MCP tool call exceeded the MRTR round limit`) when exhausted.
- To manually resume a persisted MRTR pause, call `McpClient::resume_tool_call(name, arguments, input_responses, request_state, &cancellation)`; it may return `ToolOutput::request_input` again. `Interaction` mode never replays the original `tools/call` automatically—the host must continue it (or keep the run open).

### 3.3 SEP-2640 Skills and `RunSkillProviders`

When `McpConfig.skills_enabled` is `true` (default) and the server advertises the `io.modelcontextprotocol/skills` extension, `McpClient::supports_skills()` returns `true`:

- `McpClient::list_skills(&cancellation) -> Result<McpSkillCatalog, McpError>`: paginates a lightweight catalog with byte, item-count, page-count, and cursor-cycle guards; returns `catalog.supported`, `skills: Vec<McpSkill>`, and `diagnostics: Vec<McpSkillDiagnostic>`.
- `McpClient::get_skill(...)` / `read_skill_file(uri, expected_sha256, &cancellation)`: fetches body text or resources on demand with **mandatory SHA-256 verification**; tampering fails with `McpError::SkillIntegrity`. `McpSkill` includes `name`, `description`, `uri`, `digest`, `size`, `files`, `license`, `compatibility`, `allowed_tools`, and `metadata`.
- `McpSkillProvider::new(server_code, client, skills)` implements Core's `SkillProvider` under the fixed namespace `mcp.<server_code>.<skill_name>` (`McpSkillProvider::namespaced_name`) so it never shadows local Skills; `catalog()` returns summaries only, while `load()` / `read_resource()` read and verify digests over the same connected `McpClient`.

Attach MCP skills to a **single Run** (without mutating the global registry; released automatically when the Run ends):

```rust
use eliteforge_agent_capability_official_local_first::mcp::McpSkillProvider;
use eliteforge_agent_core::{RunSkillProviders, SkillAccess};

let catalog = client.list_skills(&cancellation).await?;
let provider = std::sync::Arc::new(McpSkillProvider::new(
    "orders", client.clone(), catalog.skills.clone(),
));
let mut providers = RunSkillProviders::new();
providers.push("mcp.orders", provider.clone());

let mut request = RunRequest::new("chat-1", "Check the order according to the skill");
request.extensions.insert(providers);
request.extensions.insert(SkillAccess {
    names: provider.namespaced_names().into_iter().collect(),
});
```

- `RunSkillProviders { providers: Vec<(String, Arc<dyn SkillProvider>)> }` flows from `RunRequest.extensions` into the logical run's `RunContext.extensions`. When building the immutable snapshot for that `run_id`, `SkillsRuntime` merges them with the host's global providers, applies unified `SkillAccess` authorization and duplicate-name checks, routes `load`/`read_resource` by owner, and calls `release` when the run ends. Subsequent calls within the same run must pass the same provider instances (compared by `Arc` identity) or fail with a configuration error.
- With static `AgentSelection.skills` authorization, the framework intersects the host's `SkillAccess` with the selected list. To make dynamically attached namespaces available automatically, either run the Agent with `skills_from_host: true` using host-supplied `SkillAccess` (inserted on every request) or include the dynamic names in `AgentSelection.skills`. When using the default `SkillsPlugin`, you must still select `"skills.default"` in both `tool_providers` and `context_sources` and configure the Skills runtime and resource root; `RunSkillProviders` does not select the catalog or tools for you.
- For one-off discovery or preview, call `McpClient::list_skills` directly without creating a provider; `McpSkillCatalog` can be serialized and cached. Always verify digests before reading skill content—never bypass `expected_sha256` on `read_skill_file`.

### 3.4 Declarative HTTP Tools

REST services without an official remote MCP server can use top-level `http_tools` in the manifest (Tier 1 built-in factory; zero compilation, zero sidecar). `LocalFirstCapabilityPack` installs `HttpDeclarationFactoryPlugin` by default; other hosts must install `eliteforge_agent_official_plugin_tools_http::HttpDeclarationFactoryPlugin`. It materializes `urlTemplate`, `allowedHosts`, mappings, and credential declarations into `HttpToolsPlugin`, so the model never chooses the target host. See [Three-Tier Capability Packs: `http_tools`](capability-tiers.md#3-tier-1-declarative-http-tools-http_tools) for fields, validation, and security guardrails.

## 4. Letting an Agent Use Local Skills

Directory layout:

```text
company-skills/
└── order-review/
    ├── SKILL.md
    └── references/
        └── policy.md
```

Minimum contents of `SKILL.md`:

```markdown
---
name: order-review
description: Look up an order and determine whether manual handling is needed under after-sales rules.
---
First call lookup_order to inspect real status, then follow the rules in references/policy.md.
If the order ID is missing, ask the user; never fabricate status.
```

Configure the source and complete all three selections:

```rust
use eliteforge_agent_capability_official_local_first::skills::{FileSystemSkillsConfig, SkillsPlugin};
use eliteforge_agent_framework::AgentSelection;

let official = official.skills(SkillsPlugin::filesystem(
    FileSystemSkillsConfig::new()
        .without_system_directory()
        .with_local_directory("./company-skills"),
));
let selection = AgentSelection {
    tool_providers: Some(vec!["skills.default".into(), "shop.orders".into()]),
    context_sources: Some(vec!["skills.default".into(), "shop.instructions".into()]),
    skills: Some(vec!["order-review".into()]),
    ..Default::default()
};
```

If you do not have the orders pack, remove the two `shop.*` entries and update the business tool references in the skill accordingly.

The first model input contains only skill summaries; the model calls `skill_load` on demand for the body and `skill_read_resource` for `references/policy.md`. All four prerequisites are required: source installed, skill name authorized, tool provider selected, and catalog context selected. `allowed-tools` does not grant permissions automatically, and scripts inside a skill are not executed automatically.

## 5. Shipping Skills with a Business Pack

Place the files above under `skills/order-review/` in your business crate, and declare in `Cargo.toml`:

```toml
[build-dependencies]
eliteforge-agent-core = { path = "../eliteforge-agent-framework/crates/framework/eliteforge-agent-core" }
```

Full contents of `build.rs`:

```rust
fn main() { eliteforge_agent_core::capability_skills_build!(); }
```

Change the pack entry point to `.skills(eliteforge_agent_core::capability_skills!())`, and configure `.capability_skills_root("./agent-data/resources")` on the host builder. When using only embedded sources, set the official pack's Skills to `SkillsPlugin::sources_only()` to skip extra directory scans. Agent skill names, provider, and context selections must still be configured explicitly.

If the product includes a "Skills Management Center", installation must also walk the actually selected packs and their child packs, reading `CapabilityPack::registry_skill_sources()` to sync names, sources, versions, and resources. Runtime provider registration neither writes to the product database nor assigns skills to Agents automatically.

## 6. Web, Media, and Discovery

Add `features = ["web", "media", "discovery"]` to the official pack's Cargo dependency. Enable only what you need:

```rust
use eliteforge_agent_capability_official_local_first::{
    web::{WebToolsPlugin, WebFetchConfig}, media::MediaToolsConfig,
};
let official = official
    .web(WebToolsPlugin::new().fetch(WebFetchConfig::restricted(["docs.rs"])))
    .media(MediaToolsConfig::new("./workspace"));
```

Select `framework.web.tools` and `framework.media.tools` respectively on the Agent. Search also requires `.search(backend)`—fetch config alone does not provide a search service. Media reads images/PDFs under the root directory and is not browser automation.

By default, `MediaToolsConfig` returns zero-copy deferred references (`local-media:`) for local files and attachments. Before a vision model call, the `MediaHydrator` dispatch bridge mounted by `ToolOutputOffloadPlugin` delegates hydration and compression to the active `framework.media-hydrator` (`#[extension_point(select)] trait MediaHydrator`) implementation. The official default is provided by `media_hydration_pack` / `media_hydration_pack_with_provider` (`DefaultMediaHydrator`, defaulting to `300 KiB` per-image compression cap, retaining the latest `20` images, max long edge `1568 px`, URI/SHA-256 deduplication, and byte-budget protection); hosts or custom capability packs may register a new `MediaHydratorPlugin` implementation to replace the default policy. Model request byte limits are controlled by `ModelDescriptor::max_request_bytes` and `AgentModelConfig::max_request_bytes` (default `16 MiB`); overflows and HTTP `413` map uniformly to recoverable `ModelError::ContextOverflow`, which `ModelInvoker` automatically retries by stepping down `PayloadByteLimitOverride`. To fall back to inline Base64, call `.with_inline_base64(true)`. Hosts that switch workspace roots dynamically per session should install `scoped_local_media_resolver(base_config, scope_provider)` on `FrameworkBuilder` and assemble `tools::tool_output_offload_pack(ToolOutputOffloadConfig::default())` (included by default in `LocalFirstCapabilityPack`). That plugin automatically offloads text above `64 KiB` (or the approximate token threshold `ToolOutputOffloadConfig::max_tokens`) and in-memory Base64 media above `0` bytes into `ArtifactStore` (`offloaded_output` references), provides `framework.context.artifact-offload` (unified reader `session_file_read`, hidden legacy alias `artifact_read`), and hydrates deferred media through `framework.media-hydrator` before vision model requests, while AG-UI and history keep only public URLs and metadata. Per-session FIFO quotas for auto-offloaded artifacts are configured via `ToolOutputOffloadConfig::auto_artifact_quota` (default `64 MiB` / `64` files).

When there are too many tools, hand the provider to Discovery instead of installing it directly as well:

```rust
use eliteforge_agent_capability_official_local_first::{
    discovery::ToolDiscoveryPlugin, web::{WebToolsPlugin, WebFetchConfig},
};
let discovery = ToolDiscoveryPlugin::new().provider(
    WebToolsPlugin::new().fetch(WebFetchConfig::restricted(["docs.rs"])),
);
let official = official.tool_discovery(discovery);
```

Select only `framework.tools.discovery`; the model initially sees the three core entry points: `tool_search`, `tool_schema`, and `tool_execute`. `tool_search` returns only call names and short descriptions, `tool_schema` returns the exact execution schema by call name (with `items` wrapping for batch tools, unchanged for single-item tools), and `tool_execute` executes gated tools. Do not install the Web provider a second time via `.web(...)`. Discovery changes only visibility of already-authorized tools and never widens permissions.

To expose a small number of already-authorized tools directly in the model's tool list, insert a run-scoped whitelist into `RunRequest.extensions`. The whitelist selects exposure style by stable tool ID without registering executors or granting permissions; unadmitted, hidden, or revoked tools remain unexposed:

```rust
request.extensions.insert(eliteforge_agent_core::NativeToolWhitelist::new()
    .with("system.command.exec"));
```

Native tools still pass through the same binding, permission, approval, batch-splitting, and audit pipeline, keeping the `{"items":[...]}` contract (except single-item tools). The whitelist defaults to empty, keeping the gated tool list deterministically ordered as "the three core entry points + available native tools from the whitelist".

### Command Output, Cursors, and File Capture

By default, `command_exec` returns only an initial preview of up to 16 KiB each for stdout and stderr (Head + Tail when truncated on the first page; see below), so even for a finished process it cannot be assumed complete. `stdout` / `stderr` are structured page objects:

| Field | Meaning |
| --- | --- |
| `content` | UTF-8 text of this page |
| `headPreview?` | Present only on a truncated initial page when the command has finished and that stream exceeded 16 KiB: up to 4 KiB of UTF-8 text from the start of the stream (non-overlapping with `content`'s tail) |
| `headPreviewBytes?` | Raw byte span from byte 0 covered by `headPreview` (≤ 4096); omitted on ordinary cursor reads or when the entire stream fits |
| `pageStartCursor` | Stream cursor of the first byte on this page: `pageStartCursor = requested cursor + droppedBytes + omittedPrefixBytes` |
| `nextCursor` | Cursor for the next page (end position of the content returned on this page) |
| `endCursor` | Absolute end cursor of the entire stream (**not** the end of this page) |
| `hasMore` | `nextCursor < endCursor` |
| `droppedBytes` | Bytes since the requested cursor that were **permanently evicted** by the ring buffer (`retainedStart - requested cursor`; 0 if none evicted). Bytes still buffered but skipped are not counted here |
| `omittedPrefixBytes` | Bytes still buffered before `pageStartCursor`, equal to `pageStartCursor - retainedStart` (on a Head + Tail initial page, this includes the prefix shown in `headPreview`), or 1–3 bytes skipped for UTF-8 scalar alignment when the requested cursor falls mid-character. Zero on ordinary page-boundary reads; still readable with a smaller cursor |
| `returnedBytes` | Actual byte span consumed/returned on this page: `nextCursor - pageStartCursor`; **not** `content.length` (lossy UTF-8 replacement can make `content` longer) |
| `remainingBufferedBytes` | `endCursor - nextCursor`: bytes still buffered after `nextCursor` |
| `captureStatus` / `captureError` | `running`, `eof`, `read_error`, `drain_timeout`; never substitute process exit status for capture status |
| `fileCapture?` | Metadata when file capture is active (see below) |

**First-page Head + Tail preview**: When a command has finished and a stream exceeds 16 KiB, `command_exec`'s initial page returns `headPreview` (up to 4 KiB from the start of the stream) and `content` (a **pure contiguous tail** of up to the last 12 KiB in the retained buffer, aligned on UTF-8 scalar boundaries), totaling ≤ 16 KiB (`headPreviewBytes + returnedBytes ≤ 16384`). `content` remains a pure contiguous tail slice: `pageStartCursor` points to the tail's start, `nextCursor=endCursor`, `hasMore=false`, and `remainingBufferedBytes=0`. `droppedBytes` counts only bytes evicted by the ring buffer (`retainedStart`, 0 for outputs ≤ 64 KiB); buffered bytes before `pageStartCursor` (including the prefix covered by `headPreview`) are reported in `omittedPrefixBytes = pageStartCursor - retainedStart` (for a 20 KiB output: `headPreviewBytes=4096, pageStartCursor=8192, droppedBytes=0, omittedPrefixBytes=8192`; for a 200 KiB output: `droppedBytes=retainedStart, pageStartCursor=192512, omittedPrefixBytes=53248`). The invariant `pageStartCursor = requested cursor + droppedBytes + omittedPrefixBytes` always holds, and `headPreview` never overlaps `content`. `headPreview` / `headPreviewBytes` appear only on a truncated initial page and are omitted on ordinary cursor reads (`command_exec_write`) and streams ≤ 16 KiB. Cursor reads remain authoritative: pass `stdoutCursor`/`stderrCursor` to `command_exec_write`; passing `0` restarts from the earliest retained byte, and passing a cursor smaller than `pageStartCursor` reads from that position (clamped to the retained window), so bytes counted in `omittedPrefixBytes` remain readable. Bytes evicted from the ring buffer cannot be recovered from memory; a cursor read with `droppedBytes>0` indicates an unrecoverable gap.

**Two paths for reading full logs**: When `fileCapture.fileRef` is present, **reading or searching the full large log must use `session_file_read(fileRef)` (paginating by `nextOffset`) or `search_grep(fileRef)`**. `command_exec_write` accesses only the last 64 KiB tail ring buffer (the beginning is already gone when `droppedBytes>0`), so do not attempt to read full output with `command_exec_write(cursor=0)`. Use `command_exec_write` only to write stdin to an interactive process, poll a running task, or read that 64 KiB tail ring buffer.

**Echo capping**: `command` and `args` in the return payloads of `command_exec`, `command_exec_write`, and task summaries are echoed only for reference: each field is capped at 512 B and total `args` at 1 KiB. Overflowing values are truncated on UTF-8 boundaries with `…[N bytes omitted]`, and excess arguments collapse into a single `…[N more args, M bytes omitted]`. Truncation affects only the model-echo DTO, not actual process execution or auditing.

**Pagination**: When `data` is omitted or empty and `closeStdin=false`, `command_exec_write` performs a **pure read**: it writes nothing to stdin and works on running, background (non-interactive), and finished tasks alike. Pass `taskId`, the previous page's `stdoutCursor`/`stderrCursor` (default 0), optional `maxBytes` (1–65536, default 16384), and `waitMs` (0 or omitted for an immediate snapshot; positive waits for new output or exit, up to 10 seconds). **Do not use `command_exec_stop` to paginate**: it always requests process termination and is strictly for stopping tasks (it also returns a page of output after stopping). Confirm you received the complete ring output only when reading contiguously from cursor 0 with `droppedBytes=0` on every page, `captureStatus=eof` on both streams, and `hasMore=false`; otherwise rely on the offloaded file referenced by `fileCapture.fileRef`.

**File capture and auto-overflow**: The host must inject `CommandOutputCaptureService(Arc<dyn CommandOutputCaptureProvider>)` into run extensions; without it, explicit `captureToFile: true` errors before spawning the process. `SystemCommandConfig::with_auto_capture_overflow(true)` enables automatic overflow capture at a threshold configured by `SystemCommandConfig::with_auto_capture_threshold_bytes(usize)` (default 16 KiB); `publish` is invoked only when `capturedBytes` exceeds the threshold. The task ID (`cmd-<uuid>`) is generated before opening capture and is also returned as `taskId`.

```rust
#[async_trait]
pub trait CommandOutputCaptureProvider: Send + Sync {
    async fn create(
        &self,
        stream: &str,                   // "stdout" | "stderr"
        mode: CommandOutputCaptureMode,  // AutoOverflow | ExplicitCapture
        task_id: &str,                   // Pre-generated cmd-<uuid>
        run: &RunContext,
    ) -> Result<CommandOutputFile, ToolError>;
}

pub trait CommandOutputWriter: Write + Send {
    fn publish(&mut self) -> Result<CommandOutputPublish, String>;
}

pub enum CommandOutputPublish {
    Published(serde_json::Value),
    SkippedQuota,
}
```

- `ExplicitCapture` (`captureToFile: true`): the host writes a user-visible **session attachment** and `publish` returns `Published({"kind":"session_attachment","attachmentCode":"..."})`; consider naming it with `explicit_capture_file_name(task_id, stream)` (`cmd-<first 8 chars of task UUID>-<stream>.txt`).
- `AutoOverflow` (automatic overflow): the host **must not** create a session attachment. Write to session-scoped `ArtifactStore` auto-overflow storage and return `Published({"kind":"offloaded_output","id":"<uuid>"})`. Prefer `ArtifactStore::put_auto_overflow(bytes, session, SessionAutoArtifactQuota::default(), cancellation)` (default 64 MiB / 64 files per session, FIFO eviction on overflow), then build `fileRef` from `ArtifactMetadata.id`; on quota exhaustion (`ArtifactError::TooLarge` / `InvalidLimits`), return `Ok(CommandOutputPublish::SkippedQuota)` rather than `Err`.
- `create` may open only a temporary sink and defer persistence to `publish`; when an auto-overflow stream does not exceed the threshold, the tool drops the writer without calling `publish`. Temporary files must be cleaned up on drop; published files follow the session resource / auto-offload lifecycle.

`fileCapture` fields: `status` (`writing`, `saved`, `limit_exceeded`, `skipped_quota`, `write_error`, `publish_error`), `capturedBytes`, `maxBytes`, `truncated` (`status == "limit_exceeded"`, i.e. capped at `maxBytes`), `savedBytes` (equals `capturedBytes`), `fileRef`, optional `retrievalHint` (only when `fileRef` is present), and `error`. Empty streams produce no `fileRef`; when auto-overflow does not exceed the threshold, `fileCapture` is omitted entirely. On `skipped_quota`, `fileRef` is null and `retrievalHint` is absent, while the command result itself is unaffected. `saved` confirms only successful publication; require `captureStatus=eof` and `capturedBytes == endCursor` to conclude the file is complete.

### Unified `fileRef` and `session_file_read`

Session files use `fileRef` with two unified kinds:

- `{"kind":"offloaded_output","id":"<uuid-v4>"}`: tool outputs automatically offloaded to `ArtifactStore` (`command_exec` auto-overflow, single-tool outputs exceeding the 64 KiB text threshold, batch/turn budget degradation, etc.); no longer called `artifact`.
- `{"kind":"session_attachment","attachmentCode":"..."}`: user-uploaded chat attachments or attachments created by explicit `captureToFile`.

`session_file_read` is the unified read entry point: inputs `{fileRef, offset?(default 0), maxBytes?(default 65536, max 131072)}`, returning `{fileRef, sizeBytes, offset, returnedBytes, nextOffset, eof, encoding:"utf8"|"base64", content}`. Paginate via `nextOffset` until `eof`. UTF-8 pages return with `utf8` (incomplete trailing scalars are deferred to the next page); non-UTF-8 pages return losslessly as `base64`. It **does not accept** `workspace_path` and never reads workspace files—workspace access remains owned by `fs_read_text`. Hosts should add `session.file.read` / `session_file_read` to the native infrastructure whitelist (`session.file.read` is the tool ID; `session_file_read` is the call name).

Reading `offloaded_output` requires cross-session authorization: call `SessionLifecycleStore::has_artifact(session, artifact_id)` across the current `RunContext.session_id` plus any sessions in the trusted extension `AuthorizedArtifactSessions` (such as a delegating parent session), requiring at least one hit. Treat a missing lifecycle service or query failure as fail-closed, and return a uniform "not found / unauthorized" error on misses so you never leak whether another session owns the artifact. Core exports `artifact_access_granted(run, &dyn SessionLifecycleStore, artifact_id)` for consistent enforcement. Authorization for `session_attachment` is delegated to the host's `FileReferenceReader` (`FileReferenceReaderService` in `run.extensions`). The host must also supply `ArtifactStoreService` in run extensions (type from `eliteforge_agent_context_contracts`, re-exported by the pack's `tools` module; `Arc<dyn SessionLifecycleStore>` is injected by the framework at run start, and `SessionLifecycleStoreService` is also accepted).

The legacy model entry points `artifact_read` (`{id, length, offset}`, UUID only) and `chat_attachment_read_text` are demoted to **hidden legacy aliases**, forwarding internally to the same authorization and range-read logic. They are omitted from the default catalog for new sessions, while persisted historical sessions and legacy scripts can still invoke them. Do not recommend them in new docs or prompts.

The fixed `retrievalHint` shape returned directly after offloading is:

```json
{"tool":"session_file_read","toolId":"session.file.read",
 "arguments":{"fileRef":{"kind":"offloaded_output","id":"<uuid>"},"offset":0,"maxBytes":65536},
 "description":"Call session_file_read with this fileRef; continue with offset=nextOffset until eof."}
```

### Searching `fileRef` and `fs_read_text`

`search_grep` adds an optional `fileRef` (mutually exclusive with `root`): for `offloaded_output` it uses `ArtifactStore` with the same session authorization, and for `session_attachment` it uses `FileReferenceReader::read_range`. It scans in 256 KiB streaming chunks (default limits: 32 MiB, 15 s, 10,000 results / 2 MiB line data) without loading a 20 MiB log wholly into context. `contextLines` (0–100) attaches surrounding lines via a streaming context window; `mode=content|files|count`, where `files` stops scanning after the first match. Content entries contain `path`, `line`, `byteOffset`, `text`, `textTruncated`, and `isMatch`: `byteOffset` is the absolute offset of the first byte of the returned `text`, usable as `session_file_read`'s `offset`; lines ≤ 8 KiB match as whole lines with `byteOffset` at line start. Lines longer than 8 KiB are scanned with overlapping streaming windows of up to ~80 KiB (64 KiB stride + 8 KiB overlap on each side): any single match ≤ 8 KiB spanning a window or chunk boundary is guaranteed to be found, while single matches longer than that overlap may be missed, and `^`/`$` apply only at true line boundaries; hits return a UTF-8-safe window of up to 8 KiB around the match (`byteOffset` is the window start and may exceed line start; `textTruncated` indicates window trimming) without buffering the full line in memory. Results also support 120-second snapshot pagination (`nextCursor`); `complete` / `limitReason` report whether scanning finished, and `scannedBytes` / `scannedLines` / `sizeBytes` report actual work performed. Passing both `fileRef` and `root`, an invalid kind/ID, unauthorized access, or missing files all fail explicitly. Existing `root`-based ignore rules, globbing, and pagination remain unchanged.

The `fileRef` branch of `fs_read_text` (non-`workspace_path`) streams via `FileReferenceReader::read_range` in 256 KiB chunks instead of collecting the entire file: memory holds only the current chunk, a bounded current-line prefix, and the returned content. Reading stops as soon as `endLine` is reached or the `maxBytes` output budget is exhausted (`truncated=true`), so `startLine=1,endLine=50` does not read an entire large file. If the first range's `size_bytes` exceeds `max_edit_bytes`, it errors before reading further. UTF-8 validation (carrying incomplete scalars across chunks and rejecting invalid UTF-8; validating only scanned bytes, not unread bytes after early stop), NUL binary rejection, `\r\n` line splitting, character-boundary truncation for `maxBytes`, and `startLine`/`endLine` semantics match workspace reads. `workspace_path` continues to translate to a normal workspace path with unchanged behavior (including `version`/`totalLines`). A `fileRef` read **grants no workspace edit token**: `version` is an empty string, and `totalLines` counts only scanned lines (a lower bound when stopping early or truncating; equal to the full line count only when EOF is reached). Returned fields remain `content`, `startLine`, `endLine` (last complete line returned; truncated lines excluded), `version`, `totalLines`, `truncated`, `path` (`null` for `fileRef`), `fileName`, and `fileRef`. A host's `FileReferenceReader::read_range` should perform a true range read returning `ReferencedFileRange {name, reference, size_bytes, offset, bytes}`; the default fallback calls `read(offset + max_bytes)`, where `size_bytes` may be only a lower bound.

### Tool Output Budgets

Model-visible tool results are also governed by two byte-budget layers configured on `ToolOutputOffloadConfig`:

- `batch_output_budget` (`BatchOutputBudget`, default 64 KiB): one batch result.
- `turn_output_budget` (`TurnOutputBudget`, default 128 KiB): sum of all independent top-level results within one step.

When exceeded, the full raw result or individual batch items are offloaded to `ArtifactStore`, and the model receives equal-share bounded previews carrying whole-batch, per-item, or nested `fileRef` and `retrievalHint` fields; the turn budget degrades from the largest output down until the total fits. Explicit paginated reads from `session_file_read` are not re-offloaded under the single-tool threshold, but still count toward the turn budget. Hosts may supply a custom `ToolOutputBudgetGuard` (installed via `ToolOutputBudgetService`) to override budgeting and offloading policies; when no guard is installed, the engine applies structured truncation as a fallback. Offloaded outputs remain `offloaded_output`, read via `session_file_read` above.
