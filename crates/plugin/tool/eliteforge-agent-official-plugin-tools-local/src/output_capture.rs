//! Host-owned command output files. Temporary files must be removed on drop;
//! published references follow the host session's authorization and cleanup.
use async_trait::async_trait;
use eliteforge_agent_core::{RunContext, ToolError};
use serde_json::Value;
use std::{io::Write, sync::Arc};

/// Why a command output stream is being persisted.
///
/// The two modes have deliberately different storage destinations so automatic
/// overflow can never pollute the user-visible chat attachment table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandOutputCaptureMode {
    /// Automatic overflow capture (`SystemCommandConfig::with_auto_capture_overflow`).
    /// The host stores the bytes as session-scoped offloaded output (for example
    /// `ArtifactStore` / `{"kind":"offloaded_output","id":"..."}`), never as a
    /// chat attachment. No reference may be produced unless `publish` is called.
    AutoOverflow,
    /// Explicit `captureToFile: true` request. The host stores a user-visible
    /// session attachment (for example `{"kind":"session_attachment", ...}`).
    ExplicitCapture,
}

/// Outcome of publishing a captured command output stream.
#[derive(Debug, Clone)]
pub enum CommandOutputPublish {
    /// The host persisted the bytes and returned the model-facing `fileRef`.
    Published(Value),
    /// The host declined to retain the capture, for example because the session
    /// automatic artifact quota is exhausted. The tool reports
    /// `fileCapture.status = "skipped_quota"` with no `fileRef`/retrieval hint.
    SkippedQuota,
}

/// A host writer publishes its bytes into session storage when capture finishes.
/// Empty streams need no artifact and are finalized by dropping the writer.
pub trait CommandOutputWriter: Write + Send {
    fn publish(&mut self) -> Result<CommandOutputPublish, String>;
}

pub struct CommandOutputFile {
    pub writer: Box<dyn CommandOutputWriter>,
    pub max_bytes: u64,
}

#[async_trait]
pub trait CommandOutputCaptureProvider: Send + Sync {
    /// Open a capture sink for one command output stream.
    ///
    /// `stream` is `"stdout"` or `"stderr"`. `task_id` is the already-assigned
    /// command task id (`cmd-<uuid-v4>`), generated before this call so the
    /// host can derive a stable file name (see [`explicit_capture_file_name`]).
    /// For [`CommandOutputCaptureMode::AutoOverflow`] the provider must only
    /// create a temporary sink here and persist it from `publish`; the tool may
    /// drop the writer without publishing when the stream stayed below the
    /// configured auto-capture threshold.
    async fn create(
        &self,
        stream: &str,
        mode: CommandOutputCaptureMode,
        task_id: &str,
        run: &RunContext,
    ) -> Result<CommandOutputFile, ToolError>;
}

#[derive(Clone)]
pub struct CommandOutputCaptureService(pub Arc<dyn CommandOutputCaptureProvider>);

/// Canonical file name for an explicit `captureToFile` attachment:
/// `cmd-<short task id>-<stream>.txt`, where the short task id is the first
/// eight hexadecimal characters of the task UUID (task ids are `cmd-<uuid-v4>`).
pub fn explicit_capture_file_name(task_id: &str, stream: &str) -> String {
    let suffix = task_id.strip_prefix("cmd-").unwrap_or(task_id);
    let short = suffix.split('-').next().unwrap_or(suffix);
    format!("cmd-{short}-{stream}.txt")
}
