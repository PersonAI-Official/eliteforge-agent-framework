use async_trait::async_trait;
use eliteforge_agent_core::{Plugin, PluginContext, PluginError, extension_point};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
#[derive(Debug, thiserror::Error)]
pub enum ArtifactError {
    #[error("operation result is unknown: {0}")]
    Indeterminate(String),
    #[error("invalid artifact identifier")]
    InvalidId,
    #[error("artifact does not exist in this store or has expired")]
    NotFound,
    #[error("invalid artifact limits: {0}")]
    InvalidLimits(&'static str),
    #[error("artifact exceeds the configured byte limit")]
    TooLarge,
    #[error("invalid artifact read range")]
    InvalidRange,
    #[error("artifact operation cancelled")]
    Cancelled,
    #[error("artifact is not a regular file")]
    NotRegularFile,
    #[error("artifact I/O failed: {0}")]
    Io(#[source] std::io::Error),
    #[error("artifact worker failed: {0}")]
    Worker(String),
    #[error("tool output serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
}

impl From<std::io::Error> for ArtifactError {
    fn from(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::NotFound {
            Self::NotFound
        } else {
            Self::Io(error)
        }
    }
}

/// Only canonical, lowercase, randomly generated UUIDs can name artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ArtifactId(String);

impl ArtifactId {
    pub fn parse(value: impl Into<String>) -> Result<Self, ArtifactError> {
        let value = value.into();
        let uuid = Uuid::parse_str(&value).map_err(|_| ArtifactError::InvalidId)?;
        if uuid.get_version_num() != 4 || uuid.to_string() != value {
            return Err(ArtifactError::InvalidId);
        }
        Ok(Self(value))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn new() -> Self {
        Self(Uuid::new_v4().to_string())
    }
}

impl TryFrom<String> for ArtifactId {
    type Error = ArtifactError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}
impl From<ArtifactId> for String {
    fn from(value: ArtifactId) -> Self {
        value.0
    }
}
impl std::fmt::Display for ArtifactId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactMetadata {
    pub id: ArtifactId,
    pub size_bytes: u64,
}

/// Per-session quota for automatically offloaded artifacts (tool output
/// overflow, budget spillover, command capture overflow). Explicit artifacts
/// saved through [`ArtifactStore::put_file`] are not counted against it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionAutoArtifactQuota {
    pub max_total_bytes: u64,
    pub max_files: usize,
}

impl SessionAutoArtifactQuota {
    pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
    pub const DEFAULT_MAX_FILES: usize = 64;

    pub fn new(max_total_bytes: u64, max_files: usize) -> Self {
        Self {
            max_total_bytes,
            max_files,
        }
    }

    pub fn with_max_total_bytes(mut self, max_total_bytes: u64) -> Self {
        self.max_total_bytes = max_total_bytes;
        self
    }

    pub fn with_max_files(mut self, max_files: usize) -> Self {
        self.max_files = max_files;
        self
    }
}

impl Default for SessionAutoArtifactQuota {
    fn default() -> Self {
        Self {
            max_total_bytes: Self::DEFAULT_MAX_TOTAL_BYTES,
            max_files: Self::DEFAULT_MAX_FILES,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactChunk {
    pub metadata: ArtifactMetadata,
    pub offset: u64,
    pub bytes: Vec<u8>,
}

impl ArtifactChunk {
    pub fn next_offset(&self) -> u64 {
        self.offset + self.bytes.len() as u64
    }
    pub fn eof(&self) -> bool {
        self.next_offset() == self.metadata.size_bytes
    }
}

#[extension_point(single, adapter = crate::ArtifactStorePlugin)]
#[async_trait]
pub trait ArtifactStore: Send + Sync {
    fn max_artifact_bytes(&self) -> usize;
    fn max_read_bytes(&self) -> usize;
    /// Publish immutable bytes atomically. Success means the full data exists.
    async fn put(
        &self,
        bytes: Vec<u8>,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError>;
    /// Byte ranges may split UTF-8 codepoints; callers must preserve the bytes.
    async fn read(
        &self,
        id: &ArtifactId,
        offset: u64,
        length: usize,
        cancellation: CancellationToken,
    ) -> Result<ArtifactChunk, ArtifactError>;
    /// Host-managed retention must only delete unreferenced artifacts.
    async fn remove(
        &self,
        id: &ArtifactId,
        cancellation: CancellationToken,
    ) -> Result<(), ArtifactError>;
    /// Publish an explicitly requested file artifact. The default is
    /// [`Self::put`]; stores overriding it keep the same atomicity contract.
    async fn put_file(
        &self,
        bytes: Vec<u8>,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        self.put(bytes, cancellation).await
    }
    /// Publish an automatic overflow artifact owned by `session` under a
    /// per-session FIFO quota (default 64 MiB / 64 files).
    ///
    /// Default behavior for stores without session-aware retention: this
    /// delegates to [`Self::put`] and does not attach the artifact to the
    /// session, check that the session exists, or enforce the quota. Callers
    /// must explicitly attach the returned artifact through
    /// `SessionLifecycleStore::attach_artifact(session, id, true)` and remain
    /// responsible for their own retention policy. Session-aware stores (the
    /// local SQLite store) validate that `session` exists and is not deleted,
    /// record ownership and enforce the FIFO quota in one transaction.
    async fn put_auto_overflow(
        &self,
        bytes: Vec<u8>,
        _session: &str,
        _quota: SessionAutoArtifactQuota,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        self.put(bytes, cancellation).await
    }
    /// Publish an explicitly requested file artifact from a filesystem path.
    ///
    /// Default behavior reads the path into memory and delegates to
    /// [`Self::put_file`]. Stores that can stream should override this so the
    /// source bytes never have to fit in memory.
    async fn put_file_path(
        &self,
        path: &Path,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        let bytes = std::fs::read(path)?;
        self.put_file(bytes, cancellation).await
    }
    /// Publish a session-scoped automatic overflow artifact from a filesystem
    /// path under the per-session FIFO quota.
    ///
    /// Default behavior reads the path into memory and delegates to
    /// [`Self::put_auto_overflow`]: it only stores the bytes and does **not**
    /// attach the artifact, validate the session or enforce the quota. Callers
    /// must attach the returned artifact through
    /// `SessionLifecycleStore::attach_artifact(session, id, true)`.
    async fn put_auto_overflow_file(
        &self,
        path: &Path,
        session: &str,
        quota: SessionAutoArtifactQuota,
        cancellation: CancellationToken,
    ) -> Result<ArtifactMetadata, ArtifactError> {
        let bytes = std::fs::read(path)?;
        self.put_auto_overflow(bytes, session, quota, cancellation)
            .await
    }
}

/// The unique artifact-store service belongs with the storage contract, not a
/// particular database implementation.
pub struct ArtifactStoreService(pub Arc<dyn ArtifactStore>);

pub struct ArtifactStorePlugin(pub Arc<dyn ArtifactStore>);

impl ArtifactStorePlugin {
    pub fn new(store: impl ArtifactStore + 'static) -> Self {
        Self(Arc::new(store))
    }

    pub fn from_arc(store: Arc<dyn ArtifactStore>) -> Self {
        Self(store)
    }
}

#[async_trait]
impl Plugin for ArtifactStorePlugin {
    fn id(&self) -> &str {
        "context.artifact-store"
    }

    async fn install(&self, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
        context.provide(ArtifactStoreService(self.0.clone()))?;
        context.contribute_extension(self.0.clone())
    }
}

impl Default for ArtifactId {
    fn default() -> Self {
        Self::new()
    }
}
