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
    FileReferenceReaderService, MediaContent, MediaSource, MediaSourceResolver,
    MediaSourceResolverPlugin, Modality, ModelError, ModelInvocationContext, ModelMiddleware,
    ModelMiddlewarePlugin, ModelNext, Plugin, PluginContext, PluginError, PluginReadyContext,
    ResourceReference, RunContext, SessionLifecycleStore, SessionLifecycleStoreService, StateError,
    Tool, ToolBatchItemResult, ToolBatchResult, ToolBatchStatus, ToolBinding, ToolCatalogEntry,
    ToolCategory, ToolDescriptor, ToolError, ToolInvocationContext, ToolLease, ToolMiddleware,
    ToolMiddlewarePlugin, ToolNext, ToolOperationKind, ToolOutput, ToolOutputBudgetGuard,
    ToolOutputBudgetService, ToolProvider, ToolProviderPlugin, TurnOutputBudget,
    artifact_access_granted, compact_batch_output, model_output_bytes,
    tool_batch_output_with_offload,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const TOOL_OUTPUT_MIME: &str = "application/vnd.eliteforge-agent-framework.tool-output+json";
pub const TOOL_OUTPUT_OFFLOAD_PLUGIN_ID: &str = "framework.context.artifact-offload";
/// Legacy artifact reader identity, retained as a hidden alias for persisted
/// histories and old scripts. New sessions should use the session file reader.
pub const DEFAULT_ARTIFACT_READ_TOOL_ID: &str = "artifact.read";
pub const DEFAULT_ARTIFACT_READ_CALL_NAME: &str = "artifact_read";
/// Unified session file reader identity for `offloaded_output` and
/// `session_attachment` references.
pub const DEFAULT_SESSION_FILE_READ_TOOL_ID: &str = "session.file.read";
pub const DEFAULT_SESSION_FILE_READ_CALL_NAME: &str = "session_file_read";
/// Default and maximum `maxBytes` pages accepted by `session_file_read`.
pub const DEFAULT_SESSION_FILE_READ_MAX_BYTES: usize = 64 * 1024;
pub const MAX_SESSION_FILE_READ_MAX_BYTES: usize = 128 * 1024;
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
            session_file_read_tool_id: DEFAULT_SESSION_FILE_READ_TOOL_ID.into(),
            session_file_read_call_name: DEFAULT_SESSION_FILE_READ_CALL_NAME.into(),
            read_tool_id: DEFAULT_ARTIFACT_READ_TOOL_ID.into(),
            read_tool_call_name: DEFAULT_ARTIFACT_READ_CALL_NAME.into(),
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
                "maxBytes": DEFAULT_SESSION_FILE_READ_MAX_BYTES,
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
fn run_lifecycle(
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

const ARTIFACT_NOT_FOUND: &str = "artifact does not exist in this store or has expired";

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

fn mime_modality(mime: &str) -> Modality {
    if mime.starts_with("image/") {
        Modality::Image
    } else if mime.starts_with("audio/") {
        Modality::Audio
    } else if mime.starts_with("video/") {
        Modality::Video
    } else if mime.starts_with("text/") {
        Modality::Text
    } else {
        Modality::Document
    }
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

/// Hydrates deferred internal media URIs (`local-media:` and `artifact:`) into inline Base64
/// immediately before multimodal model requests, without writing Base64 back to durable checkpoints.
#[derive(Clone, Default)]
pub struct MediaHydrator {
    resolvers: Arc<OnceLock<Vec<Arc<dyn MediaSourceResolver>>>>,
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
        }
    }

    pub fn set_resolvers(&self, resolvers: Vec<Arc<dyn MediaSourceResolver>>) {
        let _ = self.resolvers.set(resolvers);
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
        for message in &mut request.messages {
            if !message.content.has_media() {
                continue;
            }
            for block in &mut message.content.0 {
                let ContentBlock::Media { media } = block else {
                    continue;
                };
                let Some(uri) = media.source.deferred_uri().map(str::to_owned) else {
                    continue;
                };
                let modality = mime_modality(&media.mime_type);
                if !next.descriptor.input_modalities.contains(&modality) {
                    *block = ContentBlock::Text {
                        text: omitted_media_text(
                            media,
                            "target model does not support this modality",
                        ),
                    };
                    continue;
                }
                let Some(resolver) = resolvers.iter().find(|resolver| resolver.supports(&uri))
                else {
                    *block = ContentBlock::Text {
                        text: omitted_media_text(media, "no media source resolver registered"),
                    };
                    continue;
                };
                match resolver.resolve(&uri, context.run).await {
                    Ok(bytes) => {
                        media.source = MediaSource::Base64(STANDARD.encode(bytes));
                    }
                    Err(AgentError::Cancelled) => {
                        return Err(ModelError::Fatal("media resolution cancelled".into()));
                    }
                    Err(err) => {
                        *block = ContentBlock::Text {
                            text: omitted_media_text(media, &err.to_string()),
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

struct SessionFileReadToolProvider {
    config: ToolOutputOffloadConfig,
    store_slot: Arc<OnceLock<Arc<dyn ArtifactStore>>>,
    lifecycle_slot: Arc<OnceLock<Arc<dyn SessionLifecycleStore>>>,
}

impl SessionFileReadToolProvider {
    fn descriptor(&self) -> ToolDescriptor {
        session_file_read_descriptor(
            &self.config.session_file_read_tool_id,
            &self.config.session_file_read_call_name,
        )
    }
}

#[async_trait]
impl ToolProvider for SessionFileReadToolProvider {
    fn descriptors(&self) -> Option<Vec<ToolDescriptor>> {
        Some(vec![self.descriptor()])
    }

    fn catalog_metadata(&self) -> Option<Vec<ToolCatalogEntry>> {
        Some(vec![ToolCatalogEntry {
            descriptor: self.descriptor(),
            domain_code: Some("context".into()),
            category: Some(ToolCategory::named("context.files", "Session file reader")),
        }])
    }

    async fn lease(&self, _context: &RunContext) -> Result<ToolLease, AgentError> {
        let Some(store) = self.store_slot.get().cloned() else {
            return Ok(ToolLease::new(Vec::new()));
        };
        let mut reader = SessionFileReadTool::new(store.clone());
        let mut legacy = ArtifactReadTool::new(store);
        if let Some(lifecycle) = self.lifecycle_slot.get().cloned() {
            reader = reader.with_lifecycle(lifecycle.clone());
            legacy = legacy.with_lifecycle(lifecycle);
        }
        // Primary reader first; `ArtifactReadTool::binding` marks the legacy
        // alias hidden so it stays callable for persisted histories without
        // entering descriptors, search or the native whitelist.
        let tools = vec![
            reader.binding(
                &self.config.session_file_read_tool_id,
                &self.config.session_file_read_call_name,
            ),
            legacy.binding(&self.config.read_tool_id, &self.config.read_tool_call_name),
        ];
        Ok(ToolLease::new(tools))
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
            hydrator: MediaHydrator::new(),
        }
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
            SessionFileReadToolProvider {
                config: self.config.clone(),
                store_slot: self.store_slot.clone(),
                lifecycle_slot: self.lifecycle_slot.clone(),
            },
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
        Ok(())
    }
}

fn session_file_read_descriptor(
    id: impl Into<String>,
    call_name: impl Into<String>,
) -> ToolDescriptor {
    ToolDescriptor::new(
        id,
        call_name,
        "Read a bounded byte range from a session file reference. Accepts `offloaded_output` (large tool output, preview, batch spillover or command overflow) and `session_attachment` (user chat attachment). It does not accept workspace paths; use fs_read_text for those. Start at offset 0 (default) and page with offset=nextOffset until eof. UTF-8 content is returned as `utf8` text (a trailing split codepoint is kept for the next page); non-UTF-8 pages are returned as `base64` (decode before use).",
        json!({
            "type": "object",
            "properties": {
                "fileRef": {
                    "type": "object",
                    "description": "Session file reference: offloaded_output {kind,id} or session_attachment {kind,attachmentCode}.",
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {
                                "kind": {"type": "string", "enum": ["offloaded_output"]},
                                "id": {"type": "string", "pattern": "^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"}
                            },
                            "required": ["kind", "id"],
                            "additionalProperties": false
                        },
                        {
                            "type": "object",
                            "properties": {
                                "kind": {"type": "string", "enum": ["session_attachment"]},
                                "attachmentCode": {"type": "string", "minLength": 1}
                            },
                            "required": ["kind", "attachmentCode"],
                            "additionalProperties": false
                        }
                    ]
                },
                "offset": {"type": "integer", "minimum": 0},
                "maxBytes": {"type": "integer", "minimum": 1, "maximum": MAX_SESSION_FILE_READ_MAX_BYTES}
            },
            "required": ["fileRef"],
            "additionalProperties": false
        }),
    )
    // `session_file_read` takes one flat `{fileRef, offset, maxBytes}` call
    // (as the retrievalHint shows) and must never be batch-wrapped: a wrapped
    // 64 KiB page would exceed the 64 KiB batch budget by wrapper overhead.
    .with_single_input()
    .with_operation_kind(ToolOperationKind::Query)
}

fn artifact_read_descriptor(
    id: impl Into<String>,
    call_name: impl Into<String>,
    max_read_bytes: Option<usize>,
) -> ToolDescriptor {
    let mut length_schema = json!({"type": "integer", "minimum": 1});
    if let Some(max) = max_read_bytes {
        length_schema["maximum"] = json!(max);
    }
    ToolDescriptor::new(
        id,
        call_name,
        "Legacy alias: read a bounded byte range from an authorized artifact. Use session_file_read for new work; next_offset continues and encoding is utf8 or base64.",
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "pattern": "^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"},
                "offset": {"type": "integer", "minimum": 0},
                "length": length_schema
            },
            "required": ["id", "length"],
            "additionalProperties": false
        }),
    )
    .with_operation_kind(ToolOperationKind::Query)
}

/// One decoded page of a session file range.
struct DecodedFilePage {
    offset: u64,
    size_bytes: u64,
    returned_bytes: usize,
    next_offset: u64,
    eof: bool,
    encoding: &'static str,
    content: String,
}

/// Decode a byte range without ever losing bytes: valid UTF-8 (including a
/// prefix whose trailing codepoint is split by the page boundary) is returned
/// as text and the split tail is left for the next page; invalid UTF-8 is
/// returned verbatim as base64.
fn decode_file_page(bytes: Vec<u8>, offset: u64, size_bytes: u64) -> DecodedFilePage {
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
async fn read_artifact_page(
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

/// Unified session file reader.
///
/// `offloaded_output` references go through `ArtifactStore` and session
/// ownership (`SessionLifecycleStore::has_artifact` for the current run's
/// session plus trusted `AuthorizedArtifactSessions`). `session_attachment`
/// references go through the host's `FileReferenceReader::read_range`, which
/// owns their authorization. Workspace paths are deliberately rejected.
#[derive(Clone)]
pub struct SessionFileReadTool {
    store: Arc<dyn ArtifactStore>,
    lifecycle: Option<Arc<dyn SessionLifecycleStore>>,
}

impl SessionFileReadTool {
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

    pub fn binding(self, id: impl Into<String>, call_name: impl Into<String>) -> ToolBinding {
        ToolBinding::new(session_file_read_descriptor(id, call_name), self).parallel_safe()
    }

    /// Prefer the host-injected store in run extensions, then the plugin slot.
    fn effective_store(&self, context: &RunContext) -> Arc<dyn ArtifactStore> {
        if let Some(service) = context.extensions.get::<ArtifactStoreService>() {
            return service.0.clone();
        }
        if let Some(store) = context.extensions.get::<Arc<dyn ArtifactStore>>() {
            return (*store).clone();
        }
        self.store.clone()
    }

    async fn read_page(
        &self,
        file_ref: Value,
        offset: u64,
        max_bytes: usize,
        context: &RunContext,
        token: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        let kind = file_ref
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ToolError::Failed(
                    "fileRef.kind must be offloaded_output or session_attachment".into(),
                )
            })?;
        let page = match kind {
            "offloaded_output" => {
                let raw_id = file_ref.get("id").and_then(Value::as_str).ok_or_else(|| {
                    ToolError::Failed("offloaded_output fileRef requires a string id".into())
                })?;
                let id = ArtifactId::parse(raw_id).map_err(|error| {
                    ToolError::Failed(format!("invalid offloaded_output id: {error}"))
                })?;
                let store = self.effective_store(context);
                let lifecycle = run_lifecycle(context, self.lifecycle.as_ref());
                read_artifact_page(
                    store.as_ref(),
                    lifecycle.as_ref(),
                    &id,
                    offset,
                    max_bytes,
                    context,
                    &token,
                )
                .await?
            }
            "session_attachment" => {
                let code = file_ref.get("attachmentCode").and_then(Value::as_str);
                if code.is_none_or(|code| code.trim().is_empty()) {
                    return Err(ToolError::Failed(
                        "session_attachment fileRef requires a nonempty attachmentCode".into(),
                    ));
                }
                let reader = context
                    .extensions
                    .get::<FileReferenceReaderService>()
                    .ok_or_else(|| {
                        ToolError::Failed(
                            "this host does not provide a file reference reader for session attachments"
                                .into(),
                        )
                    })?;
                let range = reader
                    .0
                    .read_range(file_ref.clone(), offset, max_bytes, context)
                    .await?;
                let bytes = if range.bytes.len() > max_bytes {
                    range.bytes[..max_bytes].to_vec()
                } else {
                    range.bytes
                };
                decode_file_page(bytes, range.offset, range.size_bytes)
            }
            "workspace_path" => {
                return Err(ToolError::Failed(
                    "session_file_read does not accept workspace_path fileRefs; use fs_read_text for workspace files"
                        .into(),
                ));
            }
            other => {
                return Err(ToolError::Failed(format!(
                    "unsupported fileRef kind `{other}`; expected offloaded_output or session_attachment"
                )));
            }
        };
        if page.returned_bytes == 0 && !page.eof {
            return Err(ToolError::Failed(
                "file reader returned no bytes before the end of the file".into(),
            ));
        }
        let value = json!({
            "fileRef": file_ref,
            "sizeBytes": page.size_bytes,
            "offset": page.offset,
            "returnedBytes": page.returned_bytes,
            "nextOffset": page.next_offset,
            "eof": page.eof,
            "encoding": page.encoding,
            "content": page.content,
        });
        Ok(ToolOutput {
            structured: Some(value.clone()),
            content: Content(vec![ContentBlock::Json { value }]),
            ..ToolOutput::default()
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SessionFileReadArguments {
    file_ref: Value,
    #[serde(default)]
    offset: u64,
    #[serde(default)]
    max_bytes: Option<usize>,
}

#[async_trait]
impl Tool for SessionFileReadTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let arguments: SessionFileReadArguments =
            serde_json::from_value(arguments).map_err(|error| {
                ToolError::Failed(format!("invalid session_file_read arguments: {error}"))
            })?;
        let max_bytes = arguments
            .max_bytes
            .unwrap_or(DEFAULT_SESSION_FILE_READ_MAX_BYTES);
        if max_bytes == 0 || max_bytes > MAX_SESSION_FILE_READ_MAX_BYTES {
            return Err(ToolError::Failed(format!(
                "maxBytes must be between 1 and {MAX_SESSION_FILE_READ_MAX_BYTES}"
            )));
        }
        let token = CancellationToken::new();
        let _cancel_on_drop = CancelOnDrop(token.clone());
        tokio::select! {
            biased;
            _ = context.cancelled() => {
                token.cancel();
                Err(ToolError::Failed("session file read cancelled".into()))
            }
            result = self.read_page(arguments.file_ref, arguments.offset, max_bytes, context, token.clone()) => result,
        }
    }
}

/// Legacy `artifact_read` alias: accepts the old `{id, offset, length}` schema
/// and emits the old snake_case result shape, but shares the authorized read
/// path and UTF-8-safe page decoding of [`SessionFileReadTool`]. Providers must
/// expose it as a hidden legacy binding.
#[derive(Clone)]
pub struct ArtifactReadTool {
    reader: SessionFileReadTool,
}

impl ArtifactReadTool {
    pub fn new(store: Arc<dyn ArtifactStore>) -> Self {
        Self {
            reader: SessionFileReadTool::new(store),
        }
    }

    pub fn with_lifecycle(mut self, lifecycle: Arc<dyn SessionLifecycleStore>) -> Self {
        self.reader = self.reader.with_lifecycle(lifecycle);
        self
    }

    pub fn binding(self, id: impl Into<String>, call_name: impl Into<String>) -> ToolBinding {
        let max_read_bytes = self.reader.store.max_read_bytes();
        ToolBinding::new(
            artifact_read_descriptor(id, call_name, Some(max_read_bytes)),
            self,
        )
        .parallel_safe()
        .hidden_legacy()
    }

    async fn read_arguments(
        &self,
        arguments: Value,
        context: &RunContext,
        token: CancellationToken,
    ) -> Result<ToolOutput, ToolError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Arguments {
            id: ArtifactId,
            #[serde(default)]
            offset: u64,
            length: usize,
        }
        let arguments: Arguments = serde_json::from_value(arguments).map_err(|error| {
            ToolError::Failed(format!("invalid artifact_read arguments: {error}"))
        })?;
        let store = self.reader.effective_store(context);
        let max_read_bytes = store.max_read_bytes();
        if arguments.length == 0 || arguments.length > max_read_bytes {
            return Err(ToolError::Failed(ArtifactError::InvalidRange.to_string()));
        }
        let lifecycle = run_lifecycle(context, self.reader.lifecycle.as_ref());
        let page = read_artifact_page(
            store.as_ref(),
            lifecycle.as_ref(),
            &arguments.id,
            arguments.offset,
            arguments.length,
            context,
            &token,
        )
        .await?;
        let value = json!({
            "id": arguments.id.as_str(),
            "size_bytes": page.size_bytes,
            "offset": page.offset,
            "next_offset": page.next_offset,
            "eof": page.eof,
            "encoding": page.encoding,
            "data": page.content,
        });
        Ok(ToolOutput {
            structured: Some(value.clone()),
            content: Content(vec![ContentBlock::Json { value }]),
            ..ToolOutput::default()
        })
    }
}

#[async_trait]
impl Tool for ArtifactReadTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let token = CancellationToken::new();
        let _cancel_on_drop = CancelOnDrop(token.clone());
        tokio::select! {
            biased;
            _ = context.cancelled() => {
                token.cancel();
                Err(ToolError::Failed("artifact read cancelled".into()))
            }
            result = self.read_arguments(arguments, context, token.clone()) => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eliteforge_agent_core::{RunId, ToolBatchItem, tool_batch_output};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MemoryStore {
        artifacts: Mutex<HashMap<ArtifactId, Vec<u8>>>,
        writes: AtomicUsize,
        max_artifact_bytes: usize,
    }

    impl Default for MemoryStore {
        fn default() -> Self {
            Self {
                artifacts: Mutex::new(HashMap::new()),
                writes: AtomicUsize::new(0),
                max_artifact_bytes: 8 * 1024 * 1024,
            }
        }
    }

    impl MemoryStore {
        fn with_max_artifact_bytes(max_artifact_bytes: usize) -> Self {
            Self {
                max_artifact_bytes,
                ..Self::default()
            }
        }

        fn writes(&self) -> usize {
            self.writes.load(Ordering::SeqCst)
        }

        fn artifact(&self, id: &ArtifactId) -> Vec<u8> {
            self.artifacts
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .expect("artifact must exist in the memory store")
        }
    }

    #[async_trait]
    impl ArtifactStore for MemoryStore {
        fn max_artifact_bytes(&self) -> usize {
            self.max_artifact_bytes
        }
        fn max_read_bytes(&self) -> usize {
            64 * 1024
        }
        async fn put(
            &self,
            bytes: Vec<u8>,
            cancellation: CancellationToken,
        ) -> Result<ArtifactMetadata, ArtifactError> {
            if cancellation.is_cancelled() {
                return Err(ArtifactError::Cancelled);
            }
            self.writes.fetch_add(1, Ordering::SeqCst);
            let id = ArtifactId::new();
            let size_bytes = bytes.len() as u64;
            self.artifacts.lock().unwrap().insert(id.clone(), bytes);
            Ok(ArtifactMetadata { id, size_bytes })
        }
        async fn read(
            &self,
            id: &ArtifactId,
            offset: u64,
            length: usize,
            _cancellation: CancellationToken,
        ) -> Result<ArtifactChunk, ArtifactError> {
            let artifacts = self.artifacts.lock().unwrap();
            let bytes = artifacts.get(id).ok_or(ArtifactError::NotFound)?;
            let size_bytes = bytes.len() as u64;
            if offset > size_bytes {
                return Err(ArtifactError::InvalidRange);
            }
            let start = offset as usize;
            let end = start.saturating_add(length).min(bytes.len());
            Ok(ArtifactChunk {
                metadata: ArtifactMetadata {
                    id: id.clone(),
                    size_bytes,
                },
                offset,
                bytes: bytes[start..end].to_vec(),
            })
        }
        async fn remove(
            &self,
            id: &ArtifactId,
            _cancellation: CancellationToken,
        ) -> Result<(), ArtifactError> {
            self.artifacts
                .lock()
                .unwrap()
                .remove(id)
                .map(|_| ())
                .ok_or(ArtifactError::NotFound)
        }
    }

    fn token() -> CancellationToken {
        CancellationToken::new()
    }

    fn item(index: usize, output: &ToolOutput) -> ToolBatchItemResult {
        ToolBatchItemResult::finished(
            ToolBatchItem {
                invocation_id: RunId::new_v4(),
                call_id: format!("call-{index}"),
                parent_call_id: "parent".into(),
                parent_invocation_id: RunId::new_v4(),
                index,
            },
            output,
        )
    }

    fn guard(store: Arc<dyn ArtifactStore>) -> ToolOutputOffloader {
        ToolOutputOffloader::with_config(store, ToolOutputOffloadConfig::default()).unwrap()
    }

    struct CommandItem {
        item: ToolBatchItemResult,
        stdout_ref: Value,
        stderr_ref: Option<Value>,
        exit_code: i32,
        original_content: String,
    }

    /// Build a realistic `command_exec` batch item: the tool's structured
    /// output has `stdout`/`stderr` pages whose `fileCapture.fileRef` point at
    /// separate capture artifacts, alongside `exitCode` and `status`.
    fn command_exec_item(
        index: usize,
        stdout_id: &str,
        stderr_id: Option<&str>,
        exit_code: i32,
        payload_bytes: usize,
    ) -> CommandItem {
        let stdout_ref = json!({"kind": "offloaded_output", "id": stdout_id});
        let stderr_ref = stderr_id.map(|id| json!({"kind": "offloaded_output", "id": id}));
        let stdout_text = format!("stdout-{index}:{}", "o".repeat(payload_bytes));
        let stderr_text = if stderr_ref.is_some() {
            format!("stderr-{index}:{}", "e".repeat(payload_bytes))
        } else {
            String::new()
        };
        let stdout_len = stdout_text.len();
        let stderr_len = stderr_text.len();
        let mut structured = json!({
            "taskId": format!("task-{index}"),
            "status": "completed",
            "command": format!("command-{index}"),
            "args": [],
            "cwd": "/workspace",
            "success": exit_code == 0,
            "exitCode": exit_code,
            "error": null,
            "stdout": {
                "content": stdout_text,
                "pageStartCursor": 0,
                "nextCursor": stdout_len,
                "returnedBytes": stdout_len,
                "endCursor": stdout_len,
                "hasMore": false,
                "remainingBufferedBytes": 0,
                "droppedBytes": 0,
                "omittedPrefixBytes": 0,
                "captureStatus": "eof",
                "captureError": null,
                "fileCapture": {
                    "status": "saved",
                    "capturedBytes": stdout_len,
                    "maxBytes": 10 * 1024 * 1024,
                    "truncated": false,
                    "savedBytes": stdout_len,
                    "fileRef": stdout_ref.clone(),
                    "retrievalHint": {
                        "tool": "session_file_read",
                        "arguments": {"fileRef": stdout_ref.clone()}
                    }
                }
            },
            "stderr": {
                "content": stderr_text,
                "pageStartCursor": 0,
                "nextCursor": stderr_len,
                "returnedBytes": stderr_len,
                "endCursor": stderr_len,
                "hasMore": false,
                "remainingBufferedBytes": 0,
                "droppedBytes": 0,
                "omittedPrefixBytes": 0,
                "captureStatus": "eof",
                "captureError": null,
            },
            "tty": false,
            "pid": 4000 + index as u32,
            "stdinOpen": false,
        });
        if let Some(stderr_ref) = &stderr_ref {
            structured["stderr"]["fileCapture"] = json!({
                "status": "saved",
                "capturedBytes": stderr_len,
                "maxBytes": 10 * 1024 * 1024,
                "truncated": false,
                "savedBytes": stderr_len,
                "fileRef": stderr_ref.clone(),
                "retrievalHint": {
                    "tool": "session_file_read",
                    "arguments": {"fileRef": stderr_ref.clone()}
                }
            });
        }
        let original_content = serde_json::to_string(&structured).unwrap();
        let mut output = ToolOutput::text(original_content.clone());
        output.structured = Some(structured);
        CommandItem {
            item: item(index, &output),
            stdout_ref,
            stderr_ref,
            exit_code,
            original_content,
        }
    }

    #[test]
    fn offloaded_contract_requires_retrieval_hint() {
        let page = ToolOutput {
            structured: Some(json!({
                "fileRef": {"kind": "offloaded_output", "id": ArtifactId::new().to_string()},
                "sizeBytes": 123u64,
                "offset": 0,
                "returnedBytes": 123,
                "nextOffset": 123,
                "eof": true,
                "encoding": "utf8",
                "content": "x"
            })),
            ..ToolOutput::default()
        };
        assert!(
            !is_offloaded_output(&page),
            "a session_file_read page is not an offloaded contract"
        );
        let contract = ToolOutput {
            structured: Some(json!({
                "fileRef": {"kind": "offloaded_output", "id": ArtifactId::new().to_string()},
                "sizeBytes": 123u64,
                "retrievalHint": {"tool": "session_file_read"}
            })),
            ..ToolOutput::default()
        };
        assert!(is_offloaded_output(&contract));
    }

    #[tokio::test]
    async fn batch_budget_creates_one_whole_artifact_for_small_items() {
        let store = Arc::new(MemoryStore::default());
        let offloader = guard(store.clone());
        let items: Vec<_> = (0..32)
            .map(|index| {
                item(
                    index,
                    &ToolOutput::text(format!("item-{index}-{}", "i".repeat(10 * 1024))),
                )
            })
            .collect();
        let batch = tool_batch_output(items);
        let budgeted = offloader
            .enforce_batch_budget(batch, &BatchOutputBudget::default(), "session-1", token())
            .await
            .unwrap();
        assert_eq!(
            store.writes(),
            1,
            "32x10KiB batch stores exactly the whole-batch artifact"
        );
        assert!(model_output_bytes(&budgeted, true) <= 64 * 1024);
        let parsed = ToolBatchResult::from_value(budgeted.structured.as_ref().unwrap()).unwrap();
        let whole = parsed.file_ref.clone().expect("whole ref");
        for result in &parsed.results {
            assert_eq!(
                result.structured.as_ref().and_then(|s| s.get("fileRef")),
                Some(&whole)
            );
        }
        // A second, tighter pass reuses the whole artifact and item contracts.
        let tighter = offloader
            .enforce_batch_budget(
                budgeted.clone(),
                &BatchOutputBudget::new(40 * 1024),
                "session-1",
                token(),
            )
            .await
            .unwrap();
        assert_eq!(store.writes(), 1, "a tighter pass creates no new artifacts");
        let tighter_parsed =
            ToolBatchResult::from_value(tighter.structured.as_ref().unwrap()).unwrap();
        assert_eq!(tighter_parsed.file_ref, parsed.file_ref);
        assert_eq!(
            tighter_parsed
                .results
                .iter()
                .map(|r| r.structured.clone())
                .collect::<Vec<_>>(),
            parsed
                .results
                .iter()
                .map(|r| r.structured.clone())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn batch_budget_reuses_nested_file_refs() {
        let store = Arc::new(MemoryStore::default());
        let offloader = guard(store.clone());
        let mut expected = Vec::new();
        let items: Vec<_> = (0..16)
            .map(|index| {
                let capture = ArtifactId::new().to_string();
                expected.push(capture.clone());
                let mut output = ToolOutput::text(format!("cmd-{index}-{}", "c".repeat(12 * 1024)));
                output.structured = Some(json!({
                    "stdoutFileCapture": {
                        "fileRef": {"kind": "offloaded_output", "id": capture},
                        "savedBytes": 55u64
                    }
                }));
                item(index, &output)
            })
            .collect();
        let budgeted = offloader
            .enforce_batch_budget(
                tool_batch_output(items),
                &BatchOutputBudget::default(),
                "session-1",
                token(),
            )
            .await
            .unwrap();
        assert_eq!(
            store.writes(),
            1,
            "command items reuse their nested capture refs"
        );
        let parsed = ToolBatchResult::from_value(budgeted.structured.as_ref().unwrap()).unwrap();
        for (result, expected) in parsed.results.iter().zip(expected.iter()) {
            assert_eq!(
                result.structured.as_ref().unwrap()["fileRef"]["id"],
                expected.as_str()
            );
        }
        assert!(model_output_bytes(&budgeted, true) <= 64 * 1024);
    }

    #[tokio::test]
    async fn batch_budget_only_offloads_oversized_items_individually() {
        let store = Arc::new(MemoryStore::default());
        let offloader = guard(store.clone());
        let mut items = vec![item(
            0,
            &ToolOutput::text(format!("big-{}", "b".repeat(100 * 1024))),
        )];
        for index in 1..5 {
            items.push(item(
                index,
                &ToolOutput::text(format!("small-{index}-{}", "s".repeat(10 * 1024))),
            ));
        }
        let budgeted = offloader
            .enforce_batch_budget(
                tool_batch_output(items),
                &BatchOutputBudget::default(),
                "session-1",
                token(),
            )
            .await
            .unwrap();
        assert_eq!(
            store.writes(),
            2,
            "whole batch + only the oversized item's own artifact"
        );
        let parsed = ToolBatchResult::from_value(budgeted.structured.as_ref().unwrap()).unwrap();
        let whole = parsed.file_ref.clone().expect("whole ref");
        assert_ne!(
            parsed.results[0].structured.as_ref().unwrap()["fileRef"],
            whole
        );
        for result in &parsed.results[1..] {
            assert_eq!(result.structured.as_ref().unwrap()["fileRef"], whole);
        }
    }

    #[tokio::test]
    async fn tight_turn_budget_is_best_effort_and_idempotent() {
        let store = Arc::new(MemoryStore::default());
        let offloader = guard(store.clone());
        let input = offloader
            .offload_model_output(
                ToolOutput::text("g".repeat(70 * 1024)),
                "session-1",
                token(),
            )
            .await
            .unwrap();
        let writes_after_offload = store.writes();
        let id = input.structured.as_ref().unwrap()["fileRef"]["id"].clone();
        let before = model_output_bytes(&input, false);
        let tight = TurnOutputBudget::new(300);
        let mut outputs = offloader
            .enforce_turn_budget(vec![input], &[false], &tight, "session-1", token())
            .await
            .unwrap();
        let shrunk = outputs.remove(0);
        assert!(model_output_bytes(&shrunk, false) < before);
        assert_eq!(shrunk.structured.as_ref().unwrap()["fileRef"]["id"], id);
        assert_eq!(
            store.writes(),
            writes_after_offload,
            "shrinking never creates artifacts"
        );
        let again = offloader
            .enforce_turn_budget(vec![shrunk.clone()], &[false], &tight, "session-1", token())
            .await
            .unwrap();
        assert_eq!(again[0], shrunk);
        assert_eq!(store.writes(), writes_after_offload);
    }

    #[tokio::test]
    async fn enforce_batch_budget_is_best_effort_for_tiny_budget() {
        let store = Arc::new(MemoryStore::default());
        let offloader = guard(store.clone());
        let items: Vec<_> = (0..16)
            .map(|index| {
                item(
                    index,
                    &ToolOutput::text(format!("tiny-{index}-{}", "z".repeat(10 * 1024))),
                )
            })
            .collect();
        let result = offloader
            .enforce_batch_budget(
                tool_batch_output(items),
                &BatchOutputBudget::new(300),
                "session-1",
                token(),
            )
            .await;
        assert!(result.is_ok());
        let parsed =
            ToolBatchResult::from_value(result.unwrap().structured.as_ref().unwrap()).unwrap();
        assert!(parsed.file_ref.is_some());
    }

    #[test]
    fn content_preview_uses_head_and_tail_for_oversized_text() {
        let content = Content(vec![
            ContentBlock::Text {
                text: format!("START-SENTINEL|{}", "h".repeat(100)),
            },
            ContentBlock::Json {
                value: json!({"ignored": true}),
            },
            ContentBlock::Text {
                text: "中".repeat(40),
            },
            ContentBlock::Text {
                text: format!("{}|END-SENTINEL", "t".repeat(100)),
            },
        ]);
        let total_len: usize = content
            .0
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.len()),
                _ => None,
            })
            .sum();
        assert_eq!(total_len, 348);
        let limit = 200usize;
        let marker_reserve = format!("\n…[{total_len} bytes omitted]…\n").len();
        let body_budget = limit - marker_reserve;
        let head_budget = body_budget * 2 / 5;
        let tail_budget = body_budget - head_budget;
        let preview = content_preview(&content, limit);
        assert!(preview.len() <= limit);
        assert!(preview.starts_with("START-SENTINEL|"));
        assert!(preview.ends_with("|END-SENTINEL"));
        assert!(
            !preview.contains("ignored"),
            "only Text blocks participate in the preview"
        );
        let marker_start = preview.find('\n').unwrap();
        let marker_end = preview.rfind('\n').unwrap() + 1;
        let head = &preview[..marker_start];
        let marker = &preview[marker_start..marker_end];
        let tail = &preview[marker_end..];
        assert_eq!(head.len(), head_budget, "head keeps 40% of the body budget");
        assert_eq!(tail.len(), tail_budget, "tail keeps 60% of the body budget");
        let omitted: usize = marker
            .strip_prefix("\n…[")
            .and_then(|rest| rest.strip_suffix(" bytes omitted]…\n"))
            .expect("head+tail omission marker")
            .parse()
            .unwrap();
        assert_eq!(omitted, total_len - head.len() - tail.len());
        assert_eq!(omitted, total_len - head_budget - tail_budget);

        // Multibyte text spread across multiple Text blocks: both cut points
        // must land on scalar boundaries.
        let wide = Content(vec![
            ContentBlock::Text {
                text: "😀".repeat(30),
            },
            ContentBlock::Text {
                text: "中文".repeat(30),
            },
        ]);
        let wide_total = 300usize;
        let wide_limit = 120usize;
        let preview = content_preview(&wide, wide_limit);
        assert!(preview.len() <= wide_limit);
        let marker_start = preview.find('\n').unwrap();
        let marker_end = preview.rfind('\n').unwrap() + 1;
        let head = &preview[..marker_start];
        let tail = &preview[marker_end..];
        assert!(!head.is_empty());
        assert!(!tail.is_empty());
        assert!(head.chars().all(|c| c == '😀' || c == '中' || c == '文'));
        assert!(tail.chars().all(|c| c == '😀' || c == '中' || c == '文'));
        let omitted: usize = preview[marker_start..marker_end]
            .strip_prefix("\n…[")
            .and_then(|rest| rest.strip_suffix(" bytes omitted]…\n"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(omitted, wide_total - head.len() - tail.len());

        // Tiny budgets keep the pure-head fallback without an omission marker.
        let mixed = Content(vec![
            ContentBlock::Text {
                text: "abcdef".into(),
            },
            ContentBlock::Text {
                text: "中文字".into(),
            },
        ]);
        assert_eq!(content_preview(&mixed, 10), "abcdef中");
        assert_eq!(content_preview(&mixed, 2), "ab");
        assert_eq!(content_preview(&mixed, 0), "");
        // Fitting content is returned as every Text block concatenated.
        assert_eq!(content_preview(&mixed, 15), "abcdef中文字");
        assert_eq!(content_preview(&mixed, 100), "abcdef中文字");
    }

    #[test]
    fn head_tail_preview_str_uses_head_tail_and_small_budget_fallback() {
        let text = format!("START|{}|END", "x".repeat(1000));
        let total = text.len();
        let limit = 200usize;
        let marker_reserve = format!("\n…[{total} bytes omitted]…\n").len();
        let body_budget = limit - marker_reserve;
        let head_budget = body_budget * 2 / 5;
        let tail_budget = body_budget - head_budget;
        let omitted = total - head_budget - tail_budget;
        let marker = format!("\n…[{omitted} bytes omitted]…\n");
        let expected = format!(
            "{}{}{}",
            &text[..head_budget],
            marker,
            &text[total - tail_budget..]
        );
        let preview = head_tail_preview_str(&text, limit);
        assert_eq!(preview, expected);
        assert!(preview.len() <= limit);
        assert!(preview.starts_with("START|"));
        assert!(preview.ends_with("|END"));
        // Exact fit passes through untouched.
        assert_eq!(head_tail_preview_str("hello", 5), "hello");
        // Sub-64 byte budgets fall back to a UTF-8-safe pure head prefix.
        assert_eq!(head_tail_preview_str("abcdef", 3), "abc");
        assert_eq!(head_tail_preview_str("中文中文中文", 10), "中文中");
        // Multibyte boundaries near the cuts never yield invalid UTF-8.
        let emoji = "😀".repeat(50);
        let preview = head_tail_preview_str(&emoji, 120);
        assert!(preview.len() <= 120);
        assert!(preview.starts_with('😀'));
        assert!(preview.ends_with('😀'));
        assert!(preview.contains(" bytes omitted]…\n"));
        // truncate_preview_text switches to head+tail at allowance >= 64 and
        // keeps the legacy pure-head marker below that.
        let text = format!("START|{}|END", "y".repeat(500));
        assert_eq!(
            truncate_preview_text(&text, 160),
            head_tail_preview_str(&text, 160)
        );
        let legacy = truncate_preview_text(&text, 40);
        assert!(legacy.ends_with("\n…[preview truncated]"));
        assert!(legacy.len() <= 40);
        assert!(legacy.starts_with("START|"));
        assert_eq!(truncate_preview_text(&text, text.len()), text);
        assert_eq!(truncate_preview_text("abc", 3), "abc");
    }

    #[tokio::test]
    async fn batch_budget_preserves_item_with_multiple_nested_file_refs() {
        let store = Arc::new(MemoryStore::default());
        let offloader = guard(store.clone());
        let stdout_ids: Vec<_> = (0..3).map(|_| ArtifactId::new().to_string()).collect();
        let stderr_ids: Vec<_> = (0..2).map(|_| ArtifactId::new().to_string()).collect();
        let fixtures = vec![
            command_exec_item(0, &stdout_ids[0], Some(&stderr_ids[0]), 7, 12 * 1024),
            command_exec_item(1, &stdout_ids[1], Some(&stderr_ids[1]), 0, 12 * 1024),
            // Single nested capture: reused in place, no per-item artifact.
            command_exec_item(2, &stdout_ids[2], None, 0, 12 * 1024),
        ];
        let expected: Vec<_> = fixtures
            .iter()
            .map(|fixture| {
                (
                    fixture.stdout_ref.clone(),
                    fixture.stderr_ref.clone(),
                    fixture.exit_code,
                    fixture.original_content.clone(),
                )
            })
            .collect();
        let batch = tool_batch_output(fixtures.into_iter().map(|fixture| fixture.item));
        let budgeted = offloader
            .enforce_batch_budget(batch, &BatchOutputBudget::default(), "session-1", token())
            .await
            .unwrap();
        assert!(model_output_bytes(&budgeted, true) <= 64 * 1024);
        assert_eq!(
            store.writes(),
            1 + 2,
            "whole batch plus only the two multi-fileRef items are stored"
        );
        let parsed = ToolBatchResult::from_value(budgeted.structured.as_ref().unwrap()).unwrap();
        for (index, result) in parsed.results.iter().enumerate() {
            assert_eq!(result.status, ToolBatchStatus::Completed);
            assert_eq!(result.is_error, Some(false));
            let structured = result.structured.as_ref().expect("item contract");
            let contract_ref = &structured["fileRef"];
            assert_eq!(contract_ref["kind"], "offloaded_output");
            assert!(structured.get("sizeBytes").is_some());
            assert!(structured.get("retrievalHint").is_some());
            if index < 2 {
                let new_id = contract_ref["id"].as_str().unwrap();
                assert_ne!(new_id, stdout_ids[index]);
                assert_ne!(new_id, stderr_ids[index]);
                let stored: ToolOutput =
                    serde_json::from_slice(&store.artifact(&ArtifactId::parse(new_id).unwrap()))
                        .expect("stored artifact is a complete ToolOutput");
                let stored_structured = stored
                    .structured
                    .as_ref()
                    .expect("stored payload keeps the original structured output");
                assert_eq!(
                    stored_structured["stdout"]["fileCapture"]["fileRef"], expected[index].0,
                    "stdout fileRef must survive in the stored item"
                );
                assert_eq!(
                    stored_structured["stderr"]["fileCapture"]["fileRef"],
                    expected[index].1.clone().unwrap(),
                    "stderr fileRef must survive in the stored item"
                );
                assert_eq!(
                    stored_structured["exitCode"],
                    json!(expected[index].2),
                    "exitCode must survive in the stored item"
                );
                assert_eq!(stored_structured["status"], "completed");
                assert_eq!(
                    stored.content.text(),
                    expected[index].3,
                    "the full item content is recoverable from the artifact"
                );
            } else {
                assert_eq!(
                    contract_ref["id"].as_str().unwrap(),
                    stdout_ids[index],
                    "a single nested fileRef is reused without a new artifact"
                );
            }
        }

        // Classification of pre-existing item references: identical refs count
        // once, distinct refs are multiple, offloaded_output is preferred over
        // session_attachment, and a top-level fileRef always wins.
        let shared_id = ArtifactId::new().to_string();
        let shared_ref = json!({"kind": "offloaded_output", "id": shared_id});
        let attachment_ref = json!({"kind": "session_attachment", "attachmentCode": "att-1"});
        let classified = |structured: Value| {
            let mut output = ToolOutput::text("payload");
            output.structured = Some(structured);
            find_nested_file_refs(&item(0, &output))
        };
        match classified(json!({
            "stdout": {"fileCapture": {"fileRef": shared_ref.clone(), "savedBytes": 42u64}},
            "stderr": {"fileCapture": {"fileRef": shared_ref.clone(), "savedBytes": 42u64}},
        })) {
            ItemFileRef::Single {
                file_ref,
                size_bytes,
                top_level,
            } => {
                assert_eq!(file_ref, shared_ref);
                assert_eq!(size_bytes, Some(42));
                assert!(!top_level);
            }
            other => panic!("identical nested refs must count once, got {other:?}"),
        }
        assert_eq!(
            classified(json!({
                "stdout": {"fileCapture": {"fileRef": shared_ref.clone()}},
                "stderr": {"fileCapture": {"fileRef": {"kind": "offloaded_output", "id": ArtifactId::new().to_string()}}},
            })),
            ItemFileRef::Multiple
        );
        match classified(json!({
            "attachment": {"fileRef": attachment_ref},
            "capture": {"fileRef": shared_ref.clone()},
        })) {
            ItemFileRef::Single {
                file_ref,
                top_level,
                ..
            } => {
                assert_eq!(file_ref, shared_ref);
                assert!(!top_level);
            }
            other => panic!("offloaded_output must be preferred, got {other:?}"),
        }
        match classified(json!({
            "fileRef": shared_ref.clone(),
            "sizeBytes": 99u64,
            "stdout": {"fileCapture": {"fileRef": {"kind": "offloaded_output", "id": ArtifactId::new().to_string()}}},
        })) {
            ItemFileRef::Single {
                file_ref,
                size_bytes,
                top_level,
            } => {
                assert_eq!(file_ref, shared_ref);
                assert_eq!(size_bytes, Some(99));
                assert!(top_level);
            }
            other => panic!("top-level fileRef must win, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn batch_budget_manifest_mode_preserves_nested_ref_item_metadata() {
        // A small artifact cap forces the whole-batch payload to fall back to a
        // manifest, while each per-item artifact still fits.
        let store = Arc::new(MemoryStore::with_max_artifact_bytes(40 * 1024));
        let offloader = guard(store.clone());
        let mut fixtures = Vec::new();
        for index in 0..8 {
            let stdout_id = ArtifactId::new().to_string();
            let stderr_id = if index % 2 == 0 {
                Some(ArtifactId::new().to_string())
            } else {
                None
            };
            fixtures.push(command_exec_item(
                index,
                &stdout_id,
                stderr_id.as_deref(),
                300 + index as i32,
                5 * 1024,
            ));
        }
        let expected: Vec<_> = fixtures
            .iter()
            .map(|fixture| {
                (
                    fixture.stdout_ref.clone(),
                    fixture.stderr_ref.clone(),
                    fixture.exit_code,
                    fixture.original_content.clone(),
                )
            })
            .collect();
        let batch = tool_batch_output(fixtures.into_iter().map(|fixture| fixture.item));
        let budgeted = offloader
            .enforce_batch_budget(batch, &BatchOutputBudget::default(), "session-1", token())
            .await
            .unwrap();
        assert!(model_output_bytes(&budgeted, true) <= 64 * 1024);
        let parsed = ToolBatchResult::from_value(budgeted.structured.as_ref().unwrap()).unwrap();
        let whole_ref = parsed.file_ref.clone().expect("whole-batch manifest ref");
        let whole_id = ArtifactId::parse(whole_ref["id"].as_str().unwrap()).unwrap();
        let manifest: Value = serde_json::from_slice(&store.artifact(&whole_id)).unwrap();
        assert_eq!(manifest["kind"], "batch_offload_manifest");
        assert_eq!(manifest["manifest"].as_bool(), Some(true));
        assert_eq!(manifest["items"].as_array().unwrap().len(), expected.len());
        assert_eq!(
            store.writes(),
            expected.len() + 1,
            "manifest mode writes one per-item artifact per item plus the manifest"
        );
        for (index, result) in parsed.results.iter().enumerate() {
            let structured = result.structured.as_ref().expect("item contract");
            let contract_ref = &structured["fileRef"];
            assert_eq!(contract_ref["kind"], "offloaded_output");
            let new_id = contract_ref["id"].as_str().unwrap();
            assert_ne!(new_id, expected[index].0["id"].as_str().unwrap());
            if let Some(stderr_ref) = &expected[index].1 {
                assert_ne!(new_id, stderr_ref["id"].as_str().unwrap());
            }
            let stored: ToolOutput =
                serde_json::from_slice(&store.artifact(&ArtifactId::parse(new_id).unwrap()))
                    .expect("stored artifact is a complete ToolOutput");
            let stored_structured = stored
                .structured
                .as_ref()
                .expect("stored payload keeps the original structured output");
            assert_eq!(
                stored_structured["stdout"]["fileCapture"]["fileRef"],
                expected[index].0
            );
            if let Some(stderr_ref) = &expected[index].1 {
                assert_eq!(
                    stored_structured["stderr"]["fileCapture"]["fileRef"],
                    *stderr_ref
                );
            }
            assert_eq!(
                stored_structured["exitCode"],
                json!(expected[index].2),
                "exitCode must survive manifest-mode offloading"
            );
            assert_eq!(stored_structured["status"], "completed");
            assert_eq!(stored.content.text(), expected[index].3);
            // The manifest must point at the new per-item artifact rather than
            // at one original nested capture, which would drop the rest of the
            // item's metadata.
            let entry = &manifest["items"][index];
            assert_eq!(entry["index"], json!(index));
            assert_eq!(entry["status"], "Completed");
            assert_eq!(entry["fileRef"], *contract_ref);
            assert!(entry.get("sizeBytes").is_some());
        }
    }
}
