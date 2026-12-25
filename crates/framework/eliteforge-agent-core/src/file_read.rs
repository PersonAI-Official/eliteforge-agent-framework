//! Shared contracts for the unified `file_read` tool.
//!
//! Source resolution/authorization stays behind [`WorkspaceFileAccess`],
//! [`crate::FileReferenceReader`], and `ArtifactStore`, while format decoders
//! (images, PDF, DOCX, XLSX, etc.) plug into [`FileFormatDecoder`].
use crate::{RunContext, ToolError, ToolOutput};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

/// Read mode requested by the caller of `file_read`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FileReadMode {
    #[default]
    Auto,
    Text,
    Raw,
}

/// Optional options for paginated document formats (PDF, DOCX).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileDocumentOptions {
    pub start_page: Option<usize>,
    pub end_page: Option<usize>,
    pub start_paragraph: Option<usize>,
    pub limit: Option<usize>,
}

/// Optional options for spreadsheet formats (XLSX).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileSpreadsheetOptions {
    pub sheet: Option<String>,
    pub start_row: Option<usize>,
    pub start_column: Option<usize>,
    pub rows: Option<usize>,
    pub columns: Option<usize>,
}

/// Normalized options passed to [`FileFormatDecoder`] implementations.
#[derive(Debug, Clone, Default)]
pub struct FileReadDecodeOptions {
    pub mode: FileReadMode,
    pub max_bytes: Option<usize>,
    pub document: Option<FileDocumentOptions>,
    pub spreadsheet: Option<FileSpreadsheetOptions>,
}

/// Metadata and leading bytes used by format decoders to decide if they match.
#[derive(Debug, Clone)]
pub struct FileProbe<'a> {
    pub file_name: Option<&'a str>,
    pub head_bytes: &'a [u8],
    pub size_bytes: Option<u64>,
    pub canonical_reference: &'a Value,
}

impl<'a> FileProbe<'a> {
    /// Lowercase file extension without leading dot, if any.
    pub fn extension(&self) -> Option<String> {
        let name = self.file_name?;
        let (_, ext) = name.rsplit_once('.')?;
        let ext = ext.trim();
        (!ext.is_empty()).then(|| ext.to_ascii_lowercase())
    }
}

/// One bounded byte read returned by [`ResolvedFileHandle::read_range`].
#[derive(Debug, Clone)]
pub struct FileHandleRange {
    pub size_bytes: u64,
    pub offset: u64,
    pub bytes: Vec<u8>,
}

impl FileHandleRange {
    pub fn next_offset(&self) -> u64 {
        self.offset.saturating_add(self.bytes.len() as u64)
    }

    pub fn eof(&self) -> bool {
        self.next_offset() >= self.size_bytes
    }
}

/// An authorized, source-agnostic file handle consumed by `file_read` and its
/// format decoders.
#[async_trait]
pub trait ResolvedFileHandle: Send + Sync {
    /// Display file name (for extension fallback and output metadata).
    fn file_name(&self) -> Option<&str>;

    /// Canonical `fileRef` JSON object (`workspace_path`, `session_attachment`,
    /// or `offloaded_output`).
    fn canonical_reference(&self) -> Value;

    /// Workspace display path, if the file comes from a workspace root.
    fn workspace_path(&self) -> Option<&str> {
        None
    }

    /// Optional deferred media URI (e.g. `local-media:...`) for image decoders.
    fn media_uri_hint(&self) -> Option<String> {
        None
    }

    /// Total byte size when known upfront.
    fn known_size_bytes(&self) -> Option<u64> {
        None
    }

    /// Read bytes `[offset, offset + max_bytes)` without loading the whole file.
    async fn read_range(
        &self,
        offset: u64,
        max_bytes: usize,
        context: &RunContext,
    ) -> Result<FileHandleRange, ToolError>;

    /// Read the complete file up to `max_bytes` for decoders that require full
    /// bytes (images, PDFs, Office ZIP containers, JSON parsing).
    async fn read_all(&self, max_bytes: usize, context: &RunContext) -> Result<Vec<u8>, ToolError> {
        const CHUNK: usize = 256 * 1024;
        let mut out = Vec::new();
        let mut offset = 0_u64;
        loop {
            let remaining = max_bytes.saturating_add(1).saturating_sub(out.len());
            if remaining == 0 {
                break;
            }
            let range = self
                .read_range(offset, remaining.min(CHUNK), context)
                .await?;
            if range.size_bytes > max_bytes as u64 {
                return Err(ToolError::Failed(format!(
                    "file exceeds maximum supported size ({max_bytes} bytes)"
                )));
            }
            if range.bytes.is_empty() {
                break;
            }
            let next = range.next_offset();
            out.extend_from_slice(&range.bytes);
            if out.len() > max_bytes {
                return Err(ToolError::Failed(format!(
                    "file exceeds maximum supported size ({max_bytes} bytes)"
                )));
            }
            if next <= offset || range.eof() {
                break;
            }
            offset = next;
        }
        Ok(out)
    }
}

/// Run-scoped workspace file access exposed to `file_read` by local-fs plugins.
#[async_trait]
pub trait WorkspaceFileAccess: Send + Sync {
    /// Open a workspace file using the current run's dynamic directory grant.
    async fn open_workspace_file(
        &self,
        path: &str,
        context: &RunContext,
    ) -> Result<Box<dyn ResolvedFileHandle>, ToolError>;

    /// Read UTF-8 text lines from a workspace file with `FileCoordination`
    /// read observation and `sha256` edit-version tracking.
    async fn read_coordinated_text(
        &self,
        path: &str,
        start_line: usize,
        end_line: Option<usize>,
        max_bytes: Option<usize>,
        context: &RunContext,
    ) -> Result<ToolOutput, ToolError>;

    /// Optional deferred `local-media:` URI hint for workspace image files.
    async fn media_uri_hint(&self, path: &str, context: &RunContext) -> Option<String> {
        let _ = (path, context);
        None
    }
}

/// Run-extension wrapper installed when a run has workspace directory access.
pub struct WorkspaceFileAccessService(pub Arc<dyn WorkspaceFileAccess>);

/// Pluggable decoder invoked by `file_read` when `mode` is `auto`.
#[crate::extension_point(adapter = crate::FileFormatDecoderPlugin, contribute)]
#[async_trait]
pub trait FileFormatDecoder: Send + Sync {
    /// Stable identifier (e.g. `media.image`, `media.pdf`, `office.docx`, `office.xlsx`).
    fn format_id(&self) -> &'static str;

    /// Higher priority decoders are checked first.
    fn priority(&self) -> i32 {
        0
    }

    /// Return true if this decoder should handle the probed file.
    fn matches(&self, probe: &FileProbe<'_>, options: &FileReadDecodeOptions) -> bool;

    /// Decode the authorized file handle into a `ToolOutput`.
    async fn decode(
        &self,
        handle: &dyn ResolvedFileHandle,
        options: &FileReadDecodeOptions,
        context: &RunContext,
    ) -> Result<ToolOutput, ToolError>;
}

/// Service wrapper used by `contribution_plugin!` for [`FileFormatDecoder`].
pub struct FileFormatDecoderService(pub Arc<dyn FileFormatDecoder>);
