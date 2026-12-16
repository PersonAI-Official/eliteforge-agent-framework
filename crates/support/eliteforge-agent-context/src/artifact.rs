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
    AgentError, ChatRequest, ChatResponse, Content, ContentBlock, MediaContent, MediaSource,
    MediaSourceResolver, MediaSourceResolverPlugin, Modality, ModelError, ModelInvocationContext,
    ModelMiddleware, ModelMiddlewarePlugin, ModelNext, Plugin, PluginContext, PluginError,
    PluginReadyContext, ResourceReference, RunContext, SessionLifecycleStore,
    SessionLifecycleStoreService, StateError, Tool, ToolBinding, ToolCatalogEntry, ToolCategory,
    ToolDescriptor, ToolError, ToolInvocationContext, ToolLease, ToolMiddleware,
    ToolMiddlewarePlugin, ToolNext, ToolOperationKind, ToolOutput, ToolProvider,
    ToolProviderPlugin,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const TOOL_OUTPUT_MIME: &str = "application/vnd.eliteforge-agent-framework.tool-output+json";
pub const TOOL_OUTPUT_OFFLOAD_PLUGIN_ID: &str = "framework.context.artifact-offload";
pub const DEFAULT_ARTIFACT_READ_TOOL_ID: &str = "artifact.read";
pub const DEFAULT_ARTIFACT_READ_CALL_NAME: &str = "artifact_read";

pub use eliteforge_agent_context_contracts::{
    ArtifactChunk, ArtifactError, ArtifactId, ArtifactMetadata, ArtifactStore, ArtifactStorePlugin,
    ArtifactStoreService,
};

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
    /// Minimum decoded byte size before inline `MediaSource::Base64` blocks offload to `ArtifactStore`.
    /// `Some(0)` offloads all inline Base64 blocks; `None` disables media offloading.
    pub media_threshold_bytes: Option<usize>,
    pub read_tool_id: String,
    pub read_tool_call_name: String,
    pub excluded_tools: HashSet<String>,
}

impl Default for ToolOutputOffloadConfig {
    fn default() -> Self {
        Self {
            text_threshold_bytes: 64 * 1024,
            preview_bytes: 4 * 1024,
            media_threshold_bytes: Some(0),
            read_tool_id: DEFAULT_ARTIFACT_READ_TOOL_ID.into(),
            read_tool_call_name: DEFAULT_ARTIFACT_READ_CALL_NAME.into(),
            excluded_tools: HashSet::new(),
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
    media_threshold_bytes: Option<usize>,
    excluded_tools: HashSet<String>,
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
        if !config.read_tool_id.trim().is_empty() {
            excluded_tools.insert(config.read_tool_id);
        }
        Ok(Self {
            store,
            lifecycle: None,
            threshold_bytes: config.text_threshold_bytes,
            preview_bytes: config.preview_bytes,
            media_threshold_bytes: config.media_threshold_bytes,
            excluded_tools,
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
        let metadata = self.store.put(bytes, cancellation.clone()).await?;
        if let (Some(lifecycle), Some(session)) = (&self.lifecycle, session_id)
            && !session.trim().is_empty()
        {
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
                                    let metadata = self
                                        .store_and_attach(bytes, session_id, cancellation.clone())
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

        // Channel B: Measure non-media content + structured payload against text_threshold_bytes.
        let non_media_refs: Vec<&ContentBlock> = output
            .content
            .0
            .iter()
            .filter(|block| !matches!(block, ContentBlock::Media { .. }))
            .collect();
        let mut counter = BoundedBuffer::counting(self.threshold_bytes);
        if serde_json::to_writer(&mut counter, &(&non_media_refs, &output.structured)).is_ok() {
            return Ok(stored);
        }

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
        let reference = ResourceReference {
            uri: format!("{}{}", MediaSource::ARTIFACT_URI_PREFIX, metadata.id),
            mime_type: Some(TOOL_OUTPUT_MIME.into()),
            name: Some("Original tool output".into()),
            size_bytes: Some(metadata.size_bytes),
        };
        output.structured = None;
        output.result_reference = Some(Box::new(reference.clone()));
        let mut next_content = vec![
            ContentBlock::Text {
                text: format!(
                    "Tool output stored as artifact {} ({} bytes). Preview:\n{}",
                    metadata.id, metadata.size_bytes, preview
                ),
            },
            ContentBlock::Resource {
                resource: reference,
            },
        ];
        next_content.extend(preserved_media);
        output.content = next_content.into();
        stored.push(metadata);
        Ok(stored)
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

fn content_preview(content: &Content, limit: usize) -> String {
    let mut preview = String::new();
    for block in &content.0 {
        if let ContentBlock::Text { text } = block {
            let mut length = text.len().min(limit - preview.len());
            while !text.is_char_boundary(length) {
                length -= 1;
            }
            preview.push_str(&text[..length]);
            if length < text.len() || preview.len() == limit {
                break;
            }
        }
    }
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

/// Resolves `artifact:<uuid>` media URIs back into bytes from `ArtifactStore`.
#[derive(Clone)]
pub struct ArtifactMediaResolver {
    store: Arc<dyn ArtifactStore>,
}

impl ArtifactMediaResolver {
    pub fn new(store: Arc<dyn ArtifactStore>) -> Self {
        Self { store }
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
        ArtifactMediaResolver::new(store.clone())
            .resolve(uri, run)
            .await
    }
}

struct ArtifactReadToolProvider {
    config: ToolOutputOffloadConfig,
    store_slot: Arc<OnceLock<Arc<dyn ArtifactStore>>>,
}

impl ArtifactReadToolProvider {
    fn descriptor(&self) -> ToolDescriptor {
        artifact_read_descriptor(
            &self.config.read_tool_id,
            &self.config.read_tool_call_name,
            self.store_slot.get().map(|store| store.max_read_bytes()),
        )
    }
}

#[async_trait]
impl ToolProvider for ArtifactReadToolProvider {
    fn descriptors(&self) -> Option<Vec<ToolDescriptor>> {
        Some(vec![self.descriptor()])
    }

    fn catalog_metadata(&self) -> Option<Vec<ToolCatalogEntry>> {
        Some(vec![ToolCatalogEntry {
            descriptor: self.descriptor(),
            domain_code: Some("context".into()),
            category: Some(ToolCategory::named("context.artifacts", "Artifact reader")),
        }])
    }

    async fn lease(&self, _context: &RunContext) -> Result<ToolLease, AgentError> {
        let Some(store) = self.store_slot.get().cloned() else {
            return Ok(ToolLease::new(Vec::new()));
        };
        Ok(ToolLease::new(vec![ArtifactReadTool::new(store).binding(
            &self.config.read_tool_id,
            &self.config.read_tool_call_name,
        )]))
    }
}

/// Framework plugin wiring automatic tool output offloading, `artifact_read`,
/// `ArtifactMediaResolver`, and `MediaHydrator` across any installation order.
pub struct ToolOutputOffloadPlugin {
    config: ToolOutputOffloadConfig,
    store_slot: Arc<OnceLock<Arc<dyn ArtifactStore>>>,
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
            offloader_slot: Arc::new(OnceLock::new()),
            hydrator: MediaHydrator::new(),
        }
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
            },
        )
        .install(context)
        .await?;
        ToolProviderPlugin::new(
            TOOL_OUTPUT_OFFLOAD_PLUGIN_ID,
            ArtifactReadToolProvider {
                config: self.config.clone(),
                store_slot: self.store_slot.clone(),
            },
        )
        .install(context)
        .await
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
        "Read a bounded byte range from an authorized artifact. Use next_offset to continue; encoding is utf8 or base64.",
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

/// Reads raw artifact bytes in bounded pages. UTF-8 pages are returned as text;
/// pages splitting a codepoint or containing binary data use base64 losslessly.
#[derive(Clone)]
pub struct ArtifactReadTool {
    store: Arc<dyn ArtifactStore>,
}
impl ArtifactReadTool {
    pub fn new(store: Arc<dyn ArtifactStore>) -> Self {
        Self { store }
    }

    pub fn binding(self, id: impl Into<String>, call_name: impl Into<String>) -> ToolBinding {
        let max_read_bytes = self.store.max_read_bytes();
        ToolBinding::new(
            artifact_read_descriptor(id, call_name, Some(max_read_bytes)),
            self,
        )
        .parallel_safe()
    }

    async fn read_arguments(
        &self,
        arguments: Value,
        token: CancellationToken,
    ) -> Result<ToolOutput, ArtifactError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Arguments {
            id: ArtifactId,
            #[serde(default)]
            offset: u64,
            length: usize,
        }
        let arguments: Arguments = serde_json::from_value(arguments)?;
        let chunk = self
            .store
            .read(&arguments.id, arguments.offset, arguments.length, token)
            .await?;
        let (encoding, data) = match std::str::from_utf8(&chunk.bytes) {
            Ok(text) => ("utf8", text.to_owned()),
            Err(_) => ("base64", STANDARD.encode(&chunk.bytes)),
        };
        let value = json!({
            "id": chunk.metadata.id,
            "size_bytes": chunk.metadata.size_bytes,
            "offset": chunk.offset,
            "next_offset": chunk.next_offset(),
            "eof": chunk.eof(),
            "encoding": encoding,
            "data": data,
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
            result = self.read_arguments(arguments, token.clone()) => result.map_err(|e| ToolError::Failed(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eliteforge_agent_core::{
        ChatModel, ChatStream, ContextBudget, Extensions, GenerationOptions, Message,
        ModelDescriptor, ModelInvocationOptions, ModelRef, RunLimits, TokenEstimator,
    };
    use std::collections::HashMap;
    use tokio::sync::Mutex;

    #[derive(Default)]
    struct MemoryArtifactStore {
        blobs: Mutex<HashMap<ArtifactId, Vec<u8>>>,
    }

    #[async_trait]
    impl ArtifactStore for MemoryArtifactStore {
        fn max_artifact_bytes(&self) -> usize {
            16 * 1024 * 1024
        }
        fn max_read_bytes(&self) -> usize {
            4096
        }
        async fn put(
            &self,
            bytes: Vec<u8>,
            _cancellation: CancellationToken,
        ) -> Result<ArtifactMetadata, ArtifactError> {
            let id = ArtifactId::new();
            let size_bytes = bytes.len() as u64;
            self.blobs.lock().await.insert(id.clone(), bytes);
            Ok(ArtifactMetadata { id, size_bytes })
        }
        async fn read(
            &self,
            id: &ArtifactId,
            offset: u64,
            length: usize,
            _cancellation: CancellationToken,
        ) -> Result<ArtifactChunk, ArtifactError> {
            let guard = self.blobs.lock().await;
            let bytes = guard.get(id).ok_or(ArtifactError::NotFound)?;
            let start = (offset as usize).min(bytes.len());
            let end = start.saturating_add(length).min(bytes.len());
            Ok(ArtifactChunk {
                metadata: ArtifactMetadata {
                    id: id.clone(),
                    size_bytes: bytes.len() as u64,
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
            self.blobs.lock().await.remove(id);
            Ok(())
        }
    }

    struct CaptureModel {
        seen_requests: Arc<Mutex<Vec<ChatRequest>>>,
    }

    #[async_trait]
    impl ChatModel for CaptureModel {
        async fn generate(
            &self,
            _model_id: &str,
            request: ChatRequest,
            _stream: &dyn ChatStream,
        ) -> Result<ChatResponse, ModelError> {
            self.seen_requests.lock().await.push(request);
            Ok(ChatResponse::text("ok"))
        }
    }

    struct DummyStream;
    #[async_trait]
    impl ChatStream for DummyStream {
        async fn text_delta(&self, _text: &str) {}
        async fn reasoning_delta(&self, _text: &str) {}
    }

    struct SimpleEstimator;
    #[async_trait]
    impl TokenEstimator for SimpleEstimator {
        async fn message(&self, _model: &ModelRef, message: &Message) -> Result<usize, ModelError> {
            Ok(message.content.text().len() + 16)
        }
        async fn request(
            &self,
            _model: &ModelRef,
            request: &ChatRequest,
        ) -> Result<usize, ModelError> {
            Ok(request
                .messages
                .iter()
                .map(|m| m.content.text().len() + 16)
                .sum())
        }
    }

    struct PrefixResolver {
        prefix: &'static str,
        payload: Vec<u8>,
        calls: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl MediaSourceResolver for PrefixResolver {
        fn supports(&self, uri: &str) -> bool {
            uri.starts_with(self.prefix)
        }
        async fn resolve(&self, _uri: &str, _run: &RunContext) -> Result<Vec<u8>, AgentError> {
            *self.calls.lock().await += 1;
            Ok(self.payload.clone())
        }
    }

    #[tokio::test]
    async fn offloader_moves_base64_media_to_artifact_and_skips_local_media() {
        let store = Arc::new(MemoryArtifactStore::default());
        let offloader = ToolOutputOffloader::new(store.clone(), 64 * 1024, 4 * 1024).unwrap();
        let raw_png = vec![137u8, 80, 78, 71, 1, 2, 3, 4];
        let mut output = ToolOutput {
            structured: Some(json!({"path": "img.png"})),
            content: Content(vec![
                ContentBlock::Text {
                    text: "{\"path\":\"img.png\"}".into(),
                },
                ContentBlock::Media {
                    media: MediaContent {
                        mime_type: "image/png".into(),
                        source: MediaSource::Base64(STANDARD.encode(&raw_png)),
                        name: Some("ephemeral.png".into()),
                        estimated_tokens: Some(64),
                    },
                },
                ContentBlock::Media {
                    media: MediaContent {
                        mime_type: "image/png".into(),
                        source: MediaSource::Url("local-media:path:sample.png".into()),
                        name: Some("sample.png".into()),
                        estimated_tokens: Some(64),
                    },
                },
            ]),
            ..ToolOutput::default()
        };

        let stored = offloader
            .offload_for_session(&mut output, None, CancellationToken::new())
            .await
            .expect("offload");
        assert_eq!(stored.len(), 1, "only Base64 media should be stored");

        let media_sources: Vec<_> = output
            .content
            .0
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Media { media } => Some(media.source.clone()),
                _ => None,
            })
            .collect();
        assert!(matches!(&media_sources[0], MediaSource::Url(u) if u.starts_with("artifact:")));
        assert_eq!(
            media_sources[1],
            MediaSource::Url("local-media:path:sample.png".into())
        );

        let resolver = ArtifactMediaResolver::new(store);
        let uri = match &media_sources[0] {
            MediaSource::Url(u) => u,
            _ => unreachable!(),
        };
        assert!(resolver.supports(uri));
        let run = ModelInvocationOptions::for_call(&RunLimits::default())
            .unwrap()
            .run
            .unwrap();
        assert_eq!(resolver.resolve(uri, &run).await.unwrap(), raw_png);
    }

    #[tokio::test]
    async fn offloader_preserves_media_when_oversized_text_is_offloaded() {
        let store = Arc::new(MemoryArtifactStore::default());
        let offloader = ToolOutputOffloader::new(store, 256, 64).unwrap();
        let big_text = "x".repeat(1024);
        let mut output = ToolOutput {
            structured: Some(json!({"blob": big_text})),
            content: Content(vec![
                ContentBlock::Text {
                    text: "a".repeat(512),
                },
                ContentBlock::Media {
                    media: MediaContent {
                        mime_type: "image/png".into(),
                        source: MediaSource::Url("local-media:path:keep.png".into()),
                        name: Some("keep.png".into()),
                        estimated_tokens: Some(64),
                    },
                },
            ]),
            ..ToolOutput::default()
        };

        let stored = offloader
            .offload_for_session(&mut output, None, CancellationToken::new())
            .await
            .expect("offload oversized text");
        assert_eq!(stored.len(), 1);
        assert!(output.structured.is_none());
        assert!(output.result_reference.is_some());
        assert!(output.content.0.iter().any(|b| matches!(
            b,
            ContentBlock::Media {
                media: MediaContent {
                    source: MediaSource::Url(u),
                    ..
                }
            } if u == "local-media:path:keep.png"
        )));
    }

    #[tokio::test]
    async fn media_hydrator_hydrates_for_vision_and_skips_resolver_for_text_only() {
        let calls = Arc::new(Mutex::new(0usize));
        let resolver = Arc::new(PrefixResolver {
            prefix: "local-media:path:",
            payload: vec![1, 2, 3, 4],
            calls: calls.clone(),
        });
        let hydrator = MediaHydrator::with_resolvers(vec![resolver]);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let model = CaptureModel {
            seen_requests: seen.clone(),
        };
        let stream = DummyStream;
        let run = ModelInvocationOptions::for_call(&RunLimits::default())
            .unwrap()
            .run
            .unwrap();
        let target = ModelRef::new("provider", "model");
        let req = ChatRequest {
            messages: vec![Message::user(Content(vec![
                ContentBlock::Text {
                    text: "look".into(),
                },
                ContentBlock::Media {
                    media: MediaContent {
                        mime_type: "image/png".into(),
                        source: MediaSource::Url("local-media:path:demo.png".into()),
                        name: Some("demo.png".into()),
                        estimated_tokens: Some(32),
                    },
                },
            ]))],
            tools: Vec::new(),
            extensions: Extensions::default(),
            options: GenerationOptions::default(),
        };
        let inv_ctx = ModelInvocationContext {
            model: &target,
            stage: "test",
            step: 0,
            attempt: 0,
            run: &run,
        };
        let budget = ContextBudget {
            max_messages: 64,
            max_tokens: 100_000,
        };

        // Text-only model skips resolver and degrades deferred block to text note.
        let text_desc = ModelDescriptor::new("text-only");
        hydrator
            .intercept(
                req.clone(),
                &inv_ctx,
                ModelNext {
                    middleware: &[],
                    provider: &model,
                    stream: &stream,
                    budget,
                    descriptor: &text_desc,
                    estimator: &SimpleEstimator,
                    max_total_tokens: 100_000,
                    default_output_tokens: 512,
                    run: &run,
                    target: &target,
                    authorized_tools: &[],
                },
            )
            .await
            .expect("text-only run");
        assert_eq!(*calls.lock().await, 0);

        // Vision model hydrates deferred URI into Base64 right before provider dispatch.
        let vision_desc =
            ModelDescriptor::new("vision").with_input_modalities([Modality::Text, Modality::Image]);
        hydrator
            .intercept(
                req,
                &inv_ctx,
                ModelNext {
                    middleware: &[],
                    provider: &model,
                    stream: &stream,
                    budget,
                    descriptor: &vision_desc,
                    estimator: &SimpleEstimator,
                    max_total_tokens: 100_000,
                    default_output_tokens: 512,
                    run: &run,
                    target: &target,
                    authorized_tools: &[],
                },
            )
            .await
            .expect("vision run");
        assert_eq!(*calls.lock().await, 1);
        let recorded = seen.lock().await;
        let last = recorded.last().unwrap();
        assert!(last.messages[0].content.0.iter().any(|b| matches!(
            b,
            ContentBlock::Media {
                media: MediaContent {
                    source: MediaSource::Base64(b64),
                    ..
                }
            } if b64 == &STANDARD.encode([1u8, 2, 3, 4])
        )));
    }
}
