//! Batch-only model contracts over atomic provider implementations.
use crate::{
    AgentError, Content, ContentBlock, ResourceReference, RunId, ToolDescriptor, ToolInputMode,
    ToolOutput,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub const MAX_TOOL_BATCH_ITEMS: usize = 32;

/// Trusted identity of the unified session file reader infrastructure tool.
/// Budget exemptions must key off this identity (from `ToolExecution.tool_id`),
/// never off the shape of an output.
pub const SESSION_FILE_READ_TOOL_ID: &str = "session.file.read";
/// Model-facing call name of the unified session file reader.
pub const SESSION_FILE_READ_CALL_NAME: &str = "session_file_read";

/// True when a trusted tool identity is the unified session file reader.
pub fn is_session_file_read_tool(tool_id: &str) -> bool {
    tool_id == SESSION_FILE_READ_TOOL_ID
}

/// Default model-visible budget for one batch result: 64 KiB.
pub const DEFAULT_BATCH_OUTPUT_BYTES: usize = 64 * 1024;
/// Default model-visible budget for all independent tool results of one step:
/// 128 KiB.
pub const DEFAULT_TURN_OUTPUT_BYTES: usize = 128 * 1024;

/// Byte budget for the model-visible projection of one batch result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchOutputBudget {
    pub max_bytes: usize,
}
impl Default for BatchOutputBudget {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_BATCH_OUTPUT_BYTES,
        }
    }
}
impl BatchOutputBudget {
    pub fn new(max_bytes: usize) -> Self {
        Self { max_bytes }
    }
}

/// Byte budget shared by every independent tool result of one model/tool step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnOutputBudget {
    pub max_bytes: usize,
}
impl Default for TurnOutputBudget {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_TURN_OUTPUT_BYTES,
        }
    }
}
impl TurnOutputBudget {
    pub fn new(max_bytes: usize) -> Self {
        Self { max_bytes }
    }
}

/// True when `output.structured` is already represented in `output.content`:
/// a `ContentBlock::Json` equal to it, a text block equal to it, or text that
/// parses to the same JSON value. Mirrors the model-view dedup in
/// [`tool_batch_output`], so e.g. a `session_file_read` page (content is one
/// `Json` block whose value equals `structured`) is not counted twice.
fn structured_is_wire_visible(output: &ToolOutput) -> bool {
    let Some(structured) = &output.structured else {
        return false;
    };
    output.content.0.iter().any(|block| match block {
        ContentBlock::Json { value } => value == structured,
        ContentBlock::Text { text } => {
            structured.as_str() == Some(text.as_str())
                || serde_json::from_str::<Value>(text).ok().as_ref() == Some(structured)
        }
        _ => false,
    })
}

/// Serialized model-visible size of one top-level tool result. A batch parent
/// renders only its `content` (the `structured` batch payload is not repeated
/// into the model message); an atomic result also counts `structured` unless
/// that payload is already represented in `content` (the authoritative,
/// wire-visible form — see `structured_is_wire_visible`).
pub fn model_output_bytes(output: &ToolOutput, batch: bool) -> usize {
    fn len<T: Serialize>(value: &T) -> usize {
        serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
    }
    let mut bytes =
        len(&output.content).saturating_add(output.result_reference.as_deref().map_or(0, len));
    if !batch && !structured_is_wire_visible(output) {
        bytes = bytes.saturating_add(output.structured.as_ref().map_or(0, len));
    }
    bytes
}

/// Offloads oversized model-visible tool outputs and enforces the batch and
/// per-turn budgets. Implemented by the context/artifact layer (which owns the
/// `ArtifactStore` and session binding); the loop and invoker only depend on
/// this contract so no batch or parallel path can bypass the budget.
#[async_trait]
pub trait ToolOutputBudgetGuard: Send + Sync {
    /// Model-visible byte budget for one batch result. Hosts may configure a
    /// custom value; the default is 64 KiB.
    fn batch_output_budget(&self) -> BatchOutputBudget {
        BatchOutputBudget::default()
    }

    /// Model-visible byte budget for all independent top-level tool results of
    /// one step. Hosts may configure a custom value; the default is 128 KiB.
    fn turn_output_budget(&self) -> TurnOutputBudget {
        TurnOutputBudget::default()
    }

    /// Offload one atomic model-visible tool output when it exceeds the
    /// guard's own per-output threshold. Returns the rewritten output (bounded
    /// preview + `offloaded_output` reference + retrieval hint) or the input
    /// unchanged. Errors are propagated, never silently ignored.
    async fn offload_model_output(
        &self,
        output: ToolOutput,
        session_id: &str,
        cancellation: CancellationToken,
    ) -> Result<ToolOutput, AgentError>;

    /// Enforce `budget` over a batch result built by [`tool_batch_output`].
    /// When its model-visible bytes exceed `budget.max_bytes`, the original
    /// batch and every item are stored as `offloaded_output` artifacts bound to
    /// `session_id`, and the batch is compacted to bounded equal-share previews
    /// carrying per-item and whole-batch references plus retrieval hints.
    /// Returns a `tool_batch_output`-shaped result (its `structured` is the
    /// compacted [`ToolBatchResult`]) so the model message, live events and
    /// durable parent record stay identical.
    async fn enforce_batch_budget(
        &self,
        output: ToolOutput,
        budget: &BatchOutputBudget,
        session_id: &str,
        cancellation: CancellationToken,
    ) -> Result<ToolOutput, AgentError>;

    /// Enforce the cumulative `budget` over the independent top-level outputs
    /// of one tool step. `batch` is parallel to `outputs` and marks batch
    /// parents (whose model message omits `structured`). The largest outputs
    /// are downgraded first until the combined [`model_output_bytes`] fits.
    /// For a batch parent the returned output must remain a
    /// [`tool_batch_output`] result (its `structured` is a [`ToolBatchResult`];
    /// compact the largest items, e.g. by calling the batch guard with a
    /// reduced budget) so the loop can project it back onto item executions.
    /// Atomic outputs are offloaded as a whole. Returns outputs in input order.
    async fn enforce_turn_budget(
        &self,
        outputs: Vec<ToolOutput>,
        batch: &[bool],
        budget: &TurnOutputBudget,
        session_id: &str,
        cancellation: CancellationToken,
    ) -> Result<Vec<ToolOutput>, AgentError>;
}

/// Framework service slot holding the installed [`ToolOutputBudgetGuard`].
#[derive(Clone)]
pub struct ToolOutputBudgetService(pub Arc<dyn ToolOutputBudgetGuard>);

/// True when a [`ToolOutputBudgetGuard`] error only reports that the minimum
/// output envelope cannot be shrunk to the requested target. The loop's
/// structural safety net can still compact such an output; any other guard
/// error (storage, serialization, cancellation) is genuine and must surface.
pub fn is_budget_shrink_error(error: &AgentError) -> bool {
    let message = error.to_string();
    [
        "cannot be reduced",
        "cannot shrink",
        "could not be reduced",
        "could not shrink",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// Shared identity for execution, approval, history and presentation. Provider
/// pairing uses parent_call_id; UI pairing uses parent_invocation_id.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolBatchItem {
    pub invocation_id: RunId,
    pub call_id: String,
    pub parent_call_id: String,
    pub parent_invocation_id: RunId,
    pub index: usize,
}

/// Project the optional narrower model schema without changing the execution
/// mode. Used for non-gateway descriptors that are already model-facing.
pub fn model_tool_descriptor(descriptor: &ToolDescriptor) -> ToolDescriptor {
    let mut result = descriptor.clone();
    if let Some(model_schema) = &descriptor.model_input_schema {
        result.input_schema = model_schema.clone();
        // Mark the descriptor as projected so a second pass cannot replace an
        // existing batch wrapper with the atomic item schema.
        result.model_input_schema = None;
    }
    result
}

/// Project only at the model boundary. Policies and executors keep the original
/// descriptor and receive one item's arguments, never the batch wrapper.
pub fn batch_tool_descriptor(descriptor: &ToolDescriptor) -> ToolDescriptor {
    let mut result = model_tool_descriptor(descriptor);
    if descriptor.input_mode == ToolInputMode::Single {
        return result;
    }
    let mut item_schema = result.input_schema.clone();
    rebase_local_refs(&mut item_schema);
    result.input_schema = json!({
        "type": "object", "additionalProperties": false, "required": ["items"],
        "properties": {"items": {
            "type": "array", "minItems": 1, "maxItems": MAX_TOOL_BATCH_ITEMS,
            "items": item_schema
        }}
    });
    result.description = format!(
        "Batch operation: combine all known independent requests in items (1–{MAX_TOOL_BATCH_ITEMS}); one request also requires an array. Results are in input order with per-item errors. Do not batch requests that depend on earlier results. {}",
        descriptor.description
    );
    result
}

// A schema with its own resource ID retains its local reference scope. Without
// one, fragment references must point to the schema's new location in the wrapper.
fn rebase_local_refs(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if map.contains_key("$id") {
                return;
            }
            for (key, value) in map {
                if matches!(key.as_str(), "$ref" | "$dynamicRef") {
                    if let Some(reference) = value.as_str()
                        && (reference == "#" || reference.starts_with("#/"))
                    {
                        *value =
                            Value::String(format!("#/properties/items/items{}", &reference[1..]));
                    }
                } else if !matches!(key.as_str(), "default" | "examples" | "const" | "enum") {
                    rebase_local_refs(value);
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(rebase_local_refs),
        _ => {}
    }
}

/// Validate the wrapper separately so an invalid item does not discard valid
/// siblings. The runtime validates each item against the original schema.
pub fn tool_batch_items(arguments: &Value) -> Result<&[Value], String> {
    let map = arguments
        .as_object()
        .ok_or("Expected an object with items")?;
    if map.len() != 1 {
        return Err("Batch tools accept only {\"items\":[...]}".into());
    }
    let items = map
        .get("items")
        .and_then(Value::as_array)
        .ok_or("Batch tools require an items array, including for one item")?;
    if items.is_empty() || items.len() > MAX_TOOL_BATCH_ITEMS {
        return Err(format!(
            "items must contain 1–{MAX_TOOL_BATCH_ITEMS} requests"
        ));
    }
    Ok(items)
}

/// Per-item lifecycle. A stopped run distinguishes undispatched work from
/// started work whose outcome cannot be confirmed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ToolBatchStatus {
    Pending,
    Waiting,
    Running,
    Completed,
    Failed,
    NotExecuted,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolBatchItemResult {
    #[serde(flatten)]
    pub identity: ToolBatchItem,
    pub status: ToolBatchStatus,
    /// Original content is retained independently of the structured payload.
    pub content: Content,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_reference: Option<ResourceReference>,
}
impl ToolBatchItemResult {
    pub fn pending(identity: ToolBatchItem, status: ToolBatchStatus) -> Self {
        Self {
            identity,
            status,
            content: Content::default(),
            structured: None,
            is_error: None,
            result_reference: None,
        }
    }
    pub fn finished(identity: ToolBatchItem, output: &ToolOutput) -> Self {
        Self {
            identity,
            status: if output.is_error {
                ToolBatchStatus::Failed
            } else {
                ToolBatchStatus::Completed
            },
            content: output.content.clone(),
            structured: output.structured.clone(),
            is_error: Some(output.is_error),
            result_reference: output.result_reference.as_deref().cloned(),
        }
    }
}

/// Public wire contract, used unchanged by live results and durable history.
/// A discriminator prevents confusing a search tool's own `results` with a batch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolBatchResult {
    pub kind: ToolBatchResultKind,
    pub results: Vec<ToolBatchItemResult>,
    /// Whole-batch `offloaded_output` contract (`{"kind":"offloaded_output","id":"<uuid>"}`)
    /// when a budget breach stored the original batch as one artifact. Absent
    /// for normal or unbudgeted batches; old rows deserialize to `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_ref: Option<Value>,
    /// Retrieval hint for the whole-batch `file_ref`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieval_hint: Option<Value>,
}

/// Replaceable progress, never a final tool result. The call ID is the parent's
/// invocation identity (the same identity used by live cards and history).
pub const TOOL_BATCH_ACTIVITY_TYPE: &str = "framework.tool.batch";
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolBatchSnapshot {
    /// Parent-local durable revision; compare only within the same invocation.
    pub revision: String,
    pub tool_call_id: RunId,
    pub tool_name: String,
    pub arguments: Value,
    pub output: ToolOutput,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ToolBatchResultKind {
    #[serde(rename = "toolBatch")]
    ToolBatch,
}
impl ToolBatchResult {
    pub fn new(items: impl IntoIterator<Item = ToolBatchItemResult>) -> Self {
        let mut results: Vec<_> = items.into_iter().collect();
        results.sort_by_key(|r| r.identity.index);
        Self {
            kind: ToolBatchResultKind::ToolBatch,
            results,
            file_ref: None,
            retrieval_hint: None,
        }
    }
    /// Attach the whole-batch `offloaded_output` contract used when the batch
    /// exceeded its model-visible budget.
    pub fn with_offload(mut self, file_ref: Value, retrieval_hint: Option<Value>) -> Self {
        self.file_ref = Some(file_ref);
        self.retrieval_hint = retrieval_hint;
        self
    }
    /// Validate that an arbitrary JSON value is a batch result.
    pub fn from_value(value: &Value) -> Option<Self> {
        serde_json::from_value(value.clone()).ok()
    }
}

/// Approval presentation uses the same identity as batch results and history.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolApprovalDetails {
    pub tool: String,
    pub parameters: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch: Option<ToolBatchItem>,
}

/// Full wire data for applications, compact content for the model. Only proven
/// duplicate text/JSON is omitted from model text; typed media stays typed.
pub fn tool_batch_output(items: impl IntoIterator<Item = ToolBatchItemResult>) -> ToolOutput {
    tool_batch_output_with_offload(items, None, None)
}

/// Like [`tool_batch_output`], optionally attaching a whole-batch
/// `offloaded_output` contract. `fileRef`/`retrievalHint` appear as top-level
/// keys of the model-content JSON (`{"results":[...],"fileRef":...,"retrievalHint":...}`)
/// and on the structured [`ToolBatchResult`], so model message, live event and
/// durable parent record carry the same whole-batch reference.
pub fn tool_batch_output_with_offload(
    items: impl IntoIterator<Item = ToolBatchItemResult>,
    file_ref: Option<Value>,
    retrieval_hint: Option<Value>,
) -> ToolOutput {
    let batch = ToolBatchResult {
        file_ref,
        retrieval_hint,
        ..ToolBatchResult::new(items)
    };
    let mut attachments = Vec::new();
    let rows: Vec<_> = batch
        .results
        .iter()
        .map(|item| {
            let mut row = json!({"index":item.identity.index,"status":item.status});
            if let Some(error) = item.is_error {
                row["isError"] = json!(error);
            }
            // The model-view result is derived on demand from the retained
            // `structured` payload or `content`; it is no longer persisted as a
            // third copy on `ToolBatchItemResult`.
            let result = derived_model_result(item);
            if let Some(result) = &result {
                row["result"] = result.clone();
            }
            if let Some(reference) = &item.result_reference {
                row["resultReference"] = json!(reference);
            }
            let mut extra = Vec::new();
            let mut media = Vec::new();
            // No content is dropped from the public contract. For model content,
            // compare complete values before deduplication, never merely presence.
            for block in &item.content.0 {
                match block {
                    ContentBlock::Media { .. } | ContentBlock::Resource { .. } => {
                        media.push(block.clone())
                    }
                    ContentBlock::Text { text }
                        if result.as_ref().is_some_and(|value| {
                            value.as_str() == Some(text.as_str())
                                || serde_json::from_str::<Value>(text).ok().as_ref() == Some(value)
                        }) => {}
                    ContentBlock::Json { value } if result.as_ref() == Some(value) => {}
                    _ => extra.push(block.clone()),
                }
            }
            // An unstructured multi-block result already contains the complete text/JSON.
            if item.structured.is_some() && !extra.is_empty() {
                row["content"] = json!(extra);
            }
            if !media.is_empty() {
                row["attachmentCount"] = json!(media.len());
                attachments.push(ContentBlock::Text {
                    text: format!("\nAttachments for batch item {}:\n", item.identity.index),
                });
                attachments.extend(media);
            }
            row
        })
        .collect();
    let mut payload = json!({"results":rows});
    if let Some(file_ref) = &batch.file_ref {
        payload["fileRef"] = file_ref.clone();
    }
    if let Some(retrieval_hint) = &batch.retrieval_hint {
        payload["retrievalHint"] = retrieval_hint.clone();
    }
    let mut output = ToolOutput::text(payload.to_string());
    output.content.0.extend(attachments);
    output.is_error = batch.results.iter().any(|r| {
        r.is_error == Some(true)
            || matches!(
                r.status,
                ToolBatchStatus::Unknown | ToolBatchStatus::NotExecuted
            )
    });
    output.structured = Some(serde_json::to_value(batch).expect("batch serializes"));
    output
}

/// Derive one item's compact model-view value from its retained payload. An
/// explicit `structured` value wins; otherwise plain text content becomes a
/// string and mixed text/JSON content its serialized representation. Pending
/// or media-only items have no textual result value.
fn derived_model_result(item: &ToolBatchItemResult) -> Option<Value> {
    if let Some(structured) = &item.structured {
        return Some(structured.clone());
    }
    let text = Content(
        item.content
            .0
            .iter()
            .filter(|block| matches!(block, ContentBlock::Text { .. } | ContentBlock::Json { .. }))
            .cloned()
            .collect(),
    );
    if text.0.is_empty() {
        return None;
    }
    Some(
        if text
            .0
            .iter()
            .all(|block| matches!(block, ContentBlock::Text { .. }))
        {
            Value::String(text.text())
        } else {
            serde_json::to_value(text).unwrap_or(Value::Null)
        },
    )
}

/// An offloaded hint (`fileRef`/`retrievalHint`) is kept verbatim; other
/// structured payloads only survive compaction while they are small enough not
/// to matter for the budget.
const COMPACT_STRUCTURED_MAX_BYTES: usize = 1024;
const PREVIEW_TRUNCATED_SUFFIX: &str = "\n…[preview truncated]";

fn compactable_structured(value: &Value) -> bool {
    if value.get("fileRef").is_some() || value.get("retrievalHint").is_some() {
        return true;
    }
    serde_json::to_vec(value).is_ok_and(|bytes| bytes.len() <= COMPACT_STRUCTURED_MAX_BYTES)
}

fn preview_text(content: &Content) -> String {
    let mut text = String::new();
    for block in &content.0 {
        match block {
            ContentBlock::Text { text: value } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(value);
            }
            ContentBlock::Json { value } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&value.to_string());
            }
            _ => {}
        }
    }
    text
}

fn truncate_preview(text: &str, allowance: usize) -> String {
    if text.len() <= allowance {
        return text.to_owned();
    }
    let suffix = PREVIEW_TRUNCATED_SUFFIX;
    if allowance <= suffix.len() {
        return String::new();
    }
    let mut end = (allowance - suffix.len()).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut preview = text[..end].to_owned();
    preview.push_str(suffix);
    preview
}

fn compacted_item(
    item: &ToolBatchItemResult,
    allowance: usize,
    keep_media: bool,
    keep_structured: bool,
) -> ToolBatchItemResult {
    let source = preview_text(&item.content);
    let preview = truncate_preview(&source, allowance);
    // Keep pending/media-only items text-free so a rebuilt row matches the
    // pending projection exactly (no fabricated empty `result`).
    let mut blocks = Vec::new();
    if !source.is_empty() {
        blocks.push(ContentBlock::Text { text: preview });
    }
    if keep_media {
        blocks.extend(
            item.content
                .0
                .iter()
                .filter(|block| {
                    matches!(
                        block,
                        ContentBlock::Media { .. } | ContentBlock::Resource { .. }
                    )
                })
                .cloned(),
        );
    }
    ToolBatchItemResult {
        identity: item.identity.clone(),
        status: item.status,
        content: Content(blocks),
        structured: keep_structured
            .then(|| {
                item.structured
                    .as_ref()
                    .filter(|value| compactable_structured(value))
                    .cloned()
            })
            .flatten(),
        is_error: item.is_error,
        result_reference: item.result_reference.clone(),
    }
}

/// Pure, I/O-free batch compaction. If the batch's model-visible bytes are
/// already within `budget.max_bytes`, returns `output` unchanged.
///
/// Otherwise every item keeps its identity, status, `isError`, existing
/// `result_reference`, and any small/offloaded `structured` hint
/// (`fileRef`/`retrievalHint`), while error text and previews are evenly
/// shrunk so the rebuilt [`tool_batch_output`] model content fits the budget.
/// Full `structured` payloads that would repeat results are dropped. The
/// returned output's `structured` is the compact [`ToolBatchResult`], so the
/// model message, live events and durable history stay identical.
///
/// This is also the graceful fallback when no [`ToolOutputBudgetGuard`] is
/// installed: data is truncated rather than silently left unbounded.
pub fn compact_batch_output(output: ToolOutput, budget: &BatchOutputBudget) -> ToolOutput {
    let Some(batch) = output
        .structured
        .as_ref()
        .and_then(|value| serde_json::from_value::<ToolBatchResult>(value.clone()).ok())
    else {
        return output;
    };
    if model_output_bytes(&output, true) <= budget.max_bytes || batch.results.is_empty() {
        return output;
    }
    // Share the budget evenly across items. Account for per-item row overhead
    // by halving the preview allowance until the rebuilt output fits.
    let whole_file_ref = batch.file_ref.clone();
    let whole_retrieval_hint = batch.retrieval_hint.clone();
    let rebuild = |compacted: Vec<ToolBatchItemResult>| {
        tool_batch_output_with_offload(
            compacted,
            whole_file_ref.clone(),
            whole_retrieval_hint.clone(),
        )
    };
    let mut allowance = (budget.max_bytes / batch.results.len()).max(1);
    let mut keep_media = true;
    let mut keep_structured = true;
    for _ in 0..24 {
        let compacted: Vec<_> = batch
            .results
            .iter()
            .map(|item| compacted_item(item, allowance, keep_media, keep_structured))
            .collect();
        let rebuilt = rebuild(compacted);
        if model_output_bytes(&rebuilt, true) <= budget.max_bytes {
            return rebuilt;
        }
        if allowance == 0 {
            if keep_media {
                keep_media = false;
                continue;
            }
            if keep_structured {
                // Last resort: keep the per-item result_reference but drop the
                // JSON hint payloads that do not fit.
                keep_structured = false;
                continue;
            }
            return rebuilt;
        }
        allowance /= 2;
    }
    let compacted: Vec<_> = batch
        .results
        .iter()
        .map(|item| compacted_item(item, 0, false, false))
        .collect();
    rebuild(compacted)
}

/// Pure structural fallback for the per-turn budget: while the combined
/// model-visible size exceeds `budget.max_bytes`, the largest output is
/// downgraded (batch outputs by [`compact_batch_output`], atomic outputs by a
/// truncated text preview with `structured` dropped). No artifacts are stored;
/// install a [`ToolOutputBudgetGuard`] for lossless offloading.
pub fn compact_turn_outputs(
    mut outputs: Vec<ToolOutput>,
    batch: &[bool],
    budget: &TurnOutputBudget,
) -> Vec<ToolOutput> {
    fn is_batch(batch: &[bool], index: usize) -> bool {
        batch.get(index).copied().unwrap_or(false)
    }
    fn total(outputs: &[ToolOutput], batch: &[bool]) -> usize {
        outputs
            .iter()
            .enumerate()
            .fold(0usize, |sum, (index, output)| {
                sum.saturating_add(model_output_bytes(output, is_batch(batch, index)))
            })
    }
    for _ in 0..256 {
        if total(&outputs, batch) <= budget.max_bytes {
            break;
        }
        let Some((index, bytes)) = outputs
            .iter()
            .enumerate()
            .map(|(index, output)| (index, model_output_bytes(output, is_batch(batch, index))))
            .max_by_key(|(_, bytes)| *bytes)
        else {
            break;
        };
        let batch_output = is_batch(batch, index);
        let excess = total(&outputs, batch).saturating_sub(budget.max_bytes);
        let target = bytes.saturating_sub(excess).min(bytes.saturating_sub(1));
        if bytes == 0 {
            break;
        }
        let compacted = if batch_output {
            compact_batch_output(outputs[index].clone(), &BatchOutputBudget::new(target))
        } else {
            let text = preview_text(&outputs[index].content);
            let mut output = outputs[index].clone();
            let mut allowance = target;
            let mut chosen = None;
            for _ in 0..16 {
                output.content = Content(vec![ContentBlock::Text {
                    text: truncate_preview(&text, allowance),
                }]);
                output.structured = None;
                if model_output_bytes(&output, false) < bytes {
                    chosen = Some(output.clone());
                    break;
                }
                if allowance == 0 {
                    break;
                }
                // Halve down to zero so an empty preview (the minimum envelope)
                // remains reachable as the last resort.
                allowance /= 2;
            }
            let Some(chosen) = chosen else {
                break;
            };
            chosen
        };
        let compacted_bytes = model_output_bytes(&compacted, batch_output);
        if compacted_bytes >= bytes {
            break;
        }
        outputs[index] = compacted;
    }
    outputs
}

fn is_batch_attachment_header(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Text { text }
            if text.starts_with("\nAttachments for batch item ") && text.ends_with(":\n")
    )
}

fn clean_batch_presentation_content(content: &Content) -> Content {
    let presented = content.for_presentation();
    let mut kept = Vec::with_capacity(presented.0.len());
    for (idx, block) in presented.0.iter().enumerate() {
        if is_batch_attachment_header(block) {
            let has_attachment = presented.0[idx + 1..]
                .iter()
                .take_while(|next| !is_batch_attachment_header(next))
                .any(|next| {
                    matches!(
                        next,
                        ContentBlock::Media { .. } | ContentBlock::Resource { .. }
                    )
                });
            if !has_attachment {
                continue;
            }
        }
        kept.push(block.clone());
    }
    Content(kept)
}

/// Returns a presentation/history-safe projection of a tool output: retains metadata,
/// resource references, and public URLs while stripping inline base64 and internal
/// deferred-resolution media URIs.
pub fn tool_output_for_presentation(output: &ToolOutput) -> ToolOutput {
    let mut projected = output.clone();
    projected.content = clean_batch_presentation_content(&output.content);
    if let Some(structured) = &output.structured
        && let Ok(mut batch) = serde_json::from_value::<ToolBatchResult>(structured.clone())
    {
        for item in &mut batch.results {
            item.content = clean_batch_presentation_content(&item.content);
        }
        projected.structured = serde_json::to_value(batch).ok();
    }
    projected
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch_identity(index: usize) -> ToolBatchItem {
        ToolBatchItem {
            invocation_id: RunId::new_v4(),
            call_id: format!("call-{index}"),
            parent_call_id: "parent-call".into(),
            parent_invocation_id: RunId::new_v4(),
            index,
        }
    }

    #[test]
    fn session_file_read_identity_is_a_trusted_constant() {
        assert_eq!(SESSION_FILE_READ_TOOL_ID, "session.file.read");
        assert_eq!(SESSION_FILE_READ_CALL_NAME, "session_file_read");
        assert!(is_session_file_read_tool(SESSION_FILE_READ_TOOL_ID));
        // Identity, not a model-supplied call name.
        assert!(!is_session_file_read_tool(SESSION_FILE_READ_CALL_NAME));
        assert!(!is_session_file_read_tool("artifact.read"));
        assert!(!is_session_file_read_tool("filesystem.read_text"));
    }

    #[test]
    fn model_output_bytes_counts_wire_visible_structured_once() {
        let page_value = json!({
            "fileRef": {"kind": "offloaded_output", "id": "00000000-0000-4000-8000-000000000000"},
            "sizeBytes": 200_000u64,
            "offset": 0u64,
            "returnedBytes": 65_536u64,
            "nextOffset": 65_536u64,
            "eof": false,
            "encoding": "utf8",
            "content": "p".repeat(65_536),
        });
        let page = ToolOutput {
            structured: Some(page_value.clone()),
            content: Content(vec![ContentBlock::Json { value: page_value }]),
            ..ToolOutput::default()
        };
        let content_only = serde_json::to_vec(&page.content).unwrap().len();
        assert_eq!(model_output_bytes(&page, false), content_only);
        assert!(model_output_bytes(&page, false) < DEFAULT_TURN_OUTPUT_BYTES);

        // Structured not represented in content is still counted.
        let unrepresented = ToolOutput {
            structured: Some(json!({"payload": "q".repeat(1024)})),
            content: Content(vec![ContentBlock::Text {
                text: "short".into(),
            }]),
            ..ToolOutput::default()
        };
        let content_only = serde_json::to_vec(&unrepresented.content).unwrap().len();
        let structured_only = serde_json::to_vec(unrepresented.structured.as_ref().unwrap())
            .unwrap()
            .len();
        assert_eq!(
            model_output_bytes(&unrepresented, false),
            content_only + structured_only
        );

        // Text that serializes the same JSON value dedupes as well.
        let text_json = ToolOutput {
            structured: Some(json!({"a": 1})),
            content: Content(vec![ContentBlock::Text {
                text: "{\"a\":1}".into(),
            }]),
            ..ToolOutput::default()
        };
        assert_eq!(
            model_output_bytes(&text_json, false),
            serde_json::to_vec(&text_json.content).unwrap().len()
        );

        // Batch parents never count their structured batch payload.
        let batch = tool_batch_output(vec![ToolBatchItemResult::finished(
            batch_identity(0),
            &ToolOutput::text("hello"),
        )]);
        assert_eq!(
            model_output_bytes(&batch, true),
            serde_json::to_vec(&batch.content).unwrap().len()
        );
    }

    #[test]
    fn compact_turn_outputs_can_reach_zero_preview_allowance() {
        // "hello" content serializes to 32 bytes; a 30-byte budget forces the
        // preview allowance below the truncation suffix and down to an empty
        // preview (the minimum envelope). With the old `.max(1)` the loop could
        // never reach allowance == 0.
        let output = ToolOutput::text("hello");
        let original = model_output_bytes(&output, false);
        assert!(original > 30);

        let compacted =
            compact_turn_outputs(vec![output.clone()], &[false], &TurnOutputBudget::new(30));
        let after = model_output_bytes(&compacted[0], false);
        assert!(
            after < original,
            "must shrink below the original: {after} vs {original}"
        );
        assert!(
            after <= 30,
            "empty preview envelope fits a 30-byte budget: {after}"
        );
        assert!(compacted[0].content.text().is_empty());
        assert!(compacted[0].structured.is_none());

        // A budget smaller than the minimum envelope is best effort, terminates,
        // and reaches the empty preview directly through target == 0.
        let tiny = compact_turn_outputs(vec![output.clone()], &[false], &TurnOutputBudget::new(0));
        assert!(model_output_bytes(&tiny[0], false) < original);
        assert!(tiny[0].content.text().is_empty());
    }

    #[test]
    fn old_batch_item_json_with_result_deserializes_and_derives_model_view() {
        let identity = batch_identity(3);
        let old = json!({
            "invocationId": identity.invocation_id,
            "callId": identity.call_id,
            "parentCallId": identity.parent_call_id,
            "parentInvocationId": identity.parent_invocation_id,
            "index": identity.index,
            "status": "Completed",
            "content": [{"type": "text", "text": "hello world"}],
            "result": "old persisted duplicate result",
            "isError": false
        });
        let item: ToolBatchItemResult =
            serde_json::from_value(old).expect("old rows with a result field must deserialize");
        assert_eq!(item.identity, identity);
        assert_eq!(item.is_error, Some(false));
        assert!(item.structured.is_none());
        // The removed field is not reserialized.
        let serialized = serde_json::to_value(&item).unwrap();
        assert!(serialized.get("result").is_none());
        // Model view derives from content: one copy, no old duplicate string.
        let output = tool_batch_output(vec![item]);
        let text = output.content.text();
        assert!(text.contains("hello world"));
        assert!(!text.contains("old persisted duplicate result"));

        // Structured-backed old row: content is the same JSON value; the model
        // message must not repeat the structured payload twice.
        let structured = json!({"answer": 42});
        let old = json!({
            "invocationId": identity.invocation_id,
            "callId": identity.call_id,
            "parentCallId": identity.parent_call_id,
            "parentInvocationId": identity.parent_invocation_id,
            "index": identity.index,
            "status": "Completed",
            "content": [{"type": "json", "value": structured}],
            "structured": structured,
            "result": structured,
            "isError": false
        });
        let item: ToolBatchItemResult = serde_json::from_value(old).unwrap();
        let output = tool_batch_output(vec![item]);
        let text = output.content.text();
        assert_eq!(
            text.matches("answer").count(),
            1,
            "structured payload repeated: {text}"
        );
        let batch = ToolBatchResult::from_value(output.structured.as_ref().unwrap()).unwrap();
        assert_eq!(batch.results.len(), 1);
        assert_eq!(batch.results[0].structured, Some(structured));
    }

    #[test]
    fn shrink_errors_are_distinguished_from_genuine_guard_errors() {
        assert!(is_budget_shrink_error(&AgentError::Run(
            "batch output cannot be reduced to the 65536 byte budget".into()
        )));
        assert!(is_budget_shrink_error(&AgentError::Run(
            "turn output budget cannot shrink the largest output".into()
        )));
        assert!(!is_budget_shrink_error(&AgentError::Run(
            "artifact store write failed".into()
        )));
        assert!(!is_budget_shrink_error(&AgentError::Cancelled));
    }
}
