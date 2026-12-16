//! In-process local media readers. No OCR, PDF rendering, remote URLs or shell
//! programs. File paths use the same confinement rules as local text tools.
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use eliteforge_agent_core::FileReferenceReaderService;
use eliteforge_agent_core::*;
use eliteforge_agent_file_access::{ConfinedFile, ConfinedFileReader, FileSystemToolsConfig};

use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::{Cursor, Write},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

/// Minimum image width and height in pixels accepted by downstream vision models.
pub const MIN_IMAGE_DIMENSION_PX: u32 = 10;
/// Internal URI prefix for deferred path-based local media reads.
pub const LOCAL_MEDIA_PATH_PREFIX: &str = "local-media:path:";
/// Internal URI prefix for deferred attachment reference media reads.
pub const LOCAL_MEDIA_FILEREF_PREFIX: &str = "local-media:fileref:";

/// Supplies per-run filesystem confinement rules when media tools or resolvers are
/// installed at host scope across sessions with different workspace roots.
#[async_trait]
pub trait MediaScopeProvider: Send + Sync {
    async fn scope(&self, run: &RunContext) -> Option<FileSystemToolsConfig>;
}

#[derive(Clone)]
pub struct MediaToolsConfig {
    scope: FileSystemToolsConfig,
    reader: ConfinedFileReader,
    max_bytes: usize,
    max_pixels: u64,
    max_pages: u32,
    max_text_bytes: usize,
    image_tokens: Option<usize>,
    deferred_media: bool,
}
impl MediaToolsConfig {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let max_bytes = 8 * 1024 * 1024;
        let scope = FileSystemToolsConfig::new(root).with_max_read_bytes(max_bytes);
        Self {
            reader: ConfinedFileReader::from_config(scope.clone()),
            scope,
            max_bytes,
            max_pixels: 16_000_000,
            max_pages: 10,
            max_text_bytes: 64 * 1024,
            image_tokens: None,
            deferred_media: true,
        }
    }
    pub fn with_filesystem_scope(mut self, scope: FileSystemToolsConfig) -> Self {
        // ConfinedFileReader caps reads at scope.max_read_bytes (64 KiB text default),
        // so align the reader scope with this media config's byte budget.
        self.scope = scope.with_max_read_bytes(self.max_bytes);
        self.reader = ConfinedFileReader::from_config(self.scope.clone());
        self
    }
    pub fn with_max_bytes(mut self, bytes: usize) -> Self {
        self.max_bytes = bytes.clamp(1, 32 * 1024 * 1024);
        self.scope = self.scope.clone().with_max_read_bytes(self.max_bytes);
        self.reader = ConfinedFileReader::from_config(self.scope.clone());
        self
    }
    pub fn with_max_pixels(mut self, pixels: u64) -> Self {
        self.max_pixels = pixels.clamp(1, 32_000_000);
        self
    }
    pub fn with_pdf_limits(mut self, pages: u32, text_bytes: usize) -> Self {
        self.max_pages = pages.clamp(1, 100);
        self.max_text_bytes = text_bytes.clamp(1, 1024 * 1024);
        self
    }
    /// Supply the host/provider's media token estimate for budgeted model calls.
    /// None deliberately preserves the core's fail-closed budget behavior.
    pub fn with_image_token_estimate(mut self, tokens: usize) -> Self {
        self.image_tokens = Some(tokens.max(1));
        self
    }
    /// Emit inline base64 data URIs instead of zero-copy deferred `local-media:` URIs.
    pub fn with_inline_base64(mut self, inline: bool) -> Self {
        self.deferred_media = !inline;
        self
    }
    pub fn filesystem_scope(&self) -> &FileSystemToolsConfig {
        &self.scope
    }
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }
    pub fn deferred_media(&self) -> bool {
        self.deferred_media
    }
}

#[derive(Clone)]
pub struct MediaToolsPlugin {
    config: MediaToolsConfig,
    scope_provider: Option<Arc<dyn MediaScopeProvider>>,
}
impl MediaToolsPlugin {
    pub fn new(config: MediaToolsConfig) -> Self {
        Self {
            config,
            scope_provider: None,
        }
    }
    pub fn with_scope_provider(mut self, provider: Arc<dyn MediaScopeProvider>) -> Self {
        self.scope_provider = Some(provider);
        self
    }
}
#[async_trait]
impl Plugin for MediaToolsPlugin {
    fn id(&self) -> &str {
        "framework.media.tools"
    }
    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        ToolProviderPlugin::new(
            self.id(),
            MediaProvider {
                config: self.config.clone(),
                scope_provider: self.scope_provider.clone(),
                slots: Arc::new(tokio::sync::Semaphore::new(2)),
            },
        )
        .install(context)
        .await?;
        local_media_resolver_plugin(self.config.clone(), self.scope_provider.clone())
            .install(context)
            .await
    }
}

/// Builds a standalone plugin that resolves `local-media:path:` and `local-media:fileref:`
/// deferred URIs using a fixed media configuration.
pub fn local_media_resolver(config: MediaToolsConfig) -> MediaSourceResolverPlugin {
    local_media_resolver_plugin(config, None)
}

/// Builds a standalone plugin that resolves `local-media:path:` and `local-media:fileref:`
/// deferred URIs using a dynamic per-run filesystem scope provider.
pub fn scoped_local_media_resolver(
    base_config: MediaToolsConfig,
    provider: Arc<dyn MediaScopeProvider>,
) -> MediaSourceResolverPlugin {
    local_media_resolver_plugin(base_config, Some(provider))
}

fn local_media_resolver_plugin(
    config: MediaToolsConfig,
    scope_provider: Option<Arc<dyn MediaScopeProvider>>,
) -> MediaSourceResolverPlugin {
    MediaSourceResolverPlugin::new(
        "framework.media.local-resolver",
        LocalMediaSourceResolver {
            config,
            scope_provider,
            slots: Arc::new(tokio::sync::Semaphore::new(2)),
        },
    )
}

fn validate_resolved_image_bytes(bytes: &[u8]) -> Result<(), AgentError> {
    let format = image::guess_format(bytes)
        .map_err(|_| AgentError::Run("resolved local media is not a recognized image".into()))?;
    match format {
        image::ImageFormat::Png
        | image::ImageFormat::Jpeg
        | image::ImageFormat::WebP
        | image::ImageFormat::Gif => Ok(()),
        _ => Err(AgentError::Run(
            "resolved local media must be PNG, JPEG, WebP, or GIF".into(),
        )),
    }
}

/// Resolves deferred `local-media:` URIs back into bytes on demand right before model dispatch.
pub struct LocalMediaSourceResolver {
    config: MediaToolsConfig,
    scope_provider: Option<Arc<dyn MediaScopeProvider>>,
    slots: Arc<tokio::sync::Semaphore>,
}

#[async_trait]
impl MediaSourceResolver for LocalMediaSourceResolver {
    fn supports(&self, uri: &str) -> bool {
        uri.starts_with(LOCAL_MEDIA_PATH_PREFIX) || uri.starts_with(LOCAL_MEDIA_FILEREF_PREFIX)
    }

    async fn resolve(&self, uri: &str, run: &RunContext) -> Result<Vec<u8>, AgentError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let _permit = tokio::select! {
            biased;
            _ = run.cancellation.cancelled() => return Err(AgentError::Cancelled),
            permit = tokio::time::timeout_at(deadline, self.slots.clone().acquire_owned()) => {
                permit
                    .map_err(|_| AgentError::Run("local media resolve timed out waiting for slot".into()))?
                    .map_err(|_| AgentError::Run("local media resolver closed".into()))?
            }
        };

        if let Some(path) = uri.strip_prefix(LOCAL_MEDIA_PATH_PREFIX) {
            #[cfg(windows)]
            let path = path.strip_prefix("//?/").unwrap_or(path);
            let scope = match &self.scope_provider {
                Some(provider) => provider.scope(run).await.ok_or_else(|| {
                    AgentError::Run(format!("local media scope unavailable for {path}"))
                })?,
                None => self.config.scope.clone(),
            };
            let max_bytes = self.config.max_bytes;
            let reader = ConfinedFileReader::from_config(scope.with_max_read_bytes(max_bytes));
            let path = path.to_string();
            let cancel = run.cancellation.clone();
            let worker = tokio::task::spawn_blocking(move || {
                if cancel.is_cancelled() {
                    return Err(AgentError::Cancelled);
                }
                let file = reader
                    .read(&path, max_bytes)
                    .map_err(|e| AgentError::Run(e.to_string()))?;
                validate_resolved_image_bytes(&file.bytes)?;
                Ok(file.bytes)
            });
            return tokio::select! {
                biased;
                _ = run.cancellation.cancelled() => Err(AgentError::Cancelled),
                result = tokio::time::timeout_at(deadline, worker) => {
                    result
                        .map_err(|_| AgentError::Run("local media resolve timed out".into()))?
                        .map_err(|e| AgentError::Run(format!("local media resolve failed: {e}")))?
                }
            };
        }

        if let Some(raw_ref) = uri.strip_prefix(LOCAL_MEDIA_FILEREF_PREFIX) {
            let reference: Value = serde_json::from_str(raw_ref).map_err(|e| {
                AgentError::Run(format!("invalid local-media fileRef payload: {e}"))
            })?;
            let service = run
                .extensions
                .get::<FileReferenceReaderService>()
                .ok_or_else(|| AgentError::Run("file reference reader is not installed".into()))?;
            let max_bytes = self.config.max_bytes;
            let file = tokio::select! {
                biased;
                _ = run.cancellation.cancelled() => return Err(AgentError::Cancelled),
                result = tokio::time::timeout_at(deadline, service.0.read(reference, max_bytes, run)) => {
                    result
                        .map_err(|_| AgentError::Run("local media fileRef resolve timed out".into()))?
                        .map_err(|e| AgentError::Run(e.to_string()))?
                }
            };
            if file.bytes.len() > max_bytes {
                return Err(AgentError::Run("media exceeds byte limit".into()));
            }
            validate_resolved_image_bytes(&file.bytes)?;
            return Ok(file.bytes);
        }

        Err(AgentError::Run(format!(
            "unsupported local media uri: {uri}"
        )))
    }
}
/// Reusable provider for run-scoped host installation and unified discovery.
#[async_trait]
impl ToolProvider for MediaToolsPlugin {
    fn catalog_metadata(&self) -> Option<Vec<eliteforge_agent_core::ToolCatalogEntry>> {
        Some(
            media_tool_catalog()
                .into_iter()
                .map(|descriptor| eliteforge_agent_core::ToolCatalogEntry {
                    descriptor,
                    domain_code: Some("media".into()),
                    category: Some(media_tool_category()),
                })
                .collect(),
        )
    }
    fn descriptors(&self) -> Option<Vec<ToolDescriptor>> {
        Some(media_tool_catalog())
    }
    async fn lease(&self, context: &RunContext) -> Result<ToolLease, AgentError> {
        let config = match &self.scope_provider {
            Some(provider) => match provider.scope(context).await {
                Some(scope) => self.config.clone().with_filesystem_scope(scope),
                None => self.config.clone(),
            },
            None => self.config.clone(),
        };
        MediaProvider {
            config,
            scope_provider: self.scope_provider.clone(),
            slots: Arc::new(tokio::sync::Semaphore::new(2)),
        }
        .lease(context)
        .await
    }
}

pub fn media_tool_catalog() -> Vec<ToolDescriptor> {
    [true, false].into_iter().map(|image| {
        let (id, name, description) = if image { ("media.read_image", "media_read_image", "plugin.tools.media.description.read_image") }
            else { ("media.read_pdf", "media_read_pdf", "plugin.tools.media.description.read_pdf") };
        let mut schema = json!({"type":"object","additionalProperties":false,"oneOf":[{"required":["path"]},{"required":["fileRef"]}],"properties":{"path":{"type":"string","minLength":1},"fileRef":{"type":"object"}}});
        if !image { schema["properties"]["startPage"]=json!({"type":"integer","minimum":1}); schema["properties"]["endPage"]=json!({"type":"integer","minimum":1}); }
        ToolDescriptor::new(id, name, description, schema)
            .with_display_resource(include_str!("tool-display.json"))
            .with_model_display_resource(include_str!("tool-display.json"))
            .with_operation_kind(eliteforge_agent_core::ToolOperationKind::Query)
    }).collect()
}

pub fn media_tool_category() -> eliteforge_agent_core::ToolCategory {
    eliteforge_agent_core::ToolCategory::named("document.media", "Document and media tools")
}

struct MediaProvider {
    config: MediaToolsConfig,
    scope_provider: Option<Arc<dyn MediaScopeProvider>>,
    slots: Arc<tokio::sync::Semaphore>,
}
#[async_trait]
impl ToolProvider for MediaProvider {
    fn catalog_metadata(&self) -> Option<Vec<eliteforge_agent_core::ToolCatalogEntry>> {
        Some(
            media_tool_catalog()
                .into_iter()
                .map(|descriptor| eliteforge_agent_core::ToolCatalogEntry {
                    descriptor,
                    domain_code: Some("media".into()),
                    category: Some(media_tool_category()),
                })
                .collect(),
        )
    }
    async fn lease(&self, run: &RunContext) -> Result<ToolLease, AgentError> {
        let config = match &self.scope_provider {
            Some(provider) => match provider.scope(run).await {
                Some(scope) => self.config.clone().with_filesystem_scope(scope),
                None => self.config.clone(),
            },
            None => self.config.clone(),
        };
        Ok(ToolLease::new(
            media_tool_catalog()
                .into_iter()
                .enumerate()
                .map(|(index, descriptor)| {
                    ToolBinding::new(
                        descriptor,
                        MediaTool {
                            config: config.clone(),
                            slots: self.slots.clone(),
                            image: index == 0,
                        },
                    )
                    .with_category(media_tool_category())
                    .parallel_safe()
                })
                .collect(),
        ))
    }
}
struct MediaTool {
    config: MediaToolsConfig,
    slots: Arc<tokio::sync::Semaphore>,
    image: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Input {
    path: Option<String>,
    file_ref: Option<Value>,
    start_page: Option<u32>,
    end_page: Option<u32>,
}
#[async_trait]
impl Tool for MediaTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let input: Input = serde_json::from_value(arguments).map_err(|e| failed(e.to_string()))?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let permit = tokio::select! {biased;
            _=context.cancellation.cancelled()=>return Err(failed("media read cancelled")),
            permit=tokio::time::timeout_at(deadline,self.slots.clone().acquire_owned())=>permit.map_err(|_|failed("media read timed out"))?.map_err(|_|failed("media reader closed"))?
        };
        let referenced = match (&input.path, &input.file_ref) {
            (Some(_), None) => None,
            (None, Some(reference)) => {
                let service = context
                    .extensions
                    .get::<FileReferenceReaderService>()
                    .ok_or_else(|| failed("file reference reader is not installed"))?;
                let file = tokio::select! {biased;
                    _ = context.cancellation.cancelled() => return Err(failed("media read cancelled")),
                    result = tokio::time::timeout_at(deadline, service.0.read(reference.clone(), self.config.max_bytes, context)) => result.map_err(|_| failed("media read timed out"))??,
                };
                if file.bytes.len() > self.config.max_bytes {
                    return Err(failed("media exceeds byte limit"));
                }
                Some((
                    ConfinedFile {
                        path: file.name,
                        bytes: file.bytes,
                    },
                    file.reference,
                ))
            }
            _ => return Err(failed("provide exactly one of path or fileRef")),
        };
        let config = self.config.clone();
        let mut worker_context = context.clone();
        worker_context.cancellation = context.cancellation.child_token();
        let _cancel_worker_on_exit = worker_context.cancellation.clone().drop_guard();
        let image = self.image;
        // The permit stays in the blocking worker even if the caller is dropped,
        // so cancellation cannot create unbounded parallel decoder workers.
        let worker = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            active(&worker_context)?;
            let (file, file_reference) = match referenced {
                Some((file, file_reference)) => (file, Some(file_reference)),
                None => (
                    config.reader.read(
                        input.path.as_deref().expect("validated path"),
                        config.max_bytes,
                    )?,
                    None,
                ),
            };
            active(&worker_context)?;
            if image {
                read_image(
                    &config,
                    file.path,
                    &file.bytes,
                    file_reference.as_ref(),
                    &worker_context,
                )
            } else {
                read_pdf(&config, file.path, &file.bytes, input, &worker_context)
            }
        });
        tokio::select! {biased;
            _=context.cancellation.cancelled()=>Err(failed("media read cancelled")),
            result=tokio::time::timeout_at(deadline,worker)=>result.map_err(|_|failed("media read timed out"))?.map_err(|_|failed("media decoder failed while parsing the file"))?
        }
    }
}

fn read_image(
    config: &MediaToolsConfig,
    path: String,
    bytes: &[u8],
    file_reference: Option<&Value>,
    context: &RunContext,
) -> Result<ToolOutput, ToolError> {
    let format = image::guess_format(bytes).map_err(|_| failed("unrecognized image format"))?;
    let mime = match format {
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::WebP => "image/webp",
        image::ImageFormat::Gif => "image/gif",
        _ => return Err(failed("only PNG/JPEG/WebP/GIF images are supported")),
    };
    let (width, height) = image::ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|e| failed(e.to_string()))?;
    if width == 0 || height == 0 {
        return Err(failed("image has invalid zero dimensions"));
    }
    if width < MIN_IMAGE_DIMENSION_PX || height < MIN_IMAGE_DIMENSION_PX {
        return Err(failed(format!(
            "image dimensions {width}x{height}px are below minimum {MIN_IMAGE_DIMENSION_PX}x{MIN_IMAGE_DIMENSION_PX}px (width >= {MIN_IMAGE_DIMENSION_PX}px and height >= {MIN_IMAGE_DIMENSION_PX}px required)"
        )));
    }
    if u64::from(width) * u64::from(height) > config.max_pixels {
        return Err(failed("image exceeds pixel limit"));
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    reader
        .decode()
        .map_err(|e| failed(format!("invalid image: {e}")))?;
    active(context)?;
    let source = if config.deferred_media {
        let uri = match file_reference {
            Some(reference) => {
                let encoded = serde_json::to_string(reference)
                    .map_err(|e| failed(format!("failed to encode fileRef: {e}")))?;
                format!("{LOCAL_MEDIA_FILEREF_PREFIX}{encoded}")
            }
            None => format!("{LOCAL_MEDIA_PATH_PREFIX}{path}"),
        };
        MediaSource::Url(uri)
    } else {
        MediaSource::Base64(STANDARD.encode(bytes))
    };
    let data =
        json!({"path":path,"mimeType":mime,"width":width,"height":height,"sizeBytes":bytes.len()});
    Ok(ToolOutput {
        structured: Some(data.clone()),
        content: Content(vec![
            ContentBlock::Text {
                text: data.to_string(),
            },
            ContentBlock::Media {
                media: MediaContent {
                    mime_type: mime.into(),
                    source,
                    name: Some(path),
                    estimated_tokens: config.image_tokens,
                },
            },
        ]),
        ..Default::default()
    })
}

struct TextBuffer<'a> {
    bytes: Vec<u8>,
    limit: usize,
    truncated: bool,
    context: &'a RunContext,
    started: Instant,
}
impl Write for TextBuffer<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.context.is_cancelled() || self.started.elapsed() > Duration::from_secs(10) {
            return Err(std::io::Error::other(
                "PDF extraction cancelled or timed out",
            ));
        }
        if self.bytes.len().saturating_add(bytes.len()) > self.limit {
            self.truncated = true;
            return Err(std::io::Error::other("PDF text byte limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn read_pdf(
    config: &MediaToolsConfig,
    path: String,
    bytes: &[u8],
    input: Input,
    context: &RunContext,
) -> Result<ToolOutput, ToolError> {
    if !bytes.starts_with(b"%PDF-") {
        return Err(failed("file is not a PDF"));
    }
    let start = input.start_page.unwrap_or(1);
    let requested_end = input
        .end_page
        .unwrap_or(start.saturating_add(config.max_pages - 1));
    if start == 0 || requested_end < start || requested_end - start >= config.max_pages {
        return Err(failed(
            "invalid page range or page count exceeds host limit",
        ));
    }
    let doc = pdf_extract::Document::load_mem_with_options(
        bytes,
        pdf_extract::LoadOptions {
            strict: true,
            ..Default::default()
        },
    )
    .map_err(|e| failed(format!("invalid PDF: {e}")))?;
    active(context)?;
    if doc.is_encrypted() {
        return Err(failed("encrypted PDF is not supported"));
    }
    let count = doc.get_pages().len();
    if count > 1000 || start as usize > count {
        return Err(failed(
            "PDF page count or requested start page is out of range",
        ));
    }
    let end = requested_end.min(count as u32);
    let started = Instant::now();
    let mut rows = Vec::new();
    let mut total = 0usize;
    let mut truncated = false;
    for page in start..=end {
        active(context)?;
        let mut buffer = TextBuffer {
            bytes: Vec::new(),
            limit: config.max_text_bytes.saturating_sub(total),
            truncated: false,
            context,
            started,
        };
        let result = pdf_extract::output_doc_page(
            &doc,
            &mut pdf_extract::PlainTextOutput::new(&mut buffer as &mut dyn Write),
            page,
        );
        active(context)?;
        if let Err(error) = result
            && !buffer.truncated
        {
            return Err(failed(format!(
                "PDF page {page} extraction failed: {error}"
            )));
        }
        let text = String::from_utf8(buffer.bytes)
            .map_err(|_| failed("PDF extraction produced invalid UTF-8"))?;
        total += text.len();
        truncated = buffer.truncated;
        rows.push(json!({"page":page,"text":text,"hasText":!text.trim().is_empty(),"truncated":buffer.truncated}));
        if truncated {
            break;
        }
    }
    let last = rows
        .last()
        .and_then(|r| r["page"].as_u64())
        .unwrap_or(start as u64) as u32;
    // A truncated page cannot be resumed at its missing byte offset. Say so
    // explicitly instead of offering a cursor which would silently skip text.
    let data = json!({"path":path,"totalPages":count,"startPage":start,"endPage":last,"pages":rows,"truncated":truncated,"nextPage":if !truncated && last<count as u32 {Some(last+1)} else {None},"ocr":false});
    let mut output = ToolOutput::text(data.to_string());
    output.structured = Some(data);
    Ok(output)
}

fn active(context: &RunContext) -> Result<(), ToolError> {
    if context.is_cancelled() {
        Err(failed("media read cancelled"))
    } else {
        Ok(())
    }
}
fn failed(message: impl Into<String>) -> ToolError {
    ToolError::Failed(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    fn write_large_png(path: &std::path::Path, width: u32, height: u32) -> usize {
        let img = ImageBuffer::from_fn(width, height, |x, y| {
            let r = ((x * 37 + y * 13) % 256) as u8;
            let g = ((x * 73 + y * 29) % 256) as u8;
            let b = ((x * 19 + y * 97) % 256) as u8;
            Rgba([r, g, b, 255])
        });
        img.save_with_format(path, image::ImageFormat::Png)
            .expect("save png");
        std::fs::metadata(path).expect("metadata").len() as usize
    }

    #[tokio::test]
    async fn media_read_image_allows_files_above_64kib_with_default_fs_scope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let img_path = dir.path().join("large.png");
        let bytes = write_large_png(&img_path, 320, 320);
        assert!(bytes > 65_536, "expected >64 KiB PNG, got {bytes}");

        let scope = FileSystemToolsConfig::new(dir.path()).with_authorized_roots([dir.path()]);
        let config = MediaToolsConfig::new(".").with_filesystem_scope(scope);
        let run = ModelInvocationOptions::for_call(&RunLimits::default())
            .expect("invocation options")
            .run
            .expect("run context");
        let lease = MediaToolsPlugin::new(config)
            .lease(&run)
            .await
            .expect("lease");
        let read_image = lease
            .tools
            .into_iter()
            .find(|b| b.descriptor.call_name == "media_read_image")
            .expect("media_read_image binding");

        let output = read_image
            .executor
            .call(json!({"path": "large.png"}), &run)
            .await
            .expect("read large png");
        let structured = output.structured.expect("structured output");
        assert_eq!(structured["sizeBytes"], bytes);
        assert_eq!(structured["width"], 320);
        assert_eq!(structured["height"], 320);
    }

    #[tokio::test]
    async fn media_read_image_respects_with_max_bytes_regardless_of_builder_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let img_path = dir.path().join("medium.png");
        let bytes = write_large_png(&img_path, 320, 320);
        assert!(bytes > 80_000);

        let scope = FileSystemToolsConfig::new(dir.path());
        let config = MediaToolsConfig::new(".")
            .with_max_bytes(70_000)
            .with_filesystem_scope(scope);
        let run = ModelInvocationOptions::for_call(&RunLimits::default())
            .expect("invocation options")
            .run
            .expect("run context");
        let lease = MediaToolsPlugin::new(config)
            .lease(&run)
            .await
            .expect("lease");
        let read_image = lease
            .tools
            .into_iter()
            .find(|b| b.descriptor.call_name == "media_read_image")
            .expect("media_read_image binding");

        let err = read_image
            .executor
            .call(json!({"path": "medium.png"}), &run)
            .await
            .expect_err("should exceed 70_000 byte limit");
        assert!(err.to_string().contains("70000"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn media_read_image_emits_deferred_local_media_uri_by_default_and_resolves_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let img_path = dir.path().join("sample.png");
        let expected_size = write_large_png(&img_path, 64, 64);
        let expected_bytes = std::fs::read(&img_path).expect("read png");

        let scope = FileSystemToolsConfig::new(dir.path()).with_authorized_roots([dir.path()]);
        let config = MediaToolsConfig::new(".").with_filesystem_scope(scope);
        let run = ModelInvocationOptions::for_call(&RunLimits::default())
            .expect("invocation options")
            .run
            .expect("run context");
        let lease = MediaToolsPlugin::new(config.clone())
            .lease(&run)
            .await
            .expect("lease");
        let read_image = lease
            .tools
            .into_iter()
            .find(|b| b.descriptor.call_name == "media_read_image")
            .expect("media_read_image binding");

        let output = read_image
            .executor
            .call(json!({"path": "sample.png"}), &run)
            .await
            .expect("deferred read");
        assert_eq!(
            output.structured.as_ref().unwrap()["sizeBytes"],
            expected_size
        );
        let uri = output
            .content
            .0
            .iter()
            .find_map(|block| match block {
                ContentBlock::Media { media } => match &media.source {
                    MediaSource::Url(uri) => Some(uri.clone()),
                    MediaSource::Base64(_) => panic!("expected deferred URI, got Base64"),
                },
                _ => None,
            })
            .expect("media block");
        assert!(uri.starts_with(LOCAL_MEDIA_PATH_PREFIX), "uri={uri}");
        assert!(
            output
                .for_presentation()
                .content
                .0
                .iter()
                .all(|b| !matches!(b, ContentBlock::Media { .. }))
        );

        let resolver = LocalMediaSourceResolver {
            config,
            scope_provider: None,
            slots: Arc::new(tokio::sync::Semaphore::new(2)),
        };
        assert!(resolver.supports(&uri));
        let resolved = resolver
            .resolve(&uri, &run)
            .await
            .expect("resolve deferred");
        assert_eq!(resolved, expected_bytes);
    }

    #[tokio::test]
    async fn media_read_image_fileref_deferred_uri_round_trips_and_inline_opt_in_works() {
        struct StubRefReader(Vec<u8>);
        #[async_trait]
        impl FileReferenceReader for StubRefReader {
            async fn read(
                &self,
                reference: Value,
                _max_bytes: usize,
                _context: &RunContext,
            ) -> Result<ReferencedFile, ToolError> {
                Ok(ReferencedFile {
                    name: "attachment.png".into(),
                    bytes: self.0.clone(),
                    reference,
                })
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let img_path = dir.path().join("ref.png");
        write_large_png(&img_path, 48, 48);
        let png_bytes = std::fs::read(&img_path).expect("read png");

        let mut ext = Extensions::default();
        ext.insert(FileReferenceReaderService(Arc::new(StubRefReader(
            png_bytes.clone(),
        ))));
        let mut opts = ModelInvocationOptions::for_call(&RunLimits::default()).expect("options");
        let mut run = opts.run.take().expect("run");
        run.extensions = ext;

        let deferred_cfg = MediaToolsConfig::new(dir.path());
        let lease = MediaToolsPlugin::new(deferred_cfg.clone())
            .lease(&run)
            .await
            .expect("lease");
        let tool = lease
            .tools
            .into_iter()
            .find(|b| b.descriptor.call_name == "media_read_image")
            .expect("binding");
        let out = tool
            .executor
            .call(json!({"fileRef": {"attachmentId": "att-1"}}), &run)
            .await
            .expect("call with fileRef");
        let uri = out
            .content
            .0
            .iter()
            .find_map(|b| match b {
                ContentBlock::Media { media } => match &media.source {
                    MediaSource::Url(u) => Some(u.clone()),
                    MediaSource::Base64(_) => None,
                },
                _ => None,
            })
            .expect("deferred fileRef URI");
        assert!(uri.starts_with(LOCAL_MEDIA_FILEREF_PREFIX), "uri={uri}");
        let resolver = LocalMediaSourceResolver {
            config: deferred_cfg,
            scope_provider: None,
            slots: Arc::new(tokio::sync::Semaphore::new(2)),
        };
        assert_eq!(resolver.resolve(&uri, &run).await.unwrap(), png_bytes);

        let inline_cfg = MediaToolsConfig::new(dir.path()).with_inline_base64(true);
        let inline_lease = MediaToolsPlugin::new(inline_cfg)
            .lease(&run)
            .await
            .expect("inline lease");
        let inline_tool = inline_lease
            .tools
            .into_iter()
            .find(|b| b.descriptor.call_name == "media_read_image")
            .expect("inline binding");
        let inline_out = inline_tool
            .executor
            .call(json!({"fileRef": {"attachmentId": "att-2"}}), &run)
            .await
            .expect("inline call");
        assert!(inline_out.content.0.iter().any(|b| matches!(
            b,
            ContentBlock::Media {
                media: MediaContent {
                    source: MediaSource::Base64(_),
                    ..
                }
            }
        )));
    }
}
