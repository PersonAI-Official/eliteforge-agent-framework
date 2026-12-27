//! Unified `file_read` tool implementation with pluggable format decoders.
//!
//! Combines workspace file access (via [`WorkspaceFileAccessService`]),
//! session attachments (via [`FileReferenceReaderService`]), and offloaded
//! tool outputs (via `ArtifactStore` + `SessionLifecycleStore`) behind one
//! flat tool schema. Format-specific readers (images, PDF, DOCX, XLSX, etc.)
//! register via [`FileFormatDecoder`].
use crate::artifact::{
    ARTIFACT_NOT_FOUND, ArtifactId, ArtifactStore, ArtifactStoreService, decode_file_page,
    read_artifact_page, run_lifecycle,
};
use async_trait::async_trait;
use eliteforge_agent_core::{
    AgentError, Content, ContentBlock, FILE_READ_CALL_NAME, FILE_READ_TOOL_ID, FileDocumentOptions,
    FileFormatDecoder, FileHandleRange, FileProbe, FileReadDecodeOptions, FileReadMode,
    FileReferenceReaderService, FileSpreadsheetOptions, ResolvedFileHandle, RunContext,
    SessionLifecycleStore, Tool, ToolBinding, ToolCatalogEntry, ToolCategory, ToolDescriptor,
    ToolError, ToolLease, ToolOperationKind, ToolOutput, ToolProvider, WorkspaceFileAccessService,
    artifact_access_granted,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;

/// Default and maximum byte page size accepted by `file_read`.
pub const DEFAULT_FILE_READ_MAX_BYTES: usize = 64 * 1024;
pub const MAX_FILE_READ_MAX_BYTES: usize = 256 * 1024;
const MAX_JSON_FILE_BYTES: usize = 32 * 1024 * 1024;
const MAX_JSON_VALUE_BYTES: usize = 256 * 1024;
const MAX_JSON_OBJECT_KEYS: usize = 100;
const MAX_REFERENCE_TEXT_FILE_BYTES: u64 = 8 * 1024 * 1024;
const PROBE_BYTES: usize = 4096;
const TEXT_CHUNK_BYTES: usize = 256 * 1024;

pub fn file_read_tool_category() -> ToolCategory {
    ToolCategory::named("system.command", "System command tools")
}

pub fn file_read_descriptor() -> ToolDescriptor {
    ToolDescriptor::new(
        FILE_READ_TOOL_ID,
        FILE_READ_CALL_NAME,
        "Read any authorized file: workspace paths (`path` or `workspace_path` fileRef), `session_attachment`, or `offloaded_output`. Auto-detects text, images, PDF, Word (.docx), Excel (.xlsx), and binary files (base64 fallback). Use `startLine`/`endLine` for line-numbered text windows (workspace reads include `version` for edits), `offset`/`maxBytes` for lossless byte paging (utf8 or base64; continue with `offset=nextOffset` until `eof`), `jsonPath` for RFC 6901 JSON Pointer extraction, `document` for PDF/Word options, `spreadsheet` for Excel options, and `mode=\"raw\"` to bypass format decoding.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "oneOf": [
                { "required": ["path"], "not": { "required": ["fileRef"] } },
                { "required": ["fileRef"], "not": { "required": ["path"] } }
            ],
            "properties": {
                "path": {
                    "type": "string",
                    "minLength": 1,
                    "description": "Workspace-relative or authorized local file path."
                },
                "fileRef": {
                    "type": "object",
                    "description": "Host-authorized file reference: workspace_path, session_attachment, or offloaded_output."
                },
                "mode": {
                    "type": "string",
                    "enum": ["auto", "text", "raw"],
                    "default": "auto",
                    "description": "auto detects format; text forces UTF-8 line-window reading; raw returns lossless byte pages (utf8 or base64)."
                },
                "startLine": { "type": "integer", "minimum": 1 },
                "endLine": { "type": "integer", "minimum": 1 },
                "offset": { "type": "integer", "minimum": 0 },
                "maxBytes": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_FILE_READ_MAX_BYTES
                },
                "jsonPath": {
                    "type": "string",
                    "description": "Optional RFC 6901 JSON Pointer (e.g. \"/items/0\" or \"\"). Parses the file as JSON and returns document stats plus the selected value."
                },
                "document": {
                    "type": "object",
                    "additionalProperties": false,
                    "description": "Options for PDF (startPage/endPage) or Word .docx (startParagraph/limit).",
                    "properties": {
                        "startPage": { "type": "integer", "minimum": 1 },
                        "endPage": { "type": "integer", "minimum": 1 },
                        "startParagraph": { "type": "integer", "minimum": 0 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 500 }
                    }
                },
                "spreadsheet": {
                    "type": "object",
                    "additionalProperties": false,
                    "description": "Options for Excel .xlsx workbooks.",
                    "properties": {
                        "sheet": { "type": "string", "minLength": 1 },
                        "startRow": { "type": "integer", "minimum": 1, "maximum": 1048576 },
                        "startColumn": { "type": "integer", "minimum": 1, "maximum": 16384 },
                        "rows": { "type": "integer", "minimum": 1, "maximum": 200 },
                        "columns": { "type": "integer", "minimum": 1, "maximum": 100 }
                    }
                }
            }
        }),
    )
    .with_operation_kind(ToolOperationKind::Query)
    .with_single_input()
}

pub(crate) struct UnifiedFileReadToolProvider {
    store_slot: Arc<OnceLock<Arc<dyn ArtifactStore>>>,
    lifecycle_slot: Arc<OnceLock<Arc<dyn SessionLifecycleStore>>>,
    decoders_slot: Arc<OnceLock<Vec<Arc<dyn FileFormatDecoder>>>>,
}

impl UnifiedFileReadToolProvider {
    pub(crate) fn new(
        store_slot: Arc<OnceLock<Arc<dyn ArtifactStore>>>,
        lifecycle_slot: Arc<OnceLock<Arc<dyn SessionLifecycleStore>>>,
        decoders_slot: Arc<OnceLock<Vec<Arc<dyn FileFormatDecoder>>>>,
    ) -> Self {
        Self {
            store_slot,
            lifecycle_slot,
            decoders_slot,
        }
    }
}

pub(crate) fn catalog_metadata() -> Vec<ToolCatalogEntry> {
    vec![ToolCatalogEntry {
        descriptor: file_read_descriptor(),
        domain_code: Some("fs".into()),
        category: Some(file_read_tool_category()),
    }]
}

#[async_trait]
impl ToolProvider for UnifiedFileReadToolProvider {
    fn descriptors(&self) -> Option<Vec<ToolDescriptor>> {
        Some(vec![file_read_descriptor()])
    }

    fn catalog_metadata(&self) -> Option<Vec<ToolCatalogEntry>> {
        Some(catalog_metadata())
    }

    async fn lease(&self, _context: &RunContext) -> Result<ToolLease, AgentError> {
        let tool = UnifiedFileReadTool {
            store_slot: self.store_slot.clone(),
            lifecycle_slot: self.lifecycle_slot.clone(),
            decoders_slot: self.decoders_slot.clone(),
        };
        Ok(ToolLease::new(vec![
            ToolBinding::new(file_read_descriptor(), tool)
                .with_domain_code("fs")
                .with_category(file_read_tool_category())
                .parallel_safe(),
        ]))
    }
}

#[derive(Clone)]
struct UnifiedFileReadTool {
    store_slot: Arc<OnceLock<Arc<dyn ArtifactStore>>>,
    lifecycle_slot: Arc<OnceLock<Arc<dyn SessionLifecycleStore>>>,
    decoders_slot: Arc<OnceLock<Vec<Arc<dyn FileFormatDecoder>>>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct FileReadArguments {
    path: Option<String>,
    file_ref: Option<Value>,
    #[serde(default)]
    mode: FileReadMode,
    start_line: Option<usize>,
    end_line: Option<usize>,
    offset: Option<u64>,
    max_bytes: Option<usize>,
    json_path: Option<String>,
    document: Option<FileDocumentOptions>,
    spreadsheet: Option<FileSpreadsheetOptions>,
}

type ReferenceArtifact = (
    Arc<dyn ArtifactStore>,
    Option<Arc<dyn SessionLifecycleStore>>,
    ArtifactId,
    Value,
);

enum ResolvedSource {
    Workspace {
        path: String,
        access: Arc<dyn eliteforge_agent_core::WorkspaceFileAccess>,
    },
    Reference {
        handle: Box<dyn ResolvedFileHandle>,
        artifact: Option<ReferenceArtifact>,
    },
}

struct SessionAttachmentHandle {
    reader: Arc<dyn eliteforge_agent_core::FileReferenceReader>,
    reference: Value,
    file_name: OnceLock<String>,
    known_size: OnceLock<u64>,
}

#[async_trait]
impl ResolvedFileHandle for SessionAttachmentHandle {
    fn file_name(&self) -> Option<&str> {
        self.file_name.get().map(String::as_str)
    }

    fn canonical_reference(&self) -> Value {
        self.reference.clone()
    }

    fn known_size_bytes(&self) -> Option<u64> {
        self.known_size.get().copied()
    }

    async fn read_range(
        &self,
        offset: u64,
        max_bytes: usize,
        context: &RunContext,
    ) -> Result<FileHandleRange, ToolError> {
        let range = self
            .reader
            .read_range(self.reference.clone(), offset, max_bytes, context)
            .await?;
        let _ = self.file_name.set(range.name.clone());
        let _ = self.known_size.set(range.size_bytes);
        let bytes = if range.bytes.len() > max_bytes {
            range.bytes[..max_bytes].to_vec()
        } else {
            range.bytes
        };
        Ok(FileHandleRange {
            size_bytes: range.size_bytes,
            offset: range.offset,
            bytes,
        })
    }
}

struct ArtifactFileHandle {
    store: Arc<dyn ArtifactStore>,
    lifecycle: Option<Arc<dyn SessionLifecycleStore>>,
    id: ArtifactId,
    reference: Value,
    file_name: String,
    known_size: OnceLock<u64>,
}

#[async_trait]
impl ResolvedFileHandle for ArtifactFileHandle {
    fn file_name(&self) -> Option<&str> {
        Some(&self.file_name)
    }

    fn canonical_reference(&self) -> Value {
        self.reference.clone()
    }

    fn known_size_bytes(&self) -> Option<u64> {
        self.known_size.get().copied()
    }

    async fn read_range(
        &self,
        offset: u64,
        max_bytes: usize,
        context: &RunContext,
    ) -> Result<FileHandleRange, ToolError> {
        let Some(lifecycle) = self.lifecycle.as_ref() else {
            return Err(ToolError::Failed(ARTIFACT_NOT_FOUND.into()));
        };
        if !artifact_access_granted(context, lifecycle.as_ref(), self.id.as_str()).await {
            return Err(ToolError::Failed(ARTIFACT_NOT_FOUND.into()));
        }
        let token = CancellationToken::new();
        let chunk_size = self.store.max_read_bytes().max(1);
        let mut bytes = Vec::new();
        let mut cursor = offset;
        let mut size_bytes = 0u64;
        loop {
            if bytes.len() >= max_bytes {
                break;
            }
            let request = (max_bytes - bytes.len()).min(chunk_size).max(1);
            let chunk = self
                .store
                .read(&self.id, cursor, request, token.clone())
                .await
                .map_err(|error| ToolError::Failed(error.to_string()))?;
            size_bytes = chunk.metadata.size_bytes;
            let _ = self.known_size.set(size_bytes);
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
        Ok(FileHandleRange {
            size_bytes,
            offset,
            bytes,
        })
    }
}

impl UnifiedFileReadTool {
    fn effective_store(&self, context: &RunContext) -> Option<Arc<dyn ArtifactStore>> {
        if let Some(service) = context.extensions.get::<ArtifactStoreService>() {
            return Some(service.0.clone());
        }
        if let Some(store) = context.extensions.get::<Arc<dyn ArtifactStore>>() {
            return Some((*store).clone());
        }
        self.store_slot.get().cloned()
    }

    fn resolve_source(
        &self,
        path: Option<String>,
        file_ref: Option<Value>,
        context: &RunContext,
    ) -> Result<ResolvedSource, ToolError> {
        if path.is_some() == file_ref.is_some() {
            return Err(ToolError::Failed(
                "provide exactly one of path and fileRef".into(),
            ));
        }
        if let Some(path) = path {
            let trimmed = path.trim();
            if trimmed.is_empty() {
                return Err(ToolError::Failed("path must not be empty".into()));
            }
            let service = context
                .extensions
                .get::<WorkspaceFileAccessService>()
                .ok_or_else(|| {
                    ToolError::Failed("this run does not have workspace file access".into())
                })?;
            return Ok(ResolvedSource::Workspace {
                path: trimmed.to_owned(),
                access: service.0.clone(),
            });
        }
        let reference = file_ref.expect("checked XOR above");
        let kind = reference
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ToolError::Failed(
                    "fileRef.kind must be workspace_path, session_attachment, or offloaded_output"
                        .into(),
                )
            })?;
        match kind {
            "workspace_path" => {
                let raw_path = reference
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ToolError::Failed("workspace_path fileRef requires a nonempty path".into())
                    })?;
                let service = context
                    .extensions
                    .get::<WorkspaceFileAccessService>()
                    .ok_or_else(|| {
                        ToolError::Failed("this run does not have workspace file access".into())
                    })?;
                Ok(ResolvedSource::Workspace {
                    path: raw_path.to_owned(),
                    access: service.0.clone(),
                })
            }
            "session_attachment" => {
                let code = reference
                    .get("attachmentCode")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ToolError::Failed(
                            "session_attachment fileRef requires a nonempty attachmentCode".into(),
                        )
                    })?;
                let reader = context
                    .extensions
                    .get::<FileReferenceReaderService>()
                    .ok_or_else(|| {
                        ToolError::Failed(
                            "this host does not provide a file reference reader for session attachments"
                                .into(),
                        )
                    })?;
                let canonical = json!({
                    "kind": "session_attachment",
                    "attachmentCode": code,
                });
                Ok(ResolvedSource::Reference {
                    handle: Box::new(SessionAttachmentHandle {
                        reader: reader.0.clone(),
                        reference: canonical,
                        file_name: OnceLock::new(),
                        known_size: OnceLock::new(),
                    }),
                    artifact: None,
                })
            }
            "offloaded_output" => {
                let raw_id = reference
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .ok_or_else(|| {
                        ToolError::Failed("offloaded_output fileRef requires a string id".into())
                    })?;
                let id = ArtifactId::parse(raw_id).map_err(|error| {
                    ToolError::Failed(format!("invalid offloaded_output id: {error}"))
                })?;
                let store = self
                    .effective_store(context)
                    .ok_or_else(|| ToolError::Failed(ARTIFACT_NOT_FOUND.into()))?;
                let lifecycle = run_lifecycle(context, self.lifecycle_slot.get());
                let short = &id.as_str()[..id.as_str().len().min(8)];
                let canonical = json!({
                    "kind": "offloaded_output",
                    "id": id.as_str(),
                });
                Ok(ResolvedSource::Reference {
                    handle: Box::new(ArtifactFileHandle {
                        store: store.clone(),
                        lifecycle: lifecycle.clone(),
                        id: id.clone(),
                        reference: canonical.clone(),
                        file_name: format!("offloaded-output-{short}.txt"),
                        known_size: OnceLock::new(),
                    }),
                    artifact: Some((store, lifecycle, id, canonical)),
                })
            }
            other => Err(ToolError::Failed(format!(
                "unsupported fileRef kind `{other}`; expected workspace_path, session_attachment, or offloaded_output"
            ))),
        }
    }

    fn decoders(&self) -> &[Arc<dyn FileFormatDecoder>] {
        self.decoders_slot.get().map(Vec::as_slice).unwrap_or(&[])
    }
}

#[async_trait]
impl Tool for UnifiedFileReadTool {
    async fn call(&self, arguments: Value, context: &RunContext) -> Result<ToolOutput, ToolError> {
        let args: FileReadArguments = serde_json::from_value(arguments)
            .map_err(|error| ToolError::Failed(format!("invalid file_read arguments: {error}")))?;
        let has_lines = args.start_line.is_some() || args.end_line.is_some();
        if args.offset.is_some() && has_lines {
            return Err(ToolError::Failed(
                "offset cannot be combined with startLine or endLine".into(),
            ));
        }
        let special_count = usize::from(args.json_path.is_some())
            + usize::from(args.document.is_some())
            + usize::from(args.spreadsheet.is_some());
        if special_count > 1 {
            return Err(ToolError::Failed(
                "jsonPath, document, and spreadsheet options are mutually exclusive".into(),
            ));
        }
        if args.mode == FileReadMode::Raw && (special_count > 0 || has_lines) {
            return Err(ToolError::Failed(
                "mode=\"raw\" cannot be combined with line windows, jsonPath, document, or spreadsheet options"
                    .into(),
            ));
        }
        if args.start_line == Some(0) {
            return Err(ToolError::Failed(
                "startLine must be greater than zero".into(),
            ));
        }
        if let (Some(start), Some(end)) = (args.start_line, args.end_line)
            && end < start
        {
            return Err(ToolError::Failed(
                "endLine must be greater than or equal to startLine".into(),
            ));
        }
        let max_bytes = args.max_bytes.unwrap_or(DEFAULT_FILE_READ_MAX_BYTES);
        if max_bytes == 0 || max_bytes > MAX_FILE_READ_MAX_BYTES {
            return Err(ToolError::Failed(format!(
                "maxBytes must be between 1 and {MAX_FILE_READ_MAX_BYTES}"
            )));
        }

        let source = self.resolve_source(args.path, args.file_ref, context)?;

        // Fast path: raw paging with explicit offset or mode=raw.
        if args.mode == FileReadMode::Raw || args.offset.is_some() {
            let offset = args.offset.unwrap_or(0);
            return match source {
                ResolvedSource::Workspace { path, access } => {
                    let handle = access.open_workspace_file(&path, context).await?;
                    read_raw_page(handle.as_ref(), offset, max_bytes, context).await
                }
                ResolvedSource::Reference {
                    artifact: Some((store, lifecycle, id, canonical)),
                    handle,
                } => {
                    let page = read_artifact_page(
                        store.as_ref(),
                        lifecycle.as_ref(),
                        &id,
                        offset,
                        max_bytes,
                        context,
                        &CancellationToken::new(),
                    )
                    .await?;
                    if page.returned_bytes == 0 && !page.eof {
                        return Err(ToolError::Failed(
                            "file reader returned no bytes before the end of the file".into(),
                        ));
                    }
                    json_tool_output(json!({
                        "fileRef": canonical,
                        "fileName": handle.file_name(),
                        "sizeBytes": page.size_bytes,
                        "offset": page.offset,
                        "returnedBytes": page.returned_bytes,
                        "nextOffset": page.next_offset,
                        "eof": page.eof,
                        "encoding": page.encoding,
                        "content": page.content,
                    }))
                }
                ResolvedSource::Reference { handle, .. } => {
                    read_raw_page(handle.as_ref(), offset, max_bytes, context).await
                }
            };
        }

        // Fast path: explicit line-window text mode.
        if args.mode == FileReadMode::Text {
            return match source {
                ResolvedSource::Workspace { path, access } => {
                    access
                        .read_coordinated_text(
                            &path,
                            args.start_line.unwrap_or(1),
                            args.end_line,
                            args.max_bytes,
                            context,
                        )
                        .await
                }
                ResolvedSource::Reference { handle, .. } => {
                    read_reference_text(
                        handle.as_ref(),
                        args.start_line.unwrap_or(1),
                        args.end_line,
                        max_bytes,
                        context,
                    )
                    .await
                }
            };
        }

        // Explicit JSON Pointer mode.
        if let Some(json_path) = args.json_path {
            let handle: Box<dyn ResolvedFileHandle> = match source {
                ResolvedSource::Workspace { path, access } => {
                    access.open_workspace_file(&path, context).await?
                }
                ResolvedSource::Reference { handle, .. } => handle,
            };
            return decode_json_pointer(handle.as_ref(), &json_path, max_bytes, context).await;
        }

        // `mode == Auto`: open handle for probing + pluggable format decoders.
        let decode_options = FileReadDecodeOptions {
            mode: args.mode,
            max_bytes: Some(max_bytes),
            document: args.document.clone(),
            spreadsheet: args.spreadsheet.clone(),
        };
        let (workspace_origin, handle): (
            Option<(String, Arc<dyn eliteforge_agent_core::WorkspaceFileAccess>)>,
            Box<dyn ResolvedFileHandle>,
        ) = match source {
            ResolvedSource::Workspace { path, access } => {
                let handle = access.open_workspace_file(&path, context).await?;
                (Some((path, access)), handle)
            }
            ResolvedSource::Reference { handle, .. } => (None, handle),
        };

        let head = handle.read_range(0, PROBE_BYTES, context).await?;
        let canonical = handle.canonical_reference();
        let probe = FileProbe {
            file_name: handle.file_name(),
            head_bytes: &head.bytes,
            size_bytes: Some(head.size_bytes),
            canonical_reference: &canonical,
        };
        if !has_lines {
            for decoder in self.decoders() {
                if decoder.matches(&probe, &decode_options) {
                    return decoder
                        .decode(handle.as_ref(), &decode_options, context)
                        .await;
                }
            }
        }
        if args.document.is_some() {
            return Err(ToolError::Failed(
                "file does not match any supported document decoder (PDF or Word .docx)".into(),
            ));
        }
        if args.spreadsheet.is_some() {
            return Err(ToolError::Failed(
                "file does not match any supported spreadsheet decoder (Excel .xlsx)".into(),
            ));
        }

        let binary = looks_binary(&head.bytes);
        if let Some((path, access)) = workspace_origin {
            if binary && !has_lines {
                return read_raw_page(handle.as_ref(), 0, max_bytes, context).await;
            }
            return access
                .read_coordinated_text(
                    &path,
                    args.start_line.unwrap_or(1),
                    args.end_line,
                    args.max_bytes,
                    context,
                )
                .await;
        }
        if has_lines && !binary {
            return read_reference_text(
                handle.as_ref(),
                args.start_line.unwrap_or(1),
                args.end_line,
                max_bytes,
                context,
            )
            .await;
        }
        read_raw_page(handle.as_ref(), 0, max_bytes, context).await
    }
}

fn json_tool_output(value: Value) -> Result<ToolOutput, ToolError> {
    Ok(ToolOutput {
        structured: Some(value.clone()),
        content: Content(vec![ContentBlock::Json { value }]),
        ..ToolOutput::default()
    })
}

async fn read_raw_page(
    handle: &dyn ResolvedFileHandle,
    offset: u64,
    max_bytes: usize,
    context: &RunContext,
) -> Result<ToolOutput, ToolError> {
    let range = handle.read_range(offset, max_bytes, context).await?;
    let bytes = if range.bytes.len() > max_bytes {
        range.bytes[..max_bytes].to_vec()
    } else {
        range.bytes
    };
    let page = decode_file_page(bytes, range.offset, range.size_bytes);
    if page.returned_bytes == 0 && !page.eof {
        return Err(ToolError::Failed(
            "file reader returned no bytes before the end of the file".into(),
        ));
    }
    json_tool_output(json!({
        "fileRef": handle.canonical_reference(),
        "fileName": handle.file_name(),
        "sizeBytes": page.size_bytes,
        "offset": page.offset,
        "returnedBytes": page.returned_bytes,
        "nextOffset": page.next_offset,
        "eof": page.eof,
        "encoding": page.encoding,
        "content": page.content,
    }))
}

fn looks_binary(head: &[u8]) -> bool {
    if head.contains(&0) {
        return true;
    }
    match std::str::from_utf8(head) {
        Ok(_) => false,
        Err(error) => error.error_len().is_some(),
    }
}

async fn read_reference_text(
    handle: &dyn ResolvedFileHandle,
    start_line: usize,
    end_line: Option<usize>,
    max_bytes: usize,
    context: &RunContext,
) -> Result<ToolOutput, ToolError> {
    let mut stream = ReferenceTextStream::new(start_line, end_line, max_bytes);
    let mut offset = 0_u64;
    loop {
        if context.cancellation.is_cancelled() {
            return Err(ToolError::Failed("file read cancelled".into()));
        }
        let range = handle.read_range(offset, TEXT_CHUNK_BYTES, context).await?;
        if range.size_bytes > MAX_REFERENCE_TEXT_FILE_BYTES {
            return Err(ToolError::Failed(
                "referenced file exceeds text line-window input limit; use offset/maxBytes paging"
                    .into(),
            ));
        }
        if range.bytes.is_empty() {
            break;
        }
        let next = range.next_offset();
        if next <= offset {
            break;
        }
        stream.feed_chunk(&range.bytes)?;
        offset = next;
        if stream.stopped || range.eof() {
            break;
        }
    }
    stream.finish()?;
    json_tool_output(json!({
        "path": Value::Null,
        "fileName": handle.file_name(),
        "fileRef": handle.canonical_reference(),
        "content": stream.content,
        "startLine": start_line,
        "endLine": stream.last_line,
        "version": "",
        "totalLines": stream.line_no,
        "truncated": stream.truncated,
    }))
}

struct ReferenceTextStream {
    start_line: usize,
    end_limit: Option<usize>,
    max_bytes: usize,
    content: String,
    truncated: bool,
    last_line: usize,
    line_no: usize,
    pending: Vec<u8>,
    utf8_carry: Vec<u8>,
    line_in_progress: bool,
    stopped: bool,
}

impl ReferenceTextStream {
    fn new(start_line: usize, end_limit: Option<usize>, max_bytes: usize) -> Self {
        Self {
            start_line,
            end_limit,
            max_bytes,
            content: String::new(),
            truncated: false,
            last_line: start_line.saturating_sub(1),
            line_no: 0,
            pending: Vec::new(),
            utf8_carry: Vec::new(),
            line_in_progress: false,
            stopped: false,
        }
    }

    fn feed_chunk(&mut self, chunk: &[u8]) -> Result<(), ToolError> {
        if self.stopped || chunk.is_empty() {
            return Ok(());
        }
        let mut data = std::mem::take(&mut self.utf8_carry);
        data.extend_from_slice(chunk);
        let valid_len = match std::str::from_utf8(&data) {
            Ok(_) => data.len(),
            Err(error) => match error.error_len() {
                Some(_) => return Err(ToolError::Failed("file is not UTF-8 text".into())),
                None => error.valid_up_to(),
            },
        };
        let valid = std::str::from_utf8(&data[..valid_len])
            .map_err(|_| ToolError::Failed("file is not UTF-8 text".into()))?;
        self.utf8_carry = data[valid_len..].to_vec();
        if valid.as_bytes().contains(&0) {
            return Err(ToolError::Failed("binary files are not supported".into()));
        }
        let bytes = valid.as_bytes();
        let mut pos = 0;
        while pos < bytes.len() && !self.stopped {
            if let Some(rel) = bytes[pos..].iter().position(|byte| *byte == b'\n') {
                self.push_line_part(&bytes[pos..pos + rel]);
                if self.stopped {
                    break;
                }
                self.finish_line(true);
                pos += rel + 1;
            } else {
                self.push_line_part(&bytes[pos..]);
                pos = bytes.len();
            }
        }
        Ok(())
    }

    fn push_line_part(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.line_in_progress = true;
        let line_number = self.line_no + 1;
        if line_number < self.start_line || self.end_limit.is_some_and(|end| line_number > end) {
            return;
        }
        if self.pending.len() <= self.max_bytes {
            let keep = (self.max_bytes + 1).saturating_sub(self.pending.len());
            self.pending
                .extend_from_slice(&bytes[..bytes.len().min(keep)]);
        }
    }

    fn finish_line(&mut self, _had_newline: bool) {
        self.line_no += 1;
        self.line_in_progress = false;
        let mut raw = std::mem::take(&mut self.pending);
        if self.line_no < self.start_line {
            return;
        }
        if self.end_limit.is_some_and(|end| self.line_no > end) {
            self.stopped = true;
            return;
        }
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
        let text = String::from_utf8_lossy(&raw);
        let prefix = (!self.content.is_empty()).then_some("\n");
        if prefix.is_some_and(|p| append_limited(&mut self.content, p, self.max_bytes))
            || append_limited(&mut self.content, &text, self.max_bytes)
        {
            self.truncated = true;
            self.stopped = true;
            return;
        }
        self.last_line = self.line_no;
        if self.end_limit.is_some_and(|end| self.line_no >= end) {
            self.stopped = true;
        }
    }

    fn finish(&mut self) -> Result<(), ToolError> {
        if !self.stopped && !self.utf8_carry.is_empty() {
            return Err(ToolError::Failed("file is not UTF-8 text".into()));
        }
        if !self.stopped && self.line_in_progress {
            self.finish_line(false);
        }
        Ok(())
    }
}

fn append_limited(output: &mut String, text: &str, max_bytes: usize) -> bool {
    if output.len().saturating_add(text.len()) <= max_bytes {
        output.push_str(text);
        return false;
    }
    let remaining = max_bytes.saturating_sub(output.len());
    let mut boundary = remaining.min(text.len());
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    output.push_str(&text[..boundary]);
    true
}

async fn decode_json_pointer(
    handle: &dyn ResolvedFileHandle,
    json_path: &str,
    max_value_bytes: usize,
    context: &RunContext,
) -> Result<ToolOutput, ToolError> {
    if !json_path.is_empty() && !json_path.starts_with('/') {
        return Err(ToolError::Failed(
            "jsonPath must be empty or a valid RFC 6901 JSON Pointer starting with '/'".into(),
        ));
    }
    let bytes = handle.read_all(MAX_JSON_FILE_BYTES, context).await?;
    let document: Value = serde_json::from_slice(&bytes)
        .map_err(|error| ToolError::Failed(format!("invalid JSON document: {error}")))?;
    let selected = document
        .pointer(json_path)
        .ok_or_else(|| ToolError::Failed(format!("JSON Pointer `{json_path}` was not found")))?;
    let mut stats = JsonStats::default();
    collect_json_stats(&document, 0, &mut stats);
    let value_limit = max_value_bytes.min(MAX_JSON_VALUE_BYTES);
    let encoded = serde_json::to_string(selected).unwrap_or_default();
    let (selection_value, truncated) = if encoded.len() <= value_limit {
        (selected.clone(), false)
    } else {
        (compact_json_preview(selected, value_limit), true)
    };
    json_tool_output(json!({
        "fileRef": handle.canonical_reference(),
        "fileName": handle.file_name(),
        "validJson": true,
        "rootType": json_type(&document),
        "document": {
            "byteSize": bytes.len(),
            "objectKeys": stats.object_keys,
            "arrayLength": stats.array_length,
            "maxDepth": stats.max_depth,
            "totalNodes": stats.total_nodes,
        },
        "selection": {
            "jsonPath": json_path,
            "valueType": json_type(selected),
            "truncated": truncated,
            "totalBytes": encoded.len(),
            "value": selection_value,
        },
    }))
}

#[derive(Default)]
struct JsonStats {
    total_nodes: usize,
    object_keys: usize,
    array_length: usize,
    max_depth: usize,
}

fn collect_json_stats(value: &Value, depth: usize, stats: &mut JsonStats) {
    stats.total_nodes = stats.total_nodes.saturating_add(1);
    stats.max_depth = stats.max_depth.max(depth);
    match value {
        Value::Object(map) => {
            if depth == 0 {
                stats.object_keys = map.len();
            }
            for child in map.values() {
                collect_json_stats(child, depth + 1, stats);
            }
        }
        Value::Array(items) => {
            if depth == 0 {
                stats.array_length = items.len();
            }
            for child in items {
                collect_json_stats(child, depth + 1, stats);
            }
        }
        _ => {}
    }
}

fn json_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn compact_json_preview(value: &Value, limit: usize) -> Value {
    match value {
        Value::Object(map) => {
            let keys: Vec<&String> = map.keys().take(MAX_JSON_OBJECT_KEYS).collect();
            json!({
                "truncated": true,
                "keyCount": map.len(),
                "sampleKeys": keys,
            })
        }
        Value::Array(items) => json!({
            "truncated": true,
            "length": items.len(),
            "previewItems": items.iter().take(3).collect::<Vec<_>>(),
        }),
        Value::String(s) => {
            let mut end = limit.min(s.len());
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            Value::String(s[..end].to_owned())
        }
        other => other.clone(),
    }
}
