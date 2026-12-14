//! Stable gateway contracts. `tool_search` discovers the authorized tool
//! inventory as compact summaries; `tool_schema` returns one exact tool's
//! execution schema; `tool_execute` wraps every other tool's execution as
//! arguments. Hosts opt in by installing the gateway bindings (see the official
//! tools-discovery plugin). The execution loop unwraps `tool_execute` envelopes
//! at admission so inner tools keep their own schemas, policies, middleware,
//! executors and audit identity.
//!
//! Discovery keeps the host's capability grouping: a binding labeled with a
//! domain id is listed by `tool_search` under that `domainCode`, and hosts
//! render the same grouping into their instructions so the model knows the
//! scope of its abilities before it starts searching.
//!
//! Cache-stability invariant: while the gateway is installed the model-visible
//! `ChatRequest.tools` list is the three descriptors below plus only the native
//! tools a run explicitly whitelisted. Discovery results are tool output, never
//! exposure effects.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Stable host identity of the inventory-search tool.
pub const TOOL_SEARCH_ID: &str = "framework.tools.search";
/// Model-visible call name of the inventory-search tool.
pub const TOOL_SEARCH_CALL_NAME: &str = "tool_search";
/// Stable host identity of the exact-schema tool.
pub const TOOL_SCHEMA_ID: &str = "framework.tools.schema";
/// Model-visible call name of the exact-schema tool.
pub const TOOL_SCHEMA_CALL_NAME: &str = "tool_schema";
/// Stable host identity of the execution gateway tool.
pub const TOOL_EXECUTE_ID: &str = "framework.tools.execute";
/// Model-visible call name of the execution gateway tool.
pub const TOOL_EXECUTE_CALL_NAME: &str = "tool_execute";

/// Atomic inventory-search descriptor. Gateway model projection wraps queries
/// in `items`; that projected schema stays fixed for the whole run.
///
/// `domainCode` and `query` are both optional so either entry point works: the
/// instructions list the capability groups, a group id lists that group's
/// tools, and a query narrows by words. Results never contain schemas; use
/// [`schema_descriptor`] for an exact definition.
pub fn search_descriptor() -> crate::ToolDescriptor {
    crate::ToolDescriptor::new(
        TOOL_SEARCH_ID,
        TOOL_SEARCH_CALL_NAME,
        "framework.tools.search.description",
        serde_json::json!({
            "type": "object", "additionalProperties": false,
            "properties": {
                "domainCode": {"type": "string", "minLength": 1, "maxLength": 128},
                "query": {"type": "string", "minLength": 1, "maxLength": 512},
                "limit": {"type": "integer", "minimum": 1, "maximum": 20}
            },
            "anyOf": [
                {"required": ["domainCode"]},
                {"required": ["query"]}
            ]
        }),
    )
    .with_display_resource(include_str!("tool-display.json"))
    .with_model_display_resource(include_str!("tool-display.json"))
    .with_operation_kind(crate::ToolOperationKind::Query)
}

/// Atomic exact-schema descriptor. Gateway model projection wraps requests in
/// `items`, so one call can fetch several independent definitions.
pub fn schema_descriptor() -> crate::ToolDescriptor {
    crate::ToolDescriptor::new(
        TOOL_SCHEMA_ID,
        TOOL_SCHEMA_CALL_NAME,
        "framework.tools.schema.description",
        serde_json::json!({
            "type": "object", "additionalProperties": false,
            "required": ["tool"],
            "properties": {
                "tool": {"type": "string", "minLength": 1, "maxLength": 256}
            }
        }),
    )
    .with_display_resource(include_str!("tool-display.json"))
    .with_model_display_resource(include_str!("tool-display.json"))
    .with_operation_kind(crate::ToolOperationKind::Query)
}

/// Descriptor of the stable execution gateway tool. Its schema stays fixed
/// for the whole run. Batch contracts live in the discovered inner schemas.
pub fn execute_descriptor() -> crate::ToolDescriptor {
    crate::ToolDescriptor::new(
        TOOL_EXECUTE_ID,
        TOOL_EXECUTE_CALL_NAME,
        "framework.tools.execute.description",
        serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["tool", "arguments"],
            "properties": {
                "tool": {"type": "string", "minLength": 1, "maxLength": 256},
                "arguments": {"type": "object"}
            }
        }),
    )
    .with_display_resource(include_str!("tool-display.json"))
    .with_model_display_resource(include_str!("tool-display.json"))
    .with_operation_kind(crate::ToolOperationKind::Command)
    .with_single_input()
}

/// True when the call name belongs to the stable gateway trio. Hosts use this
/// to keep gateway bindings out of inner-tool projections.
pub fn is_gateway_call_name(call_name: &str) -> bool {
    call_name == TOOL_SEARCH_CALL_NAME
        || call_name == TOOL_SCHEMA_CALL_NAME
        || call_name == TOOL_EXECUTE_CALL_NAME
}

/// True for the three stable gateway descriptors, never for wrapped inner tools.
pub fn is_gateway_descriptor(descriptor: &crate::ToolDescriptor) -> bool {
    matches!(
        (descriptor.id.as_str(), descriptor.call_name.as_str()),
        (TOOL_SEARCH_ID, TOOL_SEARCH_CALL_NAME)
            | (TOOL_SCHEMA_ID, TOOL_SCHEMA_CALL_NAME)
            | (TOOL_EXECUTE_ID, TOOL_EXECUTE_CALL_NAME)
    )
}

/// Run-level allowlist of tool IDs a host may expose directly alongside the
/// gateway trio. The allowlist never registers an executor and never grants
/// permission: it only chooses a direct exposure for tools already admitted
/// into the run's catalog. Empty by default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NativeToolWhitelist(std::collections::BTreeSet<String>);

impl NativeToolWhitelist {
    pub fn new() -> Self {
        Self::default()
    }

    /// Builder form used by run assembly code.
    pub fn with(mut self, tool_id: impl Into<String>) -> Self {
        self.insert(tool_id);
        self
    }

    /// Add one stable descriptor ID. Blank IDs are ignored.
    pub fn insert(&mut self, tool_id: impl Into<String>) -> &mut Self {
        let tool_id = tool_id.into();
        if !tool_id.trim().is_empty() {
            self.0.insert(tool_id);
        }
        self
    }

    pub fn contains(&self, tool_id: &str) -> bool {
        self.0.contains(tool_id)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
}

/// A parsed `tool_execute` envelope: the inner tool's call name plus the
/// arguments object addressed to it.
#[derive(Debug, Clone, PartialEq)]
pub struct GatewayEnvelope {
    pub tool: String,
    pub arguments: Value,
}

impl GatewayEnvelope {
    /// Parse the arguments of a `tool_execute` call.
    ///
    /// The declared schema is `{"tool": string, "arguments": object}`. Parsing
    /// is deliberately lenient about shapes providers produce in practice:
    /// `input`/`args` are accepted as aliases of `arguments`, a JSON-encoded
    /// string is decoded, and a missing `arguments` key tolerates the spread
    /// form `{"tool": "...", ...inner arguments}`.
    pub fn parse(arguments: &Value) -> Result<Self, String> {
        let Value::Object(map) = arguments else {
            return Err("tool_execute arguments must be an object".into());
        };
        let tool = match map.get("tool") {
            Some(Value::String(name)) if !name.trim().is_empty() => name.trim().to_owned(),
            _ => return Err(
                "tool_execute requires a nonempty string \"tool\" field at the top level. Pass {\"tool\":\"call_name\",\"arguments\":{...}} directly; do not wrap this envelope in another arguments object. No tool was executed; correct the envelope and retry.".into()
            ),
        };
        let raw = ["arguments", "input", "args"]
            .iter()
            .find_map(|key| map.get(*key));
        let arguments = match raw {
            None | Some(Value::Null) => {
                let mut spread = map.clone();
                spread.remove("tool");
                for alias in ["arguments", "input", "args"] {
                    spread.remove(alias);
                }
                Value::Object(spread)
            }
            Some(Value::Object(object)) => Value::Object(object.clone()),
            Some(Value::String(encoded)) => serde_json::from_str(encoded)
                .map_err(|e| format!("tool_execute arguments must be a JSON object: {e}"))?,
            Some(_) => return Err("tool_execute arguments must be an object".into()),
        };
        if !arguments.is_object() {
            return Err("tool_execute arguments must be an object".into());
        }
        Ok(Self { tool, arguments })
    }

    /// Rewrite a provider `tool_execute` call into the inner tool's call.
    /// The provider call id and invocation identity are preserved so tool
    /// result messages still pair with the assistant's original call.
    pub fn unwrap_call(&self, call: &crate::ToolCall) -> crate::ToolCall {
        crate::ToolCall {
            invocation_id: call.invocation_id,
            id: call.id.clone(),
            call_name: self.tool.clone(),
            arguments: self.arguments.clone(),
        }
    }
}

/// Presentation helper for protocols that show the model's tool call to a
/// human (AG-UI events, host transcripts, short-term memory blocks): display
/// the inner tool name and arguments instead of the gateway envelope.
///
/// Returns `None` when the call is not a `tool_execute` envelope or the
/// envelope cannot be parsed; callers then present the original call.
pub fn presented_call(call: &crate::ToolCall) -> Option<crate::ToolCall> {
    if call.call_name != TOOL_EXECUTE_CALL_NAME {
        return None;
    }
    GatewayEnvelope::parse(&call.arguments)
        .ok()
        .map(|envelope| envelope.unwrap_call(call))
}

/// One searchable entry of the wrapped inventory: the tool's descriptor plus
/// the host capability group it belongs to, when the host labeled the binding
/// with one. Unlabeled tools stay searchable by query and are simply absent
/// from any `domainCode` listing.
#[derive(Debug, Clone, PartialEq)]
pub struct GatewayInventoryEntry {
    pub descriptor: crate::ToolDescriptor,
    pub domain_code: Option<String>,
    /// Original description, before the execution loop adds batch instructions.
    pub summary_description: Option<String>,
}

impl GatewayInventoryEntry {
    pub fn new(descriptor: crate::ToolDescriptor) -> Self {
        Self {
            descriptor,
            domain_code: None,
            summary_description: None,
        }
    }

    pub fn with_summary_description(mut self, description: impl Into<String>) -> Self {
        self.summary_description = Some(description.into());
        self
    }

    pub fn with_domain_code(mut self, domain_code: impl Into<String>) -> Self {
        self.domain_code = Some(domain_code.into());
        self
    }
}

/// Executor of the inventory-search tool. The entry list is the wrapped
/// inventory the host authorized; hosts normally let the execution loop
/// re-mint this binding with the complete leased catalog so search covers
/// every wrapped tool, not just one plugin's contribution.
pub struct GatewaySearch {
    pub entries: Vec<GatewayInventoryEntry>,
}

/// Compact model-facing discovery entry. Search never carries schemas; fetch
/// them with [`GatewaySchema`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSearchEntry {
    pub call_name: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolSearchMode {
    Summary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename = "toolSearch")]
pub struct ToolSearchResult {
    pub mode: ToolSearchMode,
    pub tools: Vec<ToolSearchEntry>,
    pub matched: usize,
    pub truncated: bool,
}

/// One exact tool's execution-time definition. The schema is the same value
/// admission validates against: a batch wrapper for batch tools, the declared
/// shape for single-operation tools, with local references preserved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename = "toolSchema")]
pub struct ToolSchemaResult {
    pub call_name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GatewaySearchInput {
    domain_code: Option<String>,
    query: Option<String>,
    limit: Option<usize>,
    /// Removed entry point, retained only to return an actionable error.
    #[serde(default)]
    tool: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct GatewaySchemaInput {
    tool: String,
}

const TOOL_SEARCH_LEGACY_ERROR: &str = "tool_search no longer returns tool definitions. Use tool_schema with {\"items\":[{\"tool\":\"<exact call_name>\"}]} to fetch the complete input_schema.";

/// Actionable message for the removed `tool_search {tool}` entry point. The
/// execution loop uses it before schema validation so old calls fail with the
/// replacement syntax instead of a generic validation error.
pub fn tool_search_legacy_error() -> &'static str {
    TOOL_SEARCH_LEGACY_ERROR
}

#[async_trait::async_trait]
impl crate::Tool for GatewaySearch {
    async fn call(
        &self,
        arguments: Value,
        context: &crate::RunContext,
    ) -> Result<crate::ToolOutput, crate::ToolError> {
        let result = self.search_for_locale(
            arguments,
            context.locale.as_deref().unwrap_or("en-US"),
            &|| context.is_cancelled(),
            &|id| context.is_tool_revoked(id),
        )?;
        let data =
            serde_json::to_value(result).map_err(|e| crate::ToolError::Failed(e.to_string()))?;
        let mut output = crate::ToolOutput::text(data.to_string());
        output.structured = Some(data);
        Ok(output)
    }
}

impl GatewaySearch {
    /// Summaries resolve against the authorized, active inventory. Definitions
    /// are not part of this executor; callers must use [`GatewaySchema`].
    pub fn search(
        &self,
        arguments: Value,
        is_cancelled: &dyn Fn() -> bool,
        is_revoked: &dyn Fn(&str) -> bool,
    ) -> Result<ToolSearchResult, crate::ToolError> {
        self.search_for_locale(arguments, "en-US", is_cancelled, is_revoked)
    }

    pub fn search_for_locale(
        &self,
        arguments: Value,
        locale: &str,
        is_cancelled: &dyn Fn() -> bool,
        is_revoked: &dyn Fn(&str) -> bool,
    ) -> Result<ToolSearchResult, crate::ToolError> {
        let fail = |message: &str| crate::ToolError::Failed(message.into());
        let input: GatewaySearchInput = serde_json::from_value(arguments)
            .map_err(|e| crate::ToolError::Failed(e.to_string()))?;
        if is_cancelled() {
            return Err(fail("tool search cancelled"));
        }
        if input.tool.is_some() {
            return Err(fail(TOOL_SEARCH_LEGACY_ERROR));
        }
        let limit = input.limit.unwrap_or(5);
        if !(1..=20).contains(&limit) {
            return Err(fail("invalid query or limit"));
        }
        let domain = input.domain_code.as_deref().map(str::trim);
        if domain.is_some_and(|value| value.is_empty() || value.len() > 128) {
            return Err(fail("invalid domainCode"));
        }
        if input.query.as_ref().is_some_and(|value| value.len() > 512) {
            return Err(fail("invalid query"));
        }
        let terms: Vec<_> = input
            .query
            .as_deref()
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        if domain.is_none() && terms.is_empty() {
            return Err(fail("tool_search requires a nonempty domainCode or query"));
        }
        let (selected, matched) = Self::select(
            &self.entries,
            domain.map(str::to_lowercase).as_deref(),
            &terms,
            limit,
            locale,
            is_cancelled,
            is_revoked,
        )?;
        Ok(ToolSearchResult {
            mode: ToolSearchMode::Summary,
            tools: selected,
            matched,
            truncated: matched > limit,
        })
    }

    fn select(
        entries: &[GatewayInventoryEntry],
        domain: Option<&str>,
        terms: &[String],
        limit: usize,
        locale: &str,
        is_cancelled: &dyn Fn() -> bool,
        is_revoked: &dyn Fn(&str) -> bool,
    ) -> Result<(Vec<ToolSearchEntry>, usize), crate::ToolError> {
        let mut selected = Vec::new();
        let mut matches = 0;
        for entry in entries {
            if is_cancelled() {
                return Err(crate::ToolError::Failed("tool search cancelled".into()));
            }
            let descriptor = &entry.descriptor;
            if is_revoked(&descriptor.id) {
                continue;
            }
            let localized = descriptor.resolve_model_display(locale);
            if domain.is_some_and(|domain| {
                entry
                    .domain_code
                    .as_deref()
                    .map(str::to_lowercase)
                    .as_deref()
                    != Some(domain)
            }) {
                continue;
            }
            let description = if descriptor.model_display.is_some() {
                localized.description.as_str()
            } else {
                entry
                    .summary_description
                    .as_deref()
                    .unwrap_or(&descriptor.description)
            };
            let haystack = format!("{} {} {}", descriptor.id, descriptor.call_name, description)
                .to_lowercase();
            if !terms.iter().all(|term| haystack.contains(term)) {
                continue;
            }
            matches += 1;
            if selected.len() < limit {
                selected.push(ToolSearchEntry {
                    call_name: descriptor.call_name.clone(),
                    description: if description.chars().count() > 512 {
                        format!("{}…", description.chars().take(512).collect::<String>())
                    } else {
                        description.to_owned()
                    },
                });
            }
        }
        Ok((selected, matches))
    }
}

/// Executor of the exact-schema tool. It resolves against the same authorized,
/// active inventory as search, so hidden, revoked or absent tools never leak a
/// definition.
pub struct GatewaySchema {
    pub entries: Vec<GatewayInventoryEntry>,
}

#[async_trait::async_trait]
impl crate::Tool for GatewaySchema {
    async fn call(
        &self,
        arguments: Value,
        context: &crate::RunContext,
    ) -> Result<crate::ToolOutput, crate::ToolError> {
        let result = self.schema_for_locale(
            arguments,
            context.locale.as_deref().unwrap_or("en-US"),
            &|| context.is_cancelled(),
            &|id| context.is_tool_revoked(id),
        )?;
        let data =
            serde_json::to_value(result).map_err(|e| crate::ToolError::Failed(e.to_string()))?;
        let mut output = crate::ToolOutput::text(data.to_string());
        output.structured = Some(data);
        Ok(output)
    }
}

impl GatewaySchema {
    pub fn schema(
        &self,
        arguments: Value,
        is_cancelled: &dyn Fn() -> bool,
        is_revoked: &dyn Fn(&str) -> bool,
    ) -> Result<ToolSchemaResult, crate::ToolError> {
        self.schema_for_locale(arguments, "en-US", is_cancelled, is_revoked)
    }

    pub fn schema_for_locale(
        &self,
        arguments: Value,
        locale: &str,
        is_cancelled: &dyn Fn() -> bool,
        is_revoked: &dyn Fn(&str) -> bool,
    ) -> Result<ToolSchemaResult, crate::ToolError> {
        let fail = |message: &str| crate::ToolError::Failed(message.into());
        if is_cancelled() {
            return Err(fail("tool schema request cancelled"));
        }
        let input: GatewaySchemaInput = serde_json::from_value(arguments)
            .map_err(|e| crate::ToolError::Failed(e.to_string()))?;
        let tool = input.tool.trim();
        if tool.is_empty() || tool.len() > 256 {
            return Err(fail("tool must be a nonempty exact call_name"));
        }
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.descriptor.call_name == tool && !is_revoked(&entry.descriptor.id))
            .ok_or_else(|| {
                fail(
                    "Tool definition unavailable; use tool_search to confirm the exact authorized call_name",
                )
            })?;
        let localized = entry.descriptor.resolve_model_display(locale);
        let description = if entry.descriptor.model_display.is_some() {
            localized.description
        } else {
            entry
                .summary_description
                .as_ref()
                .unwrap_or(&entry.descriptor.description)
                .clone()
        };
        let input_schema = localized
            .model_input_schema
            .unwrap_or(localized.input_schema);
        Ok(ToolSchemaResult {
            call_name: entry.descriptor.call_name.clone(),
            description,
            input_schema,
        })
    }
}

/// Host-owned capability-group labels for gateway discovery.
///
/// The framework never interprets the code: it copies the host's label onto
/// each binding it snapshots into the `tool_search` inventory, so a host can
/// group official, product and plugin tools by its own taxonomy without the
/// framework knowing that taxonomy. Hosts publish one map on the run request
/// (`RunRequest::extensions`, which the run context inherits).
///
/// A key is either a tool descriptor id or its call name; the id wins, because
/// call names can be aliased per run. A binding's own `domain_code` always
/// wins over this map.
#[derive(Debug, Clone, Default)]
pub struct ToolGroupLabels(std::collections::BTreeMap<String, String>);

impl ToolGroupLabels {
    pub fn new() -> Self {
        Self::default()
    }

    /// Label one tool. Blank keys and blank codes are ignored, so hosts can
    /// project an optional catalog field without filtering first.
    pub fn set(&mut self, key: impl Into<String>, group_code: impl Into<String>) -> &mut Self {
        let key = key.into();
        let group_code = group_code.into();
        if !key.trim().is_empty() && !group_code.trim().is_empty() {
            self.0.insert(key, group_code);
        }
        self
    }

    /// Builder form for host setup code.
    pub fn with(mut self, key: impl Into<String>, group_code: impl Into<String>) -> Self {
        self.set(key, group_code);
        self
    }

    /// Group code for a tool, preferring the stable descriptor id.
    pub fn label_for(&self, id: &str, call_name: &str) -> Option<&str> {
        self.0
            .get(id)
            .or_else(|| self.0.get(call_name))
            .map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Defensive executor for the re-minted `tool_execute` binding: the loop
/// unwraps envelopes before dispatch, so this never runs. It exists so a
/// directly dispatched gateway binding fails loudly instead of succeeding.
pub struct GatewayExecute;

#[async_trait::async_trait]
impl crate::Tool for GatewayExecute {
    async fn call(
        &self,
        _: Value,
        _: &crate::RunContext,
    ) -> Result<crate::ToolOutput, crate::ToolError> {
        Err(crate::ToolError::Failed(
            "tool_execute envelopes are unwrapped before dispatch".into(),
        ))
    }
}
