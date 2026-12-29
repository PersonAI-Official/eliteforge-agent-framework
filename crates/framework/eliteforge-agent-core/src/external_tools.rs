//! Native external observations share one tool identity across lifecycle updates.
use crate::{HistoryStatus, HistoryToolInvocation, RunContext, ToolError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Trusted host-provided extension widening artifact reads beyond the current
/// run's own session (for example a delegated run's origin sessions).
///
/// The current `RunContext::session_id` is always authorized without this
/// extension. Entries here add sessions; the extension never restricts the
/// current session. Hosts must only insert sessions the run is acting for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizedArtifactSessions(pub Vec<String>);

impl AuthorizedArtifactSessions {
    pub fn new(sessions: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self(sessions.into_iter().map(Into::into).collect())
    }

    pub fn contains(&self, session: &str) -> bool {
        self.0.iter().any(|candidate| candidate == session)
    }

    /// Current session first, then each explicitly authorized extra session.
    pub fn allowed<'a>(&'a self, current: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        std::iter::once(current).chain(self.0.iter().map(String::as_str))
    }
}

/// Fail-closed artifact ownership check for the current run: the run's own
/// session plus any trusted [`AuthorizedArtifactSessions`] entries. Returns
/// `false` when the lifecycle store errors or cannot answer.
pub async fn artifact_access_granted(
    run: &RunContext,
    lifecycle: &dyn crate::SessionLifecycleStore,
    artifact_id: &str,
) -> bool {
    let extra = run.extensions.get::<AuthorizedArtifactSessions>();
    let mut sessions: Vec<&str> = vec![run.session_id.as_str()];
    if let Some(extra) = extra.as_deref() {
        sessions.extend(extra.0.iter().map(String::as_str));
    }
    for session in sessions {
        if session.trim().is_empty() {
            continue;
        }
        if matches!(lifecycle.has_artifact(session, artifact_id).await, Ok(true)) {
            return true;
        }
    }
    false
}

/// Only explicit native tool metadata can establish a result. Parent run success
/// never implies that an opaque tool completed.
pub fn external_tool_status(detail: &Value) -> HistoryStatus {
    let status = detail.get("status").and_then(Value::as_str).unwrap_or("");
    match status {
        "completed" | "success" | "succeeded"
            if detail
                .get("exitCode")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0) =>
        {
            HistoryStatus::Failed
        }
        "completed" | "success" | "succeeded" => HistoryStatus::Completed,
        "failed" | "error" => HistoryStatus::Failed,
        "cancelled" | "canceled" | "interrupted" => HistoryStatus::Interrupted,
        "in_progress" | "running" | "pending" => HistoryStatus::Running,
        _ => HistoryStatus::Unknown,
    }
}

fn native_id(detail: &Value) -> Option<&str> {
    detail
        .get("callId")
        .or_else(|| detail.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
}

/// Resolve persisted native lifecycle observations on read as well as new events.
/// Ordinary framework tool records and observations without a native ID stay intact.
pub fn merge_external_tool_observation(
    tools: &mut Vec<HistoryToolInvocation>,
    mut next: HistoryToolInvocation,
) -> HistoryToolInvocation {
    let detail = next.structured.as_ref();
    let native = detail.filter(|detail| {
        matches!(
            detail.get("event").and_then(Value::as_str),
            Some("item.started" | "item.updated" | "item.completed" | "tool_use")
        )
    });
    let id = native.and_then(native_id).map(str::to_owned);
    if let Some(detail) = native {
        let status = external_tool_status(detail);
        if status != HistoryStatus::Unknown {
            next.status = status;
        }
        next.is_error = match next.status {
            HistoryStatus::Completed => Some(false),
            HistoryStatus::Failed => Some(true),
            _ => None,
        };
    }
    if let Some(id) = &id {
        next.call_id = id.clone();
        if let Some(current) = tools.iter_mut().find(|tool| {
            tool.run_id == next.run_id
                && tool.tool_name == next.tool_name
                && tool.structured.as_ref().and_then(native_id) == Some(id.as_str())
        }) {
            let terminal = |status| {
                matches!(
                    status,
                    HistoryStatus::Completed | HistoryStatus::Failed | HistoryStatus::Interrupted
                )
            };
            if !terminal(current.status) || terminal(next.status) {
                current.status = next.status;
                current.is_error = next.is_error;
                current.structured = next.structured;
                if !next.content.is_empty() {
                    current.content = next.content;
                }
                if !next.arguments.is_null() {
                    current.arguments = next.arguments;
                }
                current.finished_at_ms = next.finished_at_ms.or(current.finished_at_ms);
            }
            current.call_id = id.clone();
            current.started_at_ms = current.started_at_ms.or(next.started_at_ms);
            return current.clone();
        }
    }
    tools.push(next.clone());
    next
}

/// A native start without its result becomes uncertain when its owning run ends.
/// The parent result cannot establish whether that command succeeded.
pub fn finalize_external_tool_observation(tool: &mut HistoryToolInvocation) {
    if tool.status == HistoryStatus::Running
        && tool.structured.as_ref().is_some_and(|detail| {
            matches!(
                detail.get("event").and_then(Value::as_str),
                Some("item.started" | "item.updated" | "item.completed" | "tool_use")
            )
        })
    {
        tool.status = HistoryStatus::Unknown;
        tool.is_error = None;
    }
}

pub fn normalize_external_tool_history(tools: &mut Vec<HistoryToolInvocation>) {
    let original = std::mem::take(tools);
    for tool in original {
        merge_external_tool_observation(tools, tool);
    }
}

/// Reads an attachment reference within the caller's run authorization.
#[async_trait::async_trait]
pub trait FileReferenceReader: Send + Sync {
    async fn read(
        &self,
        reference: serde_json::Value,
        max_bytes: usize,
        context: &RunContext,
    ) -> Result<ReferencedFile, ToolError>;

    /// Read bytes `[offset, offset + max_bytes)` from an authorized file
    /// reference, reporting the total size so callers can page without loading
    /// the whole file.
    ///
    /// The default falls back to [`Self::read`], requesting `offset + max_bytes`
    /// so the range can be sliced locally. That fallback may report only a
    /// lower bound for `size_bytes` when the source is larger than the requested
    /// prefix; hosts that can stream must override this and report the true
    /// total size.
    async fn read_range(
        &self,
        reference: serde_json::Value,
        offset: u64,
        max_bytes: usize,
        context: &RunContext,
    ) -> Result<ReferencedFileRange, ToolError> {
        let limit = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .saturating_add(max_bytes);
        let file = self.read(reference, limit, context).await?;
        let total = file.bytes.len() as u64;
        let start = usize::try_from(offset)
            .map(|offset| offset.min(file.bytes.len()))
            .unwrap_or(file.bytes.len());
        let end = start.saturating_add(max_bytes).min(file.bytes.len());
        Ok(ReferencedFileRange {
            name: file.name,
            reference: file.reference,
            size_bytes: total,
            offset: start as u64,
            bytes: file.bytes[start..end].to_vec(),
        })
    }
}

#[derive(Clone)]
pub struct ReferencedFile {
    pub name: String,
    pub bytes: Vec<u8>,
    pub reference: serde_json::Value,
}

/// One bounded range read from a file reference. `size_bytes` is the whole
/// file's size, while `offset`/`bytes` describe the returned range.
#[derive(Clone)]
pub struct ReferencedFileRange {
    pub name: String,
    pub reference: serde_json::Value,
    pub size_bytes: u64,
    pub offset: u64,
    pub bytes: Vec<u8>,
}

impl ReferencedFileRange {
    pub fn returned_bytes(&self) -> usize {
        self.bytes.len()
    }
    pub fn next_offset(&self) -> u64 {
        self.offset.saturating_add(self.bytes.len() as u64)
    }
    pub fn eof(&self) -> bool {
        self.next_offset() >= self.size_bytes
    }
}

pub struct FileReferenceReaderService(pub std::sync::Arc<dyn FileReferenceReader>);

/// Resolves deferred internal media URIs (such as `local-media:` or `artifact:`) into raw bytes
/// immediately before model dispatch.
#[crate::extension_point(adapter = crate::MediaSourceResolverPlugin, contribute)]
#[async_trait::async_trait]
pub trait MediaSourceResolver: Send + Sync {
    fn supports(&self, uri: &str) -> bool;
    async fn resolve(&self, uri: &str, run: &RunContext) -> Result<Vec<u8>, crate::AgentError>;
}

pub struct MediaSourceResolverService(pub std::sync::Arc<dyn MediaSourceResolver>);

/// Standard extension point ID for replaceable media hydration and compression.
pub const MEDIA_HYDRATOR_EXTENSION: &str = "framework.media-hydrator";

/// Context passed to a [`MediaHydrator`] implementation before model dispatch.
pub struct MediaHydrationContext<'a> {
    pub model: &'a crate::ModelRef,
    pub descriptor: &'a crate::ModelDescriptor,
    pub run: &'a RunContext,
    pub resolvers: &'a [std::sync::Arc<dyn MediaSourceResolver>],
    pub byte_limit_override: Option<&'a crate::PayloadByteLimitOverride>,
}

/// Replaceable extension point that hydrates deferred media URIs (`local-media:` / `artifact:`)
/// and optionally compresses, deduplicates, or trims inline images prior to model dispatch.
#[crate::extension_point(select, adapter = crate::MediaHydratorPlugin)]
#[async_trait::async_trait]
pub trait MediaHydrator: Send + Sync {
    async fn hydrate(
        &self,
        request: &mut crate::ChatRequest,
        context: &MediaHydrationContext<'_>,
    ) -> Result<(), crate::ModelError>;
}

pub struct MediaHydratorService(pub std::sync::Arc<dyn MediaHydrator>);
