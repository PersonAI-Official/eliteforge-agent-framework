//! Default replaceable `framework.media-hydrator` implementation.
//!
//! All images dispatched to multimodal models are compressed through a single
//! unified pipeline targeting `max_image_size_bytes` (default 300 KiB), scaled
//! within `max_image_edge_px` (default 1568 px), deduplicated newest-first by
//! URI and SHA-256, and capped at `max_recent_images` (default 20) as well as
//! the remaining request byte budget. Original files stored by the host are
//! never modified.

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use eliteforge_agent_core::{
    AgentError, ChatRequest, ContentBlock, MediaContent, MediaHydrationContext,
    MediaHydrator as MediaHydratorExt, MediaSource, Modality, ModelError,
};
use image::{ImageFormat, ImageReader};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::io::Cursor;
use std::sync::{Arc, Mutex};

pub const DEFAULT_MAX_IMAGE_SIZE_KB: usize = 300;
pub const DEFAULT_MAX_IMAGE_SIZE_BYTES: usize = DEFAULT_MAX_IMAGE_SIZE_KB * 1024;
pub const DEFAULT_MAX_RECENT_IMAGES: usize = 20;
pub const DEFAULT_MAX_IMAGE_EDGE_PX: u32 = 1568;
pub const DEFAULT_MAX_REQUEST_BYTES_FALLBACK: usize = 16 * 1024 * 1024;
pub const DEFAULT_MEDIA_HYDRATOR_PLUGIN_ID: &str = "framework.media-hydrator.default";

const MAX_CACHE_ENTRIES: usize = 32;
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MIN_NON_MEDIA_RESERVE_BYTES: usize = 512 * 1024;
const PER_IMAGE_ENVELOPE_BYTES: usize = 128;
const MIN_IMAGE_DIMENSION_PX: u32 = 10;
const MAX_DECODE_DIMENSION_PX: u32 = 16_384;
const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;

/// Dynamic configuration for [`DefaultMediaHydrator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaHydrationConfig {
    pub max_image_size_bytes: usize,
    pub max_recent_images: usize,
    pub max_image_edge_px: u32,
}

impl Default for MediaHydrationConfig {
    fn default() -> Self {
        Self {
            max_image_size_bytes: DEFAULT_MAX_IMAGE_SIZE_BYTES,
            max_recent_images: DEFAULT_MAX_RECENT_IMAGES,
            max_image_edge_px: DEFAULT_MAX_IMAGE_EDGE_PX,
        }
    }
}

impl MediaHydrationConfig {
    pub fn normalized(self) -> Self {
        Self {
            max_image_size_bytes: self.max_image_size_bytes.clamp(32 * 1024, 4 * 1024 * 1024),
            max_recent_images: self.max_recent_images.clamp(1, 100),
            max_image_edge_px: self.max_image_edge_px.clamp(512, 4096),
        }
    }
}

/// Callback returning the latest pack configuration for hot-reload without rebuild.
pub type MediaHydrationConfigProvider = Arc<dyn Fn() -> MediaHydrationConfig + Send + Sync>;

#[derive(Clone, Hash, PartialEq, Eq)]
struct CacheKey {
    sha256: [u8; 32],
    max_edge_px: u32,
    max_bytes: usize,
}

#[derive(Clone)]
struct CompressedImage {
    mime_type: String,
    base64: String,
    width: u32,
    height: u32,
    encoded_bytes: usize,
}

#[derive(Default)]
struct TranscodeCache {
    order: VecDeque<(CacheKey, CompressedImage)>,
    total_bytes: usize,
}

impl TranscodeCache {
    fn get(&mut self, key: &CacheKey) -> Option<CompressedImage> {
        let pos = self.order.iter().position(|(k, _)| k == key)?;
        let entry = self.order.remove(pos)?;
        let value = entry.1.clone();
        self.order.push_back(entry);
        Some(value)
    }

    fn insert(&mut self, key: CacheKey, value: CompressedImage) {
        if value.encoded_bytes > MAX_CACHE_BYTES {
            return;
        }
        if let Some(pos) = self.order.iter().position(|(k, _)| k == &key)
            && let Some((_, old)) = self.order.remove(pos)
        {
            self.total_bytes = self.total_bytes.saturating_sub(old.encoded_bytes);
        }
        while self.order.len() >= MAX_CACHE_ENTRIES
            || self.total_bytes.saturating_add(value.encoded_bytes) > MAX_CACHE_BYTES
        {
            if let Some((_, evicted)) = self.order.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.encoded_bytes);
            } else {
                break;
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(value.encoded_bytes);
        self.order.push_back((key, value));
    }
}

/// Default built-in implementation of `framework.media-hydrator`.
#[derive(Clone)]
pub struct DefaultMediaHydrator {
    config_provider: MediaHydrationConfigProvider,
    cache: Arc<Mutex<TranscodeCache>>,
}

impl Default for DefaultMediaHydrator {
    fn default() -> Self {
        Self::new(MediaHydrationConfig::default())
    }
}

impl DefaultMediaHydrator {
    pub fn new(config: MediaHydrationConfig) -> Self {
        let normalized = config.normalized();
        Self::with_provider(Arc::new(move || normalized))
    }

    pub fn with_provider(config_provider: MediaHydrationConfigProvider) -> Self {
        Self {
            config_provider,
            cache: Arc::new(Mutex::new(TranscodeCache::default())),
        }
    }

    fn effective_config(&self, context: &MediaHydrationContext<'_>) -> MediaHydrationConfig {
        let mut cfg = (self.config_provider)().normalized();
        if let Some(ov) = context.byte_limit_override {
            if let Some(edge) = ov.max_image_edge_px {
                cfg.max_image_edge_px = cfg.max_image_edge_px.min(edge.clamp(512, 4096));
            }
            if let Some(bytes) = ov.max_image_size_bytes {
                cfg.max_image_size_bytes = cfg.max_image_size_bytes.min(bytes.max(32 * 1024));
            }
            if let Some(recent) = ov.max_recent_images {
                cfg.max_recent_images = cfg.max_recent_images.min(recent.max(1));
            }
        }
        cfg
    }
}

fn mime_modality(mime: &str) -> Modality {
    let lower = mime.trim().to_ascii_lowercase();
    if lower.starts_with("image/") {
        Modality::Image
    } else if lower.starts_with("audio/") {
        Modality::Audio
    } else if lower.starts_with("video/") {
        Modality::Video
    } else if lower.starts_with("text/") {
        Modality::Text
    } else {
        Modality::Document
    }
}

fn mime_is_image(mime: &str) -> bool {
    mime.trim().to_ascii_lowercase().starts_with("image/")
}

fn estimate_json_bytes(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Null => 4,
        serde_json::Value::Bool(true) => 4,
        serde_json::Value::Bool(false) => 5,
        serde_json::Value::Number(n) => n.to_string().len(),
        serde_json::Value::String(s) => s.len().saturating_add(2),
        serde_json::Value::Array(items) => items.iter().fold(2usize, |acc, item| {
            acc.saturating_add(estimate_json_bytes(item) + 1)
        }),
        serde_json::Value::Object(map) => map.iter().fold(2usize, |acc, (k, v)| {
            acc.saturating_add(k.len() + 4 + estimate_json_bytes(v))
        }),
    }
}

fn estimate_non_media_request_bytes(request: &ChatRequest) -> usize {
    let mut total = 0usize;
    for msg in &request.messages {
        total = total.saturating_add(64);
        for block in &msg.content.0 {
            match block {
                ContentBlock::Text { text } => total = total.saturating_add(text.len()),
                ContentBlock::Json { value } => {
                    total = total.saturating_add(estimate_json_bytes(value));
                }
                ContentBlock::Resource { resource } => {
                    total = total.saturating_add(resource.uri.len() + 64);
                }
                ContentBlock::Media { .. } => {}
            }
        }
        for call in &msg.tool_calls {
            total = total.saturating_add(
                call.id.len() + call.call_name.len() + estimate_json_bytes(&call.arguments) + 64,
            );
        }
    }
    for tool in &request.tools {
        total = total.saturating_add(
            tool.call_name.len()
                + tool.description.len()
                + estimate_json_bytes(&tool.input_schema)
                + 64,
        );
    }
    // 15% safety margin for JSON envelope overhead, minimum 512 KiB reserve.
    let with_margin = total.saturating_add(total / 7);
    with_margin.max(MIN_NON_MEDIA_RESERVE_BYTES)
}

fn omitted_stub(media: &MediaContent, reason: &str) -> String {
    let label = media
        .name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("image");
    match media.source.deferred_uri() {
        Some(uri) if uri.starts_with("local-media:fileref:") => {
            let ref_json = uri.trim_start_matches("local-media:fileref:");
            format!(
                "[Image omitted ({label}): {reason}. Re-read with file_read using fileRef={ref_json}.]"
            )
        }
        Some(uri) if uri.starts_with("local-media:path:") => {
            let path = uri.trim_start_matches("local-media:path:");
            format!(
                "[Image omitted ({label}): {reason}. Re-read with file_read using path=\"{path}\".]"
            )
        }
        _ => format!("[Image omitted ({label}): {reason}.]"),
    }
}

fn estimate_tokens_from_dimensions(width: u32, height: u32) -> usize {
    let w = u128::from(width.max(1));
    let h = u128::from(height.max(1));
    let tokens = w
        .div_ceil(32)
        .saturating_mul(h.div_ceil(32))
        .saturating_mul(12)
        .div_ceil(10);
    usize::try_from(tokens.clamp(1, 4096)).unwrap_or(1500)
}

fn compress_image_bytes(
    raw: &[u8],
    original_mime: &str,
    max_edge_px: u32,
    max_bytes: usize,
) -> Result<CompressedImage, String> {
    let format = image::guess_format(raw).map_err(|e| format!("unsupported image format: {e}"))?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif
    ) {
        return Err(format!("unsupported image format: {original_mime}"));
    }
    let mut reader = ImageReader::with_format(Cursor::new(raw), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIMENSION_PX);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION_PX);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|e| format!("failed to decode image: {e}"))?;
    if decoded.width() < MIN_IMAGE_DIMENSION_PX || decoded.height() < MIN_IMAGE_DIMENSION_PX {
        return Err(format!(
            "image dimensions {}x{}px are below minimum {}x{}px",
            decoded.width(),
            decoded.height(),
            MIN_IMAGE_DIMENSION_PX,
            MIN_IMAGE_DIMENSION_PX
        ));
    }

    let mut edges = vec![max_edge_px, 1280, 1024, 768, 512];
    edges.retain(|&e| e <= max_edge_px);
    edges.dedup();
    if edges.is_empty() {
        edges.push(max_edge_px.max(512));
    }

    let mut best: Option<(Vec<u8>, u32, u32)> = None;
    for edge in edges {
        let resized = if decoded.width() > edge || decoded.height() > edge {
            decoded.thumbnail(edge, edge)
        } else {
            decoded.clone()
        };
        let rgba = resized.to_rgba8();
        let (w, h) = (rgba.width(), rgba.height());
        let rgb = image::RgbImage::from_fn(w, h, |x, y| {
            let p = rgba.get_pixel(x, y);
            let a = u32::from(p[3]);
            image::Rgb([
                ((u32::from(p[0]) * a + 255 * (255 - a)) / 255) as u8,
                ((u32::from(p[1]) * a + 255 * (255 - a)) / 255) as u8,
                ((u32::from(p[2]) * a + 255 * (255 - a)) / 255) as u8,
            ])
        });
        for quality in [82u8, 72, 60, 48, 36] {
            let mut buf = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality)
                .encode_image(&rgb)
                .map_err(|e| format!("jpeg encode failed: {e}"))?;
            let len = buf.len();
            if best.as_ref().is_none_or(|(prev, _, _)| len < prev.len()) {
                best = Some((buf.clone(), w, h));
            }
            if len <= max_bytes {
                let base64 = BASE64.encode(&buf);
                let encoded_bytes = base64.len();
                return Ok(CompressedImage {
                    mime_type: "image/jpeg".to_owned(),
                    base64,
                    width: w,
                    height: h,
                    encoded_bytes,
                });
            }
        }
    }

    let (buf, w, h) = best.ok_or_else(|| "failed to compress image".to_owned())?;
    let base64 = BASE64.encode(&buf);
    let encoded_bytes = base64.len();
    Ok(CompressedImage {
        mime_type: "image/jpeg".to_owned(),
        base64,
        width: w,
        height: h,
        encoded_bytes,
    })
}

async fn hydrate_non_image_deferred(
    request: &mut ChatRequest,
    context: &MediaHydrationContext<'_>,
    strip_all: bool,
    remaining_budget: &mut usize,
) -> Result<(), ModelError> {
    for msg in &mut request.messages {
        for block in &mut msg.content.0 {
            let ContentBlock::Media { media } = block else {
                continue;
            };
            if mime_is_image(&media.mime_type) {
                continue;
            }
            let Some(uri) = media.source.deferred_uri().map(str::to_owned) else {
                continue;
            };
            let modality = mime_modality(&media.mime_type);
            if strip_all || !context.descriptor.input_modalities.contains(&modality) {
                let reason = if strip_all {
                    "omitted to stay within request byte limit"
                } else {
                    "target model does not support this modality"
                };
                *block = ContentBlock::Text {
                    text: omitted_stub(media, reason),
                };
                continue;
            }
            let Some(resolver) = context.resolvers.iter().find(|r| r.supports(&uri)) else {
                *block = ContentBlock::Text {
                    text: omitted_stub(media, "no media source resolver registered"),
                };
                continue;
            };
            match resolver.resolve(&uri, context.run).await {
                Ok(bytes) => {
                    let encoded = BASE64.encode(bytes);
                    let cost = encoded.len().saturating_add(PER_IMAGE_ENVELOPE_BYTES);
                    if cost > *remaining_budget {
                        *block = ContentBlock::Text {
                            text: omitted_stub(media, "omitted to stay within request byte budget"),
                        };
                    } else {
                        *remaining_budget = remaining_budget.saturating_sub(cost);
                        media.source = MediaSource::Base64(encoded);
                    }
                }
                Err(AgentError::Cancelled) => {
                    return Err(ModelError::Fatal("media resolution cancelled".into()));
                }
                Err(err) => {
                    *block = ContentBlock::Text {
                        text: omitted_stub(media, &err.to_string()),
                    };
                }
            }
        }
    }
    Ok(())
}

#[async_trait]
impl MediaHydratorExt for DefaultMediaHydrator {
    async fn hydrate(
        &self,
        request: &mut ChatRequest,
        context: &MediaHydrationContext<'_>,
    ) -> Result<(), ModelError> {
        let strip_all = context
            .byte_limit_override
            .is_some_and(|ov| ov.strip_all_media);
        let supports_image = context
            .descriptor
            .input_modalities
            .contains(&Modality::Image);

        let request_limit = context
            .byte_limit_override
            .and_then(|ov| ov.max_request_bytes)
            .or(context.descriptor.max_request_bytes)
            .unwrap_or(DEFAULT_MAX_REQUEST_BYTES_FALLBACK);
        let non_media_bytes = estimate_non_media_request_bytes(request);
        let mut remaining_media_budget = request_limit.saturating_sub(non_media_bytes);

        hydrate_non_image_deferred(request, context, strip_all, &mut remaining_media_budget)
            .await?;

        if !supports_image || strip_all {
            let reason = if strip_all {
                "omitted to stay within request byte limit"
            } else {
                "target model does not support image input"
            };
            for msg in &mut request.messages {
                for block in &mut msg.content.0 {
                    if let ContentBlock::Media { media } = block
                        && mime_is_image(&media.mime_type)
                    {
                        *block = ContentBlock::Text {
                            text: omitted_stub(media, reason),
                        };
                    }
                }
            }
            return Ok(());
        }

        let cfg = self.effective_config(context);

        // Collect all image block positions in reverse (newest-first) order.
        let mut positions: Vec<(usize, usize)> = Vec::new();
        for (mi, msg) in request.messages.iter().enumerate() {
            for (bi, block) in msg.content.0.iter().enumerate() {
                if let ContentBlock::Media { media } = block
                    && mime_is_image(&media.mime_type)
                {
                    positions.push((mi, bi));
                }
            }
        }
        positions.reverse();

        let mut seen_uris: HashSet<String> = HashSet::new();
        let mut seen_hashes: HashSet<[u8; 32]> = HashSet::new();
        let mut active_count: usize = 0;

        for (mi, bi) in positions {
            let (mime_type, uri_opt, inline_b64, label) = {
                let ContentBlock::Media { media } = &request.messages[mi].content.0[bi] else {
                    continue;
                };
                let uri = media.source.deferred_uri().map(str::to_owned);
                let inline = match &media.source {
                    MediaSource::Base64(data) => Some(data.clone()),
                    _ => None,
                };
                (media.mime_type.clone(), uri, inline, media.name.clone())
            };

            if active_count >= cfg.max_recent_images {
                if let ContentBlock::Media { media } = &request.messages[mi].content.0[bi] {
                    let stub = omitted_stub(
                        media,
                        &format!(
                            "older than the {} most recent images",
                            cfg.max_recent_images
                        ),
                    );
                    request.messages[mi].content.0[bi] = ContentBlock::Text { text: stub };
                }
                continue;
            }

            if let Some(uri) = &uri_opt
                && !seen_uris.insert(uri.clone())
            {
                if let ContentBlock::Media { media } = &request.messages[mi].content.0[bi] {
                    let stub = omitted_stub(media, "duplicate image shown in a more recent turn");
                    request.messages[mi].content.0[bi] = ContentBlock::Text { text: stub };
                }
                continue;
            }

            let raw_bytes = if let Some(uri) = &uri_opt {
                let Some(resolver) = context.resolvers.iter().find(|r| r.supports(uri)) else {
                    if let ContentBlock::Media { media } = &request.messages[mi].content.0[bi] {
                        let stub = omitted_stub(media, "no media source resolver registered");
                        request.messages[mi].content.0[bi] = ContentBlock::Text { text: stub };
                    }
                    continue;
                };
                match resolver.resolve(uri, context.run).await {
                    Ok(bytes) => bytes,
                    Err(AgentError::Cancelled) => {
                        return Err(ModelError::Fatal("media resolution cancelled".into()));
                    }
                    Err(err) => {
                        if let ContentBlock::Media { media } = &request.messages[mi].content.0[bi] {
                            let stub = omitted_stub(media, &err.to_string());
                            request.messages[mi].content.0[bi] = ContentBlock::Text { text: stub };
                        }
                        continue;
                    }
                }
            } else if let Some(b64) = inline_b64 {
                let payload = b64
                    .split_once(',')
                    .map(|(_, rest)| rest)
                    .unwrap_or(&b64)
                    .trim();
                match BASE64.decode(payload) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        if let ContentBlock::Media { media } = &request.messages[mi].content.0[bi] {
                            let stub = omitted_stub(media, "invalid base64 image payload");
                            request.messages[mi].content.0[bi] = ContentBlock::Text { text: stub };
                        }
                        continue;
                    }
                }
            } else {
                continue;
            };

            let mut hasher = Sha256::new();
            hasher.update(&raw_bytes);
            let hash: [u8; 32] = hasher.finalize().into();

            if !seen_hashes.insert(hash) {
                if let ContentBlock::Media { media } = &request.messages[mi].content.0[bi] {
                    let stub = omitted_stub(media, "duplicate image shown in a more recent turn");
                    request.messages[mi].content.0[bi] = ContentBlock::Text { text: stub };
                }
                continue;
            }

            let cache_key = CacheKey {
                sha256: hash,
                max_edge_px: cfg.max_image_edge_px,
                max_bytes: cfg.max_image_size_bytes,
            };
            let cached = self.cache.lock().ok().and_then(|mut c| c.get(&cache_key));
            let compressed = match cached {
                Some(hit) => hit,
                None => {
                    let max_edge = cfg.max_image_edge_px;
                    let max_bytes = cfg.max_image_size_bytes;
                    let transcode = tokio::task::spawn_blocking(move || {
                        compress_image_bytes(&raw_bytes, &mime_type, max_edge, max_bytes)
                    })
                    .await
                    .map_err(|e| {
                        ModelError::Fatal(format!("image compression task failed: {e}"))
                    })?;
                    match transcode {
                        Ok(result) => {
                            if let Ok(mut c) = self.cache.lock() {
                                c.insert(cache_key, result.clone());
                            }
                            result
                        }
                        Err(err) => {
                            if let ContentBlock::Media { media } =
                                &request.messages[mi].content.0[bi]
                            {
                                let stub = omitted_stub(media, &err);
                                request.messages[mi].content.0[bi] =
                                    ContentBlock::Text { text: stub };
                            }
                            continue;
                        }
                    }
                }
            };

            let image_cost = compressed
                .encoded_bytes
                .saturating_add(PER_IMAGE_ENVELOPE_BYTES);
            if image_cost > remaining_media_budget {
                if let ContentBlock::Media { media } = &request.messages[mi].content.0[bi] {
                    let stub = omitted_stub(media, "omitted to stay within request byte budget");
                    request.messages[mi].content.0[bi] = ContentBlock::Text { text: stub };
                }
                continue;
            }

            remaining_media_budget = remaining_media_budget.saturating_sub(image_cost);
            active_count += 1;
            let tokens = estimate_tokens_from_dimensions(compressed.width, compressed.height);
            request.messages[mi].content.0[bi] = ContentBlock::Media {
                media: MediaContent {
                    mime_type: compressed.mime_type,
                    source: MediaSource::Base64(compressed.base64),
                    name: label,
                    estimated_tokens: Some(tokens),
                },
            };
        }

        Ok(())
    }
}
