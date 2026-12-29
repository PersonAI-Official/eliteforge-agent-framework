//! Capability-scoped artifact offloading, deferred media hydration, and bounded reads.
//! The host supplies an ArtifactStore (and optional SessionLifecycleStore) via plugins.

use std::{
    collections::HashSet,
    io::Write,
    sync::{Arc, OnceLock},
};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use eliteforge_agent_core::{
    AgentError, BatchOutputBudget, ChatRequest, ChatResponse, Content, ContentBlock,
    FILE_READ_CALL_NAME, FILE_READ_TOOL_ID, FileFormatDecoder, MediaContent, MediaSource,
    MediaSourceResolver, MediaSourceResolverPlugin, ModelError, ModelInvocationContext,
    ModelMiddleware, ModelMiddlewarePlugin, ModelNext, Plugin, PluginContext, PluginError,
    PluginReadyContext, ResourceReference, RunContext, SessionLifecycleStore,
    SessionLifecycleStoreService, StateError, ToolBatchItemResult, ToolBatchResult,
    ToolBatchStatus, ToolError, ToolInvocationContext, ToolMiddleware, ToolMiddlewarePlugin,
    ToolNext, ToolOutput, ToolOutputBudgetGuard, ToolOutputBudgetService, ToolProviderPlugin,
    TurnOutputBudget, artifact_access_granted, compact_batch_output, model_output_bytes,
    tool_batch_output_with_offload,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const TOOL_OUTPUT_MIME: &str = "application/vnd.eliteforge-agent-framework.tool-output+json";
pub const TOOL_OUTPUT_OFFLOAD_PLUGIN_ID: &str = "framework.context.artifact-offload";

/// Default approximate token bound paired with the 64 KiB byte threshold.
pub const DEFAULT_OFFLOAD_MAX_TOKENS: usize = 16 * 1024;

pub use eliteforge_agent_context_contracts::{
    ArtifactChunk, ArtifactError, ArtifactId, ArtifactMetadata, ArtifactStore, ArtifactStorePlugin,
    ArtifactStoreService, SessionAutoArtifactQuota,
};
pub use eliteforge_agent_core::AuthorizedArtifactSessions;

struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn check_cancelled(token: &CancellationToken) -> Result<(), ArtifactError> {
    if token.is_cancelled() {
        Err(ArtifactError::Cancelled)
    } else {
        Ok(())
    }
}

/// Configuration for automatic tool output offloading and lazy media hydration.
#[derive(Debug, Clone)]
pub struct ToolOutputOffloadConfig {
    pub text_threshold_bytes: usize,
    pub preview_bytes: usize,
    /// Approximate token bound checked alongside `text_threshold_bytes`; output
    /// exceeding either bound is offloaded. `0` disables the token bound.
    /// Defaults to 16 384 tokens, matching 64 KiB of ASCII at ~4 bytes per token.
    pub max_tokens: usize,
    /// Minimum decoded byte size before inline `MediaSource::Base64` blocks offload to `ArtifactStore`.
    /// `Some(0)` offloads all inline Base64 blocks; `None` disables media offloading.
    pub media_threshold_bytes: Option<usize>,
    /// Primary unified session file reader identity used in retrieval hints.
    pub session_file_read_tool_id: String,
    pub session_file_read_call_name: String,
    /// Legacy `artifact_read` identity, kept as a hidden alias.
    pub read_tool_id: String,
    pub read_tool_call_name: String,
    pub excluded_tools: HashSet<String>,
    /// Per-session FIFO quota for automatically offloaded artifacts.
    pub auto_artifact_quota: SessionAutoArtifactQuota,
    /// Model-visible byte budget applied to one batch result.
    pub batch_output_budget: BatchOutputBudget,
    /// Model-visible byte budget shared by the top-level outputs of one step.
    pub turn_output_budget: TurnOutputBudget,
}

impl Default for ToolOutputOffloadConfig {
    fn default() -> Self {
        Self {
            text_threshold_bytes: 64 * 1024,
            preview_bytes: 4 * 1024,
            max_tokens: DEFAULT_OFFLOAD_MAX_TOKENS,
            media_threshold_bytes: Some(0),
            session_file_read_tool_id: FILE_READ_TOOL_ID.into(),
            session_file_read_call_name: FILE_READ_CALL_NAME.into(),
            read_tool_id: String::new(),
            read_tool_call_name: String::new(),
            excluded_tools: HashSet::new(),
            auto_artifact_quota: SessionAutoArtifactQuota::default(),
            batch_output_budget: BatchOutputBudget::default(),
            turn_output_budget: TurnOutputBudget::default(),
        }
    }
}

/// Offloads oversized non-media outputs and ephemeral inline Base64 media blocks
/// to `ArtifactStore`, while preserving zero-copy `local-media:` and public URLs.
pub struct ToolOutputOffloader {
    store: Arc<dyn ArtifactStore>,
    lifecycle: Option<Arc<dyn SessionLifecycleStore>>,
    threshold_bytes: usize,
    preview_bytes: usize,
    max_tokens: usize,
    media_threshold_bytes: Option<usize>,
    session_file_read_tool_id: String,
    session_file_read_call_name: String,
    excluded_tools: HashSet<String>,
    auto_artifact_quota: SessionAutoArtifactQuota,
    batch_output_budget: BatchOutputBudget,
    turn_output_budget: TurnOutputBudget,
}

impl ToolOutputOffloader {
    pub fn new(
        store: Arc<dyn ArtifactStore>,
        threshold_bytes: usize,
        preview_bytes: usize,
    ) -> Result<Self, ArtifactError> {
        Self::with_config(
            store,
            ToolOutputOffloadConfig {
                text_threshold_bytes: threshold_bytes,
                preview_bytes,
                ..ToolOutputOffloadConfig::default()
            },
        )
    }

    pub fn with_config(
        store: Arc<dyn ArtifactStore>,
        config: ToolOutputOffloadConfig,
    ) -> Result<Self, ArtifactError> {
        if config.text_threshold_bytes == 0 || config.preview_bytes > config.text_threshold_bytes {
            return Err(ArtifactError::InvalidLimits(
                "offload threshold must be positive and preview <= threshold",
            ));
        }
        let mut excluded_tools = config.excluded_tools;
        for reader_id in [&config.read_tool_id, &config.session_file_read_tool_id] {
            if !reader_id.trim().is_empty() {
                excluded_tools.insert(reader_id.clone());
            }
        }
        Ok(Self {
            store,
            lifecycle: None,
            threshold_bytes: config.text_threshold_bytes,
            preview_bytes: config.preview_bytes,
            max_tokens: config.max_tokens,
            media_threshold_bytes: config.media_threshold_bytes,
            session_file_read_tool_id: config.session_file_read_tool_id,
            session_file_read_call_name: config.session_file_read_call_name,
            excluded_tools,
            auto_artifact_quota: config.auto_artifact_quota,
            batch_output_budget: config.batch_output_budget,
            turn_output_budget: config.turn_output_budget,
        })
    }

    pub fn with_lifecycle(mut self, lifecycle: Arc<dyn SessionLifecycleStore>) -> Self {
        self.lifecycle = Some(lifecycle);
        self
    }

    pub fn with_media_threshold_bytes(mut self, threshold_bytes: Option<usize>) -> Self {
        self.media_threshold_bytes = threshold_bytes;
        self
    }

    pub fn with_auto_artifact_quota(mut self, quota: SessionAutoArtifactQuota) -> Self {
        self.auto_artifact_quota = quota;
        self
    }

    pub fn excluding_tool(mut self, tool_id: impl Into<String>) -> Self {
        self.excluded_tools.insert(tool_id.into());
        self
    }

    async fn store_and_attach(
        &self,
        bytes: Vec<u8>,
        session_id: Option<&str>,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        let session = session_id.filter(|session| !session.trim().is_empty());
        // Text/batch automatic turnover is quota-managed: single tool overflow,
        // batch spillover and turn-budget spillover consume the per-session
        // FIFO `SessionAutoArtifactQuota`. (Inline media uses
        // `store_plain_and_attach` instead and is never counted/evicted by the
        // text quota.) Stores without quota support fall back to `put`.
        let metadata = match session {
            Some(session) => {
                self.store
                    .put_auto_overflow(
                        bytes,
                        session,
                        self.auto_artifact_quota,
                        cancellation.clone(),
                    )
                    .await?
            }
            None => self.store.put(bytes, cancellation.clone()).await?,
        };
        if let (Some(lifecycle), Some(session)) = (&self.lifecycle, session) {
            match lifecycle
                .attach_artifact(session, metadata.id.as_str(), true)
                .await
            {
                Ok(()) | Err(StateError::NotFound) => {}
                Err(err) => {
                    let _ = self.store.remove(&metadata.id, cancellation).await;
                    return Err(ArtifactError::Worker(format!(
                        "failed to attach artifact {} to session {}: {err}",
                        metadata.id, session
                    )));
                }
            }
        }
        Ok(metadata)
    }

    /// Store an inline-media artifact through the ordinary `put` path and attach
    /// it (owned) to the session. Media is deliberately **not** part of the
    /// text `SessionAutoArtifactQuota` FIFO pool: quota eviction of old text
    /// outputs can never evict a media artifact, and media bytes/files do not
    /// consume the quota.
    async fn store_plain_and_attach(
        &self,
        bytes: Vec<u8>,
        session_id: Option<&str>,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        let metadata = self.store.put(bytes, cancellation.clone()).await?;
        let session = session_id.filter(|session| !session.trim().is_empty());
        if let (Some(lifecycle), Some(session)) = (&self.lifecycle, session) {
            match lifecycle
                .attach_artifact(session, metadata.id.as_str(), true)
                .await
            {
                Ok(()) | Err(StateError::NotFound) => {}
                Err(err) => {
                    let _ = self.store.remove(&metadata.id, cancellation).await;
                    return Err(ArtifactError::Worker(format!(
                        "failed to attach media artifact {} to session {}: {err}",
                        metadata.id, session
                    )));
                }
            }
        }
        Ok(metadata)
    }

    pub async fn offload_for_session(
        &self,
        output: &mut ToolOutput,
        session_id: Option<&str>,
        cancellation: CancellationToken,
    ) -> Result<Vec<ArtifactMetadata>, ArtifactError> {
        self.offload_with_tool(output, None, session_id, cancellation)
            .await
    }

    async fn offload_with_tool(
        &self,
        output: &mut ToolOutput,
        source_tool_id: Option<&str>,
        session_id: Option<&str>,
        cancellation: CancellationToken,
    ) -> Result<Vec<ArtifactMetadata>, ArtifactError> {
        check_cancelled(&cancellation)?;
        // Already offloaded outputs are idempotent: a second budget pass (or the
        // middleware plus the budget guard) must not create nested artifacts.
        if is_offloaded_output(output) {
            return Ok(Vec::new());
        }
        sanitize_untrusted_deferred_media(output, source_tool_id);
        let mut stored = Vec::new();

        // Channel A: Offload inline Base64 media to artifact:<uuid>, skipping local-media: and public URLs.
        if let Some(media_threshold) = self.media_threshold_bytes {
            for block in &mut output.content.0 {
                enum Action {
                    Keep,
                    ReplaceUri(String),
                    DropInvalid(&'static str),
                }
                let action = match block {
                    ContentBlock::Media { media } => match &media.source {
                        MediaSource::Base64(encoded) => {
                            let payload = encoded
                                .strip_prefix("data:")
                                .and_then(|rest| rest.split_once(";base64,"))
                                .map_or(encoded.as_str(), |(_, data)| data);
                            match STANDARD.decode(payload) {
                                Ok(bytes) if bytes.is_empty() => {
                                    Action::DropInvalid("empty base64 media payload")
                                }
                                Ok(bytes) if bytes.len() < media_threshold => Action::Keep,
                                Ok(bytes) if bytes.len() > self.store.max_artifact_bytes() => {
                                    return Err(ArtifactError::TooLarge);
                                }
                                Ok(bytes) => {
                                    // Inline media is explicitly NOT part of
                                    // the text auto-artifact quota pool.
                                    let metadata = self
                                        .store_plain_and_attach(
                                            bytes,
                                            session_id,
                                            cancellation.clone(),
                                        )
                                        .await?;
                                    let uri = format!(
                                        "{}{}",
                                        MediaSource::ARTIFACT_URI_PREFIX,
                                        metadata.id
                                    );
                                    stored.push(metadata);
                                    Action::ReplaceUri(uri)
                                }
                                Err(_) => Action::DropInvalid("invalid base64 media payload"),
                            }
                        }
                        _ => Action::Keep,
                    },
                    _ => Action::Keep,
                };
                match action {
                    Action::Keep => {}
                    Action::ReplaceUri(uri) => {
                        if let ContentBlock::Media { media } = block {
                            media.source = MediaSource::Url(uri);
                        }
                    }
                    Action::DropInvalid(reason) => {
                        if let ContentBlock::Media { media } = block {
                            *block = ContentBlock::Text {
                                text: omitted_media_text(media, reason),
                            };
                        }
                    }
                }
            }
        }

        // Channel B: measure the model-visible non-media content only. Some
        // tools mirror the same payload in `structured`, so it is measured only
        // when there are no non-media content blocks at all — never both.
        let non_media_refs: Vec<&ContentBlock> = output
            .content
            .0
            .iter()
            .filter(|block| !matches!(block, ContentBlock::Media { .. }))
            .collect();
        let measure_structured = non_media_refs.is_empty() && output.structured.is_some();
        let mut counter = BoundedBuffer::collecting(self.threshold_bytes);
        let measured = if measure_structured {
            serde_json::to_writer(&mut counter, &output.structured)
        } else {
            serde_json::to_writer(&mut counter, &non_media_refs)
        };
        let over_budget = match measured {
            Ok(()) => {
                counter.exceeded
                    || (self.max_tokens > 0
                        && approximate_token_count(&counter.bytes) > self.max_tokens)
            }
            Err(_) if counter.exceeded => true,
            Err(error) => return Err(ArtifactError::Serialization(error)),
        };
        if !over_budget {
            return Ok(stored);
        }

        let metadata = self
            .rewrite_as_offloaded_output(output, session_id, cancellation)
            .await?;
        stored.push(metadata);
        Ok(stored)
    }

    /// Replace `output` with the bounded `offloaded_output` contract and store
    /// its full JSON serialization in the artifact store. Callers decide when
    /// this applies (threshold, batch or turn budget); this always offloads.
    async fn rewrite_as_offloaded_output(
        &self,
        output: &mut ToolOutput,
        session_id: Option<&str>,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        let mut buffer = BoundedBuffer::collecting(self.store.max_artifact_bytes());
        if let Err(error) = serde_json::to_writer(&mut buffer, &*output) {
            return if buffer.exceeded {
                Err(ArtifactError::TooLarge)
            } else {
                Err(ArtifactError::Serialization(error))
            };
        }
        let preview = content_preview(&output.content, self.preview_bytes);
        let preserved_media: Vec<ContentBlock> = output
            .content
            .0
            .iter()
            .filter(|block| matches!(block, ContentBlock::Media { .. }))
            .cloned()
            .collect();
        let metadata = self
            .store_and_attach(buffer.bytes, session_id, cancellation)
            .await?;
        let reference = offloaded_resource_reference(&metadata);
        let file_ref = offloaded_file_ref(&metadata.id);
        let retrieval_hint = self.retrieval_hint(&file_ref);
        let contract = json!({
            "fileRef": file_ref,
            "sizeBytes": metadata.size_bytes,
            "retrievalHint": retrieval_hint,
        });
        output.structured = Some(contract.clone());
        output.result_reference = Some(Box::new(reference.clone()));
        let mut next_content = vec![
            ContentBlock::Text {
                text: format!(
                    "Tool output ({} bytes) exceeded the inline limit and was stored as an offloaded_output. Preview:\n{}\nCall {} with fileRef={} and offset=0; continue with offset=nextOffset until eof.",
                    metadata.size_bytes, preview, self.session_file_read_call_name, file_ref,
                ),
            },
            ContentBlock::Json { value: contract },
            ContentBlock::Resource {
                resource: reference,
            },
        ];
        next_content.extend(preserved_media);
        output.content = next_content.into();
        Ok(metadata)
    }

    fn retrieval_hint(&self, file_ref: &Value) -> Value {
        json!({
            "tool": self.session_file_read_call_name,
            "toolId": self.session_file_read_tool_id,
            "arguments": {
                "fileRef": file_ref.clone(),
                "offset": 0,
                "maxBytes": crate::file_read::DEFAULT_FILE_READ_MAX_BYTES,
            },
            "description": format!(
                "Call {} with this fileRef; continue with offset=nextOffset until eof.",
                self.session_file_read_call_name
            ),
        })
    }

    pub async fn offload(
        &self,
        output: &mut ToolOutput,
        cancellation: CancellationToken,
    ) -> Result<Option<ArtifactMetadata>, ArtifactError> {
        let stored = self.offload_for_session(output, None, cancellation).await?;
        Ok(stored.into_iter().last())
    }
}

/// True when `output.structured` is the compact `offloaded_output` contract:
/// an `offloaded_output` `fileRef`, plus `sizeBytes` and `retrievalHint`.
///
/// A `session_file_read` page also carries a `fileRef` (the source artifact)
/// and `sizeBytes`, but it has page fields (`offset`/`returnedBytes`/`content`)
/// rather than `retrievalHint`, so it is not mistaken for an already-offloaded
/// output and still participates in turn-budget shrinking.
fn is_offloaded_output(output: &ToolOutput) -> bool {
    let Some(structured) = output.structured.as_ref() else {
        return false;
    };
    structured
        .get("fileRef")
        .and_then(|file_ref| file_ref.get("kind"))
        .and_then(Value::as_str)
        == Some("offloaded_output")
        && structured
            .get("fileRef")
            .and_then(|file_ref| file_ref.get("id"))
            .and_then(Value::as_str)
            .is_some()
        && structured.get("sizeBytes").is_some()
        && structured.get("retrievalHint").is_some()
}

/// An item already carries our compact offload contract.
fn item_has_offload_contract(item: &ToolBatchItemResult) -> bool {
    let Some(structured) = item.structured.as_ref() else {
        return false;
    };
    structured
        .get("fileRef")
        .and_then(|file_ref| file_ref.get("kind"))
        .and_then(Value::as_str)
        == Some("offloaded_output")
        && structured.get("sizeBytes").is_some()
        && structured.get("retrievalHint").is_some()
}

fn is_file_ref(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    match object.get("kind").and_then(Value::as_str) {
        Some("offloaded_output") => object.get("id").and_then(Value::as_str).is_some(),
        Some("session_attachment") => object
            .get("attachmentCode")
            .and_then(Value::as_str)
            .is_some(),
        _ => false,
    }
}

/// Classification of the file references an already-finished item owns.
///
/// `top_level` marks the item's own `structured.fileRef` (an earlier atomic
/// offload contract or a tool reference) as opposed to a nested capture
/// reference such as `command_exec` `stdout.fileCapture.fileRef`. `Multiple`
/// means more than one distinct nested reference exists, so the item cannot be
/// represented by a single reused reference without losing one of them.
#[derive(Debug, Clone, PartialEq)]
enum ItemFileRef {
    None,
    Single {
        file_ref: Value,
        size_bytes: Option<u64>,
        top_level: bool,
    },
    Multiple,
}

/// Collect distinct nested file references inside arbitrary structured JSON.
/// `offloaded_output` references are preferred; `session_attachment` is
/// accepted as a fallback. The nearest `sizeBytes`/`savedBytes`/`capturedBytes`
/// hint is carried along, and identical references (for example stdout and
/// stderr sharing one capture) are deduplicated by JSON value. The scan
/// short-circuits as soon as a second distinct reference appears.
fn find_nested_file_refs_in_value(value: &Value, offloaded_only: bool) -> ItemFileRef {
    fn walk(
        value: &Value,
        offloaded_only: bool,
        inherited_size: Option<u64>,
        refs: &mut Vec<(Value, Option<u64>)>,
    ) -> bool {
        match value {
            Value::Object(map) => {
                let is_ref = match map.get("kind").and_then(Value::as_str) {
                    Some("offloaded_output") => map.get("id").and_then(Value::as_str).is_some(),
                    Some("session_attachment") if !offloaded_only => {
                        map.get("attachmentCode").and_then(Value::as_str).is_some()
                    }
                    _ => false,
                };
                let local_size = ["sizeBytes", "savedBytes", "capturedBytes", "size_bytes"]
                    .iter()
                    .find_map(|key| map.get(*key).and_then(Value::as_u64))
                    .or(inherited_size);
                if is_ref {
                    let candidate = Value::Object(map.clone());
                    if let Some(existing) = refs.iter_mut().find(|(known, _)| *known == candidate) {
                        if existing.1.is_none() {
                            existing.1 = local_size;
                        }
                        return true;
                    }
                    refs.push((candidate, local_size));
                    // `false` means another distinct reference was already
                    // found, so the caller can short-circuit as `Multiple`.
                    return refs.len() < 2;
                }
                map.values()
                    .all(|child| walk(child, offloaded_only, local_size, refs))
            }
            Value::Array(items) => items
                .iter()
                .all(|child| walk(child, offloaded_only, inherited_size, refs)),
            _ => true,
        }
    }

    let mut refs = Vec::new();
    walk(value, offloaded_only, None, &mut refs);
    match refs.len() {
        0 => ItemFileRef::None,
        1 => {
            let (file_ref, size_bytes) = refs.pop().expect("checked length");
            ItemFileRef::Single {
                file_ref,
                size_bytes,
                top_level: false,
            }
        }
        _ => ItemFileRef::Multiple,
    }
}

/// The file reference(s) an item already owns: a top-level `fileRef` (prior
/// atomic offload or tool reference) or nested references inside `structured`
/// (for example command capture output). Reusing a single reference needs no
/// new artifact; multiple distinct nested references must keep the whole item.
fn find_nested_file_refs(item: &ToolBatchItemResult) -> ItemFileRef {
    let Some(structured) = item.structured.as_ref() else {
        return ItemFileRef::None;
    };
    if let Some(file_ref) = structured.get("fileRef")
        && is_file_ref(file_ref)
    {
        let size_bytes = structured
            .get("sizeBytes")
            .and_then(Value::as_u64)
            .or_else(|| structured.get("savedBytes").and_then(Value::as_u64));
        return ItemFileRef::Single {
            file_ref: file_ref.clone(),
            size_bytes,
            top_level: true,
        };
    }
    // Prefer offloaded_output captures anywhere in the payload; only fall back
    // to session_attachment references when no offloaded capture exists.
    let offloaded = find_nested_file_refs_in_value(structured, true);
    if matches!(offloaded, ItemFileRef::None) {
        find_nested_file_refs_in_value(structured, false)
    } else {
        offloaded
    }
}

fn offloaded_file_ref(id: &ArtifactId) -> Value {
    json!({"kind": "offloaded_output", "id": id.as_str()})
}

fn offloaded_resource_reference(metadata: &ArtifactMetadata) -> ResourceReference {
    ResourceReference {
        uri: format!("{}{}", MediaSource::ARTIFACT_URI_PREFIX, metadata.id),
        mime_type: Some(TOOL_OUTPUT_MIME.into()),
        name: Some("Original tool output".into()),
        size_bytes: Some(metadata.size_bytes),
    }
}

/// Manifest published as the whole-batch artifact when the original batch
/// output is too large to store byte-for-byte. It lists every item's identity,
/// status and (when offloaded) its `offloaded_output` `fileRef`/`sizeBytes`.
fn batch_offload_manifest(items: &[ToolBatchItemResult]) -> Value {
    let entries: Vec<Value> = items
        .iter()
        .map(|item| {
            let mut entry = json!({
                "index": item.identity.index,
                "status": item.status,
                "isError": item.is_error,
            });
            if let Some(structured) = &item.structured
                && let Some(file_ref) = structured.get("fileRef").cloned()
            {
                entry["fileRef"] = file_ref;
                if let Some(size_bytes) = structured.get("sizeBytes").cloned() {
                    entry["sizeBytes"] = size_bytes;
                }
            }
            entry
        })
        .collect();
    json!({
        "kind": "batch_offload_manifest",
        "manifest": true,
        "note": "The full original batch output exceeded the artifact store size limit, so this whole-batch artifact is a manifest, not the batch payload. Each completed or failed item is available via its fileRef (a per-item offloaded_output artifact or the item's existing file reference); read it with session_file_read. Pending, running, not-executed or unknown items were not offloaded.",
        "itemCount": items.len(),
        "items": entries,
    })
}

fn content_text(content: &Content) -> String {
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

/// Longest prefix of `text` that is valid UTF-8 and at most `budget` bytes.
fn utf8_head_len(text: &str, budget: usize) -> usize {
    let mut end = text.len().min(budget);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Start of the longest suffix of `text` that is valid UTF-8 and at most
/// `budget` bytes.
fn utf8_tail_start(text: &str, budget: usize) -> usize {
    let mut start = text.len().saturating_sub(budget);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    start
}

/// Bounded head + tail text preview used by generic offloaded outputs.
///
/// Text that fits within `limit` is returned unchanged. Budgets below 64 bytes
/// (or too small to hold the omission marker and a meaningful body) fall back
/// to a UTF-8-safe pure head prefix. Otherwise the preview keeps roughly 40%
/// head and 60% tail around a `\n…[N bytes omitted]…\n` marker whose count is
/// the exact number of omitted bytes, and the returned string never exceeds
/// `limit` bytes.
fn head_tail_preview_str(text: &str, limit: usize) -> String {
    let total_len = text.len();
    if total_len <= limit {
        return text.to_owned();
    }
    if limit < 64 {
        return text[..utf8_head_len(text, limit)].to_owned();
    }
    let marker_reserve = format!("\n…[{total_len} bytes omitted]…\n").len();
    let body_budget = limit.saturating_sub(marker_reserve);
    if body_budget < 16 {
        return text[..utf8_head_len(text, limit)].to_owned();
    }
    let head_budget = body_budget.saturating_mul(2) / 5;
    let tail_budget = body_budget - head_budget;
    let head = &text[..utf8_head_len(text, head_budget)];
    let tail = &text[utf8_tail_start(text, tail_budget)..];
    let omitted = total_len - head.len() - tail.len();
    let preview = format!("{head}\n…[{omitted} bytes omitted]…\n{tail}");
    debug_assert!(
        preview.len() <= limit,
        "head+tail preview must stay within the byte limit"
    );
    preview
}

fn truncate_preview_text(text: &str, allowance: usize) -> String {
    if text.len() <= allowance {
        return text.to_owned();
    }
    if allowance >= 64 {
        return head_tail_preview_str(text, allowance);
    }
    const SUFFIX: &str = "\n…[preview truncated]";
    if allowance <= SUFFIX.len() {
        return String::new();
    }
    let mut end = allowance - SUFFIX.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut preview = String::with_capacity(end + SUFFIX.len());
    preview.push_str(&text[..end]);
    preview.push_str(SUFFIX);
    preview
}

/// Gracefully shrink an already-offloaded atomic output toward `target`
/// model-visible bytes while keeping its `fileRef`/`sizeBytes` contract and
/// resource reference. This is best-effort: the caller never errors merely
/// because the minimum envelope cannot reach `target`.
///
/// When even the minimal envelope (contract + result reference + empty text)
/// exceeds `target`, the duplicate `retrievalHint` payload is reduced to a
/// `null` marker (the key stays, so later budget passes still recognize the
/// output as already offloaded and never create another artifact), and the
/// content preview is trimmed to whatever remains.
fn shrink_offloaded_output(mut output: ToolOutput, target: usize) -> ToolOutput {
    let text = content_text(&output.content);
    let overhead = {
        let mut probe = output.clone();
        probe.content = Content::default();
        model_output_bytes(&probe, false)
    };
    if overhead <= target {
        output.content = Content(vec![ContentBlock::Text {
            text: truncate_preview_text(&text, target.saturating_sub(overhead)),
        }]);
        return output;
    }
    if let Some(structured) = output.structured.as_mut()
        && let Some(object) = structured.as_object_mut()
        && object
            .get("retrievalHint")
            .is_some_and(|hint| !hint.is_null())
    {
        object.insert("retrievalHint".to_owned(), Value::Null);
    }
    let overhead = {
        let mut probe = output.clone();
        probe.content = Content::default();
        model_output_bytes(&probe, false)
    };
    output.content = Content(vec![ContentBlock::Text {
        text: truncate_preview_text(&text, target.saturating_sub(overhead)),
    }]);
    output
}

impl ToolOutputOffloader {
    /// Offload one item of a `ToolBatchResult` as its own artifact, returning a
    /// bounded preview plus a small `offloaded_output` contract.
    ///
    /// The stored `ToolOutput` carries the complete original payload: `content`
    /// (including all Media/Resource blocks), `structured`, and
    /// `result_reference`. The replacement keeps the preview text, preserves
    /// the original Media/Resource blocks alongside it (the shared
    /// `compact_batch_output` pass drops them only as a last resort), and
    /// keeps the original `result_reference` when the tool supplied one.
    async fn offload_batch_item(
        &self,
        item: ToolBatchItemResult,
        session_id: &str,
        cancellation: CancellationToken,
    ) -> Result<ToolBatchItemResult, AgentError> {
        let mut view = ToolOutput::text(item.content.clone());
        view.is_error = item.is_error.unwrap_or(false);
        view.structured = item.structured.clone();
        view.result_reference = item.result_reference.clone().map(Box::new);
        let mut buffer = BoundedBuffer::collecting(self.store.max_artifact_bytes());
        if let Err(error) = serde_json::to_writer(&mut buffer, &view) {
            return Err(AgentError::Run(if buffer.exceeded {
                ArtifactError::TooLarge.to_string()
            } else {
                ArtifactError::Serialization(error).to_string()
            }));
        }
        let metadata = self
            .store_and_attach(buffer.bytes, Some(session_id), cancellation)
            .await
            .map_err(|error| AgentError::Run(error.to_string()))?;
        let preview = content_preview(&item.content, self.preview_bytes);
        let file_ref = offloaded_file_ref(&metadata.id);
        let contract = json!({
            "fileRef": file_ref,
            "sizeBytes": metadata.size_bytes,
            "retrievalHint": self.retrieval_hint(&file_ref),
        });
        let mut content = vec![ContentBlock::Text {
            text: format!(
                "Tool output ({} bytes) exceeded the batch budget and was stored as an offloaded_output. Preview:\n{}",
                metadata.size_bytes, preview
            ),
        }];
        content.extend(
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
        // Preserve the tool's own result reference. Only when there was none
        // does the item point at the offloaded artifact; the structured
        // `fileRef` is always the authoritative handle either way.
        let result_reference = item
            .result_reference
            .clone()
            .or_else(|| Some(offloaded_resource_reference(&metadata)));
        Ok(ToolBatchItemResult {
            identity: item.identity,
            status: item.status,
            content: Content(content),
            structured: Some(contract),
            is_error: item.is_error,
            result_reference,
        })
    }

    /// Channel-B style threshold check used to decide whether an individual
    /// batch item's own inline payload would have been offloaded on its own.
    fn exceeds_offload_threshold(&self, output: &ToolOutput) -> bool {
        let non_media_refs: Vec<&ContentBlock> = output
            .content
            .0
            .iter()
            .filter(|block| !matches!(block, ContentBlock::Media { .. }))
            .collect();
        let measure_structured = non_media_refs.is_empty() && output.structured.is_some();
        let mut counter = BoundedBuffer::collecting(self.threshold_bytes);
        let measured = if measure_structured {
            serde_json::to_writer(&mut counter, &output.structured)
        } else {
            serde_json::to_writer(&mut counter, &non_media_refs)
        };
        match measured {
            Ok(()) => {
                counter.exceeded
                    || (self.max_tokens > 0
                        && approximate_token_count(&counter.bytes) > self.max_tokens)
            }
            Err(_) => counter.exceeded,
        }
    }

    fn item_exceeds_single_output_threshold(&self, item: &ToolBatchItemResult) -> bool {
        let mut view = ToolOutput::text(item.content.clone());
        view.is_error = item.is_error.unwrap_or(false);
        view.structured = item.structured.clone();
        view.result_reference = item.result_reference.clone().map(Box::new);
        self.exceeds_offload_threshold(&view)
    }

    /// Replace one finished item with a bounded preview plus a small fileRef
    /// contract while reusing an existing reference (item artifact, nested
    /// capture reference or the shared whole-batch artifact). No artifact is
    /// created here; the original payload remains in the whole-batch artifact.
    fn apply_item_contract(
        &self,
        item: &mut ToolBatchItemResult,
        file_ref: Value,
        size_bytes: Option<u64>,
        retrieval_hint: Value,
        whole_batch: bool,
    ) {
        let preview = content_preview(&item.content, self.preview_bytes);
        let mut text = if whole_batch {
            "Tool output exceeded the batch budget; the complete batch was stored as an offloaded_output. Item preview:\n".to_owned()
        } else {
            "Tool output exceeded the batch budget and was stored as an offloaded_output. Preview:\n".to_owned()
        };
        text.push_str(&preview);
        let mut content = vec![ContentBlock::Text { text }];
        content.extend(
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
        let mut contract = json!({
            "fileRef": file_ref,
            "retrievalHint": retrieval_hint,
        });
        if let Some(size_bytes) = size_bytes {
            contract["sizeBytes"] = json!(size_bytes);
        }
        item.content = Content(content);
        item.structured = Some(contract);
    }

    async fn force_offload_output(
        &self,
        mut output: ToolOutput,
        session_id: &str,
        cancellation: CancellationToken,
    ) -> Result<ToolOutput, AgentError> {
        // Run the normal media-sanitizing/threshold pass first so inline
        // Base64 is handled by the shared channel rather than baked into the
        // artifact; if that already offloaded the output, stop there.
        self.offload_for_session(&mut output, Some(session_id), cancellation.clone())
            .await
            .map_err(|error| AgentError::Run(error.to_string()))?;
        if is_offloaded_output(&output) {
            return Ok(output);
        }
        self.rewrite_as_offloaded_output(&mut output, Some(session_id), cancellation)
            .await
            .map_err(|error| AgentError::Run(error.to_string()))?;
        Ok(output)
    }
}

#[async_trait]
impl ToolOutputBudgetGuard for ToolOutputOffloader {
    async fn offload_model_output(
        &self,
        mut output: ToolOutput,
        session_id: &str,
        cancellation: CancellationToken,
    ) -> Result<ToolOutput, AgentError> {
        // NOTE: page-shaped results are not special-cased here. The engine only
        // skips this call for the trusted `session_file_read` tool identity, so
        // a page that is actually part of a budget pass can still be bounded.
        self.offload_for_session(&mut output, Some(session_id), cancellation)
            .await
            .map_err(|error| AgentError::Run(error.to_string()))?;
        Ok(output)
    }

    fn batch_output_budget(&self) -> BatchOutputBudget {
        self.batch_output_budget
    }

    fn turn_output_budget(&self) -> TurnOutputBudget {
        self.turn_output_budget
    }

    async fn enforce_batch_budget(
        &self,
        output: ToolOutput,
        budget: &BatchOutputBudget,
        session_id: &str,
        cancellation: CancellationToken,
    ) -> Result<ToolOutput, AgentError> {
        if model_output_bytes(&output, true) <= budget.max_bytes {
            return Ok(output);
        }
        let Some(batch) = output
            .structured
            .as_ref()
            .and_then(ToolBatchResult::from_value)
        else {
            // Best effort: not a batch result, still never fail on shape.
            return Ok(compact_batch_output(output, budget));
        };
        // Whole-batch artifact: on the first breach try to store the ORIGINAL
        // full batch output once. Later passes reuse the existing top-level
        // fileRef instead of creating a second whole-batch artifact.
        let mut needs_manifest = false;
        let mut whole_size: Option<u64> = None;
        let mut whole_contract: Option<(Value, Option<Value>)> = match batch.file_ref.clone() {
            Some(file_ref) => {
                if let Some(id) = file_ref
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|raw| ArtifactId::parse(raw).ok())
                    && let Ok(chunk) = self.store.read(&id, 0, 1, cancellation.clone()).await
                {
                    whole_size = Some(chunk.metadata.size_bytes);
                }
                let hint = batch
                    .retrieval_hint
                    .clone()
                    .or_else(|| Some(self.retrieval_hint(&file_ref)));
                Some((file_ref, hint))
            }
            None => {
                let mut buffer = BoundedBuffer::collecting(self.store.max_artifact_bytes());
                match serde_json::to_writer(&mut buffer, &output) {
                    Ok(()) => match self
                        .store_and_attach(buffer.bytes, Some(session_id), cancellation.clone())
                        .await
                    {
                        Ok(metadata) => {
                            whole_size = Some(metadata.size_bytes);
                            let file_ref = offloaded_file_ref(&metadata.id);
                            let hint = self.retrieval_hint(&file_ref);
                            Some((file_ref, Some(hint)))
                        }
                        // Oversized batches fall back to a small manifest built
                        // after the items are handled. Other storage failures
                        // still propagate.
                        Err(ArtifactError::TooLarge) => {
                            needs_manifest = true;
                            None
                        }
                        Err(error) => return Err(AgentError::Run(error.to_string())),
                    },
                    Err(_) if buffer.exceeded => {
                        needs_manifest = true;
                        None
                    }
                    Err(error) => {
                        return Err(AgentError::Run(
                            ArtifactError::Serialization(error).to_string(),
                        ));
                    }
                }
            }
        };
        let shared = if needs_manifest {
            None
        } else {
            whole_contract.clone()
        };
        // Process finished items. Reuse an existing item reference when it is
        // unambiguous: a top-level contract, or a single nested reference
        // such as command_exec `stdout.fileCapture.fileRef` outside manifest
        // mode. Multiple distinct nested references (or any nested reference
        // in manifest mode) store the whole item so every fileRef and its
        // exitCode/status stay recoverable. Items with no reference only
        // create a per-item artifact when their own inline payload would have
        // exceeded the single-output threshold, when there is no whole-batch
        // artifact to point at, or in manifest mode. Everything else shares
        // the whole-batch fileRef: a 16/32-item batch creates one artifact,
        // not one per item. Pending/running/not-executed/unknown items are
        // never given an artifact; the whole-batch artifact or manifest still
        // records them.
        let mut items = batch.results;
        for item in &mut items {
            if !matches!(
                item.status,
                ToolBatchStatus::Completed | ToolBatchStatus::Failed
            ) {
                continue;
            }
            if item_has_offload_contract(item) {
                continue;
            }
            match find_nested_file_refs(item) {
                ItemFileRef::Single {
                    file_ref,
                    size_bytes,
                    top_level: true,
                } => {
                    // The item already owns a top-level offload contract or
                    // tool reference: always reuse it, including in manifest
                    // mode.
                    let hint = self.retrieval_hint(&file_ref);
                    self.apply_item_contract(item, file_ref, size_bytes, hint, false);
                    continue;
                }
                ItemFileRef::Single {
                    file_ref,
                    size_bytes,
                    top_level: false,
                } if !needs_manifest => {
                    // A single nested capture reference can be reused directly
                    // while the whole batch also has an artifact to fall back
                    // on; no new artifact is needed.
                    let hint = self.retrieval_hint(&file_ref);
                    self.apply_item_contract(item, file_ref, size_bytes, hint, false);
                    continue;
                }
                // Multiple distinct nested references (for example command
                // stdout and stderr captures), or a nested reference in
                // manifest mode where there is no whole-batch payload to hold
                // the item's other metadata: store the whole item so every
                // fileRef, exitCode and status stays recoverable.
                ItemFileRef::Multiple
                | ItemFileRef::Single {
                    top_level: false, ..
                } => {
                    let taken = item.clone();
                    *item = self
                        .offload_batch_item(taken, session_id, cancellation.clone())
                        .await?;
                    continue;
                }
                ItemFileRef::None => {}
            }
            if needs_manifest || self.item_exceeds_single_output_threshold(item) {
                let taken = item.clone();
                *item = self
                    .offload_batch_item(taken, session_id, cancellation.clone())
                    .await?;
                continue;
            }
            if let Some((whole_ref, whole_hint)) = &shared {
                let hint = whole_hint
                    .clone()
                    .unwrap_or_else(|| self.retrieval_hint(whole_ref));
                self.apply_item_contract(item, whole_ref.clone(), whole_size, hint, true);
            } else {
                // No whole contract and no manifest: preserve the item payload
                // in its own artifact rather than dropping it.
                let taken = item.clone();
                *item = self
                    .offload_batch_item(taken, session_id, cancellation.clone())
                    .await?;
            }
        }
        if needs_manifest {
            // The original batch could not be stored byte-for-byte (its
            // serialized size exceeds the artifact store limit). Publish a
            // small manifest listing every item's status and file reference
            // instead, so budget enforcement still succeeds and the
            // whole-batch fileRef stays resolvable.
            let manifest = batch_offload_manifest(&items);
            let bytes = serde_json::to_vec(&manifest).map_err(|error| {
                AgentError::Run(ArtifactError::Serialization(error).to_string())
            })?;
            let metadata = self
                .store_and_attach(bytes, Some(session_id), cancellation.clone())
                .await
                .map_err(|error| AgentError::Run(error.to_string()))?;
            let file_ref = offloaded_file_ref(&metadata.id);
            let hint = self.retrieval_hint(&file_ref);
            whole_contract = Some((file_ref, Some(hint)));
        }
        let Some((whole_ref, whole_hint)) = whole_contract else {
            return Err(AgentError::Run(
                "batch budget guard could not publish a whole-batch artifact or manifest".into(),
            ));
        };
        // Equal-share preview compaction; rebuilds keep the top-level whole
        // batch contract and each item's fileRef/retrievalHint. Best effort:
        // if the minimum envelope still exceeds the budget, the engine's
        // structural safety net handles the residual.
        let rebuilt = tool_batch_output_with_offload(items, Some(whole_ref), whole_hint);
        Ok(compact_batch_output(rebuilt, budget))
    }

    async fn enforce_turn_budget(
        &self,
        outputs: Vec<ToolOutput>,
        batch: &[bool],
        budget: &TurnOutputBudget,
        session_id: &str,
        cancellation: CancellationToken,
    ) -> Result<Vec<ToolOutput>, AgentError> {
        let is_batch = |index: usize| batch.get(index).copied().unwrap_or(false);
        let total = |outputs: &[ToolOutput]| -> usize {
            outputs
                .iter()
                .enumerate()
                .fold(0usize, |sum, (index, output)| {
                    sum.saturating_add(model_output_bytes(output, is_batch(index)))
                })
        };
        let mut outputs = outputs;
        let mut blocked = vec![false; outputs.len()];
        for _ in 0..4096 {
            let current = total(&outputs);
            if current <= budget.max_bytes {
                return Ok(outputs);
            }
            let candidate = outputs
                .iter()
                .enumerate()
                .filter(|(index, _)| !blocked[*index])
                .map(|(index, output)| (index, model_output_bytes(output, is_batch(index))))
                .filter(|(_, bytes)| *bytes > 0)
                .max_by_key(|(_, bytes)| *bytes);
            let Some((index, before)) = candidate else {
                // Nothing left that can shrink: best effort (the engine's
                // structural safety net compacts any residual overshoot).
                return Ok(outputs);
            };
            // Equal-share target keeps the reduction gradual across several
            // large outputs instead of shrinking one to near zero.
            let share = ((budget.max_bytes as u128).saturating_mul(before as u128)
                / (current as u128).max(1)) as usize;
            let target = share.max(256).min(before.saturating_sub(1).max(256));
            if is_batch(index) {
                // The batch guard is best effort and never errors merely
                // because the minimum envelope cannot reach `target`; a real
                // storage error still propagates.
                let attempt = self
                    .enforce_batch_budget(
                        outputs[index].clone(),
                        &BatchOutputBudget::new(target),
                        session_id,
                        cancellation.clone(),
                    )
                    .await?;
                let attempt = if model_output_bytes(&attempt, true) < before {
                    attempt
                } else {
                    compact_batch_output(attempt, &BatchOutputBudget::new(target))
                };
                if model_output_bytes(&attempt, true) < before {
                    outputs[index] = attempt;
                    continue;
                }
                blocked[index] = true;
                continue;
            }
            let offloaded = if is_offloaded_output(&outputs[index]) {
                outputs[index].clone()
            } else {
                self.force_offload_output(outputs[index].clone(), session_id, cancellation.clone())
                    .await?
            };
            let shrunk = shrink_offloaded_output(offloaded, target);
            if model_output_bytes(&shrunk, false) < before {
                outputs[index] = shrunk;
                continue;
            }
            blocked[index] = true;
        }
        Ok(outputs)
    }
}

/// Dependency-free approximate token count for serialized UTF-8 content.
///
/// ASCII text is estimated at four bytes per token, while each non-ASCII
/// scalar counts as one token. Dense CJK text therefore reaches the token
/// bound before the byte bound, while ordinary ASCII text does not trip the
/// default token bound before the default 64 KiB byte threshold.
pub fn approximate_token_count(bytes: &[u8]) -> usize {
    let text = String::from_utf8_lossy(bytes);
    let ascii = text.bytes().filter(u8::is_ascii).count();
    let non_ascii = text
        .chars()
        .filter(|character| !character.is_ascii())
        .count();
    ascii.div_ceil(4).saturating_add(non_ascii)
}

/// Total byte length of the `Text` blocks that make up a content preview.
fn content_preview_len(content: &Content) -> usize {
    content.0.iter().fold(0usize, |total, block| match block {
        ContentBlock::Text { text } => total.saturating_add(text.len()),
        _ => total,
    })
}

/// UTF-8-safe prefix of the concatenated `Text` blocks, at most `budget`
/// bytes, without building the whole concatenation first.
fn content_preview_head(content: &Content, budget: usize) -> String {
    let mut head = String::new();
    for block in &content.0 {
        let ContentBlock::Text { text } = block else {
            continue;
        };
        let remaining = budget.saturating_sub(head.len());
        if remaining == 0 {
            break;
        }
        if text.len() <= remaining {
            head.push_str(text);
        } else {
            let end = utf8_head_len(text, remaining);
            head.push_str(&text[..end]);
            break;
        }
    }
    head
}

/// UTF-8-safe suffix of the concatenated `Text` blocks, at most `budget`
/// bytes, scanning from the end without building the whole concatenation.
fn content_preview_tail(content: &Content, budget: usize) -> String {
    let mut pieces: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for block in content.0.iter().rev() {
        let ContentBlock::Text { text } = block else {
            continue;
        };
        let remaining = budget.saturating_sub(used);
        if remaining == 0 {
            break;
        }
        if text.len() <= remaining {
            pieces.push(text.as_str());
            used += text.len();
        } else {
            let start = utf8_tail_start(text, remaining);
            pieces.push(&text[start..]);
            used += text.len() - start;
            break;
        }
    }
    pieces.reverse();
    let mut tail = String::with_capacity(used);
    for piece in pieces {
        tail.push_str(piece);
    }
    tail
}

/// Preview for a tool output's `Text` blocks. Mirrors
/// [`head_tail_preview_str`] (40% head + exact omission marker + 60% tail) but
/// walks the blocks from both ends instead of concatenating the full text.
/// Only `Text` blocks participate, matching the previous behavior.
fn content_preview(content: &Content, limit: usize) -> String {
    let total_len = content_preview_len(content);
    if total_len <= limit {
        let mut text = String::with_capacity(total_len);
        for block in &content.0 {
            if let ContentBlock::Text { text: value } = block {
                text.push_str(value);
            }
        }
        return text;
    }
    if limit < 64 {
        return content_preview_head(content, limit);
    }
    let marker_reserve = format!("\n…[{total_len} bytes omitted]…\n").len();
    let body_budget = limit.saturating_sub(marker_reserve);
    if body_budget < 16 {
        return content_preview_head(content, limit);
    }
    let head_budget = body_budget.saturating_mul(2) / 5;
    let tail_budget = body_budget - head_budget;
    let head = content_preview_head(content, head_budget);
    let tail = content_preview_tail(content, tail_budget);
    let omitted = total_len - head.len() - tail.len();
    let preview = format!("{head}\n…[{omitted} bytes omitted]…\n{tail}");
    debug_assert!(
        preview.len() <= limit,
        "head+tail content preview must stay within the byte limit"
    );
    preview
}

struct BoundedBuffer {
    bytes: Vec<u8>,
    size: usize,
    limit: usize,
    collect: bool,
    exceeded: bool,
}
impl BoundedBuffer {
    fn counting(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            size: 0,
            limit,
            collect: false,
            exceeded: false,
        }
    }
    fn collecting(limit: usize) -> Self {
        Self {
            collect: true,
            ..Self::counting(limit)
        }
    }
}
impl Write for BoundedBuffer {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.len() > self.limit - self.size {
            self.exceeded = true;
            return Err(std::io::Error::other("artifact byte limit exceeded"));
        }
        self.size += data.len();
        if self.collect {
            self.bytes.extend_from_slice(data);
        }
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn sanitize_untrusted_deferred_media(output: &mut ToolOutput, source_tool_id: Option<&str>) {
    let Some(tool_id) = source_tool_id else {
        return;
    };
    for block in &mut output.content.0 {
        let ContentBlock::Media { media } = block else {
            continue;
        };
        let Some(uri) = media.source.deferred_uri() else {
            continue;
        };
        let allowed_local = uri.starts_with(MediaSource::LOCAL_MEDIA_URI_PREFIX)
            && matches!(tool_id, "media.read_image" | "media.read_pdf");
        if !allowed_local {
            let reason = if uri.starts_with(MediaSource::ARTIFACT_URI_PREFIX) {
                "unauthorized artifact media reference"
            } else {
                "unauthorized local-media reference"
            };
            *block = ContentBlock::Text {
                text: omitted_media_text(media, reason),
            };
        }
    }
}

#[async_trait]
impl ToolMiddleware for ToolOutputOffloader {
    async fn intercept(
        &self,
        context: &ToolInvocationContext<'_>,
        next: ToolNext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let mut output = next.run().await?;
        if self.excluded_tools.contains(&context.descriptor.id) {
            return Ok(output);
        }
        {
            let token = CancellationToken::new();
            let _cancel_on_drop = CancelOnDrop(token.clone());
            let session_id = context.run.session_id.as_str();
            tokio::select! {
                biased;
                _ = context.run.cancelled() => {
                    token.cancel();
                    return Err(ToolError::Failed("artifact offload cancelled".into()));
                }
                result = self.offload_with_tool(
                    &mut output,
                    Some(context.descriptor.id.as_str()),
                    Some(session_id),
                    token.clone(),
                ) => {
                    result.map_err(|e| ToolError::Failed(e.to_string()))?;
                }
            }
        }
        Ok(output)
    }
}

/// Resolve the effective session lifecycle store for one run. The framework
/// injects `Arc<dyn SessionLifecycleStore>` into run extensions; hosts may also
/// insert the `SessionLifecycleStoreService` newtype. Falls back to the plugin
/// slot when neither is present.
pub(crate) fn run_lifecycle(
    run: &RunContext,
    fallback: Option<&Arc<dyn SessionLifecycleStore>>,
) -> Option<Arc<dyn SessionLifecycleStore>> {
    if let Some(service) = run.extensions.get::<SessionLifecycleStoreService>() {
        return Some(service.0.clone());
    }
    if let Some(lifecycle) = run.extensions.get::<Arc<dyn SessionLifecycleStore>>() {
        return Some((*lifecycle).clone());
    }
    fallback.cloned()
}

pub(crate) const ARTIFACT_NOT_FOUND: &str = "artifact does not exist in this store or has expired";

/// Resolves `artifact:<uuid>` media URIs back into bytes from `ArtifactStore`.
///
/// Reads are authorized against the run's own session and any trusted
/// [`AuthorizedArtifactSessions`] extension; without a lifecycle store every
/// read is denied (fail-closed) with the same message as a missing artifact.
#[derive(Clone)]
pub struct ArtifactMediaResolver {
    store: Arc<dyn ArtifactStore>,
    lifecycle: Option<Arc<dyn SessionLifecycleStore>>,
}

impl ArtifactMediaResolver {
    pub fn new(store: Arc<dyn ArtifactStore>) -> Self {
        Self {
            store,
            lifecycle: None,
        }
    }

    pub fn with_lifecycle(mut self, lifecycle: Arc<dyn SessionLifecycleStore>) -> Self {
        self.lifecycle = Some(lifecycle);
        self
    }
}

#[async_trait]
impl MediaSourceResolver for ArtifactMediaResolver {
    fn supports(&self, uri: &str) -> bool {
        uri.starts_with(MediaSource::ARTIFACT_URI_PREFIX)
    }

    async fn resolve(&self, uri: &str, run: &RunContext) -> Result<Vec<u8>, AgentError> {
        let raw_id = uri
            .strip_prefix(MediaSource::ARTIFACT_URI_PREFIX)
            .ok_or_else(|| AgentError::Run(format!("unsupported artifact media uri: {uri}")))?;
        let id = ArtifactId::parse(raw_id)
            .map_err(|e| AgentError::Run(format!("invalid artifact media id: {e}")))?;
        let Some(lifecycle) = run_lifecycle(run, self.lifecycle.as_ref()) else {
            return Err(AgentError::Run(ARTIFACT_NOT_FOUND.into()));
        };
        if !artifact_access_granted(run, lifecycle.as_ref(), id.as_str()).await {
            return Err(AgentError::Run(ARTIFACT_NOT_FOUND.into()));
        }
        read_full_artifact(&*self.store, &id, run).await
    }
}

async fn read_full_artifact(
    store: &dyn ArtifactStore,
    id: &ArtifactId,
    run: &RunContext,
) -> Result<Vec<u8>, AgentError> {
    let token = CancellationToken::new();
    let _cancel_on_drop = CancelOnDrop(token.clone());
    let max_total = store.max_artifact_bytes();
    let chunk_size = store.max_read_bytes().max(1);
    let mut offset = 0u64;
    let mut out = Vec::new();
    loop {
        if run.is_cancelled() {
            token.cancel();
            return Err(AgentError::Cancelled);
        }
        let chunk = tokio::select! {
            biased;
            _ = run.cancelled() => {
                token.cancel();
                return Err(AgentError::Cancelled);
            }
            res = store.read(id, offset, chunk_size, token.clone()) => {
                res.map_err(|e| AgentError::Run(format!("artifact read failed: {e}")))?
            }
        };
        if out.len().saturating_add(chunk.bytes.len()) > max_total {
            return Err(AgentError::Run(
                "artifact exceeds configured max bytes".into(),
            ));
        }
        out.extend_from_slice(&chunk.bytes);
        if chunk.eof() || chunk.bytes.is_empty() {
            break;
        }
        offset = chunk.next_offset();
    }
    Ok(out)
}

fn omitted_media_text(media: &MediaContent, reason: &str) -> String {
    let label = media
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| format!("{name} ({})", media.mime_type))
        .unwrap_or_else(|| media.mime_type.clone());
    format!("[Media unavailable: {label} — {reason}]")
}

/// Scheduling bridge middleware that delegates deferred and inline media hydration
/// to the active `framework.media-hydrator` extension implementation. When no
/// hydrator pack is active, internal deferred URIs are safely downgraded to text
/// notices so they are never sent verbatim to model APIs.
#[derive(Clone, Default)]
pub struct MediaHydrator {
    resolvers: Arc<OnceLock<Vec<Arc<dyn MediaSourceResolver>>>>,
    hydrator: Arc<OnceLock<Option<Arc<dyn eliteforge_agent_core::MediaHydrator>>>>,
}

impl MediaHydrator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_resolvers(resolvers: Vec<Arc<dyn MediaSourceResolver>>) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(resolvers);
        Self {
            resolvers: Arc::new(cell),
            hydrator: Arc::new(OnceLock::new()),
        }
    }

    pub fn set_resolvers(&self, resolvers: Vec<Arc<dyn MediaSourceResolver>>) {
        let _ = self.resolvers.set(resolvers);
    }

    pub fn set_hydrator(&self, hydrator: Option<Arc<dyn eliteforge_agent_core::MediaHydrator>>) {
        let _ = self.hydrator.set(hydrator);
    }
}

#[async_trait]
impl ModelMiddleware for MediaHydrator {
    async fn intercept(
        &self,
        mut request: ChatRequest,
        context: &ModelInvocationContext<'_>,
        next: ModelNext<'_>,
    ) -> Result<ChatResponse, ModelError> {
        let resolvers = self.resolvers.get().map(Vec::as_slice).unwrap_or(&[]);
        let active_hydrator = self.hydrator.get().and_then(Option::as_ref);
        if let Some(hydrator) = active_hydrator {
            let byte_limit_override = request
                .extensions
                .get::<eliteforge_agent_core::PayloadByteLimitOverride>()
                .or_else(|| {
                    context
                        .run
                        .extensions
                        .get::<eliteforge_agent_core::PayloadByteLimitOverride>()
                });
            let hydration_ctx = eliteforge_agent_core::MediaHydrationContext {
                model: context.model,
                descriptor: next.descriptor,
                run: context.run,
                resolvers,
                byte_limit_override: byte_limit_override.as_deref(),
            };
            hydrator.hydrate(&mut request, &hydration_ctx).await?;
        } else {
            for message in &mut request.messages {
                if !message.content.has_media() {
                    continue;
                }
                for block in &mut message.content.0 {
                    let ContentBlock::Media { media } = block else {
                        continue;
                    };
                    if media.source.deferred_uri().is_some() {
                        *block = ContentBlock::Text {
                            text: omitted_media_text(
                                media,
                                "no media hydrator capability pack is active",
                            ),
                        };
                    }
                }
            }
        }
        next.run(request, context).await
    }
}

struct LateBoundToolOffloader {
    offloader_slot: Arc<OnceLock<Arc<ToolOutputOffloader>>>,
}

#[async_trait]
impl ToolMiddleware for LateBoundToolOffloader {
    async fn intercept(
        &self,
        context: &ToolInvocationContext<'_>,
        next: ToolNext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        let Some(offloader) = self.offloader_slot.get() else {
            return next.run().await;
        };
        offloader.intercept(context, next).await
    }
}

struct LateBoundArtifactMediaResolver {
    store_slot: Arc<OnceLock<Arc<dyn ArtifactStore>>>,
    lifecycle_slot: Arc<OnceLock<Arc<dyn SessionLifecycleStore>>>,
}

#[async_trait]
impl MediaSourceResolver for LateBoundArtifactMediaResolver {
    fn supports(&self, uri: &str) -> bool {
        uri.starts_with(MediaSource::ARTIFACT_URI_PREFIX)
    }

    async fn resolve(&self, uri: &str, run: &RunContext) -> Result<Vec<u8>, AgentError> {
        let store = self
            .store_slot
            .get()
            .ok_or_else(|| AgentError::Run("artifact store is not installed".into()))?;
        let mut resolver = ArtifactMediaResolver::new(store.clone());
        if let Some(lifecycle) = self.lifecycle_slot.get().cloned() {
            resolver = resolver.with_lifecycle(lifecycle);
        }
        resolver.resolve(uri, run).await
    }
}

/// Framework plugin wiring automatic tool output offloading,
/// `session_file_read` (+ hidden `artifact_read` alias), `ArtifactMediaResolver`,
/// and `MediaHydrator` across any installation order.
pub struct ToolOutputOffloadPlugin {
    config: ToolOutputOffloadConfig,
    store_slot: Arc<OnceLock<Arc<dyn ArtifactStore>>>,
    lifecycle_slot: Arc<OnceLock<Arc<dyn SessionLifecycleStore>>>,
    offloader_slot: Arc<OnceLock<Arc<ToolOutputOffloader>>>,
    decoders_slot: Arc<OnceLock<Vec<Arc<dyn FileFormatDecoder>>>>,
    hydrator: MediaHydrator,
}

impl Clone for ToolOutputOffloadPlugin {
    fn clone(&self) -> Self {
        Self::new(self.config.clone())
    }
}

impl Default for ToolOutputOffloadPlugin {
    fn default() -> Self {
        Self::new(ToolOutputOffloadConfig::default())
    }
}

impl ToolOutputOffloadPlugin {
    pub fn new(config: ToolOutputOffloadConfig) -> Self {
        Self {
            config,
            store_slot: Arc::new(OnceLock::new()),
            lifecycle_slot: Arc::new(OnceLock::new()),
            offloader_slot: Arc::new(OnceLock::new()),
            decoders_slot: Arc::new(OnceLock::new()),
            hydrator: MediaHydrator::new(),
        }
    }

    /// Static tool catalog metadata exposed by this plugin without building a
    /// plugin container or running async initialization.
    pub fn catalog_metadata() -> Vec<eliteforge_agent_core::ToolCatalogEntry> {
        crate::file_read::catalog_metadata()
    }
}

/// Deferred `ToolOutputBudgetGuard` service: installed at `install` time but
/// backed by the offloader that `ready` builds once the artifact store and
/// lifecycle services exist. The framework builder captures the service at
/// build time, so the object itself must stay stable and read the slot lazily.
struct LateBoundToolOutputBudgetGuard {
    offloader_slot: Arc<OnceLock<Arc<ToolOutputOffloader>>>,
}

impl LateBoundToolOutputBudgetGuard {
    fn offloader(&self) -> Result<Arc<ToolOutputOffloader>, AgentError> {
        self.offloader_slot.get().cloned().ok_or_else(|| {
            AgentError::Run(
                "tool output budget guard is not ready: artifact store or lifecycle service is missing"
                    .into(),
            )
        })
    }
}

#[async_trait]
impl ToolOutputBudgetGuard for LateBoundToolOutputBudgetGuard {
    async fn offload_model_output(
        &self,
        output: ToolOutput,
        session_id: &str,
        cancellation: CancellationToken,
    ) -> Result<ToolOutput, AgentError> {
        self.offloader()?
            .offload_model_output(output, session_id, cancellation)
            .await
    }

    async fn enforce_batch_budget(
        &self,
        output: ToolOutput,
        budget: &BatchOutputBudget,
        session_id: &str,
        cancellation: CancellationToken,
    ) -> Result<ToolOutput, AgentError> {
        self.offloader()?
            .enforce_batch_budget(output, budget, session_id, cancellation)
            .await
    }

    async fn enforce_turn_budget(
        &self,
        outputs: Vec<ToolOutput>,
        batch: &[bool],
        budget: &TurnOutputBudget,
        session_id: &str,
        cancellation: CancellationToken,
    ) -> Result<Vec<ToolOutput>, AgentError> {
        self.offloader()?
            .enforce_turn_budget(outputs, batch, budget, session_id, cancellation)
            .await
    }

    fn batch_output_budget(&self) -> BatchOutputBudget {
        self.offloader_slot
            .get()
            .map(|offloader| offloader.batch_output_budget())
            .unwrap_or_default()
    }

    fn turn_output_budget(&self) -> TurnOutputBudget {
        self.offloader_slot
            .get()
            .map(|offloader| offloader.turn_output_budget())
            .unwrap_or_default()
    }
}

#[async_trait]
impl Plugin for ToolOutputOffloadPlugin {
    fn id(&self) -> &str {
        TOOL_OUTPUT_OFFLOAD_PLUGIN_ID
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        if self.config.text_threshold_bytes == 0
            || self.config.preview_bytes > self.config.text_threshold_bytes
        {
            return Err(PluginError::message(
                "offload threshold must be positive and preview <= threshold",
            ));
        }
        ToolMiddlewarePlugin::new(
            format!("{TOOL_OUTPUT_OFFLOAD_PLUGIN_ID}.tool"),
            LateBoundToolOffloader {
                offloader_slot: self.offloader_slot.clone(),
            },
        )
        .install(context)
        .await?;
        ModelMiddlewarePlugin::new(
            format!("{TOOL_OUTPUT_OFFLOAD_PLUGIN_ID}.model"),
            self.hydrator.clone(),
        )
        .install(context)
        .await?;
        MediaSourceResolverPlugin::new(
            format!("{TOOL_OUTPUT_OFFLOAD_PLUGIN_ID}.media"),
            LateBoundArtifactMediaResolver {
                store_slot: self.store_slot.clone(),
                lifecycle_slot: self.lifecycle_slot.clone(),
            },
        )
        .install(context)
        .await?;
        ToolProviderPlugin::new(
            TOOL_OUTPUT_OFFLOAD_PLUGIN_ID,
            crate::file_read::UnifiedFileReadToolProvider::new(
                self.store_slot.clone(),
                self.lifecycle_slot.clone(),
                self.decoders_slot.clone(),
            ),
        )
        .install(context)
        .await?;
        // Deferred budget guard: the framework builder captures this service
        // at build time; `ready` fills the slot with the real offloader.
        context.provide(ToolOutputBudgetService(Arc::new(
            LateBoundToolOutputBudgetGuard {
                offloader_slot: self.offloader_slot.clone(),
            },
        )))?;
        Ok(())
    }

    async fn ready(&self, context: &mut PluginReadyContext<'_>) -> Result<(), PluginError> {
        let lifecycle = context
            .extension::<dyn SessionLifecycleStore>()
            .or_else(|| {
                context
                    .services()
                    .get::<SessionLifecycleStoreService>()
                    .map(|s| s.0.clone())
            });
        if let Some(lifecycle) = lifecycle.clone() {
            let _ = self.lifecycle_slot.set(lifecycle);
        }
        if let Some(store) = context.extension::<dyn ArtifactStore>().or_else(|| {
            context
                .services()
                .get::<ArtifactStoreService>()
                .map(|s| s.0.clone())
        }) {
            let mut offloader =
                ToolOutputOffloader::with_config(store.clone(), self.config.clone())
                    .map_err(|e| PluginError::message(e.to_string()))?;
            if let Some(lifecycle) = lifecycle {
                offloader = offloader.with_lifecycle(lifecycle);
            }
            let _ = self.store_slot.set(store);
            let _ = self.offloader_slot.set(Arc::new(offloader));
        }
        self.hydrator
            .set_resolvers(context.extensions::<dyn MediaSourceResolver>());
        self.hydrator.set_hydrator(
            context
                .extensions::<dyn eliteforge_agent_core::MediaHydrator>()
                .into_iter()
                .last(),
        );
        let mut decoders = context.extensions::<dyn FileFormatDecoder>();
        decoders.sort_by_key(|decoder| std::cmp::Reverse(decoder.priority()));
        let _ = self.decoders_slot.set(decoders);
        Ok(())
    }
}

/// One decoded page of a session file range.
pub(crate) struct DecodedFilePage {
    pub(crate) offset: u64,
    pub(crate) size_bytes: u64,
    pub(crate) returned_bytes: usize,
    pub(crate) next_offset: u64,
    pub(crate) eof: bool,
    pub(crate) encoding: &'static str,
    pub(crate) content: String,
}

/// Decode a byte range without ever losing bytes: valid UTF-8 (including a
/// prefix whose trailing codepoint is split by the page boundary) is returned
/// as text and the split tail is left for the next page; invalid UTF-8 is
/// returned verbatim as base64.
pub(crate) fn decode_file_page(bytes: Vec<u8>, offset: u64, size_bytes: u64) -> DecodedFilePage {
    match std::str::from_utf8(&bytes) {
        Ok(text) => {
            let returned_bytes = bytes.len();
            let next_offset = offset.saturating_add(returned_bytes as u64);
            DecodedFilePage {
                offset,
                size_bytes,
                returned_bytes,
                next_offset,
                eof: next_offset >= size_bytes,
                encoding: "utf8",
                content: text.to_owned(),
            }
        }
        Err(error) if error.error_len().is_none() && error.valid_up_to() > 0 => {
            let returned_bytes = error.valid_up_to();
            let next_offset = offset.saturating_add(returned_bytes as u64);
            DecodedFilePage {
                offset,
                size_bytes,
                returned_bytes,
                next_offset,
                eof: next_offset >= size_bytes,
                encoding: "utf8",
                content: String::from_utf8_lossy(&bytes[..returned_bytes]).into_owned(),
            }
        }
        Err(_) => {
            let returned_bytes = bytes.len();
            let next_offset = offset.saturating_add(returned_bytes as u64);
            DecodedFilePage {
                offset,
                size_bytes,
                returned_bytes,
                next_offset,
                eof: next_offset >= size_bytes,
                encoding: "base64",
                content: STANDARD.encode(&bytes),
            }
        }
    }
}

/// Read an authorized `offloaded_output` range. Authorization happens before
/// any artifact bytes are touched; an unauthorized read is reported as
/// `ArtifactError::NotFound` (indistinguishable from a missing artifact).
pub(crate) async fn read_artifact_page(
    store: &dyn ArtifactStore,
    lifecycle: Option<&Arc<dyn SessionLifecycleStore>>,
    id: &ArtifactId,
    offset: u64,
    max_bytes: usize,
    run: &RunContext,
    token: &CancellationToken,
) -> Result<DecodedFilePage, ToolError> {
    let Some(lifecycle) = lifecycle else {
        return Err(ToolError::Failed(ARTIFACT_NOT_FOUND.into()));
    };
    if !artifact_access_granted(run, lifecycle.as_ref(), id.as_str()).await {
        return Err(ToolError::Failed(ARTIFACT_NOT_FOUND.into()));
    }
    let chunk_size = store.max_read_bytes().max(1);
    let mut bytes = Vec::new();
    let mut cursor = offset;
    let mut size_bytes = 0u64;
    loop {
        if bytes.len() >= max_bytes {
            break;
        }
        let request = (max_bytes - bytes.len()).min(chunk_size);
        let chunk = store
            .read(id, cursor, request, token.clone())
            .await
            .map_err(|error| ToolError::Failed(error.to_string()))?;
        size_bytes = chunk.metadata.size_bytes;
        if chunk.bytes.is_empty() {
            break;
        }
        let next = chunk.next_offset();
        bytes.extend_from_slice(&chunk.bytes);
        cursor = next;
        if chunk.eof() {
            break;
        }
    }
    Ok(decode_file_page(bytes, offset, size_bytes))
}
