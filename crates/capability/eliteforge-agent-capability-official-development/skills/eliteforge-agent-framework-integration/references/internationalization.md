# Framework Internationalization

The Framework does not depend on any specific i18n library and does not decide the user's language on its own. The host selects a BCP 47 locale and passes it on each request:

```rust,ignore
let request = RunRequest::new("session-1", input).with_locale("zh-CN");
```

The Framework and plugins expose stable semantics. Closed sets use enums; open identifiers use stable strings. Tool names, plugin IDs, protocol fields, persisted values, error codes, and model names are never translated and must not be used to store display copy.

## Translation Scope

- **Host UI copy:** Auto-route names, context source names, and compression strategies are exposed as keys for the host to resolve.
- **Framework-generated errors:** Represented with `AgentError::I18n(I18nMessage::new("plugin.id.error.key").with_arg("name", value))`, which the host translates according to locale. `Display` produces a transport encoding with an `__i18n__` prefix carrying the key and arguments for decoding at legacy string boundaries—it is not final user-facing copy.
- **Tool and tool-category copy:** Built-in tool names, descriptions, parameter descriptions, and `ToolCategory::named(...)` category names are standardized in English and do not switch by locale. Both `tool-display.json` (UI display) and `model-tool-display.json` (model prompts) use flat structures without `defaultLocale` or locale keys.
- **Default plugin model instructions:** `agent.goal-judge`, `memory.context-summary`, `skills.guidance`, and `a2ui.guidance` are standardized in English and do not switch with `RunContext.locale`. The host may override the text via `ManagedDeveloperPrompts`, but must supply every key required for the turn.
- **Host system instructions:** The host chooses full, natural-language instruction text when assembling context. Error keys do not automatically become model-readable instructions.

Tool resources use the Framework's flat `tool-display.json` / `model-tool-display.json` format: `tools` maps stable tool IDs to English `name` / `description`, and `parameters` and `toolParameters` map JSON Pointers to schema field descriptions. UI `display` and model-side `model_display` load independently; model requests use only `model_display`.

## What Is Not Translated

User input, model output, protocol and persisted identifiers, serialized enum values, raw provider errors, code comments, documentation, and test data are not Framework-generated UI copy. Raw provider errors may be preserved as arguments, with a key used for the wrapper copy authored by the Framework itself. Logs retain stable event codes and structured fields instead of rewriting by user language; translate them in the UI layer when presenting to users.

Low-level free text such as `AgentError::Run` and `ToolError::Failed` is diagnostic or model feedback and must not be shown directly as UI copy; the UI should display localized generic messages keyed by stable error category. Specific product prompts are returned by the Framework or plugins using `AgentError::I18n`.

Plugin keys use the plugin's own namespace, such as `plugin.example.error.item_not_found`. Keep the same semantics across locales and keep argument names stable; never put translated text into business IDs.
